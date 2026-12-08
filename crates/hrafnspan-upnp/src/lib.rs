//! UPnP IGD / NAT-PMP 端口映射（同步阻塞封装，异步后端由单线程 tokio runtime 驱动，调用方放进 spawn_blocking）。
//! 端口策略：先请求「公网端口 = 本地端口」（端口保持），网关报冲突时退化为任意公网端口（真实端口见 PortMapLease::external_port）。
//! 限制：只支持 IPv4 网关、不支持 PCP、IGD 走明文 HTTP。
//! 移植自上游项目，LGPL-3.0；出处见同目录 NOTICE。

#![forbid(unsafe_code)]

mod igd;
mod nat_pmp;

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use crate::igd::IgdBackend;
use crate::nat_pmp::NatPmpBackend;

/// SSDP 搜索总超时。
pub(crate) const UPNP_SEARCH_TIMEOUT: Duration = Duration::from_secs(1);
/// 单个 SSDP 响应的等待时间。
pub(crate) const UPNP_SEARCH_RESPONSE_TIMEOUT: Duration = Duration::from_millis(300);
/// NAT-PMP 响应等待时间。
pub(crate) const NAT_PMP_RESPONSE_TIMEOUT: Duration = Duration::from_secs(1);
/// 推荐续租间隔：租约 300 秒，240 秒时续一次。
pub const RECOMMENDED_RENEW_INTERVAL: Duration = Duration::from_secs(240);
/// Drop 时撤销映射最多等这么久，避免坏网关拖死进程退出。
const DROP_REMOVE_TIMEOUT: Duration = Duration::from_secs(2);

/// 端口映射的传输层协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Proto {
    /// UDP 端口映射。
    Udp,
    /// TCP 端口映射。
    Tcp,
}

impl Proto {
    pub(crate) fn upnp(self) -> igd_next::PortMappingProtocol {
        match self {
            Proto::Udp => igd_next::PortMappingProtocol::UDP,
            Proto::Tcp => igd_next::PortMappingProtocol::TCP,
        }
    }

    pub(crate) fn nat_pmp(self) -> natpmp::Protocol {
        match self {
            Proto::Udp => natpmp::Protocol::UDP,
            Proto::Tcp => natpmp::Protocol::TCP,
        }
    }
}

/// 一条端口映射租约。Drop 时尽最大努力删除映射，失败静默。
pub struct PortMapLease {
    backend: Backend,
    proto: Proto,
    external_ip: Option<IpAddr>,
    external_port: u16,
    internal_port: u16,
    lease_secs: u32,
    description: String,
    mapped: bool,
}

impl PortMapLease {
    fn new(
        backend: Backend,
        proto: Proto,
        external_ip: Option<IpAddr>,
        external_port: u16,
        internal_port: u16,
        lease_secs: u32,
        description: String,
    ) -> Self {
        Self {
            backend,
            proto,
            external_ip,
            external_port,
            internal_port,
            lease_secs,
            description,
            mapped: true,
        }
    }

    /// 建映射时问到的公网 IP；查询失败则为 None。
    pub fn external_ip(&self) -> Option<IpAddr> {
        self.external_ip
    }

    /// 公网端口。端口保持成功时等于 internal_port，退化时可能不同。
    pub fn external_port(&self) -> u16 {
        self.external_port
    }

    /// 本地（内网）端口。
    pub fn internal_port(&self) -> u16 {
        self.internal_port
    }

    /// 重新 AddPortMapping / 续租，刷新租约。成功返回 true。
    pub fn renew(&mut self) -> bool {
        let backend = self.backend.clone();
        let proto = self.proto;
        let external_port = self.external_port;
        let lease_secs = self.lease_secs;
        let description = self.description.clone();
        let renewed = run_blocking(async move {
            backend
                .renew_owned(proto, external_port, lease_secs, description)
                .await
        });
        renewed == Some(true)
    }
}

impl Drop for PortMapLease {
    fn drop(&mut self) {
        if !self.mapped {
            return;
        }
        let backend = self.backend.clone();
        let proto = self.proto;
        let external_port = self.external_port;
        // 删除失败不影响任何事：租约到期网关也会自己清掉。
        let _ = run_blocking(async move {
            let _ = tokio::time::timeout(
                DROP_REMOVE_TIMEOUT,
                backend.remove_owned(proto, external_port),
            )
            .await;
        });
    }
}

