//! 无账号 presence 客户端：端点上报与查询。
//!
//! 规范化待签串（逐字节契约：字段一律 LF 分隔、全 ASCII、无结尾 LF）：
//! ```text
//! ORP1-PRESENCE-REPORT
//! POST
//! /api/presence/report
//! <device_id 32hex>
//! <ts 十进制 unix 秒>
//! <nonce 32hex>
//! <sha256(body_json) 64hex>
//! ```
//! 查询把前三行换成 `ORP1-PRESENCE-QUERY` / `/api/presence/lookup`，身份 id 后多一行 `<target device_id 32hex>`。
//! 硬约束：哈希算收到的原始 body 字节（不是反序列化再序列化）；十六进制一律小写；nonce 16 字节、每次请求新生成。

use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use hrafnspan_auth::{ClientIdentity, DeviceIdentity};

/// 上报的签名域前缀。与登录 proof 的 `nonce‖device_id` 布局彻底分开（设计 §3.4）。
pub const DOMAIN_REPORT: &str = "ORP1-PRESENCE-REPORT";
/// 查询的签名域前缀。
pub const DOMAIN_LOOKUP: &str = "ORP1-PRESENCE-QUERY";
/// 上报路径。签名字节里包含它，代理改写路径会直接验签失败。
pub const PATH_REPORT: &str = "/api/presence/report";
/// 查询路径。
pub const PATH_LOOKUP: &str = "/api/presence/lookup";

/// 服务端接受的端点条数上限（§3.2：最多 8 条 `ip:port`）。
pub const MAX_ENDPOINTS: usize = 8;
/// allow 列表上限（§3.2、§7.3 第 3 条）。
pub const MAX_ALLOW: usize = 32;
/// nonce 字节数：规范串里写成 32 个 hex 字符。
pub const NONCE_LEN: usize = 16;

/// 签名头：Ed25519 签名的十六进制小写。
pub const HEADER_SIG: &str = "X-OR-Presence-Sig";
/// 时间戳头：十进制 unix 秒，必须与规范串里的 ts 相同。
pub const HEADER_TS: &str = "X-OR-Presence-Ts";
/// nonce 头：32 个十六进制小写字符，必须与规范串里的 nonce 相同。
pub const HEADER_NONCE: &str = "X-OR-Presence-Nonce";
/// 身份头：上报时是 device_id，查询时是 client_id（32 hex）。
pub const HEADER_ID: &str = "X-OR-Presence-Id";

const METHOD_POST: &str = "POST";

/// 一条上报端点：`addr` 是 `ip:port`；`source`（lan / loopback / upnp）只供服务端与排障看，不参与连接决策。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenceEndpoint {
    pub addr: String,
    pub source: String,
}

impl PresenceEndpoint {
    pub fn new(addr: impl Into<String>, source: impl Into<String>) -> Self {
        Self {
            addr: addr.into(),
            source: source.into(),
        }
    }
}

/// allow 列表的一项：控制端 id 与它的长期公钥；服务端只收这种结构（裸 id 会 400 invalid_allow），公钥取自本地 trusted/<client_id>.bin。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedClient {
    /// 32 位十六进制 client_id。
    pub id: String,
    /// Ed25519 公钥的标准 base64（32 字节 → 44 字符，带填充）：服务端按 base64 解码并校验长度 32，十六进制串会 400 invalid_allow。
    pub pubkey: String,
}

impl AllowedClient {
    /// 用已编码好的 base64 公钥构造（调用方自己负责编码正确）。
    pub fn new(id: impl Into<String>, pubkey: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            pubkey: pubkey.into(),
        }
    }

    /// 用 32 字节公钥构造：内部编码成服务端要的 base64。
    pub fn from_bytes(id: impl Into<String>, pubkey: &[u8; 32]) -> Self {
        Self {
            id: id.into(),
            pubkey: pubkey_base64(pubkey),
        }
    }
}

/// 上报请求的线上形态（`POST /api/presence/report` 的 body）：`endpoints` 线上必须是字符串数组，本地结构带 `source` 便于排障。
#[derive(Serialize)]
struct WireReport<'a> {
    pubkey: &'a str,
    endpoints: Vec<&'a str>,
    allow: &'a [AllowedClient],
    ts: i64,
}

/// 上报请求体：`ts` 在 body、规范串与请求头三处必须一致，所以必须在发送时生成，复用旧请求会因 |ts - now| > 120s 被 401。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportRequest {
    /// 设备公钥（标准 base64、带填充），由 PresenceClient::report 从签名密钥现取，
    /// 调用方不用也不该自己填（服务端拿它验签，来源必须是本次签名的那把密钥）。
    #[serde(default)]
    pub pubkey: String,
    pub endpoints: Vec<PresenceEndpoint>,
    pub allow: Vec<AllowedClient>,
    pub ts: i64,
}

impl ReportRequest {
    /// 用当前时间做 ts。
    pub fn new(endpoints: Vec<PresenceEndpoint>, allow: Vec<AllowedClient>) -> Self {
        Self::with_ts(endpoints, allow, unix_now())
    }

    /// 指定 ts（只给测试与需要可复现的调用方用）。
    pub fn with_ts(endpoints: Vec<PresenceEndpoint>, allow: Vec<AllowedClient>, ts: i64) -> Self {
        Self {
            pubkey: String::new(),
            endpoints,
            allow,
            ts,
        }
    }

