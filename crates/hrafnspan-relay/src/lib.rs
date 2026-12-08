//! 中继：让两端都不需要公网可达也能连上——两端都主动连出到中继，由中继配对并搬字节。
//! 中继不解密也不理解内容（端到端 TLS 跑在其上）；直连永远优先，中继只作回退。
//!
//! 协议：每条连接先发定长 hello，中继据此把同房间的被控端与控制端配成一对，之后变成纯字节管道：
//! ```text
//! magic(4B = "ORLY") | ver(1B) | role(1B: 0=被控端 1=控制端) | room_len(1B) | room(room_len)
//! ```

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore};

mod bandwidth;
use bandwidth::ForwardBudget;

type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Copy, Debug)]
pub struct RelayLimits {
    pub max_connections: usize,
    pub max_connections_per_ip: usize,
    /// Aggregate encrypted payload, both directions; zero means unlimited.
    pub max_kbps: u32,
    /// Aggregate per paired tunnel, both directions; zero means unlimited.
    pub max_kbps_per_session: u32,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            max_connections: 2048,
            max_connections_per_ip: 128,
            max_kbps: 0,
            max_kbps_per_session: 0,
        }
    }
}

struct Quota {
    total: Arc<Semaphore>,
    by_ip: std::sync::Mutex<HashMap<std::net::IpAddr, usize>>,
    per_ip: usize,
}

struct Admission {
    _total: OwnedSemaphorePermit,
    quota: Arc<Quota>,
    ip: std::net::IpAddr,
}

impl Quota {
    fn admit(self: &Arc<Self>, ip: std::net::IpAddr) -> Option<Admission> {
        let permit = Arc::clone(&self.total).try_acquire_owned().ok()?;
        let mut counts = self.by_ip.lock().unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(ip).or_default();
        if *count >= self.per_ip {
            return None;
        }
        *count += 1;
        Some(Admission {
            _total: permit,
            quota: Arc::clone(self),
            ip,
        })
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let mut counts = self.quota.by_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = counts.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

type MatchedPeer = (TcpStream, Vec<u8>, Admission);

/// 二期打洞会话（多 socket + 控制帧 + 撒包），有独立状态机与阻塞核心。
pub mod sym_punch;

pub use sym_punch::{punch_direct, punch_via_relay_sym, SymPunchOptions};

/// 握手魔数。用来尽早拒绝"连错端口"的连接（例如把浏览器敲到这个端口）。
pub const RELAY_MAGIC: [u8; 4] = *b"ORLY";
/// 当前的 hello 版本。字段变化时递增，中继据此拒绝不认识的版本。
pub const RELAY_VERSION: u8 = 1;
/// 带中继 token 证明的 hello 版本（v2）。旧中继只认 v1，所以只有配置了
/// token 的客户端才发 v2；中继配置 token 后也只接受 v2。
pub const RELAY_AUTH_VERSION: u8 = 2;
/// token 证明里时间戳允许的偏差。
pub const RELAY_AUTH_WINDOW: Duration = Duration::from_secs(300);
/// token 证明里的 nonce 长度。
pub const RELAY_AUTH_NONCE_LEN: usize = 16;
/// HMAC-SHA256 证明长度。
pub const RELAY_AUTH_TAG_LEN: usize = 32;
/// 房间名长度上限。房间名只是配对用的标识，不是秘密（安全性来自端到端 TLS）。
pub const MAX_ROOM_LEN: usize = 64;
/// 单侧先到时等待对端的上限。超时后清掉占位，避免半开连接把房间永久占住。
/// 账号模式的目标端会先接入中继待命、控制端可能几分钟后才切过来，所以覆盖会话短期 token 的有效期。
pub const PAIR_TIMEOUT: Duration = Duration::from_secs(600);
/// 同时挂起的房间数上限，防止被随机的房间名打满内存。
pub const MAX_ROOMS: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error("中继 IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("对端不是中继服务（魔数不匹配）")]
    BadMagic,
    #[error("中继版本不支持: {0}")]
    BadVersion(u8),
    #[error("房间名非法: {0}")]
    BadRoom(String),
    #[error("中继要求 token，但客户端没有提供")]
    AuthRequired,
    #[error("中继 token 证明无效")]
    AuthFailed,
    #[error("中继 token 证明已过期或时间戳偏差过大")]
    AuthStale,
    #[error("中继 token 证明被重放")]
    AuthReplay,
    #[error("中继 token 为空或过短")]
    BadToken,
    #[error("房间已满或中继已关闭")]
    RoomUnavailable,
    #[error("等待配对超时")]
    PairTimeout,
    #[error("打洞失败: {0}")]
    Punch(String),
}

/// 连接角色：中继靠它决定「先到的等谁」；需要 Hash，打洞配对表以（房间名, 角色）为键。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// 被控端（提供画面的一方）。
    Host = 0,
    /// 控制端（看画面的一方）。
    Client = 1,
    /// 打洞握手：两端各连一条，跑的是候选地址文本；与会话握手共用房间但绝不能被配到一起。
    Punch = 2,
}

impl Role {
    fn from_u8(v: u8) -> Result<Self, RelayError> {
        match v {
            0 => Ok(Self::Host),
            1 => Ok(Self::Client),
            2 => Ok(Self::Punch),
            other => Err(RelayError::BadRoom(format!("角色号非法: {other}"))),
        }
    }

