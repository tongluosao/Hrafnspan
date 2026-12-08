//! 局域网发现：被控端周期广播一个小信标，控制端监听并列出；固定端口让控制端在还不知道任何地址时就能开始听。
//! 补充通道是 mDNS（默认关闭，被控端 --mdns on 才注册），用于广播被掐掉的网络。
//!
//! 信标格式（`ORDB` 魔数，端口 2 字节大端，名字 UTF-8）：
//! v1（8 字节固定头）：`ORDB` + 版本(1) + 端口(2) + 名字长度(1) + 名字。
//! v2（9 字节固定头）：`ORDB` + 版本(2) + 端口(2) + 指纹长度(1) + 指纹(N) + 名字长度(1) + 名字。
//! 指纹为被控端 TLS 证书 SHA-256 的前 8 字节；fp_len 只接受 0 或 8，名字长度要与包长精确匹配，不做容错。
//! 兼容策略是双发：同一 socket 依次发 v2 与 v1，旧控制端忽略 v2、仍从 v1 看到设备；新版按 (来源 IP, 端口) 去重并保留带指纹那条。

use socket2::{Domain, Protocol, Socket, Type};

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// 广播目标端口。选一个不常见的值，减少与别的程序撞车的概率。
pub const DISCOVERY_PORT: u16 = 47980;
/// 信标魔数（Hrafnspan Discovery Beacon）。
const MAGIC: [u8; 4] = *b"ORDB";
/// 信标格式版本 1（查询包也用它）。改字段就加一，不认识的版本要被直接忽略而不是解析出错。
const VERSION: u8 = 1;
/// 信标格式版本 2：在 v1 的名字前面插入一段带长度前缀的设备指纹（见模块文档）。
const VERSION_V2: u8 = 2;
/// 设备名上限（字节）。太长会让广播包超过一个最小 MTU 的小零头，也没必要。
pub const MAX_NAME: usize = 64;
/// 设备指纹长度（字节）：取 TLS 证书 SHA-256 指纹前 8 字节，64 位足以区分设备，又让信标保持在最小 MTU 以内。
pub const FINGERPRINT_LEN: usize = 8;
/// v1 固定头长度：魔数 4 + 版本 1 + 端口 2 + 名字长度 1。
const HEADER_LEN: usize = 8;
/// v2 固定头长度：魔数 4 + 版本 1 + 端口 2 + 指纹长度 1 + 名字长度 1；指纹紧跟在头之后。
const HEADER_LEN_V2: usize = 9;
/// v2 里指纹字段的偏移（紧跟端口之后、名字长度之前）。
const V2_FP_OFFSET: usize = 8;
/// 默认广播间隔。控制端扫描窗口通常 2~3 秒，2 秒一次能保证至少收到一两个包。
pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(2);

/// 主动查询包魔数（Hrafnspan Discovery Query）：移动热点（ICS 本质是 NAT 路由器）与开了客户端隔离的 AP 里广播到不了对端，
/// 「控制端主动问、被控端单播答」这条路仍然通。
const QUERY_MAGIC: [u8; 4] = *b"ORQD";

/// 构造查询包：魔数 + 版本。被控端收到就回一个自己的信标（单播）。
pub fn query_bytes() -> [u8; 5] {
    let mut buf = [0u8; 5];
    buf[..4].copy_from_slice(&QUERY_MAGIC);
    buf[4] = VERSION;
    buf
}

/// 判断一个数据报是不是查询包（长度与魔数都要对上）。
pub fn is_query(buf: &[u8]) -> bool {
    buf.len() >= 5 && buf[..4] == QUERY_MAGIC && buf[4] == VERSION
}

/// 发现过程中的错误。
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("网络错误: {0}")]
    Io(String),
    #[error("不是 Hrafnspan 信标")]
    BadMagic,
    #[error("信标版本不支持: {0}")]
    BadVersion(u8),
    #[error("信标格式非法: {0}")]
    BadPacket(String),
    #[error("设备名非法: {0}")]
    BadName(String),
    #[error("mDNS 错误: {0}")]
    Mdns(String),
}

pub mod mdns;

/// 一条广播：设备名 + 可连接的 TCP/QUIC 端口 + 可选设备指纹。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Beacon {
    pub name: String,
    pub port: u16,
    /// 设备指纹（TLS 证书指纹的前 [FINGERPRINT_LEN] 字节）；`None` 表示这条信标不带指纹（旧 agent 或 TLS 关闭）。
    pub fingerprint: Option<[u8; FINGERPRINT_LEN]>,
}

impl Beacon {
    /// 建一条不带指纹的信标：序列化出来仍是 v1 帧，老控制端能解析。
    pub fn new(name: impl Into<String>, port: u16) -> Result<Self, DiscoveryError> {
        Self::with_fingerprint(name, port, None)
    }

