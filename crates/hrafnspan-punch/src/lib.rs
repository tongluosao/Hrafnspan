//! UDP 打洞（STUN 发现公网映射 + 双方同时连出）与候选地址交换，全部是同步阻塞调用。
//! 失败一律回退中继；安全由打穿后的 TLS + 指纹固定承担，nonce 只确认包来自本次会话，不是鉴权。

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

pub mod classify;
pub mod control;
pub mod firewall;
pub mod invitation;
pub mod net;
pub mod sym;

pub use net::{physical_iface, PhysicalIface};

/// STUN 魔术字（RFC 5389 §6）。
pub const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
/// Binding 请求 / 成功响应 / 错误响应的消息类型。
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_BINDING_ERROR: u16 = 0x0111;
/// XOR-MAPPED-ADDRESS 属性号（RFC 5389）。
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// MAPPED-ADDRESS 属性号（RFC 3489，明文、不与魔术字异或）：部分公共 STUN 只回这一个。
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
/// 打洞包的前缀：对端收到它就知道"洞开了"。
pub const PUNCH_MAGIC: [u8; 8] = *b"ORPNCH01";
/// 打洞包总长 = magic(8) + nonce(8)。
pub const PUNCH_PACKET_LEN: usize = 16;
/// 候选地址一行的最大长度（含换行）。够长到装下 IPv6，又短到不会把对端撑爆。
pub const MAX_CANDIDATE_LINE: usize = 64;
/// 单次发包间隔：打洞要么几十毫秒内成，要么就是不成。
const PUNCH_INTERVAL: Duration = Duration::from_millis(100);
/// 一次交换里最多几个候选地址：候选来自对端，上限防止一行文本撑爆内存。
pub const MAX_CANDIDATES: usize = 8;
/// 二期 PUNCH2 帧里的候选/出口条数上限：一期文本行受单行 64 字节限制只能 8 条，二期按整帧字节预算可到 24。
pub const MAX_CANDIDATES_V2: usize = 24;
/// 一行候选地址的硬上限（多地址版）。
const MAX_CANDIDATE_LINE_MULTI: usize = MAX_CANDIDATES * 64;

/// 打洞相关的错误。
#[derive(Debug, thiserror::Error)]
pub enum PunchError {
    #[error("网络错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("STUN 响应非法: {0}")]
    Stun(String),
    /// STUN 服务器没回包。与「回包了但内容不支持」分开：前者通常表示 UDP 被
    /// 防火墙丢掉或服务器不可达，后者表示地址族/属性不认识，排障方向完全不同。
    #[error("STUN 无响应（{0} ms）")]
    StunNoResponse(u64),
    /// 服务器回包了，但响应类型/属性不是本实现支持的。
    #[error("STUN 不支持: {0}")]
    StunUnsupported(String),
    /// XOR-MAPPED-ADDRESS 里出现了未知地址族（只认 0x01/0x02）。
    #[error("STUN 地址族未知: {0:#04x}")]
    StunFamily(u8),
    #[error("候选地址非法: {0}")]
    Candidate(String),
    #[error("打洞超时：{0} ms 内没有收到对端数据")]
    Timeout(u64),
    #[error("打洞协议错误: {0}")]
    Protocol(String),
}

/// 绑定一个用于打洞的 UDP 套接字。
pub fn bind_socket(port: u16) -> Result<UdpSocket, PunchError> {
    let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port))?;
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    Ok(socket)
}

/// 地址族。IPv6 套接字在 Windows 上默认是双栈（`IPV6_V6ONLY=0`），
/// 所以一个 `[::]` 套接字既能收 IPv6，也能收 v4 映射地址；反过来不行。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddrFamily {
    /// IPv4。
    V4,
    /// IPv6（Windows 上默认双栈）。
    V6,
}

impl AddrFamily {
    /// 由地址判断族（v4 映射地址算 v6，它是套接字层面的形式）。
    pub fn of(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => AddrFamily::V4,
            IpAddr::V6(_) => AddrFamily::V6,
        }
    }

    /// 未指定地址（绑定用）。
    pub fn unspecified(self) -> IpAddr {
        match self {
            AddrFamily::V4 => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            AddrFamily::V6 => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        }
    }

    /// 这个名字只给日志和诊断用，不要拿去做分支判断。
    pub fn name(self) -> &'static str {
        match self {
            AddrFamily::V4 => "v4",
            AddrFamily::V6 => "v6",
        }
    }
}

/// 按地址族绑定打洞套接字；端口必须固定——STUN 映射与真正打洞的必须是同一个套接字，否则问出来的地址毫无意义。
pub fn bind_socket_family(port: u16, family: AddrFamily) -> Result<UdpSocket, PunchError> {
    bind_socket_family_on(port, family, None)
}

/// 绑定打洞套接字并把源地址钉到 `bind`（「仅使用物理网络设备」）以绕开 TUN；族不匹配时忽略 `bind`，否则只能返回 Err。
pub fn bind_socket_family_on(
    port: u16,
    family: AddrFamily,
    bind: Option<Ipv4Addr>,
) -> Result<UdpSocket, PunchError> {
    let ip = match (family, bind) {
        (AddrFamily::V4, Some(ip)) if !ip.is_unspecified() => IpAddr::V4(ip),
        _ => family.unspecified(),
    };
    let socket = UdpSocket::bind(SocketAddr::new(ip, port))?;
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    Ok(socket)
}

/// 套接字绑定在哪个族上（`local_addr()` 是 `[::]` 就算 v6）。
pub fn socket_family(socket: &UdpSocket) -> Option<AddrFamily> {
    socket.local_addr().ok().map(|a| AddrFamily::of(a.ip()))
}

/// 把对端地址转成这个族能直接 `send_to` 的形式；跨族返回 None（Windows 拒绝对 v4-mapped 地址 send_to）。
pub fn peer_for_socket(peer: SocketAddr, family: AddrFamily) -> Option<SocketAddr> {
    if AddrFamily::of(peer.ip()) == family {
        Some(peer)
    } else {
        None
    }
}

/// 把 v4 映射地址（`::ffff:1.2.3.4`）还原成 v4：双栈套接字收包时会把 v4 对端报成映射形式。
pub fn unmap_addr(addr: SocketAddr) -> SocketAddr {
    match addr.ip() {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), addr.port()),
            None => addr,
        },
        IpAddr::V4(_) => addr,
    }
}
/// 日志用的地址脱敏：v4 只留前两段，v6 只留前两组。
pub fn redact_addr(addr: SocketAddr) -> String {
    match addr.ip() {
        // 回环地址不泄露任何信息，原样打出来——否则 127.0.0.1 被打成 127.0.x.x，
        // 与「同主机候选」的判定结果对不上，看日志的人没法确认这次到底跨没跨 NAT。
        IpAddr::V4(v4) if v4.is_loopback() => addr.to_string(),
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.x.x:{}", o[0], o[1], addr.port())
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            format!("{:x}:{:x}::x:{}", s[0], s[1], addr.port())
        }
    }
}

/// 生成一次事务 ID（12 字节）。只要不重复即可，不需要密码学强度。
fn transaction_id(seed: u64) -> [u8; 12] {
    let mut id = [0u8; 12];
    let mut x = seed | 1;
    for chunk in id.chunks_mut(4) {
        // xorshift：确定性、没有依赖，够把同一毫秒内的多次请求区分开。
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        chunk.copy_from_slice(&(x as u32).to_le_bytes());
    }
    id
}

/// 时间种子：纳秒 + pid，避免两端在同一毫秒撞同一个事务 ID。
fn seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ ((std::process::id() as u64) << 32)
}

/// 构造一个空的 Binding 请求（不带任何属性）。
pub fn binding_request(tx: &[u8; 12]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(20);
    pkt.extend_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    pkt.extend_from_slice(&0u16.to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx);
    pkt
}

fn attr_type(pkt: &[u8], offset: usize) -> Option<u16> {
    pkt.get(offset..offset + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
}

/// 从响应里取出映射地址：XOR-MAPPED-ADDRESS 与 MAPPED-ADDRESS 都认；跳过未知属性，按 RFC 四字节对齐步进。
fn parse_mapped_addr(pkt: &[u8]) -> Result<SocketAddr, PunchError> {
    if pkt.len() < 20 {
        return Err(PunchError::Stun("包长不足 20 字节".into()));
    }
    let len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    if pkt.len() < 20 + len {
        return Err(PunchError::Stun("属性长度超出包尾".into()));
    }
    let mut offset = 20;
    while offset + 4 <= 20 + len {
        let kind = attr_type(pkt, offset).ok_or_else(|| PunchError::Stun("属性头被截断".into()))?;
        let alen = u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]) as usize;
        let body = pkt
            .get(offset + 4..offset + 4 + alen)
            .ok_or_else(|| PunchError::Stun("属性体被截断".into()))?;
        if kind == ATTR_XOR_MAPPED_ADDRESS || kind == ATTR_MAPPED_ADDRESS {
            // 只有 XOR 版本才需要异或回去；MAPPED-ADDRESS 是明文的。
            let xor = kind == ATTR_XOR_MAPPED_ADDRESS;
            if body.len() < 8 {
                return Err(PunchError::Stun("映射地址属性太短".into()));
            }
            let family = body[1];
            let port_raw = u16::from_be_bytes([body[2], body[3]]);
            let port = if xor {
                port_raw ^ (STUN_MAGIC_COOKIE >> 16) as u16
            } else {
                port_raw
            };
            let addr = match family {
                0x01 => {
                    let raw = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                    let ip = if xor { raw ^ STUN_MAGIC_COOKIE } else { raw };
                    IpAddr::V4(Ipv4Addr::from(ip))
                }
                0x02 => {
                    if body.len() < 20 {
                        return Err(PunchError::Stun("IPv6 映射被截断".into()));
                    }
                    // RFC 5389 §15.2：IPv6 异或掩码 16 字节 = 4 字节魔术字 + 12 字节事务 ID，
                    // 长度不对会得到一个能 parse 但不可达的地址。
                    let mut raw = [0u8; 16];
                    raw.copy_from_slice(&body[4..20]);
                    if xor {
                        let mut mask = [0u8; 16];
                        mask[..4].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
                        mask[4..].copy_from_slice(&transaction_cookie_part(pkt));
                        for (b, m) in raw.iter_mut().zip(mask.iter()) {
                            *b ^= *m;
                        }
                    }
                    IpAddr::V6(Ipv6Addr::from(raw))
                }
                other => return Err(PunchError::StunFamily(other)),
            };
            return Ok(SocketAddr::new(addr, port));
        }
        // 属性按 4 字节对齐，补位不算进长度。
        offset += 4 + alen.div_ceil(4) * 4;
    }
    Err(PunchError::StunUnsupported("响应里没有映射地址属性".into()))
}

/// IPv6 的异或掩码后半段是事务 ID（RFC 5389 §15.2）。
fn transaction_cookie_part(pkt: &[u8]) -> [u8; 12] {
    let mut tx = [0u8; 12];
    if pkt.len() >= 20 {
        tx.copy_from_slice(&pkt[8..20]);
    }
    tx
}