    /// 是不是打洞握手连接：它有自己的一条配对通道，绝不与 Host/Client 混排。
    fn is_punch(self) -> bool {
        matches!(self, Self::Punch)
    }
}

/// 校验房间名：只允许可打印 ASCII 与少量分隔符，长度 1..=64——房间名会进中继日志，不允许控制字符。
pub fn validate_room(room: &str) -> Result<(), RelayError> {
    if room.is_empty() || room.len() > MAX_ROOM_LEN {
        return Err(RelayError::BadRoom(format!(
            "长度必须在 1..={MAX_ROOM_LEN} 之间，收到 {} 字节",
            room.len()
        )));
    }
    if !room
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(RelayError::BadRoom("只允许字母、数字与 - _ .".to_string()));
    }
    Ok(())
}

/// 从设备公钥派生中继房间名：`hex(HMAC-SHA256(device_pubkey, "ORP1-RELAY-ROOM"))[..32]`。
/// 公钥不是秘密，所以这不是鉴权，只把「知道 device_id 就能占房」降级为「知道设备公钥才能占房」；
/// 真正的防占位仍靠中继侧 token。输出恰好 32 个十六进制字符。
pub fn device_room(pubkey: &[u8; 32]) -> String {
    let mut mac = HmacSha256::new_from_slice(pubkey).expect("HMAC 接受任意长度密钥");
    mac.update(b"ORP1-RELAY-ROOM");
    let digest = mac.finalize().into_bytes();
    let mut room = String::with_capacity(32);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in &digest[..16] {
        room.push(HEX[(byte >> 4) as usize] as char);
        room.push(HEX[(byte & 0x0f) as usize] as char);
    }
    room
}

/// 把 hello 渲染成字节：阻塞线程里的重连路径也要发同一条 hello，两处共用一份格式避免漂移。
pub(crate) fn hello_bytes(role: Role, room: &str) -> Result<Vec<u8>, RelayError> {
    validate_room(room)?;
    let mut buf = Vec::with_capacity(8 + room.len());
    buf.extend_from_slice(&RELAY_MAGIC);
    buf.push(RELAY_VERSION);
    buf.push(role as u8);
    buf.push(room.len() as u8);
    buf.extend_from_slice(room.as_bytes());
    Ok(buf)
}

