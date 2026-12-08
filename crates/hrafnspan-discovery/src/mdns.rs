//! mDNS / DNS-SD 发现：广播被挡住的网络里的补充通道（Windows 移动热点 ICS、企业 AP 常把定向广播和客户端互访都掐掉，
//! mDNS 走组播 224.0.0.251，在只放行 Bonjour 的网络里仍可用）。默认关闭，被控端 --mdns on 才开。

use crate::{local_ipv4_addrs, Announcement, Beacon, DiscoveryError};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

/// 服务类型：`_hrafnspan._tcp.local.`（DNS-SD 规范要求以点结尾）。
pub const MDNS_SERVICE: &str = "_hrafnspan._tcp.local.";
/// TXT 记录里设备名的键。实例名会被系统改写/截断，所以名字单独存一份。
const TXT_NAME: &str = "name";
/// TXT 记录里的信标版本，将来改格式可以据此拒绝不认识的信标。
const TXT_VERSION: &str = "v";
/// TXT 版本值。
const VERSION: &str = "1";

/// 一个已注册的 mDNS 服务；Drop 时注销并关掉守护线程。
pub struct MdnsAdvertiser {
    daemon: ServiceDaemon,
    fullname: String,
}

impl MdnsAdvertiser {
    /// 完整服务名（`实例._hrafnspan._tcp.local.`），仅用于日志。
    pub fn fullname(&self) -> &str {
        &self.fullname
    }
}

impl Drop for MdnsAdvertiser {
    fn drop(&mut self) {
        // 注销失败无所谓：进程退出后记录会随 TTL 过期，这里只是让同网段尽快看不到我们。
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// 把设备名变成合法的 DNS-SD 实例名：去掉点（会破坏标签边界）与控制字符，限制长度。
fn instance_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && *c != '.')
        .take(40)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "hrafnspan".to_string()
    } else {
        cleaned.to_string()
    }
}

/// 挑一个「最像真实局域网」的 IPv4：只按是否私有挑会选到 Hyper-V / ICS 的虚拟网卡（地址也是私有但连不上），
/// 所以先按名字剔除虚拟设备，再偏好 Wi-Fi / 以太网，最后才退回私有地址。
fn preferred_ipv4() -> Option<Ipv4Addr> {
    const VIRTUAL_HINTS: [&str; 6] = [
        "vethernet",
        "vmware",
        "virtual",
        "loopback",
        "bluetooth",
        "npcap",
    ];
    const PHYSICAL_HINTS: [&str; 4] = ["wi-fi", "wlan", "ethernet", "以太网"];

    let mut best: Option<(i32, Ipv4Addr)> = None;
    if let Ok(list) = if_addrs::get_if_addrs() {
        for iface in list {
            let if_addrs::IfAddr::V4(v4) = iface.addr else {
                continue;
            };
            let ip = v4.ip;
            if ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() {
                continue;
            }
            let name = iface.name.to_ascii_lowercase();
            if VIRTUAL_HINTS.iter().any(|h| name.contains(h)) {
                continue;
            }
            let mut score = 0;
            if PHYSICAL_HINTS.iter().any(|h| name.contains(h)) {
                score += 10;
            }
            if ip.is_private() {
                score += 5;
            }
            match best {
                // 同分时保留先出现的那个：网卡顺序本身已经按系统优先级排过。
                Some((s, _)) if s >= score => {}
                _ => best = Some((score, ip)),
            }
        }
    }
    best.map(|(_, ip)| ip).or_else(|| {
        let all = local_ipv4_addrs();
        all.iter()
            .copied()
            .find(|ip| ip.is_private())
            .or_else(|| all.first().copied())
    })
}