/// 问 STUN 服务器：从它看到的端口出去的包，公网地址是什么。只发一次、只等一次（默认 1 秒）。
pub fn stun_reflexive(
    socket: &UdpSocket,
    server: SocketAddr,
    timeout: Duration,
) -> Result<SocketAddr, PunchError> {
    let tx = transaction_id(seed());
    let request = binding_request(&tx);
    // STUN 服务器和打洞套接字必须同族：Windows 上 v6 套接字发 v4 目标会直接
    // 报 10049，与其发一个注定失败的包，不如如实告诉调用方"这条 STUN 用不了"。
    let family = socket_family(socket).unwrap_or(AddrFamily::V4);
    let Some(server_wire) = peer_for_socket(server, family) else {
        return Err(PunchError::Candidate(format!(
            "STUN 服务器 {server} 与套接字族（{}）不一致",
            family.name()
        )));
    };
    socket.send_to(&request, server_wire)?;
    let before = Instant::now();
    let mut buf = [0u8; 512];
    loop {
        if before.elapsed() >= timeout {
            // 这里用专门的 StunNoResponse：调用方据此判断是「服务器没回」还是
            // 「回了但地址族/属性不支持」，而不是把所有失败都打成一类。
            return Err(PunchError::StunNoResponse(timeout.as_millis() as u64));
        }
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                // 只认可信来源的响应：打洞端口上可能还有别的包（比如对端在打洞）。
                if unmap_addr(from) != unmap_addr(server_wire) || n < 20 {
                    continue;
                }
                let kind = u16::from_be_bytes([buf[0], buf[1]]);
                if buf[4..8] != STUN_MAGIC_COOKIE.to_be_bytes() {
                    continue;
                }
                if buf[8..20] != tx {
                    continue;
                }
                match kind {
                    STUN_BINDING_SUCCESS => return parse_mapped_addr(&buf[..n]),
                    STUN_BINDING_ERROR => {
                        return Err(PunchError::StunUnsupported("服务器返回错误响应".into()))
                    }
                    other => {
                        return Err(PunchError::StunUnsupported(format!(
                            "未知响应类型: {other:#06x}"
                        )))
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => continue,
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// STUN 默认端口（RFC 5389 §3）：填了域名/IP 却没写端口时用它。
pub const DEFAULT_STUN_PORT: u16 = 3478;

/// 把用户填的 STUN 服务器补成可解析的 `host:port`：只给主机名/IP 补 3478，裸 IPv6 加方括号，接受 stun:// 与 stun: 写法。
/// 端口位非数字不猜，原样交给解析器报错。
pub fn normalize_stun_server(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    for scheme in ["stun://", "stun:", "udp://"] {
        if let Some(rest) = text.strip_prefix(scheme) {
            text = rest.trim().to_string();
            break;
        }
    }
    while text.ends_with('/') {
        text.pop();
    }
    if text.is_empty() {
        return text;
    }
    if text.parse::<SocketAddr>().is_ok() {
        return text;
    }
    if text.starts_with('[') {
        // [v6] 与 [v6]:端口；没写端口就补默认端口。
        return if text.contains("]:") {
            text
        } else {
            format!("{text}:{DEFAULT_STUN_PORT}")
        };
    }
    match text.matches(':').count() {
        0 => format!("{text}:{DEFAULT_STUN_PORT}"),
        1 => {
            let port = text.rsplit_once(':').map(|(_, p)| p).unwrap_or("");
            let numeric = !port.is_empty()
                && port.chars().all(|c| c.is_ascii_digit())
                && port.parse::<u16>().map(|p| p > 0).unwrap_or(false);
            if numeric {
                text
            } else if port.is_empty() {
                // "host:" —— 尾随冒号当没写端口处理。
                format!("{text}{DEFAULT_STUN_PORT}")
            } else {
                text
            }
        }
        // 两个以上冒号且没方括号：裸 IPv6。
        _ => format!("[{text}]:{DEFAULT_STUN_PORT}"),
    }
}

/// 解析 STUN 服务器地址，返回 **A 在前、AAAA 在后** 的完整列表：调用方后面才知道套接字族，只取首个会把 v6 套接字配到 v4 服务器。
pub fn resolve_server_addrs(raw: &str) -> Result<Vec<SocketAddr>, PunchError> {
    let normalized = normalize_stun_server(raw);
    let addrs: Vec<SocketAddr> = normalized
        .to_socket_addrs()
        .map_err(|e| {
            PunchError::Candidate(format!(
                "STUN 地址解析失败: {raw}（按 {normalized} 解析）: {e}"
            ))
        })?
        .collect();
    let addrs = order_server_addrs(addrs);
    if addrs.is_empty() {
        return Err(PunchError::Candidate(format!(
            "STUN 地址没有解析出任何地址: {raw}"
        )));
    }
    Ok(addrs)
}

/// 稳定排序并去重：A 记录全部在前，AAAA 在后（同族内保持 DNS 返回顺序）。
pub fn order_server_addrs(mut addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    addrs.sort_by_key(|a| u8::from(a.is_ipv6()));
    addrs.dedup();
    addrs
}

#[cfg(test)]
mod stun_server_tests {
    use super::{normalize_stun_server, DEFAULT_STUN_PORT};

    #[test]
    fn bare_host_gets_default_port() {
        assert_eq!(
            normalize_stun_server("stun.example.com"),
            "stun.example.com:3478"
        );
        assert_eq!(normalize_stun_server("  203.0.113.7  "), "203.0.113.7:3478");
        // 用户从别人那儿抄来的地址常带方案前缀和尾斜杠。
        assert_eq!(
            normalize_stun_server("stun://stun.example.com/"),
            "stun.example.com:3478"
        );
        assert_eq!(
            normalize_stun_server("stun:stun.example.com"),
            "stun.example.com:3478"
        );
    }

    #[test]
    fn explicit_port_is_kept() {
        assert_eq!(
            normalize_stun_server("stun.example.com:3479"),
            "stun.example.com:3479"
        );
        assert_eq!(
            normalize_stun_server("203.0.113.7:3478"),
            "203.0.113.7:3478"
        );
        // 端口写成 0 或非数字不猜：原样交给解析器，错误信息里能看到自己填的东西。
        assert_eq!(
            normalize_stun_server("stun.example.com:0"),
            "stun.example.com:0"
        );
        assert_eq!(
            normalize_stun_server("stun.example.com:abc"),
            "stun.example.com:abc"
        );
    }

    #[test]
    fn ipv6_is_bracketed() {
        assert_eq!(normalize_stun_server("2001:db8::1"), "[2001:db8::1]:3478");
        assert_eq!(normalize_stun_server("[2001:db8::1]"), "[2001:db8::1]:3478");
        assert_eq!(
            normalize_stun_server("[2001:db8::1]:3479"),
            "[2001:db8::1]:3479"
        );
    }

    #[test]
    fn empty_stays_empty() {
        assert_eq!(normalize_stun_server(""), "");
        assert_eq!(normalize_stun_server("   "), "");
        assert_eq!(DEFAULT_STUN_PORT, 3478);
    }

    /// 归一化后的结果必须真能被解析器接受：只对 IP 字面量断言能 parse 成 SocketAddr（域名要 DNS）。
    #[test]
    fn normalized_form_has_port_and_literals_parse() {
        for raw in [
            "stun.example.com",
            "203.0.113.7",
            "2001:db8::1",
            "[2001:db8::1]",
        ] {
            let text = normalize_stun_server(raw);
            assert!(
                text.ends_with(&format!(":{DEFAULT_STUN_PORT}")),
                "{raw} -> {text} 没补上默认端口"
            );
            if raw.chars().next().is_some_and(|c| c.is_ascii_digit()) || raw.starts_with('[') {
                let parsed: std::net::SocketAddr = text.parse().unwrap_or_else(|e| {
                    panic!("归一化后仍不能解析: {raw} -> {text}: {e}");
                });
                assert_eq!(parsed.port(), DEFAULT_STUN_PORT);
            }
        }
    }
}

/// 从已解析列表里挑同族服务器：Windows 对 v4 套接字 send_to v6 地址会 WSAEAFNOSUPPORT。
pub fn pick_server_for_family(addrs: &[SocketAddr], family: AddrFamily) -> Option<SocketAddr> {
    addrs
        .iter()
        .copied()
        .find(|a| AddrFamily::of(a.ip()) == family)
}

/// Try the configured STUN services on the same UDP socket, sharing the receive budget.
pub fn stun_reflexive_hosts(
    socket: &UdpSocket,
    primary: &str,
    alternate: Option<&str>,
    timeout: Duration,
) -> Result<SocketAddr, PunchError> {
    struct RestoreTimeout<'a>(&'a UdpSocket, Option<Duration>);
    impl Drop for RestoreTimeout<'_> {
        fn drop(&mut self) {
            let _ = self.0.set_read_timeout(self.1);
        }
    }
    let previous = socket.read_timeout()?;
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    let _restore = RestoreTimeout(socket, previous);
    let Some(alternate) = alternate
        .map(str::trim)
        .filter(|text| !text.is_empty() && *text != primary.trim())
    else {
        return stun_reflexive_host(socket, primary, timeout);
    };
    match stun_reflexive_host(socket, primary, timeout / 2) {
        Ok(mapped) => Ok(mapped),
        Err(error) => {
            tracing::debug!(event = "stun_candidate_failed", error = %error, "主 STUN 不可用，尝试备用服务");
            stun_reflexive_host(socket, alternate, timeout / 2)
        }
    }
}

/// 按主机名解析 A/AAAA，并选用与套接字同族的 STUN 地址。
pub fn stun_reflexive_host(
    socket: &UdpSocket,
    server: &str,
    timeout: Duration,
) -> Result<SocketAddr, PunchError> {
    let addrs = resolve_server_addrs(server)?;
    let family = socket_family(socket).unwrap_or(AddrFamily::V4);
    let server = pick_server_for_family(&addrs, family).ok_or_else(|| {
        PunchError::Candidate(format!(
            "STUN 服务器 {server} 没有与套接字族（{}）匹配的地址（解析到 {} 个）",
            family.name(),
            addrs.len()
        ))
    })?;
    stun_reflexive(socket, server, timeout)
}

/// 这是不是一个 STUN Binding 请求（给中继/本地 STUN 服务用）。
pub fn is_binding_request(pkt: &[u8]) -> bool {
    pkt.len() >= 20
        && u16::from_be_bytes([pkt[0], pkt[1]]) == STUN_BINDING_REQUEST
        && pkt[4..8] == STUN_MAGIC_COOKIE.to_be_bytes()
}

/// 给一个 Binding 请求造成功响应，XOR-MAPPED-ADDRESS 填 observed（局域网可自建 STUN）。
pub fn respond_binding_request(request: &[u8], observed: SocketAddr) -> Option<Vec<u8>> {
    if !is_binding_request(request) {
        return None;
    }
    let tx = &request[8..20];
    let mut attr = Vec::with_capacity(20);
    attr.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    let (family, raw): (u8, Vec<u8>) = match observed.ip() {
        IpAddr::V4(v4) => (
            0x01,
            (u32::from(v4) ^ STUN_MAGIC_COOKIE).to_be_bytes().to_vec(),
        ),
        IpAddr::V6(v6) => {
            // 掩码 = 魔术字(4) + 事务 ID(12)，与客户端解析时一致。
            let mut mask = Vec::with_capacity(16);
            mask.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask.extend_from_slice(tx);
            let masked: Vec<u8> = v6
                .octets()
                .iter()
                .zip(mask.iter())
                .map(|(b, m)| b ^ m)
                .collect();
            (0x02, masked)
        }
    };
    attr.extend_from_slice(&((raw.len() + 4) as u16).to_be_bytes());
    attr.push(0);
    attr.push(family);
    attr.extend_from_slice(&(observed.port() ^ (STUN_MAGIC_COOKIE >> 16) as u16).to_be_bytes());
    attr.extend_from_slice(&raw);
    let mut pkt = Vec::with_capacity(20 + attr.len());
    pkt.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    pkt.extend_from_slice(&(attr.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx);
    pkt.extend_from_slice(&attr);
    Some(pkt)
}

/// 由房间名派生打洞 nonce：只用于确认包来自本次会话对端，不是鉴权。
/// 两端同 nonce 会与「自己绕回来的包」不可区分，只能靠目标剔除与来源过滤解决。
pub fn nonce_for(room: &str) -> [u8; 8] {
    // FNV-1a：一行算完，没有依赖，碰撞概率对"区分同机多个会话"足够。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in room.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash.to_le_bytes()
}

/// 多个候选地址的文本形式：PUNCH <addr1>,<addr2>,...；多候选并行试，避免单条错判后干等超时。
pub fn candidates_line(addrs: &[SocketAddr]) -> String {
    let mut text = String::from("PUNCH ");
    for (i, addr) in addrs.iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        text.push_str(&addr.to_string());
    }
    text
}

/// 写入多个候选地址（一行，逗号分隔）。
pub fn send_candidates(stream: &mut impl Write, addrs: &[SocketAddr]) -> Result<(), PunchError> {
    let line = format!("{}\n", candidates_line(addrs));
    stream.write_all(line.as_bytes())?;
    stream.flush()?;
    Ok(())
}

/// 解析一行多候选地址（不含换行）：单/多地址同一语法，重复地址去掉。
pub fn parse_candidates_line(text: &str) -> Result<Vec<SocketAddr>, PunchError> {
    let rest = text
        .strip_prefix("PUNCH ")
        .ok_or_else(|| PunchError::Candidate(format!("缺少 PUNCH 前缀: {text}")))?;
    let mut out: Vec<SocketAddr> = Vec::new();
    for part in rest.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let addr = part
            .parse::<SocketAddr>()
            .map_err(|e| PunchError::Candidate(format!("地址解析失败: {e}")))?;
        if !out.contains(&addr) {
            out.push(addr);
        }
        if out.len() > MAX_CANDIDATES {
            return Err(PunchError::Candidate(format!(
                "候选地址超过 {} 个",
                MAX_CANDIDATES
            )));
        }
    }
    if out.is_empty() {
        return Err(PunchError::Candidate("候选地址为空".into()));
    }
    Ok(out)
}

/// 读一行多候选地址。
pub fn read_candidates(stream: &mut impl Read) -> Result<Vec<SocketAddr>, PunchError> {
    let mut line = Vec::with_capacity(MAX_CANDIDATE_LINE_MULTI);
    let mut byte = [0u8; 1];
    loop {
        if line.len() >= MAX_CANDIDATE_LINE_MULTI {
            return Err(PunchError::Candidate("候选地址行过长".into()));
        }
        match stream.read(&mut byte) {
            Ok(0) => return Err(PunchError::Candidate("对端在读候选地址前关闭了连接".into())),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                line.push(byte[0]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let text = std::str::from_utf8(&line)
        .map_err(|_| PunchError::Candidate("候选地址不是 UTF-8".into()))?;
    parse_candidates_line(text)
}

/// 候选地址优先级（数值越小越先尝试）：同网段 v4 → 全局 v6 → STUN 反射 v4；中继不在列表里，直连候选天然优先。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CandidateRank {
    /// 同主机（回环或本机公网 IP）：单独一级，否则本机公网映射会被误判成同网段。
    SameHost = 0,
    /// 同网段/私网 IPv4。
    SameLanV4 = 1,
    /// 用户手填的候选（设置页「我的打洞地址」），排在自动推断的公网映射之前：多出口场景下 STUN 那条可能是死地址。
    UserListed = 2,
    /// 全局 IPv6（非 ULA、非 link-local）。
    GlobalV6 = 3,
    /// 公网 IPv4（STUN 反射或对端直接给的）。
    PublicV4 = 4,
    /// ULA、link-local、v6 回环等：保留但在最后。
    Other = 5,
}

/// 给一个候选地址定级；只用于排序与诊断，不负责过滤。
pub fn candidate_rank(addr: SocketAddr) -> CandidateRank {
    candidate_rank_with_local(addr, &[])
}

/// 带本机地址表的定级：回环或本机某个网卡/公网映射上的地址 = 同主机；仅凭 is_loopback 判不出来。
pub fn candidate_rank_with_local(addr: SocketAddr, local: &[IpAddr]) -> CandidateRank {
    let ip = addr.ip();
    if ip.is_loopback() || local.iter().any(|l| unmap_addr_of(*l) == unmap_addr_of(ip)) {
        return CandidateRank::SameHost;
    }
    match ip {
        IpAddr::V4(v4) if v4.is_private() => CandidateRank::SameLanV4,
        IpAddr::V4(_) => CandidateRank::PublicV4,
        IpAddr::V6(v6)
            if !v6.is_loopback()
                && !v6.is_unspecified()
                && !v6.is_multicast()
                && !is_ipv6_link_local(v6)
                && !is_ipv6_ula(v6) =>
        {
            CandidateRank::GlobalV6
        }
        IpAddr::V6(_) => CandidateRank::Other,
    }
}

/// `fe80::/10`：link-local 只在单条链路内有意义，不能当公网候选。
pub fn is_ipv6_link_local(addr: Ipv6Addr) -> bool {
    (addr.octets()[0] == 0xfe) && (addr.octets()[1] & 0xc0) == 0x80
}

/// `fc00::/7`：唯一本地地址，默认不用于公网直连（可由上层显式允许）。
pub fn is_ipv6_ula(addr: Ipv6Addr) -> bool {
    (addr.octets()[0] & 0xfe) == 0xfc
}

/// 按 [`CandidateRank`] 稳定排序；相同级别保持调用方给的顺序。
pub fn order_candidates(addrs: &mut [SocketAddr]) {
    addrs.sort_by_key(|addr| candidate_rank(*addr));
}

/// 带本机地址表的排序：同主机 > 同网段 > 全局 v6 > 公网 v4。
pub fn order_candidates_with_local(addrs: &mut [SocketAddr], local: &[IpAddr]) {
    addrs.sort_by_key(|addr| candidate_rank_with_local(*addr, local));
}

/// 带本机地址表 + 手填候选的排序：同主机 > 同网段 > 手填 > 全局 v6 > 公网 v4；手填按 v4-mapped 归一后去重。
pub fn order_candidates_with_local_extra(
    addrs: &mut [SocketAddr],
    local: &[IpAddr],
    extra: &[SocketAddr],
) {
    let extras: Vec<SocketAddr> = extra.iter().copied().map(unmap_addr).collect();
    addrs.sort_by_key(|addr| {
        if extras.contains(&unmap_addr(*addr)) {
            CandidateRank::UserListed
        } else {
            candidate_rank_with_local(*addr, local)
        }
    });
}

/// 把手填候选并进自动候选集，返回因超上限被丢掉的条数：候选行超限会让对端直接报错断连，截断发生在排序之前。
pub fn merge_extra_candidates(
    auto: &mut Vec<SocketAddr>,
    extra: &[SocketAddr],
    cap: usize,
) -> usize {
    let mut dropped = 0usize;
    let mut seen: Vec<SocketAddr> = auto.iter().copied().map(unmap_addr).collect();
    for addr in extra {
        let normalized = unmap_addr(*addr);
        if seen.contains(&normalized) {
            continue;
        }
        if auto.len() >= cap {
            dropped += 1;
            continue;
        }
        seen.push(normalized);
        auto.push(*addr);
    }
    dropped
}

/// 把「只写了 IP」的手填条目补成候选地址（端口由 PortPolicy 决定，用户不该被要求知道端口）。
/// Both：本地端口与观测端口各报一条；LocalOnly（端口保持）：只报本地端口；PredictOnly（对称型）：不进候选，只展开预测端口。
/// 族对不上的条目跳过并计入返回值。
pub fn expand_extra_ips(
    entries: &[ExtraEgress],
    observed: &[SocketAddr],
    socket_local: SocketAddr,
) -> (Vec<SocketAddr>, Vec<SocketAddr>, usize) {
    let mut out: Vec<SocketAddr> = Vec::new();
    let mut predictions: Vec<SocketAddr> = Vec::new();
    let mut skipped = 0usize;
    for entry in entries {
        let family = AddrFamily::of(entry.ip);
        let observed_port = observed
            .iter()
            .find(|addr| AddrFamily::of(addr.ip()) == family)
            .map(|addr| addr.port());
        // 本地端口只有在套接字族与条目族一致时才有意义：v4 套接字发不到 v6 地址。
        let local_port =
            (AddrFamily::of(socket_local.ip()) == family).then_some(socket_local.port());

        match port_policy(entry.nat) {
            PortPolicy::PredictOnly => {
                let Some(base) = observed_port.or(local_port) else {
                    skipped += 1;
                    continue;
                };
                // 与 relay 的 PREDICT_PORTS_EACH_SIDE 保持一致：两侧各 3 个，再多就是撒包。
                for p in predicted_ports(base, 1, 3) {
                    push_unique(&mut predictions, SocketAddr::new(entry.ip, p));
                }
            }
            PortPolicy::LocalOnly => {
                let Some(port) = local_port else {
                    skipped += 1;
                    continue;
                };
                push_unique(&mut out, SocketAddr::new(entry.ip, port));
            }
            PortPolicy::Both => {
                if let Some(port) = local_port {
                    push_unique(&mut out, SocketAddr::new(entry.ip, port));
                }
                if let Some(port) = observed_port {
                    push_unique(&mut out, SocketAddr::new(entry.ip, port));
                }
                if local_port.is_none() && observed_port.is_none() {
                    skipped += 1;
                }
            }
        }
    }
    (out, predictions, skipped)
}

/// 按去掉 v4-mapped 前缀后的地址去重追加。
fn push_unique(list: &mut Vec<SocketAddr>, addr: SocketAddr) {
    if !list
        .iter()
        .any(|seen| unmap_addr(*seen) == unmap_addr(addr))
    {
        list.push(addr);
    }
}

/// 把可能带 ::ffff: 前缀的地址还原成纯 v4，便于比较。
fn unmap_addr_of(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        other => other,
    }
}

/// 一行候选地址的文本形式：PUNCH <ip:port>\n。
pub fn candidate_line(addr: SocketAddr) -> String {
    candidates_line(&[addr])
}

/// 把候选地址写给对端（经中继转发的 TCP 通道）。
pub fn send_candidate(stream: &mut impl Write, addr: SocketAddr) -> Result<(), PunchError> {
    send_candidates(stream, &[addr])
}

/// 读一行候选地址。超过上限、格式不对都算错误：宁可回退中继，
/// 也不要按一个来路不明的地址去发包。
pub fn read_candidate(stream: &mut impl Read) -> Result<SocketAddr, PunchError> {
    let mut addrs = read_candidates(stream)?;
    Ok(addrs.remove(0))
}

/// 解析一行候选地址（不含换行）。中继用异步读时也复用它，
/// 保证"什么算合法候选"只有一个定义。
pub fn parse_candidate_line(text: &str) -> Result<SocketAddr, PunchError> {
    let mut addrs = parse_candidates_line(text)?;
    Ok(addrs.remove(0))
}

/// 同时连出：朝对端所有候选发包，收到同一 nonce 的回包就算打通——NAT 只为出过包的映射放行入包。
/// 从目标表里剔掉本端自己的套接字地址，返回剔掉的条数；只按「IP + 端口完全相等」剔，同 IP 不同端口是合法对端。
/// 必须剔：同一房间的两条会话共用同一 nonce，自己绕回来的包与对端的包判定上完全一样。
pub fn strip_self_addrs(targets: &mut Vec<SocketAddr>, locals: &[SocketAddr]) -> usize {
    let before = targets.len();
    targets.retain(|target| {
        let target = unmap_addr(*target);
        !locals.iter().any(|local| is_own_source(target, *local))
    });
    before - targets.len()
}

/// 判断来源地址是不是本端自己：套接字绑 0.0.0.0 时 local_addr 是未指定地址、回环包来源是 127.0.0.1，
/// 所以未指定地址时退化为「端口相同即本端」。
pub fn is_own_source(from: SocketAddr, local: SocketAddr) -> bool {
    let from = unmap_addr(from);
    let local = unmap_addr(local);
    from.port() == local.port() && (local.ip().is_unspecified() || from.ip() == local.ip())
}

pub fn punch_multi(
    socket: &UdpSocket,
    peers: &[SocketAddr],
    nonce: [u8; 8],
    timeout: Duration,
) -> Result<SocketAddr, PunchError> {
    static NEVER_CANCELLED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    punch_multi_cancellable(socket, peers, nonce, timeout, &NEVER_CANCELLED)
}

pub fn punch_multi_cancellable(
    socket: &UdpSocket,
    peers: &[SocketAddr],
    nonce: [u8; 8],
    timeout: Duration,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<SocketAddr, PunchError> {
    if peers.is_empty() {
        return Err(PunchError::Candidate("没有可用候选地址".into()));
    }
    // 候选可能是混合族的（对端在 v6 上给 v6，在 v4 上给 v4）。双栈套接字统一
    // 转成映射形式再发；表示不了的（v4 套接字收到 v6 候选）直接跳过。
    let family = socket_family(socket).unwrap_or(AddrFamily::V4);
    let mut targets: Vec<SocketAddr> = peers
        .iter()
        .filter_map(|peer| peer_for_socket(*peer, family))
        .take(MAX_PUNCH_TARGETS)
        .collect();
    // 剔掉「打到自己」的目标（见 strip_self_addrs）。
    let own: Vec<SocketAddr> = socket.local_addr().ok().into_iter().collect();
    let dropped = strip_self_addrs(&mut targets, &own);
    if dropped > 0 {
        tracing::debug!(dropped, "候选里有本端自己的地址，已剔除");
    }
    if targets.is_empty() {
        return Err(PunchError::Candidate(format!(
            "候选地址都对不上本机套接字族（{}）",
            family.name()
        )));
    }
    let mut packet = [0u8; PUNCH_PACKET_LEN];
    packet[..8].copy_from_slice(&PUNCH_MAGIC);
    packet[8..].copy_from_slice(&nonce);
    let deadline = Instant::now() + timeout;
    let mut last_send: Option<Instant> = None;
    // The peer may already have handed its socket to QUIC: a 1200-byte Initial
    // into a tiny probe buffer is WSAEMSGSIZE on Windows, so consume and ignore all UDP sizes.
    let mut buf = [0u8; 65_536];
    while Instant::now() < deadline {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(PunchError::Io(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "已取消打洞",
            )));
        }
        let due = match last_send {
            None => true,
            Some(t) => t.elapsed() >= PUNCH_INTERVAL,
        };
        if due {
            for peer in &targets {
                let _ = socket.send_to(&packet, peer);
            }
            last_send = Some(Instant::now());
        }
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                if n >= PUNCH_PACKET_LEN
                    && buf[..8] == PUNCH_MAGIC
                    && buf[8..PUNCH_PACKET_LEN] == nonce
                {
                    // 双栈套接字会把 v4 对端报成 ::ffff:a.b.c.d，还原成 v4 再交给上层：
                    // 上层要拿这个地址去连 QUIC，形式不一致会让它再连一次。
                    let from = unmap_addr(from);
                    // A public nonce cannot prove which remote socket replied (proxies may loop a probe
                    // back from their own address), so the source IP must be a declared candidate.
                    if !targets
                        .iter()
                        .any(|target| unmap_addr(*target).ip() == from.ip())
                    {
                        tracing::debug!(peer=%redact_addr(from), "忽略非候选来源的打洞包");
                        continue;
                    }
                    // 兜底：来源是本端自己就让过（端口预测可能把本端地址放进目标表，
                    // 也可能有别的路径让本端包绕回来），否则会「自己打通自己」。
                    if own.iter().any(|addr| is_own_source(from, *addr)) {
                        continue;
                    }
                    tracing::debug!(peer = %redact_addr(from), "收到对端打洞包");
                    // The peer may have lost our initial probe: acknowledge the matching nonce so it
                    // also leaves its punch loop before this socket goes to QUIC.
                    if let Some(target) = peer_for_socket(from, family) {
                        for _ in 0..3 {
                            let _ = socket.send_to(&packet, target);
                        }
                    }
                    return Ok(from);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(e) => return Err(e.into()),
        }
    }
    Err(PunchError::Timeout(timeout.as_millis() as u64))
}

/// Out-of-band pairing has no extra signaling round: try advertised mappings, then a bounded adjacent-port window.
pub fn punch_with_prediction(
    socket: &UdpSocket,
    peers: &[SocketAddr],
    nonce: [u8; 8],
    timeout: Duration,
) -> Result<SocketAddr, PunchError> {
    static NEVER_CANCELLED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    punch_with_prediction_cancellable(socket, peers, nonce, timeout, &NEVER_CANCELLED)
}

pub fn punch_with_prediction_cancellable(
    socket: &UdpSocket,
    peers: &[SocketAddr],
    nonce: [u8; 8],
    timeout: Duration,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Result<SocketAddr, PunchError> {
    let started = Instant::now();
    match punch_multi_cancellable(
        socket,
        peers,
        nonce,
        timeout.min(Duration::from_secs(3)),
        cancelled,
    ) {
        Ok(peer) => return Ok(peer),
        Err(PunchError::Timeout(_)) => {}
        Err(error) => return Err(error),
    }
    let remaining = timeout.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(PunchError::Timeout(timeout.as_millis() as u64));
    }
    let predicted = expand_with_prediction(peers, 8);
    tracing::info!(
        event = "offline_port_prediction",
        targets = predicted.len(),
        "原始映射没有响应，在候选 IP 上尝试有限端口预测"
    );
    punch_multi_cancellable(socket, &predicted, nonce, remaining, cancelled)
}

pub fn punch(
    socket: &UdpSocket,
    peer: SocketAddr,
    nonce: [u8; 8],
    timeout: Duration,
) -> Result<(), PunchError> {
    punch_multi(socket, &[peer], nonce, timeout).map(|_| ())
}

/// 打完洞把套接字交回给 QUIC 之前必须复位：读超时会让 QUIC 的 IO 轮询行为变形。
pub fn handoff_socket(socket: UdpSocket) -> Result<UdpSocket, PunchError> {
    socket.set_read_timeout(None)?;
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// 用户手填的额外出口 IP 前面那台 NAT 的类型：NAT1–NAT3 的映射与目的无关，观测端口可直接配给该 IP；
/// NAT4 的端口随目的变化，只能贡献预测端口。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NatKind {
    /// 自动：先按端口保持处理（NAT1–NAT3 行为），实际类型由网络决定。
    #[default]
    Auto,
    /// NAT1 全锥。
    FullCone,
    /// NAT2 地址限制锥。
    AddrRestricted,
    /// NAT3 端口限制锥。
    PortRestricted,
    /// NAT4 对称型。
    Symmetric,
    /// 端口保持：公网端口等于打洞套接字的本地端口（分流出口、静态端口映射），只报本地端口。
    Preserve,
}

impl NatKind {
    /// 解析界面/命令行里的标注：nat1..nat4、1..4、auto、symmetric、空。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "0" => Some(Self::Auto),
            "1" | "nat1" | "full-cone" | "fullcone" => Some(Self::FullCone),
            "2" | "nat2" | "address-restricted" | "addr-restricted" => Some(Self::AddrRestricted),
            "3" | "nat3" | "port-restricted" => Some(Self::PortRestricted),
            "4" | "nat4" | "symmetric" => Some(Self::Symmetric),
            "5" | "nat5" | "preserve" | "port-preserve" | "static" => Some(Self::Preserve),
            _ => None,
        }
    }

    /// 稳定标识：写进设置、传给命令行都用它。
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::FullCone => "nat1",
            Self::AddrRestricted => "nat2",
            Self::PortRestricted => "nat3",
            Self::Symmetric => "nat4",
            Self::Preserve => "preserve",
        }
    }

    /// 界面文案。
    pub fn description(self) -> &'static str {
        match self {
            Self::Auto => "自动（按端口保持处理）",
            Self::FullCone => "NAT1 全锥",
            Self::AddrRestricted => "NAT2 地址限制锥",
            Self::PortRestricted => "NAT3 端口限制锥",
            Self::Symmetric => "NAT4 对称型",
            Self::Preserve => "端口保持（公网端口=本机端口）",
        }
    }

    /// 映射端口是否随目的地址变化。只有对称型会。
    pub fn changes_port_per_destination(self) -> bool {
        matches!(self, Self::Symmetric)
    }

    /// 这条路径是否「不改写端口」。
    pub fn is_preserve(self) -> bool {
        matches!(self, Self::Preserve)
    }

    /// 是否属于锥形家族（映射与目的无关）。声明了这类出口，本端就该充当锥形侧。
    pub fn is_cone_like(self) -> bool {
        matches!(
            self,
            Self::FullCone | Self::AddrRestricted | Self::PortRestricted | Self::Preserve
        )
    }
}

