//! 「仅使用物理网络设备」：挑一块物理网卡，把打洞套接字绑到它的地址上。
//!
//! 默认绑 0.0.0.0 时出口跟着系统路由走，机器上开着 TUN（代理、WireGuard、EasyTier 虚拟网卡）时打洞包会从 TUN 出去，
//! STUN 问到的映射是代理出口的，对端打过来收不到。这里只做源地址绑定（Windows 上它已把出口钉到该网卡）；
//! Android 的系统级 VPN 走 per-uid 路由规则，源地址绑定不一定绕得开，属于平台问题。
//!
//! 选择顺序：环境变量 HRAFNSPAN_PHYSICAL_IFACE（网卡名或 IPv4 地址）→ 默认路由指向的网卡 → 名字像物理网卡的里挑一块（WLAN 优先于以太网）。

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

/// 一块物理网卡的 IPv4 地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalIface {
    /// 网卡名（Windows 上是「WLAN」这类别名，Linux 上是 `wlan0`）。
    pub name: String,
    /// 这块网卡的 IPv4 地址，打洞套接字绑它。
    pub ip: Ipv4Addr,
}

/// 名字像虚拟/隧道设备：TUN/TAP、WireGuard、代理客户端、Hyper-V/WSL、容器网桥。
/// 只按名字判断，宁可漏杀不可错杀：错杀真实网卡会让「只走物理网卡」直接失效，漏掉的还有默认路由匹配兜底。
pub fn is_virtual_iface(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    const VIRTUAL: &[&str] = &[
        "tun",
        "tap",
        "wg",
        "wireguard",
        "utun",
        "ppp",
        "pppoe",
        "vpn",
        "clash",
        "mihomo",
        "sing-box",
        "singbox",
        "zerotier",
        "tailscale",
        "vethernet",
        "vmware",
        "virtualbox",
        "vbox",
        "hyper-v",
        "docker",
        "veth",
        "bridge",
        "isatap",
        "teredo",
        "6to4",
        "loopback",
        "ipsec",
    ];
    VIRTUAL.iter().any(|k| n.contains(k))
}

/// 像不像一块「能上网」的物理网卡地址：排除回环、未指定、link-local、组播、广播、198.18.0.0/15（RFC 2544 基准段，代理 TUN 常当网关）。
pub fn is_plausible_physical(ip: Ipv4Addr) -> bool {
    if ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
    {
        return false;
    }
    let [a, b, _, _] = ip.octets();
    !(a == 198 && (b & 0xfe) == 18)
}

fn name_score(name: &str) -> u8 {
    let n = name.to_ascii_lowercase();
    if n.contains("wlan") || n.contains("wi-fi") || n.contains("wifi") || n.contains("无线") {
        30
    } else if n.contains("eth")
        || n.contains("en")
        || n.contains("以太网")
        || n.contains("ethernet")
    {
        20
    } else {
        10
    }
}

/// 本机所有**像物理网卡**的 IPv4 地址（已过滤虚拟设备与不可用地址，按名字/地址去重）。
pub fn physical_ifaces() -> Vec<PhysicalIface> {
    let mut out: Vec<PhysicalIface> = Vec::new();
    let Ok(list) = if_addrs::get_if_addrs() else {
        return out;
    };
    for iface in list {
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        if is_virtual_iface(&iface.name) || !is_plausible_physical(v4.ip) {
            continue;
        }
        if out
            .iter()
            .any(|seen| seen.ip == v4.ip || seen.name == iface.name)
        {
            continue;
        }
        out.push(PhysicalIface {
            name: iface.name,
            ip: v4.ip,
        });
    }
    out
}

/// 默认路由的源地址：往一个公网地址 `connect` 一个 UDP 套接字再读 local_addr（不发包，只做路由查找）；没路由时返回 None。
/// 返回值可能是 TUN 的地址（198.18.x），调用方拿它优先匹配候选网卡，匹配不上再按名字挑。
fn default_route_ipv4() -> Option<Ipv4Addr> {
    let probe = UdpSocket::bind("0.0.0.0:0").ok()?;
    probe
        .set_read_timeout(Some(Duration::from_millis(50)))
        .ok()?;
    // 223.5.5.5 是阿里公共 DNS：国内可达，避免「目标不可达」影响路由查找。
    probe
        .connect(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)), 53))
        .ok()?;
    match probe.local_addr().ok()?.ip() {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    }
}

