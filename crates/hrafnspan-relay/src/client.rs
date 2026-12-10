// SPDX-License-Identifier: AGPL-3.0-or-later
// Extracted from Hrafnspan hrafnspan-relay; original licensing retained.
//! Client relay dialling and NAT traversal. Excluded from server-only builds.
use crate::protocol::*;
use crate::{punch_via_relay_sym, SymPunchOptions};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
/// 发出 hello 并进入纯字节模式。
pub async fn send_hello(stream: &mut TcpStream, role: Role, room: &str) -> Result<(), RelayError> {
    let buf = hello_bytes(role, room)?;
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}

async fn send_hello_with_token(
    stream: &mut TcpStream,
    role: Role,
    room: &str,
    token: Option<&[u8]>,
) -> Result<(), RelayError> {
    let buf = match token {
        Some(token) => hello_bytes_with_token(role, room, token)?,
        None => hello_bytes(role, room)?,
    };
    stream.write_all(&buf).await?;
    stream.flush().await?;
    Ok(())
}

/// 连到中继并完成 hello。返回的连接已经是纯字节管道，可以直接交给上层做 TLS。
pub async fn connect(relay_addr: &str, role: Role, room: &str) -> Result<TcpStream, RelayError> {
    connect_with_token(relay_addr, role, room, None).await
}

/// 带中继 token 的连接。token 为 None 时退回 v1 hello（兼容未配置 token 的旧中继）。
pub async fn connect_with_token(
    relay_addr: &str,
    role: Role,
    room: &str,
    token: Option<&[u8]>,
) -> Result<TcpStream, RelayError> {
    let mut stream = TcpStream::connect(relay_addr).await?;
    // 中继只是搬字节，关掉 Nagle 让小块控制消息立刻出去。
    stream.set_nodelay(true)?;
    // hello 必须先在这条连接上写完再返回：同一 socket 的两个写端没有顺序保证，
    // 后台慢一拍会让业务字节被当中继 hello（BadMagic 断连）。
    send_hello_with_token(&mut stream, role, room, token).await?;
    Ok(stream)
}

/// 一次打洞尝试的等待上限（5 s）：覆盖对端问 STUN + 双方发包，超时就回退中继。
pub const PUNCH_TIMEOUT: Duration = Duration::from_secs(5);

/// 端口预测时每个候选向两侧各展开几个端口（3）：家用 NAT 分配步长通常 1–2，打洞窗口只有 5 秒，再多是纯撒包。
pub const PREDICT_PORTS_EACH_SIDE: usize = 3;

/// 打洞配置。两端都用这一份，避免 CLI 参数与内部默认值各写一遍。
#[derive(Debug, Clone, Default)]
pub struct PunchConfig {
    /// STUN 服务器地址（host:port）。None 表示不问映射，直接用本地地址当候选。
    pub stun: Option<String>,
    /// 第二个 STUN 服务器。用来判断「映射端口是否随目的地变化」（对称型 NAT）。
    /// None 时不做判断，按友好 NAT 处理（多打几个端口也无害，但会多几个包）。
    pub stun_alt: Option<String>,
    /// 打洞用的本地 UDP 端口，0 = 由系统分配。
    pub bind_port: u16,
    /// 用户手填的额外出口 IP（设置页「高级 → 额外出口」，只有 IP，没有端口）。
    /// 端口由 NAT 为打洞套接字分配，只能由 expand_extra_ips 按同族观测端口补齐；标了 NAT4 的条目改为贡献预测端口。
    pub extra: Vec<hrafnspan_punch::ExtraEgress>,
    /// 仅使用物理网络设备：打洞套接字绑到物理网卡地址，绕开 TUN/代理虚拟网卡——
    /// 否则打洞包从 TUN 出去，STUN 问到的映射是代理出口，对端打过来收不到。
    pub physical_only: bool,
    /// 中继 token。打洞握手也走同一条中继连接，所以必须和会话用同一个 token。
    pub relay_token: Option<String>,
}

impl PunchConfig {
    /// 只指定 STUN 服务器（端口交给系统）。
    pub fn with_stun(stun: impl Into<String>) -> Self {
        Self {
            stun: Some(stun.into()),
            stun_alt: None,
            bind_port: 0,
            extra: Vec::new(),
            physical_only: false,
            relay_token: None,
        }
    }