/// 一条额外出口该按哪种端口假设产出候选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortPolicy {
    /// 本地端口与观测端口都报（自动/未知：两个假设都试）。
    Both,
    /// 只报本地端口（端口保持）。
    LocalOnly,
    /// 只贡献预测端口（对称型：报候选只会把对端引到死端口）。
    PredictOnly,
}

/// 由声明类型推出端口策略。未知类型按 {@link PortPolicy::Both} 处理，宁可多报一条。
pub fn port_policy(nat: NatKind) -> PortPolicy {
    match nat {
        NatKind::Auto => PortPolicy::Both,
        NatKind::FullCone | NatKind::AddrRestricted | NatKind::PortRestricted => PortPolicy::Both,
        NatKind::Preserve => PortPolicy::LocalOnly,
        NatKind::Symmetric => PortPolicy::PredictOnly,
    }
}

/// 一条手填的额外出口：公网 IP + 它前面那台 NAT 的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtraEgress {
    pub ip: IpAddr,
    pub nat: NatKind,
}

impl ExtraEgress {
    pub fn new(ip: IpAddr) -> Self {
        Self {
            ip,
            nat: NatKind::Auto,
        }
    }

    pub fn with_nat(ip: IpAddr, nat: NatKind) -> Self {
        Self { ip, nat }
    }