    /// 去重、丢掉服务端必拒的地址、按上限截断：回环与未指定地址一律不发（一个坏端点会让整条上报 400）。
    fn normalize(&mut self) {
        let mut seen = std::collections::HashSet::new();
        self.endpoints
            .retain(|item| seen.insert(item.addr.clone()) && is_dialable_addr(&item.addr));
        self.endpoints.truncate(MAX_ENDPOINTS);

        // 同一个 client_id 只留第一条：pubkey 变了说明本地授权文件被改过，交给服务端 409。
        let mut seen = std::collections::HashSet::new();
        self.allow.retain(|item| seen.insert(item.id.clone()));
        self.allow.truncate(MAX_ALLOW);
    }
}

/// 查询请求体（`POST /api/presence/lookup`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LookupRequest {
    /// 目标设备的 32 位十六进制 device_id。
    pub target: String,
}

/// 上报成功响应（§3.3：`200 {expires_at}`）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ReportAck {
    /// 记录到期时间（unix 秒）。服务端没给就是 None，不影响上报成功。
    #[serde(default, alias = "expiresAt")]
    pub expires_at: Option<i64>,
}

/// 查询成功响应（§3.3：`200 {endpoints, relay?}`）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct LookupAck {
    /// 可直接拨号的 `ip:port`。上报时带来源标记，查询结果只保证地址字符串。
    #[serde(default, deserialize_with = "endpoints_lenient")]
    pub endpoints: Vec<String>,
    /// 可选的中继地址（§4.4）：直连失败时控制端知道往哪拨。
    #[serde(default)]
    pub relay: Option<String>,
    /// 设备最后一次上报时间（unix 秒），部分服务端实现会给。
    #[serde(default, alias = "updatedAt")]
    pub updated_at: Option<i64>,

    /// 记录到期时间（毫秒，服务端 handleLookup 返回 `expires_at`）。
    #[serde(default, alias = "expiresAt")]
    pub expires_at: Option<i64>,
}

/// presence 的错误分类（对应 §3.5 的状态码契约）。
#[derive(Debug, thiserror::Error)]
pub enum PresenceError {
    /// 401：签名或时间戳被拒（§5.4 的 S-3/S-4/S-5/S-6）。
    #[error("presence 签名校验失败（401）")]
    Unauthorized,
    /// 403：控制端不在该设备的 allow 名单里。
    #[error("控制端不在该设备的授权名单里（403）")]
    Forbidden,
    /// 404：不存在、未授权、已过期、已撤销——服务端刻意合并成同一个响应（§3.5）。
    #[error("presence 记录不存在或已过期（404）")]
    NotFound,
    /// 409：device_id 已登记过，且公钥与本次上报的不同（抢注或换服务器后残留）。
    #[error("presence device_id 已登记了别的公钥（409）")]
    Conflict {
        /// 服务端返回的已登记公钥指纹（只用于提示，可能是 None）。
        registered_fingerprint: Option<String>,
    },
    /// 429：每源 IP 限流（§3.5）。
    #[error("presence 请求被限流（429）")]
    RateLimited { retry_after_seconds: Option<u32> },
    /// 5xx：服务端暂时不可用，可重试。
    #[error("presence 服务器暂时不可用（{status}）")]
    Server { status: u16 },
    /// 其它 4xx（400 参数非法等）：`code` 是服务端 error 字段（invalid_pubkey / invalid_allow / invalid_endpoints），只有这里能告诉调用方哪个字段不合法。
    #[error("presence 服务器拒绝了请求（{status} {code}）")]
    Rejected { status: u16, code: String },
    /// 响应不是预期 JSON（版本不匹配或中间设备改了响应）。
    #[error("presence 响应无法解析：{message}")]
    Decode { message: String },
    /// 网络层失败（DNS、连接、TLS、超时）。
    #[error("无法连接 presence 服务器：{message}")]
    Transport { message: String },
}

impl PresenceError {
    /// 日志用的稳定短标签：文案会改，标签不会。
    pub fn reason(&self) -> &'static str {
        match self {
            PresenceError::Unauthorized => "unauthorized",
            PresenceError::Forbidden => "forbidden",
            PresenceError::NotFound => "not_found",
            PresenceError::Conflict { .. } => "id_conflict",
            PresenceError::RateLimited { .. } => "rate_limited",
            PresenceError::Server { .. } => "server_error",
            PresenceError::Rejected { .. } => "rejected",
            PresenceError::Decode { .. } => "decode",
            PresenceError::Transport { .. } => "transport",
        }
    }

    /// HTTP 状态码（传输/解析错误没有）。
    pub fn status(&self) -> Option<u16> {
        match self {
            PresenceError::Unauthorized => Some(401),
            PresenceError::Forbidden => Some(403),
            PresenceError::NotFound => Some(404),
            PresenceError::Conflict { .. } => Some(409),
            PresenceError::RateLimited { .. } => Some(429),
            PresenceError::Server { status } => Some(*status),
            PresenceError::Rejected { status, .. } => Some(*status),
            PresenceError::Decode { .. } | PresenceError::Transport { .. } => None,
        }
    }

    /// 失败后“再试一次有意义吗”：限流、5xx、网络抖动都是暂时的；签名/授权/不存在不是。
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            PresenceError::RateLimited { .. }
                | PresenceError::Server { .. }
                | PresenceError::Transport { .. }
        )
    }

    /// 限流时服务端建议的等待秒数。
    pub fn retry_after_seconds(&self) -> Option<u32> {
        match self {
            PresenceError::RateLimited {
                retry_after_seconds,
            } => *retry_after_seconds,
            _ => None,
        }
    }
}

