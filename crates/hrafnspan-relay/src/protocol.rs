// SPDX-License-Identifier: AGPL-3.0-or-later
// Extracted from Hrafnspan hrafnspan-relay; original licensing retained.
//! Relay wire format, roles and authentication; no NAT traversal algorithms.
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
type HmacSha256 = Hmac<Sha256>;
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
    #[cfg(feature = "server")]
    pub(crate) fn from_u8(v: u8) -> Result<Self, RelayError> {
        match v {
            0 => Ok(Self::Host),
            1 => Ok(Self::Client),
            2 => Ok(Self::Punch),
            other => Err(RelayError::BadRoom(format!("角色号非法: {other}"))),
        }
    }

    /// 是不是打洞握手连接：它有自己的一条配对通道，绝不与 Host/Client 混排。
    #[cfg(feature = "server")]
    pub(crate) fn is_punch(self) -> bool {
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
pub fn hello_bytes(role: Role, room: &str) -> Result<Vec<u8>, RelayError> {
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
pub(crate) fn auth_nonce() -> [u8; RELAY_AUTH_NONCE_LEN] {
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

pub(crate) fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// token 证明：HMAC-SHA256(token, context | role | room_len | room | ts | nonce)；token 本身不上线，
/// 时间戳 + nonce 让同一份证明只在短窗口内有效。
#[cfg(feature = "server")]
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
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
pub(crate) const RELAY_SESSION_TOKEN_WINDOW_SECS: i64 = 300;
const RELAY_SESSION_TOKEN_CONTEXT: &[u8] = b"ORP1-RELAY-SESSION-V1";

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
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

pub(crate) fn relay_session_token(master: &[u8], room: &str, bucket: i64) -> String {
    let mut mac = HmacSha256::new_from_slice(master).expect("HMAC 接受任意长度密钥");
    mac.update(RELAY_SESSION_TOKEN_CONTEXT);
    mac.update(b"|");
    mac.update(room.as_bytes());
    mac.update(b"|");
    mac.update(bucket.to_string().as_bytes());
    hex_lower(&mac.finalize().into_bytes())
}

pub(crate) fn relay_auth_tag(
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
pub fn hello_bytes_with_token(role: Role, room: &str, token: &[u8]) -> Result<Vec<u8>, RelayError> {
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