    /// 解析一条手填项：`203.0.113.7` 或 `203.0.113.7#nat4`（也接受 `#4`）；端口永远是 NAT 分配的，不接受。
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("条目为空".into());
        }
        let (ip_part, nat_part) = match raw.split_once('#') {
            Some((ip, nat)) => (ip.trim(), nat.trim()),
            None => (raw, ""),
        };
        let ip_text = ip_part.trim_matches(|c| c == '[' || c == ']');
        let ip: IpAddr = ip_text
            .parse()
            .map_err(|_| format!("不是合法的 IP：{ip_part}（只填 IP，不要端口）"))?;
        let nat = NatKind::parse(nat_part).ok_or_else(|| {
            format!("未知的 NAT 类型：{nat_part}（可用 auto/nat1/nat2/nat3/nat4）")
        })?;
        Ok(Self { ip, nat })
    }

    /// 回写设置用的文本形式：auto 省略后缀，保持旧值干净。
    pub fn encode(&self) -> String {
        match self.nat {
            NatKind::Auto => self.ip.to_string(),
            other => format!("{}#{}", self.ip, other.label()),
        }
    }
}

/// 解析命令行/设置里手填的额外出口列表（逗号分隔）：同一 IP 只留一条（保留更具体的 NAT 标注），超配额直接报错。
pub fn parse_extra_list(raw: &str) -> Result<Vec<ExtraEgress>, String> {
    let mut out: Vec<ExtraEgress> = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let entry = ExtraEgress::parse(part)?;
        match out.iter_mut().find(|seen| seen.ip == entry.ip) {
            Some(seen) => {
                if seen.nat == NatKind::Auto && entry.nat != NatKind::Auto {
                    *seen = entry;
                }
            }
            None => out.push(entry),
        }
    }
    let cap = MAX_CANDIDATES.saturating_sub(2);
    if out.len() > cap {
        return Err(format!(
            "最多 {cap} 条（候选行上限 {MAX_CANDIDATES}，自动候选占 2 条）"
        ));
    }
    Ok(out)
}

/// NAT 映射行为（RFC 4787 的分类，只区分打洞真正关心的两类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NatBehavior {
    /// 同一个内部端口对**任何**外部目的地都用同一个公网端口——打洞友好。
    EndpointIndependent,
    /// 公网端口随目的地变化（对称型 NAT）——只能靠端口预测，成功率有限。
    AddressDependent,
    /// 只测到一个映射，无法判断。
    Unknown,
}

impl NatBehavior {
    /// 从两次「问不同目的地得到的映射」判断行为：只比较端口，端口变了即 AddressDependent，调用方应启用端口预测。
    pub fn classify(first: SocketAddr, second: SocketAddr) -> Self {
        if first.ip() != second.ip() {
            // IP 都变了说明有多个出口，同样属于「映射随目的地变化」。
            return NatBehavior::AddressDependent;
        }
        if first.port() == second.port() {
            NatBehavior::EndpointIndependent
        } else {
            NatBehavior::AddressDependent
        }
    }

    /// 是否需要端口预测。
    pub fn needs_prediction(self) -> bool {
        matches!(self, NatBehavior::AddressDependent)
    }
}

/// 端口分配步长上限：家用 NAT 的步长常见 1、2，运营商级 NAT 会更大，
/// 但窗口开太大就等于对每个可能端口乱发包（会被当成扫描）。
pub const MAX_PREDICTION_STEP: u16 = 8;

