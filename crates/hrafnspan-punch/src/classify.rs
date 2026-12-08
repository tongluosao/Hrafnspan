//! 判断「到对端这条路」的 NAT 类型：同一个套接字朝不同目的发包时公网端口会不会变。
//! 不变是锥形（对端可按公布的端口直接打进），会变是对称型（公布的端口只对那个 STUN 有效，对端必须撒包去撞）。
//! 不用 CHANGE-REQUEST 四连测法：今天大量公共 STUN 只做 RFC 5389，而它区分的是全锥/地址限制/端口限制这些对打洞意义不大的细节。

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use crate::sym::SocketSet;
use crate::{stun_reflexive_host, NatKind};

/// 一条路径的粗分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathClass {
    /// 锥形：到不同 STUN 看到同一个公网端口，对端能直接打进来。
    Cone { observed: Option<SocketAddr> },
    /// 对称型：公网端口随目的变，只能靠撒包撞。
    Symmetric { min_port: u16, max_port: u16 },
    /// 问不出来（没有 STUN 应答，或都不支持）。
    Unknown { reason: String },
}

impl PathClass {
    pub fn is_symmetric(&self) -> bool {
        matches!(self, Self::Symmetric { .. })
    }

    /// 是否值得让对端朝我们撒包：只有对称型需要。
    pub fn needs_sweep(&self) -> bool {
        self.is_symmetric()
    }

    /// 给日志/界面看的一句话。
    pub fn describe(&self) -> String {
        match self {
            Self::Cone {
                observed: Some(addr),
            } => format!("锥形（公网 {addr}）"),
            Self::Cone { observed: None } => "锥形".to_string(),
            Self::Symmetric { min_port, max_port } => {
                format!("对称型（端口 {min_port}–{max_port} 随目的变化）")
            }
            Self::Unknown { reason } => format!("未知（{reason}）"),
        }
    }
}

/// 问若干个 STUN 服务器判断这条路是否对称型：主机名按套接字族各选一个地址，问不出来的跳过；
/// 拿到两个及以上不同公网端口即对称，全同即锥形，一个都没问到返回 Unknown。
pub fn classify_path(socket: &UdpSocket, servers: &[String], timeout: Duration) -> PathClass {
    let mut samples: Vec<SocketAddr> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    for server in servers {
        let server = server.trim();
        if server.is_empty() {
            continue;
        }
        match stun_reflexive_host(socket, server, timeout) {
            Ok(addr) => {
                if !samples.iter().any(|s| s == &addr) {
                    samples.push(addr);
                }
            }
            Err(e) => errors.push(format!("{server}: {e}")),
        }
    }
    classify_from_samples(&samples, &errors)
}

/// 纯函数版本：给定各处观测到的映射地址给出分类（单独抽出以便不联网也能验证判定逻辑）。
pub fn classify_from_samples(samples: &[SocketAddr], errors: &[String]) -> PathClass {
    if samples.is_empty() {
        let reason = if errors.is_empty() {
            "没有可用的 STUN 服务器".to_string()
        } else {
            format!("STUN 无应答（{}）", errors.join("; "))
        };
        return PathClass::Unknown { reason };
    }
    if samples.len() == 1 {
        // 只有一个样本时不敢判对称：很多对称 NAT 在同一目的上端口是稳定的，一次观测看不出来。
        // 误判锥形还能靠对端撒包翻盘；误判对称会让双方都等对方撒包，更容易僵住。
        return PathClass::Cone {
            observed: samples.first().copied(),
        };
    }
    let mut ports: Vec<u16> = samples.iter().map(|s| s.port()).collect();
    ports.sort_unstable();
    ports.dedup();
    if ports.len() == 1 {
        return PathClass::Cone {
            observed: samples.first().copied(),
        };
    }
    PathClass::Symmetric {
        min_port: ports[0],
        max_port: ports[ports.len() - 1],
    }
}

/// 本端是否拥有至少一条「可被直接打进来」的出口：手填出口只要不是 NAT4（对称型）就能当锥形路径用。
pub fn has_cone_egress(kinds: &[NatKind]) -> bool {
    kinds.iter().any(|kind| kind.is_cone_like())
}