    /// 建一条信标；`fingerprint` 为 `None` 时与 [Beacon::new] 完全等价。
    pub fn with_fingerprint(
        name: impl Into<String>,
        port: u16,
        fingerprint: Option<[u8; FINGERPRINT_LEN]>,
    ) -> Result<Self, DiscoveryError> {
        let name = name.into();
        if name.is_empty() {
            return Err(DiscoveryError::BadName("设备名不能为空".into()));
        }
        if name.len() > MAX_NAME {
            return Err(DiscoveryError::BadName(format!(
                "设备名太长（{} 字节，上限 {MAX_NAME}）",
                name.len()
            )));
        }
        if name.chars().any(|c| c.is_control()) {
            // 名字会被直接打印到控制端列表里：允许控制字符等于允许日志注入。
            return Err(DiscoveryError::BadName("设备名不能含控制字符".into()));
        }
        Ok(Self {
            name,
            port,
            fingerprint,
        })
    }

    /// 序列化成广播载荷：有指纹发 v2，没有指纹发 v1。
    pub fn to_bytes(&self) -> Vec<u8> {
        match self.fingerprint.as_ref() {
            Some(fp) => self.encode_v2(fp),
            None => self.to_bytes_v1(),
        }
    }

    /// v1 帧：魔数 + 版本(1) + 端口 + 名字长度 + 名字。带指纹时也发这一帧（双发兼容）。
    pub fn to_bytes_v1(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.name.len());
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.extend_from_slice(&self.port.to_be_bytes());
        out.push(self.name.len() as u8);
        out.extend_from_slice(self.name.as_bytes());
        out
    }

    /// v2 帧；信标没有指纹时返回 `None`。布局：魔数 4 + 版本(2) 1 + 端口 2 + 指纹长度 1 + 指纹 8 + 名字长度 1 + 名字。
    pub fn to_bytes_v2(&self) -> Option<Vec<u8>> {
        let fp = self.fingerprint.as_ref()?;
        Some(self.encode_v2(fp))
    }

    fn encode_v2(&self, fp: &[u8; FINGERPRINT_LEN]) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN_V2 + FINGERPRINT_LEN + self.name.len());
        out.extend_from_slice(&MAGIC);
        out.push(VERSION_V2);
        out.extend_from_slice(&self.port.to_be_bytes());
        out.push(FINGERPRINT_LEN as u8);
        out.extend_from_slice(fp);
        out.push(self.name.len() as u8);
        out.extend_from_slice(self.name.as_bytes());
        out
    }

    /// 一轮广播要发的帧：带指纹时 `[v2, v1]`（先 v2，新控制端第一眼就拿到指纹），
    /// 不带指纹时只有 `[v1]`。
    pub fn frames(&self) -> Vec<Vec<u8>> {
        match self.to_bytes_v2() {
            Some(v2) => vec![v2, self.to_bytes_v1()],
            None => vec![self.to_bytes_v1()],
        }
    }

    /// 从广播载荷解析，同时接受 v1（无指纹）与 v2（带指纹）。
    /// 任何一步不合法都返回错误，调用方忽略这个包。
    pub fn from_bytes(buf: &[u8]) -> Result<Self, DiscoveryError> {
        if buf.len() < HEADER_LEN {
            return Err(DiscoveryError::BadPacket(format!(
                "长度不足（{} 字节）",
                buf.len()
            )));
        }
        if buf[0..4] != MAGIC {
            return Err(DiscoveryError::BadMagic);
        }
        let version = buf[4];
        let port = u16::from_be_bytes([buf[5], buf[6]]);
        match version {
            VERSION => Self::from_v1(buf, port),
            VERSION_V2 => Self::from_v2(buf, port),
            other => Err(DiscoveryError::BadVersion(other)),
        }
    }

    fn from_v1(buf: &[u8], port: u16) -> Result<Self, DiscoveryError> {
        let name_len = buf[7] as usize;
        if buf.len() != HEADER_LEN + name_len {
            return Err(DiscoveryError::BadPacket(format!(
                "长度与名字长度不符（包 {} 字节，名字 {name_len} 字节）",
                buf.len()
            )));
        }
        let name = parse_name(&buf[HEADER_LEN..])?;
        Beacon::with_fingerprint(name, port, None)
    }

    fn from_v2(buf: &[u8], port: u16) -> Result<Self, DiscoveryError> {
        if buf.len() < HEADER_LEN_V2 {
            return Err(DiscoveryError::BadPacket(format!(
                "v2 长度不足（{} 字节）",
                buf.len()
            )));
        }
        let fp_len = buf[7] as usize;
        // 只接受「没有指纹」或「正好 FINGERPRINT_LEN」：长度可变会带来截断/填充歧义，
        // 而信标是广播域里的外部输入，不能给解析器留这种余地。
        if fp_len != 0 && fp_len != FINGERPRINT_LEN {
            return Err(DiscoveryError::BadPacket(format!(
                "指纹长度非法（{fp_len} 字节，只接受 0 或 {FINGERPRINT_LEN}）"
            )));
        }
        let name_off = HEADER_LEN_V2 + fp_len;
        if buf.len() < name_off {
            return Err(DiscoveryError::BadPacket(format!(
                "v2 长度不足（{} 字节，至少需要 {name_off}）",
                buf.len()
            )));
        }
        let name_len = buf[name_off - 1] as usize;
        if name_len > MAX_NAME {
            return Err(DiscoveryError::BadPacket(format!(
                "名字长度非法（{name_len} 字节，上限 {MAX_NAME}）"
            )));
        }
        if buf.len() != name_off + name_len {
            return Err(DiscoveryError::BadPacket(format!(
                "v2 长度与名字长度不符（包 {} 字节，头+指纹 {name_off}，名字 {name_len} 字节）",
                buf.len()
            )));
        }
        let fingerprint = if fp_len == 0 {
            None
        } else {
            let mut fp = [0u8; FINGERPRINT_LEN];
            fp.copy_from_slice(&buf[V2_FP_OFFSET..V2_FP_OFFSET + FINGERPRINT_LEN]);
            Some(fp)
        };
        let name = parse_name(&buf[name_off..])?;
        Beacon::with_fingerprint(name, port, fingerprint)
    }
}