/// 注册 mDNS 服务。成功返回的句柄必须一直活着，否则记录会立刻消失。
pub fn advertise(name: &str, port: u16) -> Result<MdnsAdvertiser, DiscoveryError> {
    // 先按广播的同一套规则校验名字，避免两条通道对「合法名字」的定义不一致。
    let beacon = Beacon::new(name, port)?;
    let ip =
        preferred_ipv4().ok_or_else(|| DiscoveryError::Mdns("本机没有可用的 IPv4 地址".into()))?;
    let instance = instance_name(&beacon.name);
    // 主机名只用于 A 记录，给个稳定且不会和别的机器撞的值。
    let host = format!("hrafnspan-{port}.local.");
    let props = [(TXT_NAME, beacon.name.as_str()), (TXT_VERSION, VERSION)];
    let info = ServiceInfo::new(
        MDNS_SERVICE,
        &instance,
        &host,
        IpAddr::V4(ip),
        beacon.port,
        &props[..],
    )
    .map_err(|e| DiscoveryError::Mdns(format!("构造服务信息失败: {e}")))?;
    let fullname = info.get_fullname().to_string();
    let daemon =
        ServiceDaemon::new().map_err(|e| DiscoveryError::Mdns(format!("启动 mDNS 失败: {e}")))?;
    daemon
        .register(info)
        .map_err(|e| DiscoveryError::Mdns(format!("注册服务失败: {e}")))?;
    tracing::info!(event = "mdns_advertise", fullname = %fullname, addr = %ip, port, "mDNS 服务已注册");
    Ok(MdnsAdvertiser { daemon, fullname })
}

/// 浏览 mDNS 服务，最多等 `timeout`；返回类型与广播扫描一致，调用方可直接合并去重。
pub fn browse(timeout: Duration) -> Result<Vec<Announcement>, DiscoveryError> {
    let daemon =
        ServiceDaemon::new().map_err(|e| DiscoveryError::Mdns(format!("启动 mDNS 失败: {e}")))?;
    let rx = daemon
        .browse(MDNS_SERVICE)
        .map_err(|e| DiscoveryError::Mdns(format!("浏览服务失败: {e}")))?;
    let deadline = Instant::now() + timeout;
    let mut out: Vec<Announcement> = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                if let Some(a) = to_announcement(&info) {
                    // 同一个服务可能因为多网卡被解析多次：按连接地址去重。
                    if !out.iter().any(|x| x.connect_addr() == a.connect_addr()) {
                        out.push(a);
                    }
                }
            }
            // 其余事件（发现/移除/搜索结束）对「列设备」没有增量信息。
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(MDNS_SERVICE);
    let _ = daemon.shutdown();
    Ok(out)
}

/// 把一条解析结果翻成广播用的同一种结构；字段不合法就丢弃这一条。
fn to_announcement(info: &ResolvedService) -> Option<Announcement> {
    let port = info.get_port();
    // 名字优先取 TXT，缺失时退回实例名（实例名后面的 ._hrafnspan._tcp.local. 要切掉）。
    let name = info
        .get_property_val_str(TXT_NAME)
        .map(str::to_string)
        .unwrap_or_else(|| {
            info.get_fullname()
                .split('.')
                .next()
                .unwrap_or("hrafnspan")
                .to_string()
        });
    let beacon = Beacon::new(name, port).ok()?;
    let ip = info.get_addresses_v4().into_iter().next()?;
    Some(Announcement {
        beacon,
        from: SocketAddr::new(IpAddr::V4(ip), port),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names_are_sanitized() {
        assert_eq!(instance_name("书房的电脑"), "书房的电脑");
        // 点会破坏 DNS 标签边界，必须去掉。
        assert_eq!(instance_name("my.pc"), "mypc");
        assert_eq!(instance_name("  "), "hrafnspan");
        assert_eq!(instance_name("a\u{7}b"), "ab");
        // 超长名字截断到 40 个字符，避免超过单个标签上限。
        assert_eq!(instance_name(&"x".repeat(80)).chars().count(), 40);
    }

    #[test]
    fn preferred_ipv4_is_not_link_local_when_possible() {
        // 这台机器上可能没有网卡（CI），所以只断言「有就优先私有」这条不变量。
        if let Some(ip) = preferred_ipv4() {
            let all = local_ipv4_addrs();
            if all.iter().any(|x| x.is_private()) {
                assert!(ip.is_private(), "应优先私有地址，实际 {ip}");
            }
        }
    }

    /// 真机自检：注册一个服务，再从同一进程浏览回来。
    /// 依赖本机允许组播（Windows 防火墙放行或同机回环）。
    #[test]
    #[ignore = "需要本机允许 mDNS 组播，用 --ignored 手动跑"]
    fn advertise_then_browse_finds_self() {
        let adv = advertise("mdns-test", 9711).expect("注册失败");
        let found = browse(Duration::from_secs(3)).expect("浏览失败");
        assert!(
            found
                .iter()
                .any(|a| a.beacon.name == "mdns-test" && a.beacon.port == 9711),
            "没扫到自己: {:?}",
            found.iter().map(|a| a.connect_addr()).collect::<Vec<_>>()
        );
        drop(adv);
    }
}
