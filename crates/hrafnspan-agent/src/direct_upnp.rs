//! --upnp：把直连监听端口映射到公网，并把公网端点交给 presence 上报。
//! 只支持 IPv4 网关（IGD / NAT-PMP）；只在直连监听且非回环时建映射，默认关闭，失败只 warn。
//! 对外可见形态只有一份快照：拿不到就不报，不让已失效的地址继续挂在服务端。

use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hrafnspan_upnp::{try_map, PortMapLease, Proto};
use tracing::{info, warn};

/// 请求的租约秒数：短到路由器回收不心疼，长到偶发一次续租失败不会让映射提前消失。
pub(crate) const LEASE_SECS: u32 = 300;

/// 续租间隔下限。租约再短也不会比这更勤：部分家用路由对高频 AddPortMapping
/// 会直接返回错误，反而把好好的映射打成「续租失败」。
const MIN_RENEW_INTERVAL: Duration = Duration::from_secs(15);

/// 连续续租失败到这一次数就撤回上报：3 × 150s = 450s > 300s 租约，
/// 此时网关那份租约必然已到期，继续上报等于伪造一个连不上的端点。
const RENEW_FAILURE_LIMIT: u32 = 3;

/// 一次成功映射的对外端点快照。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MappedEndpoint {
    /// 已经过 public_endpoint 校验的 ip:port，presence 直接用它上报。
    pub addr: String,
    pub external_ip: IpAddr,
    pub external_port: u16,
    pub internal_port: u16,
}

/// 映射快照的共享槽：后台任务写，presence 线程读。
/// 用 std Mutex 而不是 tokio 锁：临界区只有一次 clone，presence 侧也在 spawn_blocking 里跑。
#[derive(Clone, Default)]
pub(crate) struct Shared(Arc<Mutex<Option<MappedEndpoint>>>);

impl Shared {
    /// 当前是否有一个「网关已经接受、且地址真的能从公网到达」的端点。
    pub(crate) fn snapshot(&self) -> Option<MappedEndpoint> {
        match self.0.lock() {
            Ok(guard) => guard.clone(),
            // 锁中毒说明别的线程 panic；读最后写入的那份快照，比让 presence 永远不再报 UPnP 更接近事实。
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn store(&self, endpoint: Option<MappedEndpoint>) {
        match self.0.lock() {
            Ok(mut guard) => *guard = endpoint,
            Err(poisoned) => *poisoned.into_inner() = endpoint,
        }
    }
}

/// 这次启动要不要建映射；Err 里是写进 upnp_unavailable 的 reason。
///
/// 纯函数：不碰 socket，测试能直接覆盖「中继 / 回环 / 没有端口 / 正常直连」四档。
pub(crate) fn mapping_target(
    port: Option<u16>,
    proto: Option<Proto>,
    loopback_only: bool,
) -> Result<(u16, Proto), &'static str> {
    let (Some(port), Some(proto)) = (port, proto) else {
        // 中继模式：只连出，没有入站端口可映射。
        return Err("relay_mode");
    };
    if port == 0 {
        return Err("no_listen_port");
    }
    if loopback_only {
        // 网关只会把公网端口转发到内网网卡地址，回环上的监听收不到。
        return Err("loopback_only");
    }
    Ok((port, proto))
}

/// 续租间隔：租约的一半，且不低于 MIN_RENEW_INTERVAL。
/// 比 crate 推荐的 240s/300s 更保守一档，给网关重启、DHCP 换网段留一次重试余量。
pub(crate) fn renew_interval(lease_secs: u32) -> Duration {
    let half = Duration::from_secs(u64::from(lease_secs) / 2);
    half.max(MIN_RENEW_INTERVAL)
}

/// 续租连续失败这么多次后是否该撤回上报（见 RENEW_FAILURE_LIMIT）。
pub(crate) fn withdraw_after(failures: u32) -> bool {
    failures >= RENEW_FAILURE_LIMIT
}

/// 映射协议在日志里的名字，和 --transport 的取值保持一致，方便 grep。
pub(crate) fn proto_label(proto: Proto) -> &'static str {
    match proto {
        Proto::Tcp => "tcp",
        Proto::Udp => "udp",
    }
}