/// 一对「身份 id + Ed25519 签名能力」：只为复用 hrafnspan-auth 已有的长期密钥，不引入新密钥材料。
pub trait PresenceKey: Sync {
    /// 上报时是 device_id，查询时是 client_id（16 字节 / 32 hex）。
    fn presence_id(&self) -> [u8; 16];

    /// 长期公钥（32 字节）。上报时随请求体发出，服务端拿它验签（副作用：首次登记即绑定）。
    fn presence_pubkey(&self) -> [u8; 32];

    /// 对规范化待签串签名。
    fn sign_presence(&self, message: &[u8]) -> [u8; 64];
}

impl PresenceKey for DeviceIdentity {
    fn presence_id(&self) -> [u8; 16] {
        self.device_id()
    }

    fn presence_pubkey(&self) -> [u8; 32] {
        self.public_key()
    }

    fn sign_presence(&self, message: &[u8]) -> [u8; 64] {
        self.sign(message)
    }
}

impl PresenceKey for ClientIdentity {
    fn presence_id(&self) -> [u8; 16] {
        self.client_id()
    }

    fn presence_pubkey(&self) -> [u8; 32] {
        self.public_key()
    }

    fn sign_presence(&self, message: &[u8]) -> [u8; 64] {
        self.sign(message)
    }
}

/// 无账号 presence 客户端。只持有 base URL 与连接池，不持有任何密钥。
pub struct PresenceClient {
    base: String,
    agent: ureq::Agent,
}

impl std::fmt::Debug for PresenceClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PresenceClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl PresenceClient {
    /// `base` 形如 `http://127.0.0.1:8787`（末尾斜杠可有可无）。
    pub fn new(base: &str) -> Self {
        Self::with_timeout(base, std::time::Duration::from_secs(10))
    }

    /// 会话连接可用更短的预算，服务不可达时尽快回到正常重试。
    pub fn with_timeout(base: &str, timeout: std::time::Duration) -> Self {
        Self {
            base: base.trim().trim_end_matches('/').to_string(),
            agent: ureq::AgentBuilder::new()
                .timeout_connect(timeout.min(std::time::Duration::from_secs(5)))
                .timeout(timeout)
                .build(),
        }
    }

    pub fn base(&self) -> &str {
        &self.base
    }

    /// 上报本机端点与 allow 名单（设备私钥签名）。
    pub fn report<K>(&self, key: &K, request: &ReportRequest) -> Result<ReportAck, PresenceError>
    where
        K: PresenceKey + ?Sized,
    {
        let mut request = request.clone();
        request.normalize();
        // 公钥永远取自签名密钥，调用方填什么都覆盖掉：body 里的公钥与服务端验签用的
        // 必须同一把，否则等于允许调用方替别人登记端点。
        request.pubkey = pubkey_base64(&key.presence_pubkey());
        // 线上形态：endpoints 是字符串数组（"1.2.3.4:9600"），不是 [{addr,source}] 对象数组——source 服务端不认识。
        let wire = WireReport {
            pubkey: &request.pubkey,
            endpoints: request
                .endpoints
                .iter()
                .map(|item| item.addr.as_str())
                .collect(),
            allow: &request.allow,
            ts: request.ts,
        };
        let body = serde_json::to_vec(&wire).map_err(|e| PresenceError::Decode {
            message: format!("上报体序列化失败: {e}"),
        })?;
        let id = key.presence_id();
        let nonce: [u8; NONCE_LEN] = hrafnspan_auth::random_bytes();
        let canonical = canonical_report(&id, request.ts, &nonce, &body);
        let signature = key.sign_presence(canonical.as_bytes());
        let bytes = self.post(PATH_REPORT, &body, id, request.ts, nonce, signature)?;
        decode_body(&bytes, "上报响应")
    }

    /// 查询某个 device_id 当前的可达端点（控制端私钥签名）。
    pub fn lookup<K>(&self, key: &K, target: &[u8; 16]) -> Result<LookupAck, PresenceError>
    where
        K: PresenceKey + ?Sized,
    {
        let request = LookupRequest {
            target: hex_lower(target),
        };
        let body = serde_json::to_vec(&request).map_err(|e| PresenceError::Decode {
            message: format!("查询体序列化失败: {e}"),
        })?;
        let ts = unix_now();
        let nonce: [u8; NONCE_LEN] = hrafnspan_auth::random_bytes();
        let id = key.presence_id();
        let canonical = canonical_lookup(&id, target, ts, &nonce, &body);
        let signature = key.sign_presence(canonical.as_bytes());
        let bytes = self.post(PATH_LOOKUP, &body, id, ts, nonce, signature)?;
        decode_body(&bytes, "查询响应")
    }