    /// 打洞只走物理网卡（绕开 TUN / 代理虚拟网卡）。
    pub fn with_physical_only(mut self, yes: bool) -> Self {
        self.physical_only = yes;
        self
    }

    /// 再指定一个 STUN 服务器，用于识别对称型 NAT（识别到就启用端口预测）。
    pub fn with_stun_alt(mut self, stun: impl Into<String>) -> Self {
        self.stun_alt = Some(stun.into());
        self
    }

    /// 按默认超时做一次打洞尝试。
    pub async fn attempt(
        &self,
        relay_addr: &str,
        role: Role,
        room: &str,
    ) -> Result<Punched, RelayError> {
        punch_via_relay_multi_with_token(
            relay_addr,
            role,
            room,
            self.stun.as_deref(),
            self.stun_alt.as_deref(),
            self.bind_port,
            &self.extra,
            PUNCH_TIMEOUT,
            self.relay_token.as_deref(),
        )
        .await
    }

    /// 二期打洞：多套接字 + 控制帧会话 + 撒包，对称 NAT 下也能打；与 Self::attempt 并存，调用方按对端能力择一。
    pub async fn attempt_sym(
        &self,
        relay_addr: &str,
        role: Role,
        room: &str,
        opts: &SymPunchOptions,
    ) -> Result<Punched, RelayError> {
        punch_via_relay_sym(relay_addr, role, room, self, opts).await
    }
}

/// 一次打洞尝试的结果：已经打通并复位好的 UDP 套接字，与对端的候选地址。
pub struct Punched {
    /// 已经复位（阻塞超时清掉、转非阻塞）的套接字，可直接交给 QUIC 端点。
    pub socket: std::net::UdpSocket,
    /// 对端的候选地址（UDP 打洞成功后双方地址互为对方的 NAT 映射）。
    pub peer: std::net::SocketAddr,
}

/// 经中继尝试一次打洞：连中继 → 问 STUN → 交换候选 → 双方同时连出。
/// 失败返回错误，调用方丢弃这条中继连接重连走纯 TLS 兜底（此时还没开始应用层握手，代价只有一次 TCP 握手）。
/// stun 为 None 时用本地地址当候选（同局域网可通，跨 NAT 只能退回中继）。
pub async fn punch_via_relay(
    relay_addr: &str,
    role: Role,
    room: &str,
    stun: Option<&str>,
    stun_alt: Option<&str>,
    bind_port: u16,
    punch_timeout: Duration,
) -> Result<Punched, RelayError> {
    punch_via_relay_multi(
        relay_addr,
        role,
        room,
        stun,
        stun_alt,
        bind_port,
        &[],
        punch_timeout,
    )
    .await
}