/// 名字段的 UTF-8 校验（v1 / v2 共用）。
fn parse_name(bytes: &[u8]) -> Result<String, DiscoveryError> {
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|_| DiscoveryError::BadPacket("设备名不是合法 UTF-8".into()))
}

/// 扫描结果：信标 + 它来自哪个地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announcement {
    pub beacon: Beacon,
    pub from: SocketAddr,
}

impl Announcement {
    /// 可直接拿去连接的地址：信标里的端口 + 发包方 IP。
    pub fn connect_addr(&self) -> String {
        format!("{}:{}", self.from.ip(), self.beacon.port)
    }
}

/// 扫描局域网：发一轮广播 + 查询包 + /24 扫描，然后听到超时为止。
pub fn scan(timeout: Duration) -> Result<Vec<Announcement>, DiscoveryError> {
    scan_impl(&format!("0.0.0.0:{DISCOVERY_PORT}"), timeout, true)
}

/// 一块网卡上要扫的主机地址：只扫 /24 及更小网段——/16 有 65534 个地址，既慢又像扫描器。
fn sweep_for(ip: Ipv4Addr, mask: Ipv4Addr) -> Vec<Ipv4Addr> {
    let mask_bits = u32::from(mask);
    let prefix = mask_bits.count_ones();
    if prefix < 24 {
        return Vec::new();
    }
    let ip_bits = u32::from(ip);
    let network = ip_bits & mask_bits;
    let host_bits = !mask_bits;
    let mut out = Vec::new();
    // 跳过网络地址与广播地址：对它们单播没有意义。
    for host in 1..host_bits {
        let addr = network | host;
        if addr != ip_bits {
            out.push(Ipv4Addr::from(addr));
        }
    }
    out
}

/// 本机所有可扫网段里的候选地址（去重，正常 254 个；多网卡按网段累加）。
pub fn sweep_targets() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    if let Ok(list) = if_addrs::get_if_addrs() {
        for iface in list {
            let if_addrs::IfAddr::V4(v4) = iface.addr else {
                continue;
            };
            for addr in sweep_for(v4.ip, v4.netmask) {
                if !out.contains(&addr) {
                    out.push(addr);
                }
            }
        }
    }
    out
}

/// 一块网卡上的 IPv6 地址。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalIpv6 {
    pub interface: String,
    pub addr: Ipv6Addr,
}

/// 本机可用于直连的 IPv6 地址（去重）：过滤回环、未指定、组播、link-local；ULA 保留，是否允许公网直连由上层决定。
pub fn local_ipv6_addrs() -> Vec<LocalIpv6> {
    let mut out: Vec<LocalIpv6> = Vec::new();
    if let Ok(list) = if_addrs::get_if_addrs() {
        for iface in list {
            let if_addrs::IfAddr::V6(v6) = iface.addr else {
                continue;
            };
            if !usable_local_ipv6(v6.ip) {
                continue;
            }
            if out.iter().any(|a| a.addr == v6.ip) {
                continue;
            }
            out.push(LocalIpv6 {
                interface: iface.name,
                addr: v6.ip,
            });
        }
    }
    out
}

/// 本机可作公网直连的 IPv6（排除 ULA）。
pub fn public_ipv6_addrs() -> Vec<LocalIpv6> {
    local_ipv6_addrs()
        .into_iter()
        .filter(|a| !is_ula(a.addr))
        .collect()
}