/// 网关报的 external_ip 是否真能从公网打进来：CGNAT（100.64/10）、内网、回环、链路本地、
/// 文档网段都不算（说明路由器自己也在 NAT 后面），报这种地址会让控制端白等一次超时。
pub(crate) fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        // 本 crate 只支持 IPv4 网关，UPnP 答复里不可能出现可用的 v6 地址。
        IpAddr::V6(_) => false,
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [first, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_documentation()
        // 0.0.0.0/8（本网络）与 240.0.0.0/4（保留）都不是可路由的公网地址。
        || first == 0
        || first >= 240
        || is_cgnat(ip))
}

/// 100.64.0.0/10：运营商级 NAT。Ipv4Addr::is_private 不含它，但可达性
/// 与内网地址完全一样（很多移动/小区宽带的「公网 IP」就落在这里）。
fn is_cgnat(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 100 && (64..=127).contains(&second)
}

/// 组装 presence 要用的 ip:port；不可对外的地址或不合法端口返回 None。
pub(crate) fn public_endpoint(ip: IpAddr, port: u16) -> Option<String> {
    if port == 0 || !is_public_ip(ip) {
        return None;
    }
    Some(format!("{ip}:{port}"))
}

/// 从租约字段得到快照。external_ip 缺失（网关不答 GetExternalIPAddress）
/// 或不是公网地址时不产生快照：宁可不报，也不报一个连不上的地址。
pub(crate) fn endpoint_from(
    internal_port: u16,
    external_ip: Option<IpAddr>,
    external_port: u16,
) -> Option<MappedEndpoint> {
    let external_ip = external_ip?;
    let addr = public_endpoint(external_ip, external_port)?;
    Some(MappedEndpoint {
        addr,
        external_ip,
        external_port,
        internal_port,
    })
}

/// 起后台映射任务并返回快照槽。立即返回，不等网关。
pub(crate) fn spawn(port: u16, proto: Proto) -> Shared {
    let shared = Shared::default();
    let slot = shared.clone();
    info!(
        event = "upnp_start",
        proto = proto_label(proto),
        internal_port = port,
        lease_secs = LEASE_SECS,
        "开始在默认网关上建立端口映射（后台任务，不阻塞监听与 accept 循环）"
    );
    tokio::spawn(async move {
        let mapped = tokio::task::spawn_blocking(move || try_map(port, proto, LEASE_SECS)).await;
        let lease: PortMapLease = match mapped {
            Ok(Some(lease)) => lease,
            Ok(None) => {
                warn!(
                    event = "upnp_unavailable",
                    proto = proto_label(proto),
                    internal_port = port,
                    reason = "no_gateway",
                    "没找到可用的 UPnP/NAT-PMP 网关，本次不建立端口映射（直连/中继都不受影响）"
                );
                return;
            }
            Err(err) => {
                warn!(
                    event = "upnp_unavailable",
                    proto = proto_label(proto),
                    internal_port = port,
                    reason = "join_failed",
                    error = %err,
                    "UPnP 映射任务异常结束，本次不建立端口映射（直连/中继都不受影响）"
                );
                return;
            }
        };

        let endpoint = match endpoint_from(
            lease.internal_port(),
            lease.external_ip(),
            lease.external_port(),
        ) {
            Some(endpoint) => endpoint,
            None => {
                let reason = if lease.external_ip().is_none() {
                    "no_external_ip"
                } else {
                    "external_ip_not_public"
                };
                warn!(
                    event = "upnp_unavailable",
                    proto = proto_label(proto),
                    internal_port = lease.internal_port(),
                    external_port = lease.external_port(),
                    external_ip = ?lease.external_ip(),
                    reason = reason,
                    "映射已在网关上建立，但拿不到可对外的公网地址（CGNAT/内网），不上报 presence"
                );
                // 不上报就不该留着这条映射：显式撤销，别把路由器的端口表占住。
                let _ = tokio::task::spawn_blocking(move || drop(lease)).await;
                return;
            }
        };

        info!(
            event = "upnp_mapped",
            proto = proto_label(proto),
            internal_port = endpoint.internal_port,
            external_ip = %endpoint.external_ip,
            external_port = endpoint.external_port,
            addr = %endpoint.addr,
            "UPnP 端口映射成功，公网端点已加入 presence 上报"
        );
        slot.store(Some(endpoint));
        renew_loop(lease, proto, slot).await;
    });
    shared
}