/// 决定本次打洞本端扮演什么角色：true = 对称侧（负责发起与撒包）。
/// 只要自己有一条锥形出口就能被对方打进，于是把撒包交给对方，自己扮演锥形侧；否则只能自己发起。
pub fn role_is_symmetric(path: &PathClass, extras: &[NatKind]) -> bool {
    if has_cone_egress(extras) {
        return false;
    }
    path.is_symmetric()
}

/// 便捷入口：按配置开好的 socket 组里取一路问 STUN，并带回全部本地地址。
pub fn classify_with_sockets(
    sockets: &SocketSet,
    servers: &[String],
    timeout: Duration,
) -> (PathClass, Vec<SocketAddr>) {
    let locals = sockets.local_addrs();
    let Some(first) = sockets.first_socket() else {
        return (
            PathClass::Unknown {
                reason: "没有可用的打洞套接字".to_string(),
            },
            locals,
        );
    };
    (classify_path(first, servers, timeout), locals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn addr(ip: [u8; 4], port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port)
    }

    #[test]
    fn same_port_across_servers_is_cone() {
        let samples = vec![addr([203, 0, 113, 7], 40000), addr([203, 0, 113, 7], 40000)];
        assert_eq!(
            classify_from_samples(&samples, &[]),
            PathClass::Cone {
                observed: Some(addr([203, 0, 113, 7], 40000))
            }
        );
    }

    #[test]
    fn changing_port_is_symmetric() {
        let samples = vec![
            addr([203, 0, 113, 7], 40000),
            addr([203, 0, 113, 7], 41234),
            addr([203, 0, 113, 7], 40100),
        ];
        assert_eq!(
            classify_from_samples(&samples, &[]),
            PathClass::Symmetric {
                min_port: 40000,
                max_port: 41234
            }
        );
    }

    #[test]
    fn changed_public_ip_alone_is_still_cone() {
        // 多出口（按目的地分流）会给出不同公网 IP，但端口不变仍是锥形。
        let samples = vec![
            addr([203, 0, 113, 7], 40000),
            addr([198, 51, 100, 9], 40000),
        ];
        assert!(matches!(
            classify_from_samples(&samples, &[]),
            PathClass::Cone { .. }
        ));
    }

    #[test]
    fn single_sample_is_conservatively_cone() {
        let samples = vec![addr([203, 0, 113, 7], 40000)];
        assert!(matches!(
            classify_from_samples(&samples, &[]),
            PathClass::Cone { .. }
        ));
    }

    #[test]
    fn no_sample_is_unknown_with_reason() {
        let class = classify_from_samples(&[], &["stun.example:3478: 超时".to_string()]);
        match class {
            PathClass::Unknown { reason } => {
                assert!(reason.contains("无应答"), "{reason}");
                assert!(reason.contains("stun.example"), "{reason}");
            }
            other => panic!("应当是 Unknown，实际 {other:?}"),
        }
        assert!(matches!(
            classify_from_samples(&[], &[]),
            PathClass::Unknown { .. }
        ));
    }

    #[test]
    fn cone_egress_overrides_symmetric_path() {
        let sym = PathClass::Symmetric {
            min_port: 1000,
            max_port: 2000,
        };
        assert!(role_is_symmetric(&sym, &[]));
        // 自己有锥形出口时不该扮演对称侧：让对端撒包更省。
        assert!(!role_is_symmetric(&sym, &[NatKind::Preserve]));
        assert!(!role_is_symmetric(&sym, &[NatKind::FullCone]));
        // 手填对称出口不算锥形出口。
        assert!(role_is_symmetric(&sym, &[NatKind::Symmetric]));
        assert!(role_is_symmetric(&sym, &[NatKind::Auto]));
    }

    #[test]
    fn descriptions_are_human_readable() {
        let cone = PathClass::Cone {
            observed: Some(addr([203, 0, 113, 7], 40000)),
        };
        assert!(cone.describe().contains("203.0.113.7:40000"));
        let sym = PathClass::Symmetric {
            min_port: 40000,
            max_port: 41234,
        };
        assert!(sym.describe().contains("41234"));
        assert!(sym.needs_sweep());
        assert!(!cone.needs_sweep());
    }
}
