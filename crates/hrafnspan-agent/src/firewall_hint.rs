//! 直连端口的防火墙放行自检：缺规则就补，补不上就打印可直接粘贴的命令。
//! 只在非回环监听时做；Windows 直接丢弃没有放行规则的入站连接，失败表现为控制端连接超时。

use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use hrafnspan_punch::firewall::{
    allow_command, check_inbound, ensure_inbound, FirewallStatus, InboundState, Proto,
};

/// 放行脚本相对「安装目录 / 仓库根」的路径（与 scripts/release-windows.ps1 的摆法一致）。
pub const SCRIPT_RELATIVE: &str = r"scripts\allow-firewall.ps1";

/// 回环地址不需要放行规则：加了也用不上，还会在系统里留一条无人认领的条目。
pub fn needs_inbound_rule(ip: IpAddr) -> bool {
    !ip.is_loopback()
}

/// 传输对应的入向协议：QUIC 走 UDP，其余（TCP/TLS/中继）走 TCP。
pub fn proto_for(quic: bool) -> Proto {
    if quic {
        Proto::Udp
    } else {
        Proto::Tcp
    }
}

/// 自检结论。判定与打日志分开，判定本身就能被单测覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// 规则已在（含 TCP/UDP 都已在的情况）。
    Allowed,
    /// 本次补上了规则。
    Added,
    /// 缺规则且当前权限加不了：需要用户点一次「放行防火墙」。
    NeedsElevation,
    /// 非 Windows / 没有防火墙。
    Unsupported,
    /// 查询或添加失败，结论未知。
    Unknown(String),
}

/// 探测某个端口的入向放行状态；缺失时尝试补规则（失败会落到 NeedsElevation）。
pub fn probe(exe: &Path, proto: Proto, port: u16) -> Probe {
    match check_inbound(exe, proto, port) {
        InboundState::Allowed => Probe::Allowed,
        InboundState::Unsupported => Probe::Unsupported,
        InboundState::Unknown(e) => Probe::Unknown(e),
        InboundState::Missing => match ensure_inbound(exe, port) {
            // 另一个协议已经在了：结论仍是「这个端口是放行的」。
            FirewallStatus::AlreadyAllowed => Probe::Allowed,
            FirewallStatus::Added => Probe::Added,
            FirewallStatus::NeedsElevation => Probe::NeedsElevation,
            FirewallStatus::Unsupported => Probe::Unsupported,
            FirewallStatus::Failed(e) => Probe::Unknown(e),
        },
    }
}

/// 在后台线程里跑自检：起 netsh 要几十到几百毫秒，同步跑会拖慢「已就绪」的时间。
pub fn audit_async(addr: SocketAddr, proto: Proto) {
    let spawned = std::thread::Builder::new()
        .name("fw-selfcheck".into())
        .spawn(move || audit(addr, proto));
    if let Err(e) = spawned {
        tracing::debug!(error = %e, "防火墙自检线程没能启动，跳过本次自检");
    }
}

/// 自检并把结论写进 tracing（外壳读 stderr 上的这些行）。
pub fn audit(addr: SocketAddr, proto: Proto) {
    if !needs_inbound_rule(addr.ip()) {
        tracing::debug!(%addr, "监听在回环地址上，跳过防火墙自检");
        return;
    }
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(event = "firewall_check_failed", error = %e, "取本进程路径失败，无法检查防火墙规则");
            return;
        }
    };
    let port = addr.port();
    match probe(&exe, proto, port) {
        Probe::Allowed => tracing::info!(
            event = "firewall_ok",
            port,
            proto = proto.as_label(),
            "直连端口已有入向放行规则"
        ),
        Probe::Added => tracing::info!(
            event = "firewall_added",
            port,
            proto = proto.as_label(),
            "已添加直连端口的入向放行规则（当前有管理员权限）"
        ),
        Probe::NeedsElevation => {
            let command = allow_command(SCRIPT_RELATIVE, port, &exe);
            tracing::warn!(
                event = "firewall_hint",
                port,
                proto = proto.as_label(),
                upstream = "direct",
                command = %command,
                "直连端口缺少入向放行规则，其它设备连过来会被 Windows 防火墙静默丢弃；点「放行防火墙」或执行 command 里的命令（需要管理员）"
            );
        }
        Probe::Unsupported => tracing::debug!(
            event = "firewall_check_skipped",
            port,
            "当前平台没有可检查的防火墙规则"
        ),
        Probe::Unknown(e) => tracing::warn!(
            event = "firewall_check_failed",
            port,
            error = %e,
            "检查防火墙入向规则失败，无法确认直连端口是否已放行"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn loopback_needs_no_rule() {
        assert!(!needs_inbound_rule(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!needs_inbound_rule(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(needs_inbound_rule(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(needs_inbound_rule(IpAddr::V4(Ipv4Addr::new(
            192, 168, 1, 5
        ))));
        assert!(needs_inbound_rule(IpAddr::V6(Ipv6Addr::UNSPECIFIED)));
    }

    #[test]
    fn proto_follows_the_transport() {
        assert_eq!(proto_for(false), Proto::Tcp);
        assert_eq!(proto_for(true), Proto::Udp);
    }

    #[test]
    fn script_path_points_at_the_shipped_script() {
        assert!(SCRIPT_RELATIVE.ends_with("allow-firewall.ps1"));
        assert!(SCRIPT_RELATIVE.contains("scripts"));
    }
}