/// 周期续租；续租失败到撤回阈值就清掉快照并撤销映射。
/// renew 是阻塞调用（最长等网关一两秒），每轮都扔进 blocking 池，不占 tokio worker。
async fn renew_loop(mut lease: PortMapLease, proto: Proto, slot: Shared) {
    let interval = renew_interval(LEASE_SECS);
    let mut failures = 0u32;
    loop {
        tokio::time::sleep(interval).await;
        let internal_port = lease.internal_port();
        let external_port = lease.external_port();
        let renewed = tokio::task::spawn_blocking(move || {
            let ok = lease.renew();
            (lease, ok)
        })
        .await;
        let (returned, ok) = match renewed {
            Ok(value) => value,
            Err(err) => {
                // 续租任务 panic/取消：租约随闭包一起丢了，这条映射已经不可维护。
                warn!(
                    event = "upnp_renew_failed",
                    proto = proto_label(proto),
                    internal_port,
                    external_port,
                    error = %err,
                    "续租任务异常结束，撤回 presence 上报的 UPnP 端点"
                );
                slot.store(None);
                return;
            }
        };
        lease = returned;
        if ok {
            if failures > 0 {
                info!(
                    event = "upnp_renewed",
                    proto = proto_label(proto),
                    internal_port,
                    external_port,
                    failures,
                    "UPnP 续租恢复正常"
                );
            }
            failures = 0;
            continue;
        }
        failures += 1;
        warn!(
            event = "upnp_renew_failed",
            proto = proto_label(proto),
            internal_port,
            external_port,
            failures,
            "UPnP 续租失败（网关重启/不支持长租约/网络切换），稍后重试"
        );
        if withdraw_after(failures) {
            slot.store(None);
            warn!(
                event = "upnp_unavailable",
                proto = proto_label(proto),
                internal_port,
                external_port,
                failures,
                "连续续租失败，撤回 presence 上报的 UPnP 端点（网关侧租约应已到期）"
            );
            // Drop 会尽力删除映射；它自己要 ~2s，放 blocking 池里等。
            let _ = tokio::task::spawn_blocking(move || drop(lease)).await;
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 中继、回环、没有端口都必须拒绝，直连 TCP/QUIC 才放行。
    #[test]
    fn only_direct_listeners_get_a_mapping() {
        assert_eq!(mapping_target(None, None, false), Err("relay_mode"));
        assert_eq!(mapping_target(Some(9500), None, false), Err("relay_mode"));
        assert_eq!(
            mapping_target(Some(9500), Some(Proto::Tcp), true),
            Err("loopback_only"),
            "映射到 127.0.0.1 的端口从外面打不进来"
        );
        assert_eq!(
            mapping_target(Some(0), Some(Proto::Udp), false),
            Err("no_listen_port")
        );
        assert_eq!(
            mapping_target(Some(9500), Some(Proto::Tcp), false),
            Ok((9500, Proto::Tcp))
        );
        assert_eq!(
            mapping_target(Some(9600), Some(Proto::Udp), false),
            Ok((9600, Proto::Udp))
        );
    }

    /// 续租节奏：租约一半；短租约有下限；撤回阈值必须晚于租约到期。
    #[test]
    fn renew_interval_follows_the_lease_and_the_floor() {
        assert_eq!(renew_interval(300), Duration::from_secs(150));
        assert_eq!(renew_interval(600), Duration::from_secs(300));
        assert_eq!(
            renew_interval(20),
            MIN_RENEW_INTERVAL,
            "短租约不能变成高频续租"
        );
        assert_eq!(renew_interval(0), MIN_RENEW_INTERVAL);

        let default_interval = renew_interval(LEASE_SECS);
        assert!(
            u64::from(RENEW_FAILURE_LIMIT) * default_interval.as_secs() > u64::from(LEASE_SECS),
            "撤回前要给够超过一个租约的时长，否则会先撤掉还在生效的映射"
        );
        assert!(!withdraw_after(RENEW_FAILURE_LIMIT - 1));
        assert!(withdraw_after(RENEW_FAILURE_LIMIT));
    }

    /// 只有真能从公网到达的 IPv4 才允许上报。
    #[test]
    fn public_endpoint_accepts_only_routable_ipv4() {
        let public: IpAddr = "8.8.8.8".parse().expect("测试 IP");
        assert_eq!(
            public_endpoint(public, 9500).as_deref(),
            Some("8.8.8.8:9500")
        );

        for rejected in [
            "192.168.1.5",
            "10.1.2.3",
            "172.16.0.9",
            "100.64.1.2",      // CGNAT 起点
            "100.127.255.254", // CGNAT 终点
            "127.0.0.1",
            "169.254.3.4",
            "0.0.0.0",
            "203.0.113.7", // TEST-NET-3
            "240.0.0.1",   // 保留段
            "2001:4860::1",
        ] {
            let ip: IpAddr = rejected.parse().expect("测试 IP");
            assert_eq!(
                public_endpoint(ip, 9500),
                None,
                "{rejected} 不能被当成公网端点上报"
            );
        }
        // 100.128/10 已经出了 CGNAT 段，按公网处理。
        assert_eq!(
            public_endpoint("100.128.0.1".parse().expect("测试 IP"), 9500).as_deref(),
            Some("100.128.0.1:9500")
        );
        // 端口 0 不成端点，无论 IP 多公网。
        assert_eq!(public_endpoint(public, 0), None);
    }

    /// 快照只由网关的真实答复产生：缺 external_ip 或不公网都不产生。
    #[test]
    fn snapshot_requires_a_verified_public_address() {
        let endpoint = endpoint_from(9500, Some("8.8.8.8".parse().expect("测试 IP")), 40000)
            .expect("公网地址应能生成快照");
        assert_eq!(endpoint.addr, "8.8.8.8:40000");
        assert_eq!(endpoint.internal_port, 9500);
        assert_eq!(
            endpoint.external_port, 40000,
            "端口保持失败时公网端口可以不同"
        );

        assert_eq!(
            endpoint_from(9500, None, 40000),
            None,
            "问不到公网 IP 就不报"
        );
        assert_eq!(
            endpoint_from(9500, Some("192.168.1.7".parse().expect("测试 IP")), 40000),
            None,
            "内网地址不能当公网端点"
        );
    }

    /// 共享槽的写入/撤回都反映在 snapshot 上；默认是空的。
    #[test]
    fn shared_slot_tracks_the_current_mapping() {
        let shared = Shared::default();
        assert_eq!(shared.snapshot(), None);

        let endpoint = endpoint_from(9500, Some("8.8.8.8".parse().expect("测试 IP")), 9500)
            .expect("公网地址应能生成快照");
        shared.store(Some(endpoint.clone()));
        assert_eq!(shared.snapshot(), Some(endpoint));

        // presence 拿到的是克隆：槽被撤回不影响已经读到的那一份。
        let shared_reader = shared.clone();
        let read = shared_reader.snapshot().expect("应读到快照");
        shared.store(None);
        assert_eq!(shared.snapshot(), None);
        assert_eq!(read.addr, "8.8.8.8:9500");
    }

    #[test]
    fn proto_label_matches_transport_values() {
        assert_eq!(proto_label(Proto::Tcp), "tcp");
        assert_eq!(proto_label(Proto::Udp), "udp");
    }
}