/// 从候选里挑一块：默认路由那块优先，否则按名字偏好（WLAN > 以太网 > 其它）；拆成纯函数以便测试。
pub fn pick_physical(
    candidates: &[PhysicalIface],
    default_ip: Option<Ipv4Addr>,
) -> Option<PhysicalIface> {
    if candidates.is_empty() {
        return None;
    }
    if let Some(ip) = default_ip {
        if let Some(found) = candidates.iter().find(|c| c.ip == ip) {
            return Some(found.clone());
        }
    }
    let mut sorted: Vec<&PhysicalIface> = candidates.iter().collect();
    sorted.sort_by(|a, b| {
        name_score(&b.name)
            .cmp(&name_score(&a.name))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.ip.cmp(&b.ip))
    });
    sorted.first().map(|c| (*c).clone())
}

/// 选一块用来打洞的物理网卡。没找到就是 None（调用方退回默认绑定）。
pub fn physical_iface() -> Option<PhysicalIface> {
    let candidates = physical_ifaces();
    if candidates.is_empty() {
        return None;
    }
    if let Ok(forced) = std::env::var("HRAFNSPAN_PHYSICAL_IFACE") {
        let forced = forced.trim();
        if !forced.is_empty() {
            if let Some(found) = candidates
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(forced) || c.ip.to_string() == forced)
            {
                return Some(found.clone());
            }
        }
    }
    pick_physical(&candidates, default_route_ipv4())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn iface(name: &str, ip: [u8; 4]) -> PhysicalIface {
        PhysicalIface {
            name: name.to_string(),
            ip: Ipv4Addr::from(ip),
        }
    }

    #[test]
    fn virtual_names_are_rejected() {
        for name in [
            "tun0",
            "FlClash",
            "wg0",
            "vEthernet (WSL (Hyper-V firewall))",
            "utun3",
            "ppp0",
            "docker0",
            "sing-box",
        ] {
            assert!(is_virtual_iface(name), "{name} 应判为虚拟网卡");
        }
    }

    #[test]
    fn real_names_are_kept() {
        for name in ["WLAN", "以太网 2", "eth0", "wlan0", "en0", "Ethernet 3"] {
            assert!(!is_virtual_iface(name), "{name} 不该判为虚拟网卡");
        }
    }

    #[test]
    fn implausible_addresses_are_rejected() {
        for ip in [
            "127.0.0.1",
            "169.254.1.1",
            "198.18.0.1",
            "198.19.255.1",
            "224.0.0.1",
            "0.0.0.0",
        ] {
            assert!(
                !is_plausible_physical(ip.parse().unwrap()),
                "{ip} 不该当物理地址"
            );
        }
        for ip in ["10.0.0.2", "192.168.1.2", "172.16.0.2", "39.144.1.2"] {
            assert!(
                is_plausible_physical(ip.parse().unwrap()),
                "{ip} 应可当物理地址"
            );
        }
    }

    #[test]
    fn default_route_match_wins() {
        let list = [
            iface("以太网", [10, 0, 0, 5]),
            iface("WLAN", [192, 168, 1, 9]),
        ];
        let got = pick_physical(&list, Some(Ipv4Addr::new(10, 0, 0, 5))).unwrap();
        assert_eq!(got.name, "以太网", "默认路由指向的那块应当优先，不看名字");
    }

    #[test]
    fn wlan_beats_ethernet_without_default_route() {
        let list = [
            iface("以太网 2", [10, 1, 1, 2]),
            iface("WLAN", [192, 168, 1, 9]),
        ];
        let got = pick_physical(&list, None).unwrap();
        assert_eq!(got.name, "WLAN");
    }

    #[test]
    fn empty_list_is_none() {
        assert!(pick_physical(&[], Some(Ipv4Addr::new(10, 0, 0, 1))).is_none());
    }
}