/// 带手填出口 IP 的一次打洞：`extra` 只带 IP，端口由本会话 STUN 观测到的同族映射补齐。
/// 超出手填上限的条目丢弃（对端解析超限会直接断连），丢弃条数写进 punch_exchange 日志。
#[allow(clippy::too_many_arguments)]
pub async fn punch_via_relay_multi(
    relay_addr: &str,
    role: Role,
    room: &str,
    stun: Option<&str>,
    stun_alt: Option<&str>,
    bind_port: u16,
    extra: &[hrafnspan_punch::ExtraEgress],
    punch_timeout: Duration,
) -> Result<Punched, RelayError> {
    punch_via_relay_multi_with_token(
        relay_addr,
        role,
        room,
        stun,
        stun_alt,
        bind_port,
        extra,
        punch_timeout,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn punch_via_relay_multi_with_token(
    relay_addr: &str,
    role: Role,
    room: &str,
    stun: Option<&str>,
    stun_alt: Option<&str>,
    bind_port: u16,
    extra: &[hrafnspan_punch::ExtraEgress],
    punch_timeout: Duration,
    relay_token: Option<&str>,
) -> Result<Punched, RelayError> {
    // 打洞通道先连上：它选中的本机地址一定是对端能路由到的那条，而 UDP 套接字绑 0.0.0.0 给不出可用地址。
    let mut punch_conn = connect_with_token(
        relay_addr,
        Role::Punch,
        room,
        relay_token.map(str::as_bytes),
    )
    .await?;
    let relay_local_ip = punch_conn
        .local_addr()
        .map(|addr| addr.ip())
        .unwrap_or(std::net::IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED));

    // STUN 主机名可能同时有 A/AAAA，也可能只有 AAAA。先把所有地址取回来，
    // 再按实际套接字族挑；只取第一个会把「只有 AAAA」直接判死。
    let stun_addrs = match stun {
        Some(server) => Some(resolve_all(server).await?),
        None => None,
    };
    let stun_alt_addrs = match stun_alt {
        Some(server) => Some(resolve_all(server).await?),
        None => None,
    };
    let has_v4_stun = stun_addrs.iter().flatten().any(|addr| addr.is_ipv4());
    let v6_stun = stun_addrs
        .iter()
        .flatten()
        .find(|addr| addr.is_ipv6())
        .copied();

    // 套接字族通常跟着中继 TCP 走；例外是「中继走 v4、STUN 只有 AAAA」，此时必须改用 v6 套接字，否则候选里没有可直连地址。
    let mut family = hrafnspan_punch::AddrFamily::of(relay_local_ip);
    let mut local_ip = relay_local_ip;
    if family == hrafnspan_punch::AddrFamily::V4 && !has_v4_stun {
        if let Some(stun_v6) = v6_stun {
            if let Some(ip) = local_ipv6_towards(stun_v6) {
                family = hrafnspan_punch::AddrFamily::V6;
                local_ip = std::net::IpAddr::V6(ip);
            }
        }
    }

    let socket = match hrafnspan_punch::bind_socket_family(bind_port, family) {
        Ok(socket) => socket,
        Err(e) if family == hrafnspan_punch::AddrFamily::V6 => {
            // 本机可能关了 IPv6；只有中继本来就是 v4 时才能安全退回。
            if relay_local_ip.is_ipv4() {
                tracing::debug!(error = %e, "IPv6 打洞套接字绑定失败，退回 IPv4");
                family = hrafnspan_punch::AddrFamily::V4;
                local_ip = relay_local_ip;
                hrafnspan_punch::bind_socket_family(bind_port, family)
                    .map_err(|e| RelayError::Punch(e.to_string()))?
            } else {
                return Err(RelayError::Punch(e.to_string()));
            }
        }
        Err(e) => return Err(RelayError::Punch(e.to_string())),
    };
    let local_port = socket
        .local_addr()
        .map_err(|e| RelayError::Punch(e.to_string()))?
        .port();

    // 只挑与套接字同族的 STUN；没有就退回本地候选（同一局域网仍可打通）。
    let pick_stun = |addrs: &Option<Vec<std::net::SocketAddr>>| {
        addrs
            .as_ref()
            .and_then(|a| hrafnspan_punch::pick_server_for_family(a, family))
    };
    let stun_server = pick_stun(&stun_addrs);
    let stun_alt_server = pick_stun(&stun_alt_addrs);
    if stun.is_some() && stun_server.is_none() {
        tracing::debug!(
            family = family.name(),
            "STUN 没有与打洞套接字同族的地址，改用本地候选"
        );
    }
    // 同一套接字问出来的所有映射样本：两个样本才能判对称、才能推端口步长。
    let mut observed: Vec<std::net::SocketAddr> = Vec::new();
    // 第二个探测端点测到的映射：独立的一条出口样本，要作为候选报给对端。
    let mut path_samples: Vec<std::net::SocketAddr> = Vec::new();
    let mut behavior = hrafnspan_punch::NatBehavior::Unknown;
    let socket_local = socket
        .local_addr()
        .unwrap_or_else(|_| std::net::SocketAddr::from(([0, 0, 0, 0], 0)));
    let reflexive = match stun_server {
        Some(server) => {
            // STUN 与打洞必须共用一个套接字：换个套接字去问，拿到的就是另一条
            // NAT 映射，打洞会对着一个没人用的端口发。
            let probe = socket
                .try_clone()
                .map_err(|e| RelayError::Punch(e.to_string()))?;
            let res = tokio::task::spawn_blocking(move || {
                hrafnspan_punch::stun_reflexive(&probe, server, Duration::from_secs(1))
            })
            .await
            .map_err(|e| RelayError::Punch(e.to_string()))?;
            match res {
                Ok(addr) => {
                    // NAT 不存在（两端同机、或套接字已绑在直接暴露的地址上）时反射地址与本地端口相同，
                    // 它只是一条本地地址，按同主机处理，不当新的公网候选。
                    if is_local_echo(addr, socket_local) {
                        tracing::info!(
                            event = "stun_local_echo",
                            server = %hrafnspan_punch::redact_addr(server),
                            mapped = %hrafnspan_punch::redact_addr(addr),
                            local = %hrafnspan_punch::redact_addr(socket_local),
                            "STUN 回显了本地端口（无 NAT），按同主机候选处理"
                        );
                    } else {
                        tracing::info!(
                            event = "stun_reflexive",
                            server = %hrafnspan_punch::redact_addr(server),
                            mapped = %hrafnspan_punch::redact_addr(addr),
                            local = %hrafnspan_punch::redact_addr(socket_local),
                            "STUN 反射地址"
                        );
                        observed.push(addr);
                    }
                    Some(addr)
                }
                Err(e) => {
                    tracing::debug!(error = %e, "STUN 查询失败，改用本地地址做候选");
                    None
                }
            }
        }
        None => None,
    };
    if let (Some(first), Some(alt)) = (reflexive, stun_alt_server) {
        let probe = socket
            .try_clone()
            .map_err(|e| RelayError::Punch(e.to_string()))?;
        let second = tokio::task::spawn_blocking(move || {
            hrafnspan_punch::stun_reflexive(&probe, alt, Duration::from_secs(1))
        })
        .await
        .map_err(|e| RelayError::Punch(e.to_string()))?;
        match second {
            Ok(second) => {
                observed.push(second);
                // 第二条路径的映射本身就是可用候选：出口按目的分流时，只有「去往某个方向」测到的 ip:port 对该方向的对端有效。
                if !is_local_echo(second, socket_local) && second != first {
                    path_samples.push(second);
                }
                behavior = hrafnspan_punch::NatBehavior::classify(first, second);
                tracing::info!(
                    event = "nat_behavior",
                    first = %hrafnspan_punch::redact_addr(first),
                    second = %hrafnspan_punch::redact_addr(second),
                    predicted = behavior.needs_prediction(),
                    "NAT 映射行为已判定"
                );
            }
            Err(e) => {
                tracing::debug!(error = %e, "第二个 STUN 查询失败，按友好 NAT 处理");
            }
        }
    }
    // 两个候选一起发：公网映射在多数网络可用，但同局域网时从公网绕回常被 NAT 回环丢弃，局域网地址补上这条路径。
    // 排序交给 order_candidates_with_local：同主机 > 同网 v4 > 全局 v6 > 公网 v4；本机地址表要一起传才能认出「没跨 NAT」。
    let local_candidate = std::net::SocketAddr::new(local_ip, local_port);
    let mut candidates: Vec<std::net::SocketAddr> = Vec::new();
    if let Some(reflexive) = reflexive {
        candidates.push(reflexive);
    }
    for sample in &path_samples {
        if !candidates.contains(sample) {
            candidates.push(*sample);
        }
    }
    if !local_ip.is_unspecified() && !candidates.contains(&local_candidate) {
        candidates.push(local_candidate);
    }
    let mut local_addrs: Vec<std::net::IpAddr> = Vec::new();
    if !local_ip.is_unspecified() {
        local_addrs.push(local_ip);
    }
    if !relay_local_ip.is_unspecified() {
        local_addrs.push(relay_local_ip);
    }
    // 手填项只带 IP：端口要按本会话 STUN 观测到的同族映射补齐。用户不该知道端口，
    // 程序在观测之后自己拼——补齐放在合并与排序之前，排序才认得出这是用户列出的项。
    let (extra_addrs, extra_predictions, extra_skipped) =
        hrafnspan_punch::expand_extra_ips(extra, &observed, socket_local);
    if extra_skipped > 0 {
        tracing::warn!(
            event = "punch_extra_skipped",
            skipped = extra_skipped,
            family = family.name(),
            "手填出口 IP 与本机打洞套接字的地址族不同，已跳过"
        );
    }
    // 合并与截断：上限是硬的（MAX_CANDIDATES），先合并再排序，排序决定超限时
    // 谁先被丢——同主机/同网段留下，公网推断项最先让位。
    let extra_dropped = hrafnspan_punch::merge_extra_candidates(
        &mut candidates,
        &extra_addrs,
        hrafnspan_punch::MAX_CANDIDATES,
    );
    hrafnspan_punch::order_candidates_with_local_extra(&mut candidates, &local_addrs, &extra_addrs);

    // 对称型 NAT 的关键一步：把自己接下来可能用到的端口报给对端，否则锥型一侧只能打「对方向 STUN 的端口」，必被过滤。
    let mut predictions =
        hrafnspan_punch::self_prediction_candidates(&observed, PREDICT_PORTS_EACH_SIDE);
    // 手填条目里标了 NAT4 的那几条，端口随目的变化，观测端口对它们无效：
    // 它们不进候选，而是把自己那一侧的预测端口并进来，让对端照着扫。
    for addr in extra_predictions {
        if !predictions.contains(&addr) {
            predictions.push(addr);
        }
    }
    // 一条连接同时干两件事：我写我的候选、我读对端的候选；两端各写一小段后立刻转去读，谁都不会堵住对方。
    // 不能拆成 GET/PUT 两条：中继按角色配对，我的 PUT 只与对端的 PUT 配，读的那条永远等不到字节。
    let mut line = format!("{}\n", hrafnspan_punch::candidates_line(&candidates)).into_bytes();
    if !predictions.is_empty() {
        line.extend_from_slice(
            format!("{}\n", hrafnspan_punch::predictions_line(&predictions)).as_bytes(),
        );
    }
    punch_conn.write_all(&line).await?;
    punch_conn.flush().await?;
    let (peers, peer_predictions) = read_candidates_async(
        &mut punch_conn,
        Duration::from_secs(5),
        Duration::from_millis(500),
    )
    .await?;
    // 对称型 NAT：对端给我的端口，和它实际会收到的包的目的端口不是一个，
    // 要在候选端口附近一起发。预测放在交换之后做，这样只用对端给的真实候选。
    let mut targets = hrafnspan_punch::merge_targets(
        &peers,
        &peer_predictions,
        behavior.needs_prediction(),
        PREDICT_PORTS_EACH_SIDE,
    );
    // 剔掉「打到自己」的目标：端口预测展开 ±3 时本端端口可能落在对端候选附近，
    // 而 nonce 只由房间名派生，自己绕回来的包与对端的包不可区分；punch_multi 里还有一层同源兜底。
    let self_dropped = match socket.local_addr() {
        Ok(local) => hrafnspan_punch::strip_self_addrs(&mut targets, &[local]),
        Err(_) => 0,
    };
    if self_dropped > 0 {
        tracing::warn!(
            event = "punch_self_skip",
            dropped = self_dropped,
            "候选/预测里出现了本端自己的地址，已剔除"
        );
    }
    let redacted_candidates: Vec<String> = candidates
        .iter()
        .copied()
        .map(hrafnspan_punch::redact_addr)
        .collect();
    let redacted_peers: Vec<String> = peers
        .iter()
        .copied()
        .map(hrafnspan_punch::redact_addr)
        .collect();
    tracing::info!(
        event = "punch_exchange",
        candidates = ?redacted_candidates,
        peers = ?redacted_peers,
        targets = targets.len(),
        peer_predictions = peer_predictions.len(),
        extra = extra.len(),
        extra_addrs = extra_addrs.len(),
        extra_dropped,
        "候选地址已交换，开始同时连出"
    );

    let nonce = hrafnspan_punch::nonce_for(room);
    let punch_socket = socket
        .try_clone()
        .map_err(|e| RelayError::Punch(e.to_string()))?;
    let peer = tokio::task::spawn_blocking(move || {
        hrafnspan_punch::punch_multi(&punch_socket, &targets, nonce, punch_timeout)
    })
    .await
    .map_err(|e| RelayError::Punch(e.to_string()))?
    .map_err(|e| RelayError::Punch(e.to_string()))?;

    let socket = tokio::task::spawn_blocking(move || hrafnspan_punch::handoff_socket(socket))
        .await
        .map_err(|e| RelayError::Punch(e.to_string()))?
        .map_err(|e| RelayError::Punch(e.to_string()))?;

    tracing::info!(
        event = "punch_ok",
        role = ?role,
        peer = %hrafnspan_punch::redact_addr(peer),
        "打洞成功，媒体改走直连"
    );
    Ok(Punched { socket, peer })
}

/// 解析 "host:port"（允许主机名），保留全部 A/AAAA 地址（A 在前、AAAA 在后），绝不丢弃 AAAA。
pub(crate) async fn resolve_all(raw: &str) -> Result<Vec<std::net::SocketAddr>, RelayError> {
    // 先补默认端口 3478，再交给 lookup_host；归一化规则与命令行/手机/桌面共用 normalize_stun_server，避免口径漂移。
    let raw = hrafnspan_punch::normalize_stun_server(raw);
    if let Ok(addr) = raw.parse::<std::net::SocketAddr>() {
        return Ok(vec![addr]);
    }
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host(raw.as_str())
        .await
        .map_err(|e| RelayError::Punch(format!("无法解析地址: {raw}: {e}")))?
        .collect();
    if addrs.is_empty() {
        return Err(RelayError::Punch(format!("无法解析地址: {raw}")));
    }
    Ok(hrafnspan_punch::order_server_addrs(addrs))
}

/// 本机去往 remote 时使用的 IPv6 源地址：UDP connect 只做路由查找、不发包，用临时套接字避免污染打洞套接字。
///
/// STUN 反射回来的地址是不是「就是本机这一条」：要求端口相同、反射地址非回环，且本地套接字绑的是通配地址。
fn is_local_echo(reflexive: std::net::SocketAddr, local: std::net::SocketAddr) -> bool {
    if reflexive.port() != local.port() || reflexive.ip().is_loopback() {
        return false;
    }
    // 本机套接字绑的是具体地址（不是 0.0.0.0/::）时，反射地址若等于它，
    // 那就是本机自己这条地址，不必再当公网候选重复一份。
    !local.ip().is_unspecified() && reflexive.ip() == local.ip()
}

pub(crate) fn local_ipv6_towards(remote: std::net::SocketAddr) -> Option<std::net::Ipv6Addr> {
    if !remote.is_ipv6() {
        return None;
    }
    let probe = std::net::UdpSocket::bind("[::]:0").ok()?;
    probe.connect(remote).ok()?;
    match probe.local_addr().ok()?.ip() {
        std::net::IpAddr::V6(ip) if !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

/// 从异步 TCP 上读一行候选地址（对端可能还在问 STUN，必须限时）。
/// 从一条打洞通道里读回「候选行 + 可选的预测行」：两行在同一任务里读，避免两次读抢同一个读半；
/// 第一行必须读满（超时报错），第二行尽力而为。
async fn read_candidates_async(
    tcp: &mut TcpStream,
    timeout: Duration,
    predict_wait: Duration,
) -> Result<(Vec<std::net::SocketAddr>, Vec<std::net::SocketAddr>), RelayError> {
    let mut buf = Vec::with_capacity(256);
    // 先把候选行读满：行尾的换行是硬边界。
    let first = tokio::time::timeout(timeout, read_line_into(tcp, &mut buf)).await;
    match first {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => return Err(RelayError::Punch("对端在发送候选地址前关闭".into())),
        Ok(Err(e)) => return Err(RelayError::Io(e)),
        Err(_) => return Err(RelayError::Punch("等待对端候选地址超时".into())),
    }
    let end = buf
        .iter()
        .position(|b| *b == b'\n')
        .ok_or_else(|| RelayError::Punch("候选地址行过长".into()))?;
    let text = std::str::from_utf8(&buf[..end])
        .map_err(|_| RelayError::Punch("候选地址不是 UTF-8".into()))?;
    let peers = hrafnspan_punch::parse_candidates_line(text)
        .map_err(|e| RelayError::Punch(e.to_string()))?;
    // 预测行可选：读不到（超时、对端关闭、格式不对）就当作对端没有预测。
    let mut rest = buf.split_off(end + 1);
    let predict = match tokio::time::timeout(predict_wait, read_line_into(tcp, &mut rest)).await {
        Ok(Ok(true)) => {
            let line_end = rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
            std::str::from_utf8(&rest[..line_end])
                .ok()
                .and_then(|text| hrafnspan_punch::parse_predictions_line(text).ok())
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    Ok((peers, predict))
}

/// 往缓冲里续读到一行结束（读到换行返回 Ok(true)；对端先关返回 Ok(false)）。
async fn read_line_into(tcp: &mut TcpStream, buf: &mut Vec<u8>) -> std::io::Result<bool> {
    let mut byte = [0u8; 1];
    loop {
        if buf.len() >= 2048 {
            return Ok(true);
        }
        match tcp.read(&mut byte).await? {
            0 => return Ok(false),
            _ => {
                buf.push(byte[0]);
                if byte[0] == b'\n' {
                    return Ok(true);
                }
            }
        }
    }
}