/// 两个后端共用的操作入口。
#[derive(Clone)]
enum Backend {
    NatPmp(NatPmpBackend),
    Igd(IgdBackend),
}

impl Backend {
    async fn renew_owned(
        self,
        proto: Proto,
        external_port: u16,
        lease_secs: u32,
        description: String,
    ) -> bool {
        match self {
            Backend::NatPmp(backend) => backend.renew(proto, external_port, lease_secs).await,
            Backend::Igd(backend) => {
                backend
                    .renew(proto, external_port, lease_secs, description)
                    .await
            }
        }
    }

    async fn remove_owned(self, proto: Proto, external_port: u16) -> bool {
        match self {
            Backend::NatPmp(backend) => backend.remove(proto, external_port).await,
            Backend::Igd(backend) => backend.remove(proto, external_port).await,
        }
    }
}

/// 在默认网关上为 internal_port 建立映射；先试 NAT-PMP，不通再试 IGD（NAT-PMP 无法只查外部 IP，这条路径只有建映射）。
pub fn try_map(internal_port: u16, proto: Proto, lease_secs: u32) -> Option<PortMapLease> {
    if internal_port == 0 {
        return None;
    }
    run_blocking(async move {
        if let Some((backend, external_port, external_ip)) =
            nat_pmp::establish(internal_port, proto, lease_secs).await
        {
            return Some(PortMapLease::new(
                Backend::NatPmp(backend),
                proto,
                external_ip,
                external_port,
                internal_port,
                lease_secs,
                mapping_description(internal_port),
            ));
        }
        igd::establish(None, UPNP_SEARCH_TIMEOUT, internal_port, proto, lease_secs).await
    })
    .flatten()
}

/// 只查外部 IP（不建映射）。
pub fn external_ip(_proto: Proto) -> Option<IpAddr> {
    run_blocking(async move {
        if let Some(ip) = nat_pmp::external_ip().await {
            return Some(ip);
        }
        igd::external_ip(None, UPNP_SEARCH_TIMEOUT).await
    })
    .flatten()
}

/// 便于测试：指定 SSDP 目标与整体搜索超时，只走 IGD 后端（控制请求仍由 igd-next 的超时约束）。
pub fn try_map_with(
    target: SocketAddr,
    timeout: Duration,
    internal_port: u16,
    proto: Proto,
    lease_secs: u32,
) -> Option<PortMapLease> {
    if internal_port == 0 {
        return None;
    }
    let timeout = if timeout.is_zero() {
        UPNP_SEARCH_TIMEOUT
    } else {
        timeout
    };
    run_blocking(igd::establish(
        Some(target),
        timeout,
        internal_port,
        proto,
        lease_secs,
    ))
    .flatten()
}

pub(crate) fn mapping_description(internal_port: u16) -> String {
    format!("hrafnspan-{}-{internal_port}", std::process::id())
}

/// 在内部单线程 runtime 上跑一个 future；调用方已在 tokio runtime 里时改到独立线程跑，避免嵌套 runtime panic。
fn run_blocking<F, T>(future: F) -> Option<T>
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    fn new_runtime() -> Option<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
    }

    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::spawn(move || new_runtime().map(|runtime| runtime.block_on(future)))
            .join()
            .ok()
            .flatten();
    }
    new_runtime().map(|runtime| runtime.block_on(future))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapping_description_uses_own_prefix() {
        let text = mapping_description(40000);
        assert_eq!(text, format!("hrafnspan-{}-40000", std::process::id()));
        assert!(text.len() <= 64);
    }

    #[test]
    fn rejects_port_zero_without_touching_network() {
        assert!(try_map(0, Proto::Udp, 300).is_none());
    }

    #[test]
    fn proto_maps_to_both_protocol_families() {
        assert_eq!(Proto::Udp.upnp(), igd_next::PortMappingProtocol::UDP);
        assert_eq!(Proto::Tcp.upnp(), igd_next::PortMappingProtocol::TCP);
        assert_eq!(Proto::Udp.nat_pmp(), natpmp::Protocol::UDP);
        assert_eq!(Proto::Tcp.nat_pmp(), natpmp::Protocol::TCP);
    }

    #[test]
    fn run_blocking_works_outside_and_inside_runtime() {
        assert_eq!(run_blocking(async { 7u8 }), Some(7));

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("测试 runtime");
        let value = runtime.block_on(async { run_blocking(async { 9u8 }) });
        assert_eq!(value, Some(9));
    }
}