fn usable_local_ipv6(addr: Ipv6Addr) -> bool {
    !addr.is_unspecified() && !addr.is_loopback() && !addr.is_multicast() && !is_link_local(addr)
}

/// fe80::/10。
pub fn is_link_local(addr: Ipv6Addr) -> bool {
    let o = addr.octets();
    o[0] == 0xfe && (o[1] & 0xc0) == 0x80
}

/// fc00::/7。
pub fn is_ula(addr: Ipv6Addr) -> bool {
    (addr.octets()[0] & 0xfe) == 0xfc
}

/// 在被控端起一个「查询应答器」：收到查询包就把自己的信标单播回去（按需、能穿过 NAT/热点）；端口被占用时返回 Err，调用方记一条日志即可。
///
/// 绑一个 UDP 套接字并打开地址复用：应答器与同机扫描器都用固定端口，不复用会 bind 失败（Windows 10048），本机回环联调永远扫不到。
fn bind_udp(bind: &str) -> Result<UdpSocket, DiscoveryError> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|e| DiscoveryError::Io(format!("解析 {bind} 失败: {e}")))?;
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))
        .map_err(|e| DiscoveryError::Io(format!("创建套接字失败: {e}")))?;
    socket
        .set_reuse_address(true)
        .map_err(|e| DiscoveryError::Io(format!("设置地址复用失败: {e}")))?;
    socket
        .bind(&addr.into())
        .map_err(|e| DiscoveryError::Io(format!("绑定 {bind} 失败: {e}")))?;
    Ok(socket.into())
}

/// 启动查询应答器，回包里不带设备指纹（老行为，只发 v1 帧）。
pub fn respond_to_queries(name: impl Into<String>, port: u16) -> Result<Announcer, DiscoveryError> {
    respond_to_queries_with_fingerprint(name, port, None)
}

/// 同 [respond_to_queries]，但回包带设备指纹：双发 v2 + v1，旧控制端只认 v1 的回包。
pub fn respond_to_queries_with_fingerprint(
    name: impl Into<String>,
    port: u16,
    fingerprint: Option<[u8; FINGERPRINT_LEN]>,
) -> Result<Announcer, DiscoveryError> {
    let beacon = Beacon::with_fingerprint(name, port, fingerprint)?;
    let frames = beacon.frames();
    let socket = bind_udp(&format!("0.0.0.0:{DISCOVERY_PORT}"))
        .map_err(|e| DiscoveryError::Io(format!("绑定发现端口失败: {e}")))?;
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| DiscoveryError::Io(e.to_string()))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("discovery-answer".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            while !stop_thread.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        if is_query(&buf[..n]) {
                            // 单播回包：请求方在等这个地址的回音，广播回它没用；双发先 v2 后 v1，旧控制端只认 v1。
                            for frame in &frames {
                                let _ = socket.send_to(frame, from);
                            }
                            tracing::debug!(%from, "已回答发现查询");
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(e) => {
                        tracing::debug!(error = %e, "发现应答器读包失败");
                        // 端口被系统回收之类：退出线程，不空转。
                        break;
                    }
                }
            }
        })
        .map_err(|e| DiscoveryError::Io(format!("启动应答线程失败: {e}")))?;
    Ok(Announcer {
        stop,
        handle: Some(handle),
    })
}

/// 在指定地址上扫描（测试用：绑到回环或临时端口）。同样会先发查询。
pub fn scan_at(bind: &str, timeout: Duration) -> Result<Vec<Announcement>, DiscoveryError> {
    scan_impl(bind, timeout, true)
}

/// 只被动听，不发任何查询（测试与「只想看广播」的场合用）：主动查询会被本机真实在跑的 agent 应答，单测断言会假失败。
pub fn listen_at(bind: &str, timeout: Duration) -> Result<Vec<Announcement>, DiscoveryError> {
    scan_impl(bind, timeout, false)
}