/// 由两次映射推出步长：|p2 - p1|，夹在 1..=MAX_PREDICTION_STEP；步长未知时按 1 猜。
pub fn prediction_step(first: u16, second: u16) -> u16 {
    let diff = first.abs_diff(second);
    if diff == 0 || diff > MAX_PREDICTION_STEP {
        1
    } else {
        diff
    }
}

/// 预测对端接下来可能使用的端口：以 base 为中心、按 step 向两侧各展开 count 个，返回顺序离 base 越近越靠前。
pub fn predicted_ports(base: u16, step: u16, count: usize) -> Vec<u16> {
    let step = step.clamp(1, MAX_PREDICTION_STEP);
    let mut out = Vec::with_capacity(count * 2);
    for k in 1..=count as u16 {
        // 端口 0 是保留值，越界直接跳过，不要让上层拿到非法地址。
        if let Some(p) = base.checked_add(k * step) {
            if p != 0 {
                out.push(p);
            }
        }
        if let Some(p) = base.checked_sub(k * step) {
            if p != 0 {
                out.push(p);
            }
        }
    }
    out.dedup();
    out
}

/// 把一组候选地址扩展成「候选 + 每个候选的预测端口」：对称型 NAT 下对端看到的端口与朝我们用的不同。
pub fn expand_with_prediction(peers: &[SocketAddr], count: usize) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = peers.to_vec();
    for peer in peers {
        let step = 1;
        for port in predicted_ports(peer.port(), step, count) {
            let addr = SocketAddr::new(peer.ip(), port);
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out.truncate(MAX_CANDIDATES * 4);
    out
}

/// 预测端口信令一行最多装多少个预测地址：48 个目标已是每秒约 480 包，再多就成了端口扫描。
pub const MAX_PREDICTIONS: usize = 24;

/// 一次打洞最多同时朝多少个目标发包（候选 + 预测）。
pub const MAX_PUNCH_TARGETS: usize = 48;

/// 对称型 NAT 下，由两个样本推出分配步长，把朝别的目的地时可能用到的公网端口算出来交给对端；锥型 NAT 返回空。
pub fn self_prediction_candidates(observed: &[SocketAddr], count: usize) -> Vec<SocketAddr> {
    if observed.len() < 2 {
        return Vec::new();
    }
    let mut moved = false;
    let mut step = 1u16;
    for pair in observed.windows(2) {
        if pair[0] != pair[1] {
            moved = true;
        }
        if pair[0].port() != pair[1].port() {
            step = prediction_step(pair[0].port(), pair[1].port());
        }
    }
    if !moved {
        return Vec::new();
    }
    let mut out: Vec<SocketAddr> = Vec::new();
    for base in observed {
        for port in predicted_ports(base.port(), step, count) {
            let addr = SocketAddr::new(base.ip(), port);
            if !observed.contains(&addr) && !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out.truncate(MAX_PREDICTIONS);
    out
}

/// 预测端口的信令行：`PREDICT <addr1>,<addr2>,...`；不并进 PUNCH 行，否则会把 8 条真实候选挤掉。
pub fn predictions_line(addrs: &[SocketAddr]) -> String {
    let mut text = String::from("PREDICT ");
    for (i, addr) in addrs.iter().enumerate() {
        if i > 0 {
            text.push(',');
        }
        text.push_str(&addr.to_string());
    }
    text
}

/// 解析一行预测端口。格式不对由调用方决定是否忽略（缺这行不是错误）。
pub fn parse_predictions_line(text: &str) -> Result<Vec<SocketAddr>, PunchError> {
    let rest = text
        .trim()
        .strip_prefix("PREDICT ")
        .ok_or_else(|| PunchError::Candidate(format!("缺少 PREDICT 前缀: {text}")))?;
    let mut out: Vec<SocketAddr> = Vec::new();
    for part in rest.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let addr = part
            .parse::<SocketAddr>()
            .map_err(|e| PunchError::Candidate(format!("预测地址解析失败: {e}")))?;
        if !out.contains(&addr) {
            out.push(addr);
        }
        if out.len() > MAX_PREDICTIONS {
            return Err(PunchError::Candidate(format!(
                "预测地址超过 {} 个",
                MAX_PREDICTIONS
            )));
        }
    }
    Ok(out)
}

/// 合并本次打洞要打的全部目标：对端候选（必打）、对端发布的预测端口、本地判定对称时对候选端口的扩张。
pub fn merge_targets(
    peers: &[SocketAddr],
    peer_predictions: &[SocketAddr],
    local_prediction: bool,
    count: usize,
) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = peers.to_vec();
    // 预测先并入：本地扩张可能一次就吃掉几十个名额，预测被截掉就白算了。
    for addr in peer_predictions {
        if !out.contains(addr) {
            out.push(*addr);
        }
    }
    if local_prediction {
        for addr in expand_with_prediction(peers, count) {
            if !out.contains(&addr) {
                out.push(addr);
            }
        }
    }
    out.truncate(MAX_PUNCH_TARGETS);
    out
}

/// 默认的路径探测目标（只做路由查找，不发包）：三个不同服务商的 DNS 地址 + 一个 IPv6 目标。
pub const DEFAULT_PATH_PROBES: [SocketAddr; 4] = [
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 53),
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(223, 5, 5, 5)), 53),
    SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53),
    SocketAddr::new(
        IpAddr::V6(Ipv6Addr::new(0x2001, 0x4860, 0x4860, 0, 0, 0, 0, 0x8888)),
        53,
    ),
];

/// 采样本机当前「路径身份」：默认路由为每个探测目标选出的本地源地址。
/// 不枚举全部网卡：换网络真正让通路失效的是默认路由换了出口地址，VPN/WSL 等虚拟网卡浮动只是误报。
/// 用 `UdpSocket::connect` 只做路由查找、不发包，离线也能安全调用。
pub fn local_path_addrs(probes: &[SocketAddr]) -> Vec<IpAddr> {
    let mut out: Vec<IpAddr> = Vec::new();
    for target in probes {
        let socket = match UdpSocket::bind(("0.0.0.0", 0)) {
            Ok(s) => s,
            Err(_) => continue,
        };
        // 目标不可达只是"这条探测没有结论"，不是错误：多探测点的意义就在容错。
        if socket.connect(target).is_err() {
            // IPv6 目标在纯 IPv4 机器上必然失败，换让内核选族的绑定点再试一次。
            let Ok(socket) = UdpSocket::bind("[::]:0") else {
                continue;
            };
            if socket.connect(target).is_err() {
                continue;
            }
            if let Ok(addr) = socket.local_addr() {
                push_unique_ip(&mut out, addr.ip());
            }
            continue;
        }
        if let Ok(addr) = socket.local_addr() {
            push_unique_ip(&mut out, addr.ip());
        }
    }
    out.sort();
    out
}

fn push_unique_ip(out: &mut Vec<IpAddr>, ip: IpAddr) {
    if ip.is_unspecified() || ip.is_loopback() {
        return;
    }
    if !out.contains(&ip) {
        out.push(ip);
    }
}

/// 一次路径变化：变化前后的源地址集合。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathChange {
    pub before: Vec<IpAddr>,
    pub after: Vec<IpAddr>,
}

impl PathChange {
    /// 一句话说明，日志里直接读得懂。
    pub fn describe(&self) -> String {
        format!(
            "{} -> {}",
            format_addrs(&self.before),
            format_addrs(&self.after)
        )
    }

    /// 是否完全失去了本地出口（离线）。
    pub fn went_offline(&self) -> bool {
        self.before.iter().any(|ip| !ip.is_unspecified()) && self.after.is_empty()
    }
}

fn format_addrs(addrs: &[IpAddr]) -> String {
    if addrs.is_empty() {
        return "无".to_string();
    }
    addrs
        .iter()
        .map(|ip| ip.to_string())
        .collect::<Vec<_>>()
        .join(",")
}

/// 路径监视器：判定只看集合不看顺序，第一次采样只作基线（否则每次连上就自己踢自己）。
#[derive(Debug, Default)]
pub struct PathMonitor {
    last: Option<Vec<IpAddr>>,
    checks: u64,
}

impl PathMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    /// 用一次采样更新基线；集合变化时返回前后差异。
    pub fn update(&mut self, mut current: Vec<IpAddr>) -> Option<PathChange> {
        current.sort();
        current.dedup();
        self.checks = self.checks.saturating_add(1);
        match self.last.replace(current.clone()) {
            None => None,
            Some(before) if before == current => None,
            Some(before) => Some(PathChange {
                before,
                after: current,
            }),
        }
    }

    /// 当前基线（还没采样过时为空）。
    pub fn current(&self) -> &[IpAddr] {
        self.last.as_deref().unwrap_or(&[])
    }

    /// 已经采样过几次，用于日志与"别在主循环里每次都调"的断言。
    pub fn checks(&self) -> u64 {
        self.checks
    }
}
#[cfg(test)]
mod predict_tests {
    #[test]
    fn a_quic_sized_datagram_before_the_probe_does_not_abort_rendezvous() {
        let own = UdpSocket::bind("127.0.0.1:0").unwrap();
        own.set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_addr = peer.local_addr().unwrap();
        let target = own.local_addr().unwrap();
        let nonce = [19; 8];
        // Queue the large packet first. With a 64-byte receive buffer Windows
        // reports 10040 and never reaches the genuine probe behind it.
        peer.send_to(&vec![0xc3; 1400], target).unwrap();
        let mut probe = PUNCH_MAGIC.to_vec();
        probe.extend_from_slice(&nonce);
        peer.send_to(&probe, target).unwrap();
        let hit = punch_multi(&own, &[peer_addr], nonce, Duration::from_secs(1)).unwrap();
        assert_eq!(hit, peer_addr);
    }

    #[test]
    fn nonce_echo_from_non_candidate_ip_cannot_claim_a_punched_route() {
        use std::{
            net::{SocketAddr, UdpSocket},
            time::Duration,
        };
        let own = UdpSocket::bind("127.0.0.1:0").unwrap();
        own.set_read_timeout(Some(Duration::from_millis(25)))
            .unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rogue = UdpSocket::bind("127.0.0.2:0").unwrap();
        let destination = own.local_addr().unwrap();
        let expected = peer.local_addr().unwrap();
        peer.connect(destination).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let nonce = [9; 8];
        let mut packet = [0; super::PUNCH_PACKET_LEN];
        packet[..8].copy_from_slice(&super::PUNCH_MAGIC);
        packet[8..].copy_from_slice(&nonce);
        rogue.send_to(&packet, destination).unwrap();
        let sender = std::thread::spawn(move || {
            let mut request = [0; super::PUNCH_PACKET_LEN];
            let length = peer.recv(&mut request).unwrap();
            assert_eq!(length, request.len());
            assert_eq!(request, packet);
            peer.send(&packet).unwrap();
        });
        let actual: SocketAddr =
            super::punch_multi(&own, &[expected], nonce, Duration::from_secs(4)).unwrap();
        assert_eq!(actual, expected);
        sender.join().unwrap();
    }
    use super::*;