/// 一次 token 证明的 nonce。不用密码学随机数：nonce 只用于让中继识别重放，
/// 证明本身由 HMAC(token) 保证。时间戳 + 进程号 + 计数器足以在 5 分钟窗口内唯一。
fn auth_nonce() -> [u8; RELAY_AUTH_NONCE_LEN] {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut nonce = [0u8; RELAY_AUTH_NONCE_LEN];
    nonce[0..8].copy_from_slice(&now.to_be_bytes());
    nonce[8..12].copy_from_slice(&std::process::id().to_be_bytes());
    nonce[12..16].copy_from_slice(&(count as u32).to_be_bytes());
    nonce
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// token 证明：HMAC-SHA256(token, context | role | room_len | room | ts | nonce)；token 本身不上线，
/// 时间戳 + nonce 让同一份证明只在短窗口内有效。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// 会话 token 的时间桶。服务端签发时同宽；中继接受当前桶与上一桶。
const RELAY_SESSION_TOKEN_WINDOW_SECS: i64 = 300;
const RELAY_SESSION_TOKEN_CONTEXT: &[u8] = b"ORP1-RELAY-SESSION-V1";

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

/// 由部署级 secret + 房间 + 时间桶派生会话 token（与服务端 relay-token.ts 的 HMAC 输入逐字节一致）。
/// 输出 64 个十六进制字符，客户端把它当 v2 证明的 HMAC key，token 本身不上线。
pub fn derive_session_token(master: &str, room: &str, unix_secs: i64) -> String {
    relay_session_token(
        master.as_bytes(),
        room,
        unix_secs / RELAY_SESSION_TOKEN_WINDOW_SECS,
    )
}

fn relay_session_token(master: &[u8], room: &str, bucket: i64) -> String {
    let mut mac = HmacSha256::new_from_slice(master).expect("HMAC 接受任意长度密钥");
    mac.update(RELAY_SESSION_TOKEN_CONTEXT);
    mac.update(b"|");
    mac.update(room.as_bytes());
    mac.update(b"|");
    mac.update(bucket.to_string().as_bytes());
    hex_lower(&mac.finalize().into_bytes())
}

fn relay_auth_tag(
    token: &[u8],
    role: Role,
    room: &str,
    ts: i64,
    nonce: &[u8; RELAY_AUTH_NONCE_LEN],
) -> [u8; RELAY_AUTH_TAG_LEN] {
    let mut mac = HmacSha256::new_from_slice(token).expect("HMAC 接受任意长度密钥");
    mac.update(b"ORP1-RELAY-AUTH-V2");
    mac.update(&[role as u8]);
    mac.update(&[room.len() as u8]);
    mac.update(room.as_bytes());
    mac.update(&ts.to_be_bytes());
    mac.update(nonce);
    mac.finalize().into_bytes().into()
}

/// 把带 token 证明的 hello 渲染成字节（v2）。
pub(crate) fn hello_bytes_with_token(
    role: Role,
    room: &str,
    token: &[u8],
) -> Result<Vec<u8>, RelayError> {
    validate_room(room)?;
    if token.is_empty() {
        return Err(RelayError::BadToken);
    }
    let ts = now_unix_secs();
    let nonce = auth_nonce();
    let tag = relay_auth_tag(token, role, room, ts, &nonce);
    let mut buf =
        Vec::with_capacity(8 + room.len() + 8 + RELAY_AUTH_NONCE_LEN + RELAY_AUTH_TAG_LEN);
    buf.extend_from_slice(&RELAY_MAGIC);
    buf.push(RELAY_AUTH_VERSION);
    buf.push(role as u8);
    buf.push(room.len() as u8);
    buf.extend_from_slice(room.as_bytes());
    buf.extend_from_slice(&ts.to_be_bytes());
    buf.extend_from_slice(&nonce);
    buf.extend_from_slice(&tag);
    Ok(buf)
}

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

/// 客户端 hello 里携带的 token 证明（v2）。
struct HelloAuth {
    ts: i64,
    nonce: [u8; RELAY_AUTH_NONCE_LEN],
    tag: [u8; RELAY_AUTH_TAG_LEN],
}

/// 读 hello（中继侧）。返回角色、房间名、hello 后已预读的字节，以及可选的 token 证明。
async fn read_hello(
    stream: &mut TcpStream,
) -> Result<(Role, String, Vec<u8>, Option<HelloAuth>), RelayError> {
    let mut head = [0u8; 7];
    stream.read_exact(&mut head).await?;
    if head[0..4] != RELAY_MAGIC {
        return Err(RelayError::BadMagic);
    }
    let version = head[4];
    if version != RELAY_VERSION && version != RELAY_AUTH_VERSION {
        return Err(RelayError::BadVersion(version));
    }
    let role = Role::from_u8(head[5])?;
    let len = head[6] as usize;
    if len > MAX_ROOM_LEN {
        return Err(RelayError::BadRoom(format!("房间名过长: {len}")));
    }
    let mut room = vec![0u8; len];
    stream.read_exact(&mut room).await?;
    let room =
        String::from_utf8(room).map_err(|_| RelayError::BadRoom("房间名不是 UTF-8".into()))?;
    validate_room(&room)?;
    let proof = if version == RELAY_AUTH_VERSION {
        let mut fixed = [0u8; 8 + RELAY_AUTH_NONCE_LEN + RELAY_AUTH_TAG_LEN];
        stream.read_exact(&mut fixed).await?;
        let ts = i64::from_be_bytes(fixed[0..8].try_into().expect("8 字节时间戳"));
        let mut nonce = [0u8; RELAY_AUTH_NONCE_LEN];
        nonce.copy_from_slice(&fixed[8..8 + RELAY_AUTH_NONCE_LEN]);
        let mut tag = [0u8; RELAY_AUTH_TAG_LEN];
        tag.copy_from_slice(&fixed[8 + RELAY_AUTH_NONCE_LEN..]);
        Some(HelloAuth { ts, nonce, tag })
    } else {
        None
    };
    // 同一次读里可能已带回紧跟 hello 的字节：中继配对前谁也不读，不收下来配对后 splice 会把首包连同半关闭一起丢掉。
    let mut rest = Vec::new();
    match stream.try_read_buf(&mut rest) {
        // 此刻还没有额外字节：正常，业务首包会在配对之后到达。
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        result => {
            result?;
        }
    }
    Ok((role, room, rest, proof))
}

/// 等待配对的一侧：id 只用于超时清理，只删自己那一份，否则会把重连后的新连接静默踢掉。
struct Pending {
    id: u64,
    role: Role,
    tx: oneshot::Sender<MatchedPeer>,
}

/// 给每次等待分配一个递增编号。
static NEXT_PENDING: AtomicU64 = AtomicU64::new(1);

type Rooms = Arc<Mutex<HashMap<String, Pending>>>;

/// 中继服务。
pub struct Relay {
    rooms: Rooms,
    punch_rooms: PunchRooms,
    quota: Arc<Quota>,
    bandwidth: ForwardBudget,
    /// 配置后只接受携带有效 token 证明的 v2 hello；None 时保持旧行为。
    auth_token: Option<Arc<[u8]>>,
    /// 已用过的 token nonce，用于在时间窗口内拒绝重放。
    auth_seen: Arc<std::sync::Mutex<HashMap<[u8; RELAY_AUTH_NONCE_LEN], std::time::Instant>>>,
}

impl Default for Relay {
    fn default() -> Self {
        Self::new()
    }
}

impl Relay {
    pub fn new() -> Self {
        Self::with_limits(RelayLimits::default())
    }

    pub fn with_limits(limits: RelayLimits) -> Self {
        Self {
            rooms: Arc::new(Mutex::new(HashMap::new())),
            punch_rooms: Arc::new(Mutex::new(HashMap::new())),
            quota: Arc::new(Quota {
                total: Arc::new(Semaphore::new(limits.max_connections.clamp(1, 1_000_000))),
                by_ip: std::sync::Mutex::new(HashMap::new()),
                per_ip: limits.max_connections_per_ip.max(1),
            }),
            bandwidth: ForwardBudget::new(limits.max_kbps, limits.max_kbps_per_session),
            auth_token: None,
            auth_seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// 要求所有客户端在 hello 里携带 token 证明（v2）；None 时接受 v1 无鉴权 hello。
    pub fn with_token(mut self, token: impl Into<Vec<u8>>) -> Self {
        let token = token.into();
        if token.is_empty() {
            self.auth_token = None;
        } else {
            self.auth_token = Some(Arc::from(token));
        }
        self
    }

    /// 是否要求 token。日志与调用方用它决定提示文案，不暴露 token 本身。
    pub fn requires_auth(&self) -> bool {
        self.auth_token.is_some()
    }

    /// 绑定并开始服务。返回后由调用方 await（永不返回）。
    pub async fn serve(self, listen: &str) -> Result<(), RelayError> {
        let listener = TcpListener::bind(listen).await?;
        let local = listener.local_addr()?;
        tracing::info!(event = "relay_listen", addr = %local, "中继已开始监听");
        self.serve_on(listener).await
    }

    /// 在已有 listener 上服务。测试里先 bind(0) 拿到随机端口再调它。
    pub async fn serve_on(self, listener: TcpListener) -> Result<(), RelayError> {
        loop {
            let (stream, peer) = listener.accept().await?;
            let Some(admission) = self.quota.admit(peer.ip()) else {
                // Reject before spawning or reading hello. Slow handshakes and
                // already-paired tunnels both consume the same bounded quota.
                drop(stream);
                continue;
            };
            let rooms = Arc::clone(&self.rooms);
            let punch_rooms = Arc::clone(&self.punch_rooms);
            let bandwidth = self.bandwidth.clone();
            let auth_token = self.auth_token.clone();
            let auth_seen = Arc::clone(&self.auth_seen);
            tokio::spawn(async move {
                if let Err(e) = handle_conn(
                    stream,
                    peer,
                    rooms,
                    punch_rooms,
                    admission,
                    bandwidth,
                    auth_token,
                    auth_seen,
                )
                .await
                {
                    tracing::debug!(peer = %hrafnspan_punch::redact_addr(peer), error = %e, "中继连接结束");
                }
            });
        }
    }
}

/// 打洞握手的一个等待位：同 (房间, 角色) 下可能排着多条（半开 TCP 里中继看不到 FIN），配对取最新那条。
struct PunchPending {
    /// 与 Pending::id 同一套编号，只用于「只清理自己这一条」。
    id: u64,
    tx: oneshot::Sender<MatchedPeer>,
}

/// 打洞握手专用的房间表：键是「房间名 + 角色」，不并进 rooms（否则同房间的连接会被判成同角色重复）。
type PunchRooms = Arc<Mutex<HashMap<(String, Role), Vec<PunchPending>>>>;

/// 打洞握手的配对等待上限（5 s）：打洞单次预算就是几秒，5 s 内没配上就重来一次，比干等更快。
const PUNCH_PAIR_TIMEOUT: Duration = Duration::from_secs(5);

/// 等待配对期间最多先收多少字节：为了边等边读、对端一关立刻发现；64 KiB 纯属防御。
const MAX_PUNCH_HEAD: usize = 64 * 1024;

/// 只清理自己这一条等待位；房间里若还有别的新连接，一条都不能动。
async fn remove_punch_pending(punch_rooms: &PunchRooms, key: &(String, Role), id: u64) {
    let mut rooms = punch_rooms.lock().await;
    if let Some(list) = rooms.get_mut(key) {
        list.retain(|pending| pending.id != id);
        if list.is_empty() {
            rooms.remove(key);
        }
    }
}

/// 处理一条打洞握手连接：与同房间的另一条配对，然后双向搬字节。
/// 两端各在自己的连接上写候选、读对端候选，全双工 TCP 允许这样；配对前收到的字节由 splice 一并交给对端。
async fn handle_punch_conn(
    mut stream: TcpStream,
    role: Role,
    room: String,
    head: Vec<u8>,
    punch_rooms: PunchRooms,
    mut admission: Admission,
    bandwidth: ForwardBudget,
) -> Result<(), RelayError> {
    let key = (room.clone(), role);
    let id = NEXT_PENDING.fetch_add(1, Ordering::Relaxed);
    let mut head = head;

    // 取最新 / 自己排队必须在**同一次** map 加锁里完成，中间不能有 await：
    // 分成「看一眼没人」再「排队」两步时，两端同时进来会双双排队、双双超时。
    // 取最新而不是先到先配：两端同时重连时，先到先配会把新连接配给旧连接。
    let mut queued_rx: Option<oneshot::Receiver<MatchedPeer>> = None;
    let mut requeue_tx: Option<oneshot::Sender<MatchedPeer>> = None;
    let (newest, evicted) = {
        let mut rooms = punch_rooms.lock().await;
        if !rooms.contains_key(&key) && rooms.len() >= MAX_ROOMS {
            return Err(RelayError::RoomUnavailable);
        }
        let mut had_waiter = false;
        let (newest, evicted) = {
            let list = rooms.entry(key.clone()).or_default();
            // 等方任务已经退出了（超时清理过、或任务被丢弃）的条目先扔掉。
            list.retain(|pending| !pending.tx.is_closed());
            let newest = list.pop();
            let evicted = list.len();
            list.clear();
            match &newest {
                Some(_) => had_waiter = true,
                None => {
                    // 没人在等：把这条连接的等待位就地排进去，与上面的判断同一次加锁。
                    let (tx, rx) = oneshot::channel();
                    queued_rx = Some(rx);
                    list.push(PunchPending { id, tx });
                }
            }
            (newest, evicted)
        };
        // 配对成功 / 驱逐完，桶就空了：顺手收掉。房间名一条会话一个，长跑的中继
        // 不该攒下成千上万个空 Vec。
        if had_waiter {
            rooms.remove(&key);
        }
        (newest, evicted)
    };
    if evicted > 0 {
        tracing::info!(
            event = "punch_evict_stale",
            %room,
            ?role,
            evicted,
            "打洞房间里还排着更旧的等待连接，已作废（优先与最新的一条配对）"
        );
    }
    if let Some(PunchPending { tx, .. }) = newest {
        match tx.send((stream, std::mem::take(&mut head), admission)) {
            Ok(()) => return Ok(()),
            // 对方任务刚好退出：把连接还回来，自己重新排队，别把这次握手直接丢掉。
            Err((back, back_head, back_admission)) => {
                stream = back;
                head = back_head;
                admission = back_admission;
                let (tx, rx) = oneshot::channel();
                queued_rx = Some(rx);
                requeue_tx = Some(tx);
            }
        }
    }
    if let Some(tx) = requeue_tx {
        punch_rooms
            .lock()
            .await
            .entry(key.clone())
            .or_default()
            .push(PunchPending { id, tx });
    }
    let _admission = admission;
    let mut rx = queued_rx.expect("要么已排队，要么退回重排");
    tracing::info!(
        event = "punch_wait",
        %room,
        ?role,
        id,
        timeout_ms = PUNCH_PAIR_TIMEOUT.as_millis() as u64,
        "打洞握手已排队，等待对端配对"
    );
    // 等待期间的结局。分成枚举而不是直接在 select 分支里 splice：分支里的 future
    // 借了 stream，分支体再借一次会和它打架。
    enum Waited {
        Paired(TcpStream, Vec<u8>, Admission),
        Timeout,
        PeerGone,
    }
    let deadline = tokio::time::Instant::now() + PUNCH_PAIR_TIMEOUT;
    let mut buf = [0u8; 4096];
    // 收够 MAX_PUNCH_HEAD 之后不再读，但仍要继续等配对。
    let mut reading = true;
    let waited = loop {
        tokio::select! {
            result = &mut rx => {
                break match result {
                    Ok((other, other_head, other_admission)) => Waited::Paired(other, other_head, other_admission),
                    // 等待位被清理/被驱逐：没有对端了。
                    Err(_) => Waited::Timeout,
                };
            }
            // 边等边读：对端关连接就立刻退出等待位，别拿半开 socket 去配对。
            read = stream.read(&mut buf), if reading => {
                match read {
                    Ok(0) => break Waited::PeerGone,
                    Ok(n) => {
                        if head.len() + n > MAX_PUNCH_HEAD {
                            // 缓冲满了：只保留已收到的部分，继续等配对，不再读。
                            reading = false;
                        } else {
                            head.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(e) => {
                        tracing::debug!(
                            event = "punch_peer_gone",
                            %room,
                            ?role,
                            error = %e,
                            "等待配对期间读失败，连接已不可用"
                        );
                        break Waited::PeerGone;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => break Waited::Timeout,
        }
    };

    match waited {
        Waited::Paired(mut other, mut other_head, _other_admission) => {
            tracing::info!(
                event = "punch_pair",
                %room,
                ?role,
                id,
                head = head.len(),
                peer_head = other_head.len(),
                "打洞握手配对成功，开始双向搬字节"
            );
            splice_both_ways(
                &mut stream,
                &mut head,
                &mut other,
                &mut other_head,
                &bandwidth,
            )
            .await;
            Ok(())
        }
        Waited::PeerGone => {
            remove_punch_pending(&punch_rooms, &key, id).await;
            Err(RelayError::PairTimeout)
        }
        Waited::Timeout => {
            remove_punch_pending(&punch_rooms, &key, id).await;
            Err(RelayError::PairTimeout)
        }
    }
}

/// 两条连接对着搬字节，配对前已读进缓冲的字节先写过去：否则半关闭的 EOF 会让对端以为对方什么都没说，候选丢失。
#[allow(clippy::too_many_arguments)]
async fn splice_both_ways(
    a: &mut TcpStream,
    a_head: &mut [u8],
    b: &mut TcpStream,
    b_head: &mut [u8],
    bandwidth: &ForwardBudget,
) {
    let _ = bandwidth.splice(a, a_head, b, b_head).await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_conn(
    stream: TcpStream,
    peer: std::net::SocketAddr,
    rooms: Rooms,
    punch_rooms: PunchRooms,
    admission: Admission,
    bandwidth: ForwardBudget,
    auth_token: Option<Arc<[u8]>>,
    auth_seen: Arc<std::sync::Mutex<HashMap<[u8; RELAY_AUTH_NONCE_LEN], std::time::Instant>>>,
) -> Result<(), RelayError> {
    let _ = stream.set_nodelay(true);
    let mut stream = stream;
    // hello 必须很快到达；同一次读里可能已带回紧跟 hello 的字节，不收下来配对后 splice 会把候选连同半关闭一起丢掉。
    let hello = tokio::time::timeout(Duration::from_secs(5), read_hello(&mut stream)).await;
    let (role, room, head, proof) = match hello {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(RelayError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "等待 hello 超时",
            )))
        }
    };
    if let Some(token) = auth_token.as_deref() {
        let Some(proof) = proof else {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %hrafnspan_punch::redact_addr(peer),
                reason = "missing",
                "中继拒绝了没有 token 证明的连接"
            );
            return Err(RelayError::AuthRequired);
        };
        let now = now_unix_secs();
        if now.abs_diff(proof.ts) > RELAY_AUTH_WINDOW.as_secs() {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %hrafnspan_punch::redact_addr(peer),
                reason = "stale",
                "中继拒绝了时间戳超出窗口的连接"
            );
            return Err(RelayError::AuthStale);
        }
        // 兼容两种 token：部署级静态 token，与服务端按「房间 + 时间桶」派生的会话 token
        // （同时试当前桶与上一桶，容忍时钟差与跨桶）。
        let mut accepted = {
            let expected = relay_auth_tag(token, role, &room, proof.ts, &proof.nonce);
            constant_time_eq(&expected, &proof.tag)
        };
        let bucket = proof.ts / RELAY_SESSION_TOKEN_WINDOW_SECS;
        for candidate_bucket in [bucket, bucket - 1] {
            let session_token = relay_session_token(token, &room, candidate_bucket);
            let expected = relay_auth_tag(
                session_token.as_bytes(),
                role,
                &room,
                proof.ts,
                &proof.nonce,
            );
            accepted |= constant_time_eq(&expected, &proof.tag);
        }
        // 常量时间比较：不能按字节提前返回，否则标签可被逐字节试探。
        if !accepted {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %hrafnspan_punch::redact_addr(peer),
                reason = "bad_token",
                "中继拒绝了 token 证明错误的连接"
            );
            return Err(RelayError::AuthFailed);
        }
        let mut seen = auth_seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, at| at.elapsed() < RELAY_AUTH_WINDOW * 2);
        if seen.contains_key(&proof.nonce) {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %hrafnspan_punch::redact_addr(peer),
                reason = "replay",
                "中继拒绝了重放的 token nonce"
            );
            return Err(RelayError::AuthReplay);
        }
        seen.insert(proof.nonce, std::time::Instant::now());
        tracing::debug!(
            event = "relay_auth_ok",
            %room,
            ?role,
            peer = %hrafnspan_punch::redact_addr(peer),
            "中继 token 证明通过"
        );
    }

    if role.is_punch() {
        // 打洞握手独立成对：同一房间可以同时有一对 Punch 和一对 Host/Client，
        // 两者互不相干（见 PUNCH_ROOMS）。
        return handle_punch_conn(stream, role, room, head, punch_rooms, admission, bandwidth)
            .await;
    }

    // 先看房间里是否已经有另一个角色在等。
    let mut guard = rooms.lock().await;
    if let Some(pending) = guard.remove(&room) {
        if pending.role == role {
            // 同角色重连：后到的一方接管等待位，先来的那条连接 drop 掉 tx 自行收尾。
            // 先来的连接常常是对端已死的半开 TCP，若拒绝后到者会占满 PAIR_TIMEOUT，用户表现为「一直连不上」。
            tracing::info!(
                event = "relay_takeover",
                %room,
                ?role,
                peer = %hrafnspan_punch::redact_addr(peer),
                "同角色重连，接管等待位"
            );
            drop(pending.tx);
        } else {
            if guard.len() >= MAX_ROOMS {
                return Err(RelayError::RoomUnavailable);
            }
            drop(guard);
            tracing::info!(
                event = "relay_pair",
                %room,
                role = ?role,
                peer = %hrafnspan_punch::redact_addr(peer),
                "配对成功，开始转发（由先到的一方搬字节）"
            );
            // 连配对前已经读到的字节一起交过去：那是 hello 之后紧跟着的业务首包，
            // 只交半条连接会让先到的一方看到"对端什么都没写就关了"。
            let mut head = head;
            pending
                .tx
                .send((stream, std::mem::take(&mut head), admission))
                .map_err(|_| RelayError::RoomUnavailable)?;
            // 这一半的连接交给"配对成功的那一方"去 splice 了，这里直接返回。
            return Ok(());
        }
    }

    if guard.len() >= MAX_ROOMS {
        return Err(RelayError::RoomUnavailable);
    }
    let (tx, rx) = oneshot::channel();
    let id = NEXT_PENDING.fetch_add(1, Ordering::Relaxed);
    guard.insert(room.clone(), Pending { id, role, tx });
    drop(guard);
    tracing::info!(
        event = "relay_wait",
        %room,
        role = ?role,
        peer = %hrafnspan_punch::redact_addr(peer),
        "等待对端配对"
    );

    let _admission = admission;
    match tokio::time::timeout(PAIR_TIMEOUT, rx).await {
        Ok(Ok((mut other, mut other_head, _other_admission))) => {
            // 两半都在这里了：配对前攒下的字节也算在这条通道里，一起搬，谁先关都结束。
            let mut head = head;
            splice_both_ways(
                &mut stream,
                &mut head,
                &mut other,
                &mut other_head,
                &bandwidth,
            )
            .await;
            Ok(())
        }
        Ok(Err(_)) => Ok(()),
        Err(_) => {
            // 只清理本次等待占的那一条：房间可能已被重连的新连接接手，
            // 无条件 remove 会把新连接变成刚进来就被关，触发对端重连风暴。
            expire_pending(&rooms, &room, id).await;
            Err(RelayError::PairTimeout)
        }
    }
}
/// 起一个只做 STUN Binding 的 UDP 服务（打洞用），返回实际绑定地址：部署中继的机器本就是双方可达的公网节点。
/// 只回一条 XOR-MAPPED-ADDRESS，不记录、不转发任何数据。
pub fn spawn_stun_server(bind: std::net::SocketAddr) -> std::io::Result<std::net::SocketAddr> {
    let socket = std::net::UdpSocket::bind(bind)?;
    let local = socket.local_addr()?;
    std::thread::Builder::new()
        .name("stun".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                match socket.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        if let Some(reply) =
                            hrafnspan_punch::respond_binding_request(&buf[..n], from)
                        {
                            let _ = socket.send_to(&reply, from);
                        }
                    }
                    Err(e) => {
                        // 单个包的错误（例如 ICMP 端口不可达）不该杀掉服务线程。
                        tracing::debug!(error = %e, "STUN 收包失败");
                    }
                }
            }
        })?;
    tracing::info!(event = "stun_listen", addr = %local, "STUN 服务已启动");
    Ok(local)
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
async fn resolve_all(raw: &str) -> Result<Vec<std::net::SocketAddr>, RelayError> {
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

fn local_ipv6_towards(remote: std::net::SocketAddr) -> Option<std::net::Ipv6Addr> {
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

/// 超时清理：仅当房间里仍是本次等待（id 相同）时才移除。
async fn expire_pending(rooms: &Rooms, room: &str, id: u64) {
    let mut guard = rooms.lock().await;
    if guard.get(room).is_some_and(|pending| pending.id == id) {
        guard.remove(room);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_room_matches_vector_and_is_a_valid_room() {
        let room = device_room(&[7u8; 32]);
        assert_eq!(room, "7ba50e2134ba6fb09ba7555163cdc663");
        assert_eq!(room.len(), 32);
        validate_room(&room).expect("派生房间必须满足中继字符集");
        assert_ne!(room, device_room(&[8u8; 32]));
    }

    /// 与 hrafnspan-server/test/relay-token.test.ts 共用同一组固定向量。
    /// 任一端改了 context/分隔符/桶宽，这个测试会先失败。
    #[test]
    fn session_token_matches_server_vector() {
        assert_eq!(
            derive_session_token("0123456789abcdef-session", "s-abc", 1_700_000_000),
            "110699233146d2e5fe8492c3eeba7c41cd2db347eb2f47b7bab9ab4186cf2424"
        );
        assert_eq!(
            derive_session_token("0123456789abcdef-session", "s-abc", 1_700_000_300),
            "0ef838e9a90a1660cabf35f113d049e4d268daedcf110a15ba2f461f72a39cff"
        );
        assert_ne!(
            derive_session_token("0123456789abcdef-session", "s-abc", 1_700_000_000),
            derive_session_token("0123456789abcdef-session", "s-other", 1_700_000_000)
        );
    }

    #[tokio::test]
    async fn expired_pairing_does_not_remove_newer_pending() {
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = oneshot::channel();
        rooms.lock().await.insert(
            "demo".to_string(),
            Pending {
                id: 2,
                role: Role::Host,
                tx,
            },
        );
        // 旧等待（id=1）到点：不能动 id=2 这一条。
        expire_pending(&rooms, "demo", 1).await;
        assert!(
            rooms.lock().await.contains_key("demo"),
            "旧超时不应删掉重连后的新等待"
        );
        // 真正的 owner 到点才清理。
        expire_pending(&rooms, "demo", 2).await;
        assert!(!rooms.lock().await.contains_key("demo"));
    }

    /// 打洞房间排着多条等待连接时，新来的必须配给**最新**那条，更旧的当场作废：
    /// 残留连接上永远不会有人写 Hello，配过去只会让两边各等一轮后一起超时。
    #[tokio::test]
    async fn punch_pairing_prefers_newest_and_evicts_older_waiters() {
        let relay = Relay::new();
        let punch_rooms = Arc::clone(&relay.punch_rooms);
        let admission = relay
            .quota
            .admit(std::net::Ipv4Addr::LOCALHOST.into())
            .unwrap();
        let room = "room-evict";
        let key = (room.to_string(), Role::Punch);
        let (tx_old, rx_old) = oneshot::channel();
        let (tx_new, rx_new) = oneshot::channel();
        {
            // 直接摆两个等待位：生产上它们来自对端上一轮残留的半开连接。
            let mut rooms = punch_rooms.lock().await;
            rooms.insert(
                key.clone(),
                vec![
                    PunchPending { id: 1, tx: tx_old },
                    PunchPending { id: 2, tx: tx_new },
                ],
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dialer = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            // 保持连接开着，直到配对完成后才丢掉。
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(stream);
        });
        let (server, _) = listener.accept().await.unwrap();
        let handler = tokio::spawn(handle_punch_conn(
            server,
            Role::Punch,
            room.to_string(),
            Vec::new(),
            Arc::clone(&punch_rooms),
            admission,
            ForwardBudget::new(0, 0),
        ));

        let paired = tokio::time::timeout(Duration::from_secs(2), rx_new)
            .await
            .expect("最新等待位应当立刻拿到连接")
            .expect("最新等待位不能被作废");
        assert_eq!(paired.1.len(), 0, "配对时不该多出字节");
        // 更旧的那条被驱逐：它的 sender 已随列表清空被丢弃。
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx_old)
                .await
                .expect("旧的等待位应当立刻有结论")
                .is_err(),
            "更旧的等待连接必须被驱逐，而不是继续排队等 5 秒"
        );
        handler.await.unwrap().expect("配对成功后应当正常返回");
        dialer.await.unwrap();
        assert!(
            punch_rooms.lock().await.get(&key).is_none(),
            "配对完成后房间里不该留下等待位"
        );
    }

    #[test]
    fn relay_auth_tag_binds_role_room_timestamp_and_nonce() {
        let token = b"unit-test-relay-token";
        let nonce = [9u8; RELAY_AUTH_NONCE_LEN];
        let base = relay_auth_tag(token, Role::Host, "room-a", 1_700_000_000, &nonce);
        assert_eq!(
            base,
            relay_auth_tag(token, Role::Host, "room-a", 1_700_000_000, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(token, Role::Client, "room-a", 1_700_000_000, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(token, Role::Host, "room-b", 1_700_000_000, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(token, Role::Host, "room-a", 1_700_000_001, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(
                token,
                Role::Host,
                "room-a",
                1_700_000_000,
                &[8u8; RELAY_AUTH_NONCE_LEN]
            )
        );
        assert!(constant_time_eq(&base, &base));
        assert!(!constant_time_eq(&base, &[0u8; RELAY_AUTH_TAG_LEN]));
    }
}