fn scan_impl(
    bind: &str,
    timeout: Duration,
    probe: bool,
) -> Result<Vec<Announcement>, DiscoveryError> {
    let socket = bind_udp(bind)?;
    // 读超时比总时长小：能在总时长内多次醒来检查截止时间，
    // 又不会忙等（0 超时会让 CPU 空转）。
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .map_err(|e| DiscoveryError::Io(e.to_string()))?;
    // 主动问一遍：广播在热点/NAT、开了客户端隔离的 AP 上到不了对端，但单播回程是通的。
    // 查询包很小（5 字节），254 个地址一次扫完也不会打爆网络。
    if probe {
        let query = query_bytes();
        // 定向广播也问一次：能收到广播的拓扑会立刻回，省掉一轮扫描时间。
        let _ = socket.set_broadcast(true);
        for target in broadcast_targets() {
            let _ = socket.send_to(&query, target);
        }
        for host in sweep_targets() {
            let _ = socket.send_to(&query, SocketAddr::from((host, DISCOVERY_PORT)));
        }
    }
    let deadline = Instant::now() + timeout;
    let mut found: Vec<Announcement> = Vec::new();
    let mut buf = [0u8; 512];
    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => match Beacon::from_bytes(&buf[..n]) {
                Ok(beacon) => {
                    // 按 (来源 IP, 端口) 去重：同一被控端每 2 秒广播一次。带指纹的广播器双发 v2 + v1，
                    // 两帧要合并而不是丢掉后到的那条（指纹只在一条里）；UDP 不保证 v2 先到。
                    match found
                        .iter()
                        .position(|a| a.from.ip() == from.ip() && a.beacon.port == beacon.port)
                    {
                        Some(idx) => {
                            if found[idx].beacon.fingerprint.is_none() {
                                found[idx].beacon.fingerprint = beacon.fingerprint;
                            }
                        }
                        None => found.push(Announcement { beacon, from }),
                    }
                }
                // 不认识的包（别的程序、别的版本、扫描器）静默忽略：
                // 广播域里本来就有别人的流量。
                Err(e) => tracing::trace!(error = %e, %from, "忽略无法解析的广播"),
            },
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(e) => return Err(DiscoveryError::Io(e.to_string())),
        }
    }
    Ok(found)
}

/// 广播器句柄：Drop 时停掉后台线程。
pub struct Announcer {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Announcer {
    pub fn is_running(&self) -> bool {
        self.handle.is_some()
    }
}

impl Drop for Announcer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            // 线程每 100 ms 醒一次看停止标志，join 最多等这么久。
            let _ = h.join();
        }
    }
}

/// 枚举要发信标的广播地址：受限广播 + 每块网卡的定向广播。
/// 不能只发 255.255.255.255：Windows 只从默认路由所在网卡发出，多网卡机器（Wi-Fi + 热点 + VPN）另一侧的设备永远收不到。
/// 前缀长度 0（未配置掩码）的接口跳过。
pub fn broadcast_targets() -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))];
    if let Ok(list) = if_addrs::get_if_addrs() {
        for iface in list {
            let if_addrs::IfAddr::V4(v4) = iface.addr else {
                continue;
            };
            let ip = u32::from(v4.ip);
            let mask = u32::from(v4.netmask);
            if mask == 0 {
                continue;
            }
            let bcast = SocketAddr::from((Ipv4Addr::from((ip & mask) | !mask), DISCOVERY_PORT));
            if !targets.contains(&bcast) {
                targets.push(bcast);
            }
        }
    }
    targets
}