    #[test]
    fn cancelling_a_long_punch_releases_the_worker_promptly() {
        let own = bind_socket_family(0, AddrFamily::V4).unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").unwrap();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let signal = cancelled.clone();
        let worker = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            signal.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let began = Instant::now();
        let result = punch_with_prediction_cancellable(
            &own,
            &[peer.local_addr().unwrap()],
            [7; 8],
            Duration::from_secs(60),
            &cancelled,
        );
        assert!(
            matches!(result, Err(PunchError::Io(ref error)) if error.kind() == std::io::ErrorKind::Interrupted)
        );
        assert!(began.elapsed() < Duration::from_secs(1));
        worker.join().unwrap();
    }

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(203, 0, 113, 7)), port)
    }

    #[test]
    fn same_port_means_endpoint_independent() {
        assert_eq!(
            NatBehavior::classify(addr(40000), addr(40000)),
            NatBehavior::EndpointIndependent
        );
        assert!(!NatBehavior::classify(addr(40000), addr(40000)).needs_prediction());
    }

    #[test]
    fn different_port_means_address_dependent() {
        let b = NatBehavior::classify(addr(40000), addr(40002));
        assert_eq!(b, NatBehavior::AddressDependent);
        assert!(b.needs_prediction());
    }

    #[test]
    fn different_ip_also_means_address_dependent() {
        let a = addr(40000);
        let b = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 9)), 40000);
        assert_eq!(NatBehavior::classify(a, b), NatBehavior::AddressDependent);
    }

    #[test]
    fn step_is_absolute_difference_within_limit() {
        assert_eq!(prediction_step(40000, 40002), 2);
        assert_eq!(prediction_step(40002, 40000), 2);
        // 差得太远不像步长，按 1 猜。
        assert_eq!(prediction_step(40000, 50000), 1);
        // 同一个端口（不该发生）也不能算出 0 步长，否则预测会退化成重复地址。
        assert_eq!(prediction_step(40000, 40000), 1);
    }

    #[test]
    fn predicted_ports_wrap_both_directions_and_skip_zero() {
        assert_eq!(
            predicted_ports(40000, 2, 2),
            vec![40002, 39998, 40004, 39996]
        );
        // base 太小，向下会越过 0：只保留合法的那几个。
        assert_eq!(predicted_ports(1, 1, 2), vec![2, 3]);
    }

    #[test]
    fn expand_keeps_original_candidates_and_adds_predictions() {
        let peers = vec![addr(40000)];
        let out = expand_with_prediction(&peers, 2);
        assert_eq!(out[0], addr(40000), "原候选必须排在最前面（最可能命中）");
        assert!(out.contains(&addr(40001)));
        assert!(out.contains(&addr(39999)));
        assert!(out.len() <= MAX_CANDIDATES * 4);
    }

    #[test]
    fn expand_deduplicates_shared_ports() {
        let peers = vec![addr(40000), addr(40001)];
        let out = expand_with_prediction(&peers, 1);
        let mut sorted = out.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), out.len(), "扩展结果里不应有重复地址");
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().expect("测试用地址必须合法")
    }

    #[test]
    fn first_sample_is_baseline_not_a_change() {
        let mut m = PathMonitor::new();
        assert!(
            m.update(vec![ip("192.168.1.10")]).is_none(),
            "首次采样只立基线"
        );
        assert_eq!(m.checks(), 1);
        assert!(
            m.update(vec![ip("192.168.1.10")]).is_none(),
            "同一集合不应判成变化"
        );
    }

    #[test]
    fn same_set_in_different_order_is_not_a_change() {
        let mut m = PathMonitor::new();
        m.update(vec![ip("10.0.0.2"), ip("192.168.1.10")]);
        assert!(
            m.update(vec![ip("192.168.1.10"), ip("10.0.0.2")]).is_none(),
            "集合相同、顺序不同不算换网"
        );
        assert!(m
            .update(vec![ip("10.0.0.2"), ip("10.0.0.2"), ip("192.168.1.10")])
            .is_none())
    }

    #[test]
    fn new_address_reports_before_and_after() {
        let mut m = PathMonitor::new();
        m.update(vec![ip("192.168.1.10")]);
        let change = m.update(vec![ip("10.42.0.5")]).expect("换网必须被识别出来");
        assert_eq!(change.before, vec![ip("192.168.1.10")]);
        assert_eq!(change.after, vec![ip("10.42.0.5")]);
        assert!(!change.went_offline());
        let text = change.describe();
        assert!(
            text.contains("192.168.1.10") && text.contains("10.42.0.5"),
            "{text}"
        );
    }

    #[test]
    fn losing_every_address_is_offline() {
        let mut m = PathMonitor::new();
        m.update(vec![ip("192.168.1.10"), ip("fe80::1")]);
        let change = m.update(Vec::new()).expect("断网也是变化");
        assert!(change.went_offline());
        assert_eq!(change.describe(), "192.168.1.10,fe80::1 -> 无");
    }

    #[test]
    fn empty_baseline_then_online_is_a_change() {
        // 启动时断网、之后连上：这里必须报变化，否则重连永远等不到触发。
        let mut m = PathMonitor::new();
        assert!(m.update(Vec::new()).is_none());
        let change = m.update(vec![ip("192.168.137.2")]).expect("从无到有是变化");
        assert!(!change.went_offline());
        assert_eq!(change.before, Vec::<IpAddr>::new());
    }

    #[test]
    fn default_probes_cover_v4_and_v6_and_are_not_local() {
        assert!(DEFAULT_PATH_PROBES.iter().any(|a| a.is_ipv4()));
        assert!(DEFAULT_PATH_PROBES.iter().any(|a| a.is_ipv6()));
        for probe in DEFAULT_PATH_PROBES {
            assert!(!probe.ip().is_loopback(), "探测点不该是本机回环");
            assert!(!probe.ip().is_unspecified());
        }
    }

    #[test]
    fn local_path_addrs_is_stable_and_never_reports_loopback() {
        // 只断言"两次采样一致、且不返回回环/未指定地址"：具体值取决于本机网络，
        // 离线时返回空集合也是合法结果。
        let first = local_path_addrs(&DEFAULT_PATH_PROBES);
        let second = local_path_addrs(&DEFAULT_PATH_PROBES);
        assert_eq!(first, second, "同一时刻两次采样必须一致");
        for addr in &first {
            assert!(!addr.is_loopback(), "回环地址不是路径身份: {addr}");
            assert!(!addr.is_unspecified(), "未指定地址不是路径身份: {addr}");
        }
        println!("本机路径身份: {:?}", first);
    }
}
/// 地址族：这些是 IPv6 打洞能成立的前提，出错时表现为
/// 「候选地址都有、就是发不出去」，所以单独测到真能收发为止。
#[cfg(test)]
mod family_tests {
    use super::*;

    #[test]
    fn family_of_and_name() {
        assert_eq!(
            AddrFamily::of(IpAddr::V4(Ipv4Addr::LOCALHOST)),
            AddrFamily::V4
        );
        assert_eq!(
            AddrFamily::of(IpAddr::V6(Ipv6Addr::LOCALHOST)),
            AddrFamily::V6
        );
        assert_eq!(AddrFamily::V4.name(), "v4");
        assert_eq!(AddrFamily::V6.name(), "v6");
    }

    #[test]
    fn cross_family_candidates_are_skipped_not_mangled() {
        let v4_peer: SocketAddr = "192.0.2.7:4000".parse().unwrap();
        let v6_peer: SocketAddr = "[2001:db8::1]:4000".parse().unwrap();
        // Windows 拒绝对 v4 映射地址 send_to（10049），所以这里必须是 None 而不是
        // 一个"看起来能发"的 ::ffff: 地址——错误只有发出去才会暴露，那时已经超时了。
        assert!(peer_for_socket(v4_peer, AddrFamily::V6).is_none());
        assert!(peer_for_socket(v6_peer, AddrFamily::V4).is_none());
        assert_eq!(peer_for_socket(v4_peer, AddrFamily::V4), Some(v4_peer));
        assert_eq!(peer_for_socket(v6_peer, AddrFamily::V6), Some(v6_peer));
    }

    #[test]
    fn ipv6_xor_mapped_roundtrip_uses_magic_cookie_and_tx() {
        let tx = [0x5au8; 12];
        let request = binding_request(&tx);
        let observed: SocketAddr = "[2001:db8:1234:5678:9abc:def0:1234:5678]:4567"
            .parse()
            .unwrap();
        let response = respond_binding_request(&request, observed).expect("应当能造 v6 响应");
        let parsed = parse_mapped_addr(&response).expect("v6 XOR-MAPPED-ADDRESS 应当能解析");
        assert_eq!(parsed, observed);
        // 同一份响应里地址族必须是 0x02，防止以后有人把 v6 当 v4 写。
        assert_eq!(response[25], 0x02);
    }

    #[test]
    fn unknown_address_family_is_not_silently_treated_as_v4() {
        let tx = [7u8; 12];
        let request = binding_request(&tx);
        let observed: SocketAddr = "[2001:db8::9]:4000".parse().unwrap();
        let mut response = respond_binding_request(&request, observed).unwrap();
        // 属性体：header(20) + attr header(4) + reserved(1) + family(1)。
        response[25] = 0x03;
        assert!(matches!(
            parse_mapped_addr(&response),
            Err(PunchError::StunFamily(0x03))
        ));
    }

    #[test]
    fn plain_mapped_address_is_accepted() {
        // 国内公共 STUN（stun.miwifi.com）只回 RFC 3489 的明文 MAPPED-ADDRESS；
        // 不认它等于这台服务器整台不可用，所以两种属性必须走同一条解析路径。
        let tx = [9u8; 12];
        let request = binding_request(&tx);
        let observed: SocketAddr = "192.0.2.10:4000".parse().unwrap();
        let mut response = respond_binding_request(&request, observed).unwrap();
        response[20] = 0x00;
        response[21] = 0x01; // 改成 MAPPED-ADDRESS
        let magic = STUN_MAGIC_COOKIE.to_be_bytes();
        // 端口异或的是魔术字高 16 位（0x2112），地址异或整个魔术字。
        let port_mask = ((STUN_MAGIC_COOKIE >> 16) as u16).to_be_bytes();
        for k in 0..2 {
            response[26 + k] ^= port_mask[k];
        }
        for k in 0..4 {
            response[28 + k] ^= magic[k];
        }
        assert_eq!(
            parse_mapped_addr(&response).expect("明文映射地址应当能解析"),
            observed
        );
    }

    #[test]
    fn missing_mapping_attribute_is_unsupported_not_no_response() {
        let tx = [9u8; 12];
        let request = binding_request(&tx);
        let observed: SocketAddr = "192.0.2.10:4000".parse().unwrap();
        let mut response = respond_binding_request(&request, observed).unwrap();
        // 0x8022 SOFTWARE：不是任何映射地址属性，应当报「不支持」而不是当成没回包。
        response[20] = 0x80;
        response[21] = 0x22;
        assert!(matches!(
            parse_mapped_addr(&response),
            Err(PunchError::StunUnsupported(_))
        ));
    }

    #[test]
    fn silent_stun_server_reports_no_response() {
        let silent = UdpSocket::bind("127.0.0.1:0").expect("绑定静默服务器");
        let server = silent.local_addr().unwrap();
        let client = bind_socket(0).expect("绑定客户端");
        let err = stun_reflexive(&client, server, Duration::from_millis(80))
            .expect_err("静默服务器必须超时");
        assert!(
            matches!(err, PunchError::StunNoResponse(_)),
            "无响应应当是独立错误: {err:?}"
        );
    }