    /// 发一条已签名的 POST。body 必须与算哈希时的字节完全一致。
    fn post(
        &self,
        path: &str,
        body: &[u8],
        id: [u8; 16],
        ts: i64,
        nonce: [u8; NONCE_LEN],
        signature: [u8; 64],
    ) -> Result<Vec<u8>, PresenceError> {
        let url = format!("{}{}", self.base, path);
        let result = self
            .agent
            .post(&url)
            .set(HEADER_SIG, &hex_lower(&signature))
            .set(HEADER_TS, &ts.to_string())
            .set(HEADER_NONCE, &hex_lower(&nonce))
            .set(HEADER_ID, &hex_lower(&id))
            .set("Content-Type", "application/json")
            .send_bytes(body);
        match result {
            Ok(resp) => {
                resp.into_string()
                    .map(String::into_bytes)
                    .map_err(|e| PresenceError::Decode {
                        message: format!("读取响应失败: {e}"),
                    })
            }
            Err(ureq::Error::Status(status, resp)) => Err(map_status(status, resp)),
            Err(ureq::Error::Transport(err)) => Err(PresenceError::Transport {
                message: err.to_string(),
            }),
        }
    }
}

/// 规范化待签串的公共骨架：domain、method、path、若干字段、body 的 sha256，LF 分隔。
pub fn canonical(domain: &str, method: &str, path: &str, fields: &[&str], body: &[u8]) -> String {
    debug_assert!(
        domain.is_ascii() && method.is_ascii() && path.is_ascii(),
        "规范串只允许 ASCII"
    );
    debug_assert!(!domain.contains('\n') && !method.contains('\n') && !path.contains('\n'));
    debug_assert!(fields.iter().all(|f| f.is_ascii() && !f.contains('\n')));

    let digest = sha256_hex(body);
    let mut out = String::with_capacity(
        domain.len() + method.len() + path.len() + digest.len() + fields.len() * 33 + 8,
    );
    out.push_str(domain);
    out.push('\n');
    out.push_str(method);
    out.push('\n');
    out.push_str(path);
    for field in fields {
        out.push('\n');
        out.push_str(field);
    }
    out.push('\n');
    out.push_str(&digest);
    out
}

/// 上报请求的规范化待签串（§3.4 第一段）。
pub fn canonical_report(
    device_id: &[u8; 16],
    ts: i64,
    nonce: &[u8; NONCE_LEN],
    body: &[u8],
) -> String {
    let id_hex = hex_lower(device_id);
    let ts_text = ts.to_string();
    let nonce_hex = hex_lower(nonce);
    canonical(
        DOMAIN_REPORT,
        METHOD_POST,
        PATH_REPORT,
        &[&id_hex, &ts_text, &nonce_hex],
        body,
    )
}

/// 查询请求的规范化待签串（§3.4 第二段）。
pub fn canonical_lookup(
    client_id: &[u8; 16],
    target: &[u8; 16],
    ts: i64,
    nonce: &[u8; NONCE_LEN],
    body: &[u8],
) -> String {
    let id_hex = hex_lower(client_id);
    let target_hex = hex_lower(target);
    let ts_text = ts.to_string();
    let nonce_hex = hex_lower(nonce);
    canonical(
        DOMAIN_LOOKUP,
        METHOD_POST,
        PATH_LOOKUP,
        &[&id_hex, &target_hex, &ts_text, &nonce_hex],
        body,
    )
}

/// 当前 unix 秒。时钟回拨只会让服务端 401，不会 panic。
pub fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn map_status(status: u16, resp: ureq::Response) -> PresenceError {
    // 429 的等待秒数可能在响应头（Retry-After）也可能在体里（retryAfterSeconds）。
    let retry_header = resp
        .header("Retry-After")
        .and_then(|value| value.trim().parse::<u32>().ok());
    let body: serde_json::Value = resp.into_json().unwrap_or(serde_json::Value::Null);
    let retry_body = body
        .get("retryAfterSeconds")
        .and_then(|value| value.as_u64())
        .map(|value| value as u32);
    // 409 只用于排障：服务端可能给出已登记公钥的指纹，别把它当授权判断。
    let registered_fingerprint = body
        .get("registeredFingerprint")
        .or_else(|| body.get("registered_fingerprint"))
        .and_then(|value| value.as_str())
        .map(str::to_string);
    match status {
        401 => PresenceError::Unauthorized,
        403 => PresenceError::Forbidden,
        404 => PresenceError::NotFound,
        409 => PresenceError::Conflict {
            registered_fingerprint,
        },
        429 => PresenceError::RateLimited {
            retry_after_seconds: retry_body.or(retry_header),
        },
        status if status >= 500 => PresenceError::Server { status },
        status => PresenceError::Rejected {
            status,
            code: body
                .get("error")
                .and_then(|value| value.as_str())
                .unwrap_or("unknown")
                .to_string(),
        },
    }
}