/// 本机所有可用于被直连的 IPv4 地址：只保留对方真能拨到的地址——剔除回环与 169.254/16，VPN/虚拟网卡地址保留（有时是唯一可达路径）。
pub fn local_ipv4_addrs() -> Vec<Ipv4Addr> {
    let mut out: Vec<Ipv4Addr> = Vec::new();
    if let Ok(list) = if_addrs::get_if_addrs() {
        for iface in list {
            let if_addrs::IfAddr::V4(v4) = iface.addr else {
                continue;
            };
            let ip = v4.ip;
            if ip.is_loopback() || ip.is_link_local() {
                continue;
            }
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
    }
    out
}

/// 向广播地址周期发送信标（受限广播 + 每块网卡的定向广播），不带设备指纹，发 v1 帧。
pub fn announce(name: impl Into<String>, port: u16) -> Result<Announcer, DiscoveryError> {
    announce_with_fingerprint(name, port, None)
}

/// 向广播地址周期发送带指纹的信标：有指纹时每轮双发 v2 + v1，`None` 时退化成 v1（等价于 [announce]）。
pub fn announce_with_fingerprint(
    name: impl Into<String>,
    port: u16,
    fingerprint: Option<[u8; FINGERPRINT_LEN]>,
) -> Result<Announcer, DiscoveryError> {
    announce_to_with_fingerprint(
        name,
        port,
        fingerprint,
        broadcast_targets(),
        DEFAULT_INTERVAL,
    )
}

/// 向指定目标周期发送信标（测试用：发给回环上的临时端口）。
pub fn announce_to(
    name: impl Into<String>,
    port: u16,
    targets: Vec<SocketAddr>,
    interval: Duration,
) -> Result<Announcer, DiscoveryError> {
    announce_to_with_fingerprint(name, port, None, targets, interval)
}

/// 同 [announce_to]，但可以带设备指纹（测试与双发兼容用）。
pub fn announce_to_with_fingerprint(
    name: impl Into<String>,
    port: u16,
    fingerprint: Option<[u8; FINGERPRINT_LEN]>,
    targets: Vec<SocketAddr>,
    interval: Duration,
) -> Result<Announcer, DiscoveryError> {
    let beacon = Beacon::with_fingerprint(name, port, fingerprint)?;
    let frames = beacon.frames();
    let socket = UdpSocket::bind("0.0.0.0:0").map_err(|e| DiscoveryError::Io(e.to_string()))?;
    socket
        .set_broadcast(true)
        .map_err(|e| DiscoveryError::Io(format!("开启广播失败: {e}")))?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::Builder::new()
        .name("discovery-beacon".into())
        .spawn(move || {
            // 分片睡眠而不是 sleep(interval)：停止时不用等满一个周期。
            let slice = Duration::from_millis(100);
            while !stop_thread.load(Ordering::Relaxed) {
                for target in &targets {
                    for frame in &frames {
                        if let Err(e) = socket.send_to(frame, target) {
                            // 广播发不出去不该影响会话：可能只是这台机器没连网。
                            // 两帧里有一帧失败也不算致命：老控制端只靠 v1。
                            tracing::debug!(error = %e, %target, "发送发现信标失败");
                        }
                    }
                }
                let mut waited = Duration::ZERO;
                while waited < interval && !stop_thread.load(Ordering::Relaxed) {
                    std::thread::sleep(slice);
                    waited += slice;
                }
            }
        })
        .map_err(|e| DiscoveryError::Io(format!("启动广播线程失败: {e}")))?;
    Ok(Announcer {
        stop,
        handle: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_packet_roundtrip() {
        let q = query_bytes();
        assert!(is_query(&q));
        // 信标不能被当成查询（魔数不同），否则被控端会把自己的广播当查询无限回环。
        let b = Beacon::new("pc", 9500).expect("信标").to_bytes();
        assert!(!is_query(&b));
        assert!(!is_query(b"ORQD"));
    }

    /// 只扫 /24：/16 会生成 65534 个目标，既慢又像端口扫描器。
    /// 应答器与同机扫描器必须能同时绑住同一端口，否则本机回环联调时「扫描」永远返回 0 台（Windows 10048）。
    #[test]
    fn two_sockets_can_share_one_port() {
        let a = bind_udp("0.0.0.0:47981").expect("第一次绑定");
        let b = bind_udp("0.0.0.0:47981").expect("第二次绑定（需要地址复用）");
        drop(a);
        drop(b);
    }
    #[test]
    fn sweep_is_capped_to_24() {
        let targets = sweep_for(
            Ipv4Addr::new(192, 168, 1, 10),
            Ipv4Addr::new(255, 255, 255, 0),
        );
        assert_eq!(targets.len(), 253, "/24 应该排除自己，共 253 个");
        assert!(!targets.contains(&Ipv4Addr::new(192, 168, 1, 10)));
        assert!(targets.contains(&Ipv4Addr::new(192, 168, 1, 1)));
        assert!(targets.contains(&Ipv4Addr::new(192, 168, 1, 254)));
        assert!(sweep_for(Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(255, 255, 0, 0)).is_empty());
    }

    /// 广播目标里必须保留受限广播，且不能出现重复项（重复 = 同一网卡发两遍）。
    #[test]
    fn broadcast_targets_include_limited_broadcast() {
        let targets = broadcast_targets();
        assert!(targets.contains(&SocketAddr::from(([255, 255, 255, 255], DISCOVERY_PORT))));
        let mut sorted = targets.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), targets.len(), "广播目标里有重复项");
    }

    #[test]
    fn beacon_roundtrip_and_limits() {
        let b = Beacon::new("workstation-01", 9500).expect("建信标失败");
        let bytes = b.to_bytes();
        assert_eq!(bytes.len(), HEADER_LEN + b.name.len());
        assert_eq!(Beacon::from_bytes(&bytes).expect("解析失败"), b);

        // 空名、超长名、控制字符都要拒。
        assert!(Beacon::new("", 1).is_err());
        assert!(Beacon::new("x".repeat(MAX_NAME + 1), 1).is_err());
        assert!(Beacon::new("bad\nname", 1).is_err());
        // 正好 64 字节是允许的。
        assert!(Beacon::new("y".repeat(MAX_NAME), 1).is_ok());
    }

    #[test]
    fn rejects_foreign_and_malformed_packets() {
        let mut bytes = Beacon::new("pc", 1).expect("建信标失败").to_bytes();
        // 别的程序的广播：魔数不对。
        let mut other = bytes.clone();
        other[0] = b'X';
        assert!(matches!(
            Beacon::from_bytes(&other),
            Err(DiscoveryError::BadMagic)
        ));
        // 旧/新版本：明确区分，便于以后兼容处理。
        let mut newer = bytes.clone();
        newer[4] = VERSION_V2 + 1;
        assert!(matches!(
            Beacon::from_bytes(&newer),
            Err(DiscoveryError::BadVersion(_))
        ));
        // 截断 / 长度与名字长度不符。
        assert!(Beacon::from_bytes(&bytes[..4]).is_err());
        bytes.pop();
        assert!(matches!(
            Beacon::from_bytes(&bytes),
            Err(DiscoveryError::BadPacket(_))
        ));
        // 名字不是 UTF-8。
        let mut bad_name = Beacon::new("ab", 1).expect("建信标失败").to_bytes();
        let last = bad_name.len() - 1;
        bad_name[last] = 0xFF;
        assert!(matches!(
            Beacon::from_bytes(&bad_name),
            Err(DiscoveryError::BadPacket(_))
        ));
    }

    #[test]
    fn v1_beacon_still_parses_without_fingerprint() {
        let b = Beacon::new("legacy-pc", 9500).expect("建信标失败");
        let bytes = b.to_bytes();
        // 没有指纹就必须发 v1：老控制端看到 version=2 会直接忽略整条广播。
        assert_eq!(bytes[4], VERSION);
        assert_eq!(bytes.len(), HEADER_LEN + b.name.len());
        let parsed = Beacon::from_bytes(&bytes).expect("v1 解析失败");
        assert_eq!(parsed, b);
        assert_eq!(parsed.fingerprint, None);
    }

    /// v2 布局：魔数 4 + 版本 1 + 端口 2 + 指纹长度 1 + 指纹 8 + 名字长度 1 + 名字。
    #[test]
    fn v2_roundtrip_and_layout() {
        let fp = [0x6c, 0x1c, 0xc5, 0xc2, 0x11, 0x22, 0x33, 0x44];
        let b = Beacon::with_fingerprint("fingerprinted", 9500, Some(fp)).expect("建信标失败");
        let bytes = b.to_bytes();
        assert_eq!(bytes[4], VERSION_V2);
        assert_eq!(&bytes[5..7], 9500u16.to_be_bytes().as_slice());
        assert_eq!(bytes[7] as usize, FINGERPRINT_LEN);
        assert_eq!(
            &bytes[V2_FP_OFFSET..V2_FP_OFFSET + FINGERPRINT_LEN],
            fp.as_slice()
        );
        let name_len_off = HEADER_LEN_V2 + FINGERPRINT_LEN - 1;
        assert_eq!(bytes[name_len_off] as usize, b.name.len());
        assert_eq!(bytes.len(), HEADER_LEN_V2 + FINGERPRINT_LEN + b.name.len());

        let parsed = Beacon::from_bytes(&bytes).expect("v2 解析失败");
        assert_eq!(parsed, b);
        assert_eq!(parsed.fingerprint, Some(fp));

        // 显式 v2 但 fp_len=0：解析成「无指纹」，语义上等同于 v1 帧。
        let mut explicit_none = Vec::new();
        explicit_none.extend_from_slice(&bytes[..7]);
        explicit_none.push(0);
        explicit_none.push(b.name.len() as u8);
        explicit_none.extend_from_slice(b.name.as_bytes());
        let parsed = Beacon::from_bytes(&explicit_none).expect("v2 无指纹解析失败");
        assert_eq!(
            parsed,
            Beacon::new(b.name.clone(), b.port).expect("建信标失败")
        );
    }

    #[test]
    fn v2_rejects_truncated_and_tampered_packets() {
        let fp = [7u8; FINGERPRINT_LEN];
        let b = Beacon::with_fingerprint("hpc", 9500, Some(fp)).expect("建信标失败");
        let v2 = b.to_bytes();

        // 任何一个截断点都必须报错，不能靠「剩下的字节猜」蒙过去。
        for cut in [0usize, 4, 7, HEADER_LEN, HEADER_LEN_V2, v2.len() - 1] {
            assert!(
                Beacon::from_bytes(&v2[..cut]).is_err(),
                "截断到 {cut} 字节应被拒"
            );
        }
        // 尾部多一个字节：长度必须精确匹配。
        let mut longer = v2.clone();
        longer.push(0);
        assert!(matches!(
            Beacon::from_bytes(&longer),
            Err(DiscoveryError::BadPacket(_))
        ));
        // 非法指纹长度：fp_len 是外部输入，只接受 0 或 FINGERPRINT_LEN。
        for bad in [
            1u8,
            FINGERPRINT_LEN as u8 - 1,
            FINGERPRINT_LEN as u8 + 1,
            u8::MAX,
        ] {
            let mut tampered = v2.clone();
            tampered[7] = bad;
            assert!(
                matches!(
                    Beacon::from_bytes(&tampered),
                    Err(DiscoveryError::BadPacket(_))
                ),
                "fp_len={bad} 应被拒"
            );
        }
        // 名字长度被改大 / 改小：两者都不能接受。
        let name_len_off = HEADER_LEN_V2 + FINGERPRINT_LEN - 1;
        for bad in [b.name.len() as u8 + 1, b.name.len() as u8 - 1] {
            let mut tampered = v2.clone();
            tampered[name_len_off] = bad;
            assert!(matches!(
                Beacon::from_bytes(&tampered),
                Err(DiscoveryError::BadPacket(_))
            ));
        }
    }

    #[test]
    fn v2_without_fingerprint_equals_v1() {
        let v1 = Beacon::new("same-pc", 9500).expect("建信标失败");
        let no_fp = Beacon::with_fingerprint("same-pc", 9500, None).expect("建信标失败");
        assert_eq!(v1, no_fp);
        assert_eq!(v1.to_bytes(), no_fp.to_bytes(), "fp=None 必须仍是 v1 帧");
        assert!(no_fp.to_bytes_v2().is_none());
        assert_eq!(no_fp.frames(), vec![v1.to_bytes()]);

        let with_fp = Beacon::with_fingerprint("same-pc", 9500, Some([9; FINGERPRINT_LEN]))
            .expect("建信标失败");
        let frames = with_fp.frames();
        assert_eq!(frames.len(), 2, "带指纹必须双发 v2 + v1");
        assert_eq!(frames[0][4], VERSION_V2);
        assert_eq!(frames[1], with_fp.to_bytes_v1());
        assert_eq!(frames[1][4], VERSION);
    }

    /// 同一个 socket 上双发 v2 + v1，扫描端按 (IP, 端口) 合并成一条且保留指纹。
    #[test]
    fn dual_send_dedupes_to_one_announcement_with_fingerprint() {
        let listener = UdpSocket::bind("127.0.0.1:0").expect("绑定监听方失败");
        let port = listener.local_addr().expect("取地址失败").port();
        drop(listener);

        let fp = [0xaa, 0xbb, 0xcc, 0xdd, 1, 2, 3, 4];
        let target = SocketAddr::from(([127, 0, 0, 1], port));
        let _announcer = announce_to_with_fingerprint(
            "dual-agent",
            9500,
            Some(fp),
            vec![target],
            Duration::from_millis(30),
        )
        .expect("启动广播失败");

        let found =
            listen_at(&format!("127.0.0.1:{port}"), Duration::from_millis(600)).expect("扫描失败");
        assert_eq!(found.len(), 1, "v2 + v1 双发必须合并成一条: {found:?}");
        assert_eq!(
            found[0].beacon.fingerprint,
            Some(fp),
            "合并时要保留带指纹的那条"
        );
        assert_eq!(found[0].beacon.name, "dual-agent");
        assert_eq!(found[0].beacon.port, 9500);
    }

    #[test]
    fn scan_finds_and_dedupes_announcements() {
        // 绑一个临时端口当监听方，把广播直接发到回环的这个端口。
        let listener = UdpSocket::bind("127.0.0.1:0").expect("绑定监听方失败");
        let port = listener.local_addr().expect("取地址失败").port();
        drop(listener);

        let target = SocketAddr::from(([127, 0, 0, 1], port));
        let _announcer = announce_to(
            "loopback-agent",
            9500,
            vec![target],
            Duration::from_millis(30),
        )
        .expect("启动广播失败");

        let found =
            listen_at(&format!("127.0.0.1:{port}"), Duration::from_millis(600)).expect("扫描失败");
        assert_eq!(found.len(), 1, "同一台设备只该出现一次: {found:?}");
        assert_eq!(found[0].beacon.name, "loopback-agent");
        assert_eq!(found[0].beacon.port, 9500);
        assert_eq!(found[0].connect_addr(), "127.0.0.1:9500");
    }
    #[test]
    fn local_ipv6_listing_filters_loopback_and_link_local() {
        let addrs = local_ipv6_addrs();
        let mut seen: Vec<Ipv6Addr> = Vec::new();
        for item in &addrs {
            assert!(
                !item.addr.is_loopback(),
                "回环不应出现在候选: {}",
                item.addr
            );
            assert!(
                !is_link_local(item.addr),
                "link-local 不应出现在候选: {}",
                item.addr
            );
            assert!(!item.addr.is_unspecified());
            assert!(!item.addr.is_multicast());
            assert!(!seen.contains(&item.addr), "候选重复: {}", item.addr);
            seen.push(item.addr);
        }
        // public_* 只是再排掉 ULA，过滤后应是 local_* 的子集。
        let public: Vec<Ipv6Addr> = public_ipv6_addrs().into_iter().map(|a| a.addr).collect();
        assert!(public.iter().all(|a| seen.contains(a)));
        assert!(public.iter().all(|a| !is_ula(*a)));
    }

    #[test]
    fn ipv6_classification_matches_ranges() {
        assert!(is_link_local("fe80::1".parse().unwrap()));
        assert!(is_link_local("febf::1".parse().unwrap()));
        assert!(!is_link_local("fec0::1".parse().unwrap()));
        assert!(is_ula("fc00::1".parse().unwrap()));
        assert!(is_ula("fd12:3456::1".parse().unwrap()));
        assert!(!is_ula("2001:db8::1".parse().unwrap()));
    }
}