    #[test]
    fn dns_order_prefers_a_but_keeps_aaaa() {
        let v4: SocketAddr = "203.0.113.9:3478".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::9]:3478".parse().unwrap();
        let ordered = order_server_addrs(vec![v6, v4, v6]);
        assert_eq!(ordered, vec![v4, v6], "A 在前、AAAA 保留且去重");
        assert_eq!(pick_server_for_family(&ordered, AddrFamily::V4), Some(v4));
        assert_eq!(pick_server_for_family(&ordered, AddrFamily::V6), Some(v6));
        // 纯 AAAA 的服务器在 v6 上仍然可用；v4 套接字明确拿不到。
        let only_aaaa = vec![v6];
        assert_eq!(pick_server_for_family(&only_aaaa, AddrFamily::V6), Some(v6));
        assert!(pick_server_for_family(&only_aaaa, AddrFamily::V4).is_none());
    }

    #[test]
    fn candidate_rank_prefers_lan_then_global_v6_then_public_v4() {
        let lan: SocketAddr = "192.168.1.20:9700".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::20]:9700".parse().unwrap();
        let public: SocketAddr = "203.0.113.20:9700".parse().unwrap();
        let ula: SocketAddr = "[fd00::20]:9700".parse().unwrap();
        assert_eq!(candidate_rank(lan), CandidateRank::SameLanV4);
        assert_eq!(candidate_rank(v6), CandidateRank::GlobalV6);
        assert_eq!(candidate_rank(public), CandidateRank::PublicV4);
        assert_eq!(candidate_rank(ula), CandidateRank::Other);
        let mut list = vec![public, ula, v6, lan];
        order_candidates(&mut list);
        assert_eq!(list, vec![lan, v6, public, ula]);
    }

    #[test]
    fn same_host_candidates_sort_before_lan() {
        // 本机公网出口 + 本机局域网地址都要被认成「同主机」，排到最前；
        // 否则两端同机联调时日志会把回环候选写成「同网段」，看不出没跨 NAT。
        let loopback: SocketAddr = "127.0.0.1:9700".parse().unwrap();
        let own_public: SocketAddr = "183.134.225.13:9700".parse().unwrap();
        let own_lan: SocketAddr = "192.168.1.20:9700".parse().unwrap();
        let public: SocketAddr = "203.0.113.20:9700".parse().unwrap();
        let local: Vec<IpAddr> = vec![
            "192.168.1.20".parse().unwrap(),
            "183.134.225.13".parse().unwrap(),
            "::ffff:192.168.1.20".parse().unwrap(),
        ];
        assert_eq!(
            candidate_rank_with_local(loopback, &local),
            CandidateRank::SameHost
        );
        assert_eq!(
            candidate_rank_with_local(own_public, &local),
            CandidateRank::SameHost
        );
        assert_eq!(
            candidate_rank_with_local(own_lan, &local),
            CandidateRank::SameHost
        );
        assert_eq!(
            candidate_rank_with_local(public, &local),
            CandidateRank::PublicV4
        );
        // 不带本机地址表时只有回环算同主机。
        assert_eq!(candidate_rank(own_public), CandidateRank::PublicV4);
        let mut list = vec![public, own_lan, own_public, loopback];
        order_candidates_with_local(&mut list, &local);
        assert_eq!(list.last(), Some(&public));
        assert!(list[..3]
            .iter()
            .all(|a| candidate_rank_with_local(*a, &local) == CandidateRank::SameHost));
    }

    #[test]
    fn redact_keeps_loopback_but_masks_public() {
        let lo: SocketAddr = "127.0.0.1:9700".parse().unwrap();
        assert_eq!(
            redact_addr(lo),
            "127.0.0.1:9700",
            "回环原样输出，才能核对同主机判定"
        );
        let v4 = redact_addr("203.0.113.20:9700".parse().unwrap());
        assert_eq!(v4, "203.0.x.x:9700", "公网仍打码后两段");
        let v6 = redact_addr("[2001:db8::20]:9700".parse().unwrap());
        assert!(v6.starts_with("2001:db8::"), "v6 仍保留前两组：{v6}");
        assert!(!v6.contains(":20:"), "v6 后段不出现：{v6}");
    }

    #[test]
    fn unmap_restores_v4_from_mapped_form() {
        let mapped: SocketAddr = "[::ffff:198.51.100.9]:4000".parse().unwrap();
        let v4 = unmap_addr(mapped);
        assert_eq!(v4, "198.51.100.9:4000".parse::<SocketAddr>().unwrap());
    }

    #[test]
    fn unmap_leaves_plain_v6_alone() {
        let peer: SocketAddr = "[::1]:9000".parse().unwrap();
        assert_eq!(unmap_addr(peer), peer);
    }

    #[test]
    fn ipv6_loopback_punch_connects_both_ways() {
        let Ok(a) = bind_socket_family(0, AddrFamily::V6) else {
            println!("本机没有可用 IPv6，跳过");
            return;
        };
        let b = bind_socket_family(0, AddrFamily::V6).expect("第二个套接字");
        let a_addr = a.local_addr().expect("地址");
        let b_addr = b.local_addr().expect("地址");
        // 绑的是 [::]，真正发包要打到**对端**的 ::1；本端地址会被 strip_self_addrs 剔除，所以必须互打。
        let a_peer = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), b_addr.port());
        let b_peer = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), a_addr.port());
        let nonce_a = nonce_for("room-a");
        let nonce_b = nonce_for("room-a");
        let worker =
            std::thread::spawn(move || punch_multi(&b, &[b_peer], nonce_b, Duration::from_secs(3)));
        let got = punch_multi(&a, &[a_peer], nonce_a, Duration::from_secs(3));
        let other = worker.join().expect("线程不能 panic");
        let got = got.expect("IPv6 回环上打洞应当成功");
        let other = other.expect("对端也应当打通");
        assert!(got.is_ipv6());
        assert_eq!(
            got.port(),
            b_addr.port(),
            "收到包的来源端口应当是对端套接字"
        );
        assert_eq!(other.port(), a_addr.port());
    }

    #[test]
    fn mixed_family_candidates_keep_the_usable_one() {
        // 真实场景：对端同时给 v4 局域网地址和 v6 公网地址。套接字是 v6 时
        // 只能试 v6；如果实现里把 v4 也塞进去，发包会失败并占满超时预算。
        let Ok(socket) = bind_socket_family(0, AddrFamily::V6) else {
            println!("本机没有可用 IPv6，跳过");
            return;
        };
        let mixed: Vec<SocketAddr> =
            vec!["127.0.0.1:9".parse().unwrap(), "[::1]:9".parse().unwrap()];
        let usable: Vec<SocketAddr> = mixed
            .iter()
            .copied()
            .filter(|p| peer_for_socket(*p, AddrFamily::V6).is_some())
            .collect();
        assert_eq!(usable.len(), 1);
        assert!(usable[0].is_ipv6());
        // 打洞本身会超时（对端没人），这里只确认它没有因为地址族而提前失败。
        let err = punch_multi(
            &socket,
            &mixed,
            nonce_for("mix"),
            Duration::from_millis(200),
        )
        .expect_err("没人应答就该超时");
        assert!(
            matches!(err, PunchError::Timeout(_)),
            "应当是超时而不是候选错误: {err:?}"
        );
    }
}
/// NAT3 与 NAT4 互通要靠「对称一侧发布预测端口」，这里把预测与合并规则测到
/// 文字层面：回环上没有真 NAT，能验证的是决策与信令，不是穿透率。
#[cfg(test)]
mod nat34_tests {
    use super::*;