/// 2xx 响应体：空体当默认值，非空必须是 JSON。
fn decode_body<T: DeserializeOwned + Default>(
    bytes: &[u8],
    what: &str,
) -> Result<T, PresenceError> {
    if bytes.iter().all(|byte| byte.is_ascii_whitespace()) {
        return Ok(T::default());
    }
    serde_json::from_slice(bytes).map_err(|e| PresenceError::Decode {
        message: format!("{what}: {e}"),
    })
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// 这个 `ip:port` 值不值得发给服务端：回环、未指定地址、解析不了的都丢掉。
pub fn is_dialable_addr(addr: &str) -> bool {
    let (host, port) = match addr.rsplit_once(':') {
        Some(parts) => parts,
        None => return false,
    };
    if port.parse::<u16>().map(|p| p == 0).unwrap_or(true) {
        return false;
    }
    let host = host.trim_start_matches('[').trim_end_matches(']');
    match host.parse::<std::net::IpAddr>() {
        Ok(ip) => !ip.is_loopback() && !ip.is_unspecified(),
        // 主机名也允许（服务端只校验 host:port 形态与端口范围）。
        Err(_) => !host.is_empty() && !host.eq_ignore_ascii_case("localhost"),
    }
}

/// Ed25519 公钥的标准 base64（带填充，服务端要求 length % 4 == 0）。
pub fn pubkey_base64(bytes: &[u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn hex_lower(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 查询响应的 endpoints 容错：服务端可能回地址字符串，也可能回带来源标记的对象。
fn endpoints_lenient<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let mut out = Vec::new();
    match value {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::String(text)) => out.push(text),
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                match item {
                    serde_json::Value::String(text) => out.push(text),
                    serde_json::Value::Object(map) => {
                        if let Some(addr) = map.get("addr").and_then(|value| value.as_str()) {
                            out.push(addr.to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(_) => {}
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread::JoinHandle;

    use hrafnspan_auth::verify_signature;

    /// 服务端收到的一条请求（测试里只解析需要断言的部分）。
    struct SeenRequest {
        method: String,
        path: String,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl SeenRequest {
        /// HTTP 头名大小写不敏感，这里统一按小写查（测试也顺带证明头真的发出去了）。
        fn header(&self, name: &str) -> Option<&str> {
            let name = name.to_ascii_lowercase();
            self.headers
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.as_str())
        }
    }

    /// 起一个只服务若干条连接的假 presence 服务端：按顺序回 `responses`，并把收到的
    /// 请求交给调用方断言。用 `std::net::TcpListener` 手搓，不引入任何测试依赖。
    fn fake_server(
        responses: &[(u16, &'static str)],
    ) -> (String, Arc<Mutex<Vec<SeenRequest>>>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定假服务端端口");
        let base = format!("http://{}", listener.local_addr().expect("本机地址"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen_in_thread = Arc::clone(&seen);
        let responses: Vec<(u16, &'static str)> = responses.to_vec();
        let handle = std::thread::spawn(move || {
            for (status, body) in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let request = read_request(&mut stream);
                seen_in_thread
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(request);
                let response = format!(
                    "HTTP/1.1 {status} TEST\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        (base, seen, handle)
    }

    /// 极简 HTTP/1.1 请求解析：只认内容长度与 CRLF 头。
    fn read_request(stream: &mut std::net::TcpStream) -> SeenRequest {
        let mut raw = Vec::new();
        let mut header_end = None;
        let mut chunk = [0u8; 512];
        while header_end.is_none() {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    raw.extend_from_slice(&chunk[..n]);
                    header_end = raw
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                        .map(|position| position + 4);
                }
            }
        }
        let split = header_end.unwrap_or(raw.len()).min(raw.len());
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let mut lines = head.split("\r\n");
        let mut request_line = lines.next().unwrap_or_default().split_whitespace();
        let method = request_line.next().unwrap_or_default().to_string();
        let path = request_line.next().unwrap_or_default().to_string();
        let mut headers = Vec::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
            }
        }
        let want = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .and_then(|(_, value)| value.parse::<usize>().ok())
            .unwrap_or(0);
        let mut body = raw[split..].to_vec();
        while body.len() < want {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => body.extend_from_slice(&chunk[..n]),
            }
        }
        body.truncate(want);
        SeenRequest {
            method,
            path,
            headers,
            body,
        }
    }

    fn hex_decode(text: &str) -> Vec<u8> {
        assert!(
            text.len().is_multiple_of(2),
            "十六进制长度必须是偶数: {text}"
        );
        (0..text.len() / 2)
            .map(|index| {
                u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).expect("合法十六进制")
            })
            .collect()
    }

    fn device_id_fixture() -> [u8; 16] {
        [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ]
    }

    /// 规范串是逐字节契约：这里把期望串整条写成字面量，多一个空格、换行位置变了都会红。
    #[test]
    fn canonical_report_bytes_are_locked() {
        let nonce = [0x11u8; NONCE_LEN];
        // allow 必须是 [{id, pubkey}]：服务端对裸 id 直接 400 invalid_allow。
        let body = br#"{"endpoints":[{"addr":"192.0.2.10:9500","source":"lan"}],"allow":[{"id":"00112233445566778899aabbccddeeff","pubkey":"8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f8f"}],"ts":1700000000}"#;
        let expected = "ORP1-PRESENCE-REPORT\nPOST\n/api/presence/report\n000102030405060708090a0b0c0d0e0f\n1700000000\n11111111111111111111111111111111\n4d81ef5327471b23032669b81c4dab38ca0d0f1e52424bc6c7d8118f0fab0cc0";
        let actual = canonical_report(&device_id_fixture(), 1_700_000_000, &nonce, body);
        assert_eq!(actual, expected);
        assert!(actual.is_ascii(), "规范串必须全是 ASCII: {actual}");
        assert_eq!(
            actual.lines().count(),
            7,
            "domain/method/path/3 字段/body 哈希"
        );
        assert!(
            !actual.ends_with('\n'),
            "不能有结尾 LF：服务端按同一串重算签名"
        );
        assert!(actual.starts_with("ORP1-PRESENCE-REPORT\n"), "签名域前缀");
    }

    /// 查询串多一行 target，域前缀也不同（防止上报/查询签名互相重放）。
    #[test]
    fn canonical_lookup_bytes_are_locked() {
        let client_id = [0xaau8; 16];
        let target = [0xbbu8; 16];
        let nonce = [0x22u8; NONCE_LEN];
        let body = br#"{"target":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#;
        let expected = "ORP1-PRESENCE-QUERY\nPOST\n/api/presence/lookup\naaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\nbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n1700000001\n22222222222222222222222222222222\n3644916d9ddb2b016d594e495d62ef931824778d938f38041cd211f1a1826698";
        let actual = canonical_lookup(&client_id, &target, 1_700_000_001, &nonce, body);
        assert_eq!(actual, expected);
        assert!(actual.is_ascii());
        assert_eq!(actual.lines().count(), 8);
        assert!(!actual.ends_with('\n'));
    }

    /// 方法/路径/body/域 任意一处变化，签名都必须跟着变；同一串必须稳定。
    #[test]
    fn signature_covers_method_path_and_body() {
        let identity = DeviceIdentity::generate();
        let body = br#"{"target":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}"#;
        let sign = |text: &str| identity.sign(text.as_bytes());
        let base = canonical(
            DOMAIN_LOOKUP,
            METHOD_POST,
            PATH_LOOKUP,
            &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
            body,
        );
        let baseline = sign(&base);
        assert_eq!(baseline, sign(&base), "同一串必须签出同一个签名");

        let variants = [
            canonical(
                DOMAIN_LOOKUP,
                "GET",
                PATH_LOOKUP,
                &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                body,
            ),
            canonical(
                DOMAIN_LOOKUP,
                METHOD_POST,
                PATH_REPORT,
                &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                body,
            ),
            canonical(
                DOMAIN_LOOKUP,
                METHOD_POST,
                PATH_LOOKUP,
                &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                br#"{"target":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#,
            ),
            canonical(
                DOMAIN_REPORT,
                METHOD_POST,
                PATH_LOOKUP,
                &["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"],
                body,
            ),
        ];
        for (index, variant) in variants.iter().enumerate() {
            assert_ne!(
                baseline,
                sign(variant),
                "第 {index} 处改动（method/path/body/domain）必须改变签名"
            );
        }
    }

    /// 端到端：签名头齐全且是十六进制小写，假服务端按同一规范串能验签，body 与头里的 ts 一致。
    #[test]
    fn report_sends_verifiable_signature_headers() {
        let identity = DeviceIdentity::generate();
        let (base, seen, server) = fake_server(&[(200, r#"{"ok":true,"expires_at":1700000180}"#)]);
        let client = PresenceClient::new(&format!("{base}/"));
        assert_eq!(client.base(), base, "末尾斜杠必须被去掉");
        let client_pubkey = [0x8fu8; 32];
        let client_pubkey_b64 = pubkey_base64(&client_pubkey);
        let request = ReportRequest::with_ts(
            vec![PresenceEndpoint::new("192.0.2.10:9500", "lan")],
            vec![AllowedClient::from_bytes(
                "00112233445566778899aabbccddeeff",
                &client_pubkey,
            )],
            1_700_000_000,
        );
        let ack = client.report(&identity, &request).expect("上报应成功");
        assert_eq!(ack.expires_at, Some(1_700_000_180));
        server.join().expect("假服务端线程不该 panic");

        let seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let request = &seen[0];
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, PATH_REPORT);

        let sig_hex = request.header(HEADER_SIG).expect("缺少 X-OR-Presence-Sig");
        assert_eq!(sig_hex.len(), 128, "Ed25519 签名 64 字节 = 128 hex");
        assert!(
            sig_hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "签名必须是十六进制小写: {sig_hex}"
        );
        assert_eq!(request.header(HEADER_TS), Some("1700000000"));
        let nonce_hex = request.header(HEADER_NONCE).expect("缺少 nonce 头");
        assert_eq!(nonce_hex.len(), NONCE_LEN * 2);
        assert_eq!(
            request.header(HEADER_ID),
            Some(hex_lower(&identity.device_id()).as_str()),
            "上报时身份头是 device_id"
        );

        // 服务端的验签方式：raw body + 头里的 ts/nonce 重算规范串。
        let nonce: [u8; NONCE_LEN] =
            <[u8; NONCE_LEN]>::try_from(hex_decode(nonce_hex).as_slice()).expect("nonce 长度");
        let canonical =
            canonical_report(&identity.device_id(), 1_700_000_000, &nonce, &request.body);
        let signature = hex_decode(sig_hex);
        assert!(
            verify_signature(&identity.public_key(), canonical.as_bytes(), &signature),
            "服务端按同一规范串必须验签通过"
        );

        let body: serde_json::Value =
            serde_json::from_slice(&request.body).expect("body 是上报 JSON");
        assert_eq!(body["ts"], 1_700_000_000, "body.ts 必须与头一致");
        // 线上形态：endpoints 是字符串数组（服务端 normalizeEndpoints 只认字符串）。
        assert_eq!(body["endpoints"][0], "192.0.2.10:9500");
        // allow 是对象数组：id 给服务端认人，pubkey 是本次上报的授权证据。
        assert_eq!(body["allow"][0]["id"], "00112233445566778899aabbccddeeff");
        let allow_pubkey = body["allow"][0]["pubkey"]
            .as_str()
            .expect("allow.pubkey 是字符串");
        assert_eq!(allow_pubkey, client_pubkey_b64);
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(allow_pubkey)
                .expect("allow.pubkey 必须是标准 base64")
                .len(),
            32,
            "服务端按 decodeBase64 + 32 字节校验"
        );
        // 服务端 handleReport 第一步就是 isValidEd25519Pubkey(body.pubkey)：
        // 没有这个字段直接 400 invalid_pubkey，整条上报作废。
        let announced = body["pubkey"].as_str().expect("body.pubkey 是字符串");
        assert_eq!(announced, pubkey_base64(&identity.public_key()));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(announced)
                .expect("body.pubkey 必须是标准 base64")
                .len(),
            32
        );
        assert_eq!(announced.len(), 44, "32 字节 base64 带填充 = 44 字符");
    }

    /// 服务端会拒的地址不能发出去：回环、未指定、端口 0、没有端口的都丢掉，
    /// 其余保留并去重；一个坏端点连累整条上报变成 400 的坑在这里堵住。
    #[test]
    fn normalize_drops_addrs_the_server_would_reject() {
        let mut request = ReportRequest::with_ts(
            vec![
                PresenceEndpoint::new("127.0.0.1:9500", "loopback"),
                PresenceEndpoint::new("0.0.0.0:9500", "lan"),
                PresenceEndpoint::new("192.0.2.10:0", "lan"),
                PresenceEndpoint::new("192.0.2.10", "lan"),
                PresenceEndpoint::new("[::1]:9500", "loopback"),
                PresenceEndpoint::new("192.0.2.10:9500", "lan"),
                PresenceEndpoint::new("192.0.2.10:9500", "loopback"),
            ],
            vec![AllowedClient::from_bytes(
                "00112233445566778899aabbccddeeff",
                &[7u8; 32],
            )],
            1_700_000_000,
        );
        request.normalize();
        assert_eq!(
            request
                .endpoints
                .iter()
                .map(|item| item.addr.as_str())
                .collect::<Vec<_>>(),
            vec!["192.0.2.10:9500"],
            "只剩可拨号的公网地址，且去重后保留第一条"
        );
    }

    /// 上报体按服务端 schema 逐字段核对：body 顶层必须同时有 pubkey(base64) / endpoints([{addr,source}]) / allow([{id,pubkey}]) / ts，多一个少一个都可能 400。
    #[test]
    fn report_body_matches_server_schema() {
        let identity = DeviceIdentity::generate();
        let (base, seen, server) = fake_server(&[(200, r#"{"ok":true}"#)]);
        let client = PresenceClient::new(&base);
        let request = ReportRequest::with_ts(
            vec![PresenceEndpoint::new("198.51.100.7:9600", "lan")],
            vec![AllowedClient::from_bytes(
                "00112233445566778899aabbccddeeff",
                &[0x11u8; 32],
            )],
            unix_now(),
        );
        client.report(&identity, &request).expect("上报应成功");
        server.join().expect("假服务端线程不该 panic");

        let seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let raw: serde_json::Value =
            serde_json::from_slice(&seen[0].body).expect("body 必须是 JSON 对象");
        let object = raw.as_object().expect("body 顶层是对象");
        for key in ["pubkey", "endpoints", "allow", "ts"] {
            assert!(
                object.contains_key(key),
                "服务端要读 body.{key}，缺了就是 400"
            );
        }
        assert_eq!(object.len(), 4, "不该有多余字段（服务端只认这四个）");
        assert!(object["ts"].is_i64());
        assert!(object["pubkey"].as_str().is_some_and(|v| !v.is_empty()));
        let endpoints = object["endpoints"].as_array().expect("endpoints 是数组");
        assert_eq!(endpoints.len(), 1);
        // 服务端 normalizeEndpoints 只认字符串：对象数组会被整条判成 invalid_endpoints。
        assert_eq!(endpoints[0], "198.51.100.7:9600");
        assert!(endpoints[0].as_object().is_none());
        let allow = object["allow"].as_array().expect("allow 是数组");
        assert_eq!(allow[0]["id"], "00112233445566778899aabbccddeeff");
        assert_eq!(allow[0]["pubkey"], pubkey_base64(&[0x11u8; 32]));
    }

    /// 状态码映射：401/403/404/429/5xx 各自独立，404 的文案里不能带任何端点信息。
    #[test]
    fn status_codes_map_to_distinct_errors() {
        let identity = DeviceIdentity::generate();
        let responses: Vec<(u16, &'static str)> = vec![
            (401, r#"{"ok":false,"error":"bad_signature"}"#),
            (403, r#"{"ok":false,"error":"not_allowed"}"#),
            (404, r#"{"ok":false,"error":"not_found"}"#),
            (
                409,
                r#"{"ok":false,"error":"id_conflict","registeredFingerprint":"abcd1234"}"#,
            ),
            (
                429,
                r#"{"ok":false,"error":"presence_rate_limited","retryAfterSeconds":12}"#,
            ),
            (503, r#"{"ok":false,"error":"unavailable"}"#),
        ];
        let (base, _seen, server) = fake_server(&responses);
        let client = PresenceClient::new(&base);
        let request = ReportRequest::with_ts(vec![], vec![], 1_700_000_000);
        let errors: Vec<PresenceError> = (0..responses.len())
            .map(|_| {
                client
                    .report(&identity, &request)
                    .expect_err("非 2xx 必须是错误")
            })
            .collect();
        server.join().expect("假服务端线程不该 panic");

        assert!(matches!(errors[0], PresenceError::Unauthorized));
        assert_eq!(errors[0].reason(), "unauthorized");
        assert!(matches!(errors[1], PresenceError::Forbidden));
        assert_eq!(errors[1].status(), Some(403));
        assert!(matches!(errors[2], PresenceError::NotFound));
        assert_eq!(
            errors[2].to_string(),
            "presence 记录不存在或已过期（404）",
            "404 文案必须固定，且不含端点（§3.5 不可枚举）"
        );
        assert!(matches!(
            errors[3],
            PresenceError::Conflict {
                registered_fingerprint: Some(ref fingerprint)
            } if fingerprint == "abcd1234"
        ));
        assert_eq!(errors[3].status(), Some(409));
        assert_eq!(errors[3].reason(), "id_conflict");
        assert!(!errors[3].is_retryable(), "409 是配置问题，重试无意义");
        assert!(matches!(
            errors[4],
            PresenceError::RateLimited {
                retry_after_seconds: Some(12)
            }
        ));
        assert_eq!(errors[4].retry_after_seconds(), Some(12));
        assert_eq!(errors[4].reason(), "rate_limited");
        assert!(matches!(errors[5], PresenceError::Server { status: 503 }));
        assert!(errors[5].is_retryable());
        assert!(!errors[0].is_retryable(), "401 重试无意义");
        assert!(!errors[2].is_retryable(), "404 重试无意义");
        assert_eq!(errors[0].status(), Some(401));
    }

    /// 查询：404 统一为 not_found、每次 nonce 都是新的、body.target 就是请求里的目标，
    /// 且服务端回对象形式的 endpoints 也能解析。
    #[test]
    fn lookup_404_fresh_nonce_and_lenient_endpoints() {
        let identity = ClientIdentity::generate();
        let target = [0xbbu8; 16];
        let (base, seen, server) = fake_server(&[
            (404, r#"{"ok":false,"error":"not_found"}"#),
            (
                200,
                r#"{"endpoints":["203.0.113.7:9500"],"relay":"relay:9802"}"#,
            ),
            (
                200,
                r#"{"endpoints":[{"addr":"203.0.113.8:9500","source":"lan"}]}"#,
            ),
        ]);
        let client = PresenceClient::new(&base);

        let missing = client
            .lookup(&identity, &target)
            .expect_err("404 必须是错误");
        assert!(matches!(missing, PresenceError::NotFound));

        let ack = client.lookup(&identity, &target).expect("200 应成功");
        assert_eq!(ack.endpoints, vec!["203.0.113.7:9500".to_string()]);
        assert_eq!(ack.relay.as_deref(), Some("relay:9802"));

        let tagged = client.lookup(&identity, &target).expect("对象形式也应成功");
        assert_eq!(tagged.endpoints, vec!["203.0.113.8:9500".to_string()]);
        server.join().expect("假服务端线程不该 panic");

        let seen = seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let body: LookupRequest = serde_json::from_slice(&seen[0].body).expect("body 是查询 JSON");
        assert_eq!(body.target, hex_lower(&target));
        assert_eq!(seen[0].path, PATH_LOOKUP);
        assert_eq!(
            seen[0].header(HEADER_ID),
            Some(hex_lower(&identity.client_id()).as_str()),
            "查询时身份头是 client_id"
        );
        let nonce_0 = seen[0].header(HEADER_NONCE).expect("nonce 头").to_string();
        let nonce_1 = seen[1].header(HEADER_NONCE).expect("nonce 头");
        assert_ne!(nonce_0, nonce_1, "每次请求都必须换 nonce（防重放）");
        let ts: i64 = seen[1]
            .header(HEADER_TS)
            .expect("ts 头")
            .parse()
            .expect("ts 是整数");
        assert!(
            (unix_now() - ts).abs() <= 5,
            "ts 必须是发送时刻: {ts} vs {}",
            unix_now()
        );
    }

    /// 超限自己先收敛：服务端会 400，但客户端不该把明显非法的请求发出去。
    #[test]
    fn report_normalizes_endpoints_and_allow() {
        let endpoints = (0..20)
            .map(|index| PresenceEndpoint::new(format!("10.0.0.{index}:9500"), "lan"))
            .collect::<Vec<_>>();
        let allow = (0..40)
            .map(|index| AllowedClient::new(format!("{index:032x}"), "8f".repeat(32)))
            .collect::<Vec<_>>();
        let mut request = ReportRequest::with_ts(endpoints, allow, 0);
        request.endpoints.push(request.endpoints[0].clone()); // 重复项
        request.allow.push(request.allow[0].clone()); // 重复 id
        request.normalize();
        assert_eq!(request.endpoints.len(), MAX_ENDPOINTS);
        assert_eq!(request.allow.len(), MAX_ALLOW, "按 id 去重后再截断");
        assert_eq!(
            request.endpoints[0].addr, "10.0.0.0:9500",
            "顺序保持稳定，只去重与截断"
        );
    }
}