    fn addr(port: u16) -> SocketAddr {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 7)), port)
    }

    #[test]
    fn cone_side_publishes_nothing() {
        // 锥型 NAT：两个样本端口相同，没有任何可预测的东西，发布会白白增加噪声。
        let observed = [addr(40000), addr(40000)];
        assert!(self_prediction_candidates(&observed, 3).is_empty());
    }

    #[test]
    fn single_sample_cannot_be_classified() {
        assert!(self_prediction_candidates(&[addr(40000)], 3).is_empty());
        assert!(self_prediction_candidates(&[], 3).is_empty());
    }

    #[test]
    fn symmetric_side_predicts_around_both_samples() {
        // 两次映射 40000 / 40002 -> 步长 2，两侧各展开 2 个，且绝不把样本本身当预测。
        let observed = [addr(40000), addr(40002)];
        let out = self_prediction_candidates(&observed, 2);
        for port in [39996u16, 39998, 40004, 40006] {
            assert!(out.contains(&addr(port)), "缺少预测端口 {port}: {out:?}");
        }
        assert!(!out.contains(&addr(40000)), "样本本身不是预测");
        assert!(!out.contains(&addr(40002)), "样本本身不是预测");
        assert!(out.len() <= MAX_PREDICTIONS);
    }

    #[test]
    fn step_is_derived_from_moved_samples() {
        // 步长未知时按 1 猜；这里 50000/50003 步长 3，必须用 3 而不是 1。
        let out = self_prediction_candidates(&[addr(50000), addr(50003)], 1);
        assert!(out.contains(&addr(50003 + 3)), "应当按步长 3 预测: {out:?}");
        assert!(!out.contains(&addr(50001)), "不该退回步长 1: {out:?}");
    }

    #[test]
    fn predictions_line_round_trips() {
        let addrs = vec![addr(40001), addr(40003)];
        let line = predictions_line(&addrs);
        assert!(line.starts_with("PREDICT "));
        assert_eq!(parse_predictions_line(&line).unwrap(), addrs);
        // 末尾换行与空白要被容忍（读行实现可能把 \r 留下）。
        assert_eq!(parse_predictions_line(&(line + "\r\n")).unwrap(), addrs);
    }

    #[test]
    fn foreign_line_is_rejected() {
        assert!(parse_predictions_line("PUNCH 1.2.3.4:5").is_err());
        assert!(parse_predictions_line("PREDICT not-an-addr").is_err());
        assert!(parse_predictions_line("").is_err());
    }

    #[test]
    fn oversized_prediction_list_is_rejected() {
        let many: Vec<String> = (0..=MAX_PREDICTIONS)
            .map(|i| format!("198.51.100.7:{}", 40000 + i))
            .collect();
        let line = format!("PREDICT {}", many.join(","));
        assert!(parse_predictions_line(&line).is_err(), "超过上限必须拒绝");
    }

    #[test]
    fn merge_keeps_peer_predictions_even_when_local_expansion_is_large() {
        // 关键场景：本地是对称型（会扩张几十个目标），对端也发布了预测；
        // 预测不能因为截断而被丢掉，否则 NAT3 一侧仍然打不到 NAT4。
        let peers = vec![addr(40000)];
        let predictions: Vec<SocketAddr> = (1..=16).map(|i| addr(41000 + i)).collect();
        let targets = merge_targets(&peers, &predictions, true, 3);
        for p in &predictions {
            assert!(targets.contains(p), "预测被截掉了: {p}");
        }
        assert!(targets.len() <= MAX_PUNCH_TARGETS);
    }

    #[test]
    fn merge_dedups_and_respects_local_prediction_switch() {
        let peers = vec![addr(40000)];
        let predictions = vec![addr(40002), addr(40000)];
        let off = merge_targets(&peers, &predictions, false, 3);
        assert_eq!(
            off,
            vec![addr(40000), addr(40002)],
            "未判定对称时只打候选与预测"
        );
        let on = merge_targets(&peers, &predictions, true, 2);
        assert!(
            on.contains(&addr(39998)),
            "判定对称后要扩张对端候选: {on:?}"
        );
        assert!(on.len() <= MAX_PUNCH_TARGETS);
    }

    #[test]
    fn user_listed_candidates_sort_after_lan_and_before_global_v6() {
        // 手填项代表「我知道自己还有一条路」，要压过自动推断的公网映射；
        // 但局域网能通时它最快，所以不能顶掉同网段候选。
        let lan: SocketAddr = "192.168.1.20:9700".parse().unwrap();
        let user: SocketAddr = "203.0.113.55:40000".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::20]:9700".parse().unwrap();
        let public: SocketAddr = "198.51.100.7:9700".parse().unwrap();
        let mut list = vec![public, v6, user, lan];
        order_candidates_with_local_extra(&mut list, &[], &[user]);
        assert_eq!(list, vec![lan, user, v6, public]);
        // 不传手填项时行为与旧排序完全一致（回归保护）。
        let mut plain = vec![public, v6, lan];
        order_candidates_with_local_extra(&mut plain, &[], &[]);
        assert_eq!(plain, vec![lan, v6, public]);
    }

    #[test]
    fn merge_extra_candidates_dedups_mapped_forms_and_reports_dropped() {
        let mut auto = vec![addr(40000)];
        let mapped: SocketAddr = "[::ffff:198.51.100.7]:40000".parse().unwrap();
        let extra = vec![mapped, addr(40001), addr(40001)];
        let dropped = merge_extra_candidates(&mut auto, &extra, MAX_CANDIDATES);
        assert_eq!(auto, vec![addr(40000), addr(40001)], "重复项只留一条");
        assert_eq!(dropped, 0, "去重不算丢弃");
    }

    #[test]
    fn merge_extra_candidates_caps_at_protocol_limit() {
        // 上限是对端解析的硬约束：超了整条 PUNCH 行会被拒，所以宁可丢手填项。
        let mut auto: Vec<SocketAddr> = (0..2).map(|i| addr(41000 + i)).collect();
        let extra: Vec<SocketAddr> = (0..10).map(|i| addr(42000 + i)).collect();
        let dropped = merge_extra_candidates(&mut auto, &extra, MAX_CANDIDATES);
        assert_eq!(auto.len(), MAX_CANDIDATES, "合并后不能超过协议上限");
        assert_eq!(dropped, 4, "10 条里只放得下 6 条");
        let line = candidates_line(&auto);
        assert!(
            parse_candidates_line(&line).is_ok(),
            "合并结果必须能被对端解析"
        );
    }

    #[test]
    fn expand_extra_ips_borrows_the_observed_port_of_the_same_family() {
        // 用户只填 IP：端口必须取 STUN 在打洞套接字上观测到的那个，而不是随便一个。
        // auto 的策略是 PortPolicy::Both，所以本机端口与同族观测端口各报一条。
        let observed: Vec<SocketAddr> = vec!["203.0.113.9:45678".parse().unwrap()];
        let local: SocketAddr = "0.0.0.0:9700".parse().unwrap();
        let (got, predicted, skipped) = expand_extra_ips(
            &[
                ExtraEgress::new("198.51.100.4".parse().unwrap()),
                // 同一个 IP 再填一遍：候选里只该出现那一份（策略内的两条互不相同）。
                ExtraEgress::new("198.51.100.4".parse().unwrap()),
            ],
            &observed,
            local,
        );
        assert!(
            predicted.is_empty(),
            "auto（Both）不该产生预测端口: {predicted:?}"
        );
        assert_eq!(skipped, 0);
        assert!(
            got.contains(&"198.51.100.4:45678".parse::<SocketAddr>().unwrap()),
            "必须借到同族的观测端口: {got:?}"
        );
        assert!(
            got.contains(&"198.51.100.4:9700".parse::<SocketAddr>().unwrap()),
            "Both 策略同时保留打洞套接字的本地端口: {got:?}"
        );
        assert_eq!(got.len(), 2, "两条相同的 IP 条目应被去重: {got:?}");
    }

    #[test]
    fn expand_extra_ips_falls_back_to_the_socket_port_without_stun() {
        // 没有 STUN 时（静态端口映射的典型情形）按端口保持假设补齐，总比丢掉强。
        let local: SocketAddr = "0.0.0.0:9700".parse().unwrap();
        let (got, _predicted, skipped) = expand_extra_ips(
            &[ExtraEgress::new("198.51.100.8".parse().unwrap())],
            &[],
            local,
        );
        assert_eq!(skipped, 0);
        assert_eq!(
            got,
            vec!["198.51.100.8:9700".parse::<SocketAddr>().unwrap()]
        );
    }

    #[test]
    fn expand_extra_ips_skips_the_other_family() {
        // v4 观测端口拿去拨 v6 没有意义：明确跳过并计数，让日志能说清为什么没用上。
        let observed: Vec<SocketAddr> = vec!["203.0.113.9:45678".parse().unwrap()];
        let local: SocketAddr = "0.0.0.0:9700".parse().unwrap();
        let (got, _predicted, skipped) = expand_extra_ips(
            &[ExtraEgress::new("2001:db8::5".parse().unwrap())],
            &observed,
            local,
        );
        assert!(got.is_empty());
        assert_eq!(skipped, 1);
    }

    #[test]
    fn expand_extra_ips_prefers_the_matching_family_sample() {
        let observed: Vec<SocketAddr> = vec![
            "[2001:db8::9]:51234".parse().unwrap(),
            "203.0.113.9:45678".parse().unwrap(),
        ];
        let local: SocketAddr = "0.0.0.0:9700".parse().unwrap();
        let (got, _predicted, skipped) = expand_extra_ips(
            &[
                ExtraEgress::new("2001:db8::20".parse().unwrap()),
                ExtraEgress::new("198.51.100.4".parse().unwrap()),
            ],
            &observed,
            local,
        );
        assert_eq!(skipped, 0, "两个条目都有本族端口可用，不该被跳过");

        // v6 条目只能拿 v6 的观测端口；v4 的 45678 属于另一条流，套过去就是死候选。
        // 而且打洞套接字是 v4，没有 v6 本地端口可借，所以 v6 侧只有这一条。
        let v6: Vec<SocketAddr> = got.iter().copied().filter(|a| a.is_ipv6()).collect();
        assert_eq!(
            v6,
            vec!["[2001:db8::20]:51234".parse::<SocketAddr>().unwrap()],
            "v6 条目必须匹配 v6 样本且不借 v4 本地端口: {got:?}"
        );

        // v4 条目：本地端口（族一致才有意义）与 v4 观测端口都报，顺序为先本地后观测。
        let v4: Vec<SocketAddr> = got.iter().copied().filter(|a| a.is_ipv4()).collect();
        assert_eq!(
            v4,
            vec![
                "198.51.100.4:9700".parse::<SocketAddr>().unwrap(),
                "198.51.100.4:45678".parse::<SocketAddr>().unwrap(),
            ],
            "v4 条目应同时带本地端口和同族观测端口: {got:?}"
        );
    }

    #[test]
    fn expand_extra_ips_preserve_uses_only_the_local_port() {
        // 端口保持（分流出口、静态端口映射）：公网端口就是本机端口；
        // 观测端口是 STUN 那条路径的映射，拿来当候选就是把对端引到别的流上。
        let observed: Vec<SocketAddr> = vec!["203.0.113.9:45678".parse().unwrap()];
        let local: SocketAddr = "0.0.0.0:9700".parse().unwrap();
        let (got, predicted, skipped) = expand_extra_ips(
            &[
                ExtraEgress::with_nat("198.51.100.4".parse().unwrap(), NatKind::Preserve),
                // 重复条目：LocalOnly 只产出一条，去重后仍是 1 条。
                ExtraEgress::with_nat("198.51.100.4".parse().unwrap(), NatKind::Preserve),
            ],
            &observed,
            local,
        );
        assert_eq!(skipped, 0);
        assert!(
            predicted.is_empty(),
            "端口保持不该产生预测端口: {predicted:?}"
        );
        assert_eq!(
            got,
            vec!["198.51.100.4:9700".parse::<SocketAddr>().unwrap()],
            "端口保持只报本地端口，观测端口不参与: {got:?}"
        );

        // 与 auto（Both）的差别正好是「少一条观测端口候选」。
        let (auto, _, _) = expand_extra_ips(
            &[ExtraEgress::new("198.51.100.4".parse().unwrap())],
            &observed,
            local,
        );
        assert_eq!(auto.len(), 2, "auto 同时报本地与观测端口: {auto:?}");
        assert!(auto.contains(&"198.51.100.4:45678".parse::<SocketAddr>().unwrap()));
    }

    #[test]
    fn symmetric_extra_contributes_prediction_ports_not_a_dead_candidate() {
        // NAT4 出口的观测端口只对 STUN 那条路径有效：拿它当候选就是把对端引到死端口。
        // 正确做法是给出观测端口两侧的预测端口，让对端照着扫。
        let observed: Vec<SocketAddr> = vec!["203.0.113.9:45678".parse().unwrap()];
        let local: SocketAddr = "0.0.0.0:9700".parse().unwrap();
        let (got, predicted, skipped) = expand_extra_ips(
            &[ExtraEgress::with_nat(
                "198.51.100.4".parse().unwrap(),
                NatKind::Symmetric,
            )],
            &observed,
            local,
        );
        assert!(got.is_empty(), "对称型不该直接进候选: {got:?}");
        assert_eq!(skipped, 0);
        assert!(
            predicted
                .iter()
                .all(|a| a.ip().to_string() == "198.51.100.4"),
            "预测端口必须挂在手填的那个 IP 上: {predicted:?}"
        );
        assert!(predicted.iter().any(|a| a.port() == 45678 + 1));
        assert!(
            !predicted.iter().any(|a| a.port() == 45678),
            "不要把观测端口本身当预测"
        );
    }

    #[test]
    fn nat_kind_parses_ui_labels() {
        assert_eq!(NatKind::parse("auto"), Some(NatKind::Auto));
        assert_eq!(NatKind::parse(""), Some(NatKind::Auto));
        assert_eq!(NatKind::parse("nat1"), Some(NatKind::FullCone));
        assert_eq!(NatKind::parse("2"), Some(NatKind::AddrRestricted));
        assert_eq!(NatKind::parse("NAT3"), Some(NatKind::PortRestricted));
        assert_eq!(NatKind::parse("symmetric"), Some(NatKind::Symmetric));
        // 「端口保持」的别名：nat5 / preserve / static / port-preserve。
        assert_eq!(NatKind::parse("nat5"), Some(NatKind::Preserve));
        assert_eq!(NatKind::parse("preserve"), Some(NatKind::Preserve));
        assert_eq!(NatKind::parse("static"), Some(NatKind::Preserve));
        assert_eq!(NatKind::parse("port-preserve"), Some(NatKind::Preserve));
        assert_eq!(NatKind::Preserve.label(), "preserve");
        let e = ExtraEgress::parse("203.0.113.7#nat4").unwrap();
        assert_eq!(e.nat, NatKind::Symmetric);
        assert_eq!(e.encode(), "203.0.113.7#nat4");
        assert!(ExtraEgress::parse("203.0.113.7:4000").is_err());
        assert!(ExtraEgress::parse("[2001:db8::1]#3").is_ok());
    }

    #[test]
    fn extra_list_dedups_by_ip_and_keeps_the_specific_nat_tag() {
        let got = parse_extra_list(" 203.0.113.7 , 203.0.113.7#nat4, 2001:db8::9 ").unwrap();
        assert_eq!(got.len(), 2, "同一 IP 不该占两条配额");
        // auto 在前、nat4 在后：保留更具体的那个，顺序不变。
        assert_eq!(got[0].ip.to_string(), "203.0.113.7");
        assert_eq!(got[0].nat, NatKind::Symmetric);
        assert_eq!(got[1].ip.to_string(), "2001:db8::9");
    }

    #[test]
    fn extra_list_rejects_ports_and_unknown_nat() {
        assert!(parse_extra_list("203.0.113.7:4000").is_err());
        assert!(parse_extra_list("203.0.113.7#nat9").is_err());
        // 空串/纯分隔符当作没填，不报错。
        assert!(parse_extra_list("  , ").unwrap().is_empty());
    }

    /// 两个端口相差 2 的套接字互打：任何一侧都不得把自己当对端（同房间共用 nonce + 端口预测 ±3）；
    /// 修法见 strip_self_addrs（目标剔除）+ punch_multi 的来源兜底。
    #[test]
    fn dueling_sockets_never_report_themselves() {
        let mut bound = None;
        for _ in 0..64 {
            let a = bind_socket(0).expect("绑 UDP");
            let port = a.local_addr().unwrap().port();
            // 端口相差 2：predicted_ports(peer, 1, 3) 正好覆盖到本端端口。
            if let Ok(b) = std::net::UdpSocket::bind(("127.0.0.1", port + 2)) {
                b.set_nonblocking(true).unwrap();
                bound = Some((a, b, port));
                break;
            }
        }
        let (a, b, port) = bound.expect("找不到相差 2 的可用端口对");
        let a_addr = SocketAddr::from(([127, 0, 0, 1], port));
        let b_addr = SocketAddr::from(([127, 0, 0, 1], port + 2));

        // 双方的目标表里**故意**都带上自己 + 对方的预测端口，复现探针场景。
        let a_targets = expand_with_prediction(&[b_addr, a_addr], 3);
        let b_targets = expand_with_prediction(&[a_addr, b_addr], 3);
        assert!(
            a_targets.contains(&a_addr) && b_targets.contains(&b_addr),
            "前提：目标表里确实包含本端自己的地址"
        );

        let nonce = nonce_for("dueling-room");
        let ha =
            std::thread::spawn(move || punch_multi(&a, &a_targets, nonce, Duration::from_secs(3)));
        let hb =
            std::thread::spawn(move || punch_multi(&b, &b_targets, nonce, Duration::from_secs(3)));
        let ra = ha.join().unwrap().expect("两端互打应当成功");
        let rb = hb.join().unwrap().expect("两端互打应当成功");
        assert_ne!(unmap_addr(ra), a_addr, "A 把自己当成了对端: {ra}");
        assert_ne!(unmap_addr(rb), b_addr, "B 把自己当成了对端: {rb}");
        assert_eq!(unmap_addr(ra), b_addr, "A 应当命中 B: {ra}");
        assert_eq!(unmap_addr(rb), a_addr, "B 应当命中 A: {rb}");
    }

    #[test]
    fn extra_list_enforces_the_candidate_budget() {
        let cap = MAX_CANDIDATES - 2;
        let ok: String = (1..=cap).map(|i| format!("203.0.113.{i},")).collect();
        assert_eq!(parse_extra_list(&ok).unwrap().len(), cap);
        let too_many = format!("{ok}203.0.113.200");
        let err = parse_extra_list(&too_many).unwrap_err();
        assert!(err.contains("最多"), "错误要说清上限: {err}");
    }
}
