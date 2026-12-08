//! 账号模式的信令客户端：登录、设备注册、会话会合；只管拼 HTTP 请求、把 JSON 解成强类型、把错误码翻成中文，打洞/媒体/TOFU 存储不在这里。

pub mod account;
pub mod presence;
pub mod ws;

pub use ws::{DeviceSocket, WsEvent};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

/// 服务端错误码（只对 error 分支，message 只用于展示）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SignalError {
    /// 网络层失败（DNS、连接、TLS、超时）。
    #[error("无法连接信令服务器：{0}")]
    Transport(String),
    /// 服务端返回了结构化错误。
    #[error("{message}")]
    Api {
        status: u16,
        code: String,
        message: String,
        retry_after_seconds: Option<u32>,
    },
    /// 响应不是预期的 JSON（多半是版本不匹配或中间设备改了响应）。
    #[error("服务器响应无法解析：{0}")]
    Decode(String),
}

impl SignalError {
    /// 机器可读的错误码。网络错误返回 transport，解析错误返回 decode。
    pub fn code(&self) -> &str {
        match self {
            SignalError::Transport(_) => "transport",
            SignalError::Api { code, .. } => code,
            SignalError::Decode(_) => "decode",
        }
    }

    /// 限流时服务端建议的等待秒数。
    pub fn retry_after_seconds(&self) -> Option<u32> {
        match self {
            SignalError::Api {
                retry_after_seconds,
                ..
            } => *retry_after_seconds,
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct User {
    pub id: String,
    pub email: String,
}

/// GET /api/auth/config：注册可用性由服务端算，客户端只照着显示入口。
#[derive(Debug, Clone, Deserialize)]
pub struct AuthConfig {
    /// bootstrap（首个管理员）/ open / invite / closed。
    pub registration: String,
    /// 邀请制时界面上要显示一次性邀请码输入框。
    #[serde(rename = "inviteCodes", alias = "invite_codes", default)]
    pub invite_codes: bool,
    /// 注册必须先收邮箱验证码（两步：发码 → 带 challengeId + code 注册）。
    #[serde(
        rename = "emailVerificationRequired",
        alias = "email_verification_required",
        default
    )]
    pub email_verification_required: bool,
}

/// POST /api/auth/register/email-code 的响应：验证码只发到邮箱，正文里没有码。
#[derive(Debug, Clone, Deserialize)]
pub struct RegistrationEmailCode {
    #[serde(rename = "challengeId", alias = "challenge_id")]
    pub challenge_id: String,
    #[serde(rename = "expiresInSeconds", alias = "expires_in_seconds", default)]
    pub expires_in_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct Device {
    pub id: String,
    pub name: String,
    /// 32 字节 ed25519 公钥的标准 base64。
    pub pubkey: String,
    pub created_at: i64,
    pub last_seen: Option<i64>,
    pub online: bool,
    /// 服务端下发的最近一次直连地址。
    /// 不能给 serde alias：addr 与兼容别名 last_addr 同时出现会报 duplicate field，需分字段接收后按 addr > last_addr > lastAddr 取值。
    pub addr: Option<String>,
    /// 服务端下发的直连候选地址：键名可能是 endpoints / candidates / addrs，值可能是 null、单条或数组，坏条目不连累整个响应。
    pub endpoints: Vec<String>,
}

impl<'de> Deserialize<'de> for Device {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct DeviceJson {
            id: String,
            name: String,
            pubkey: String,
            created_at: i64,
            last_seen: Option<i64>,
            online: bool,
            #[serde(default, deserialize_with = "optional_string")]
            addr: Option<String>,
            #[serde(default, rename = "last_addr", deserialize_with = "optional_string")]
            last_addr_snake: Option<String>,
            #[serde(default, rename = "lastAddr", deserialize_with = "optional_string")]
            last_addr_camel: Option<String>,
            #[serde(default, deserialize_with = "string_list")]
            endpoints: Vec<String>,
            #[serde(default, rename = "candidates", deserialize_with = "string_list")]
            candidates: Vec<String>,
            #[serde(default, rename = "addrs", deserialize_with = "string_list")]
            addrs: Vec<String>,
        }

        let raw = DeviceJson::deserialize(deserializer)?;
        let addr = raw.addr.or(raw.last_addr_snake).or(raw.last_addr_camel);
        let endpoints = if !raw.endpoints.is_empty() {
            raw.endpoints
        } else if !raw.candidates.is_empty() {
            raw.candidates
        } else {
            raw.addrs
        };
        Ok(Device {
            id: raw.id,
            name: raw.name,
            pubkey: raw.pubkey,
            created_at: raw.created_at,
            last_seen: raw.last_seen,
            online: raw.online,
            addr,
            endpoints,
        })
    }
}

/// 账号设备表的一行（`GET /api/account/devices`）。
/// 这张表不返回 addr/pubkey，只给公钥指纹；要拨号地址得按 id 再查 `device()`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDevice {
    pub id: String,
    pub name: String,
    /// `sha256:` + sha256(32 字节公钥) 的小写 hex；同一把公钥恒定，用来肉眼核对"是不是同一台"。
    pub pubkey_fingerprint: String,
    /// 注册时间的毫秒时间戳。
    pub created_at: i64,
    /// 最近一次 WS 连上的毫秒时间戳；从未连过为 null。
    pub last_seen: Option<i64>,
    /// 与 `/api/devices` 同一口径（有活跃 WS 且心跳未超 90 秒）；已吊销恒为 false。
    pub online: bool,
    pub revoked: bool,
    pub revoked_at: Option<i64>,
    /// 设备所属账号的邮箱（管理员排障用；看自己时就是登录邮箱）。
    pub email: Option<String>,
}

/// 账号设备表的一页。`total` 是可见范围内的总条数，不受分页影响。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountDevicePage {
    /// `self`（普通账号）或 `all`（管理员）；只用于日志/排障，缺省当空串。
    #[serde(default)]
    pub scope: String,
    pub devices: Vec<AccountDevice>,
    pub page: u32,
    pub page_size: u32,
    pub total: u64,
    pub has_more: bool,
}

/// 单个可选字符串：非字符串/空白一律当成"没有"，避免一个新字段把整份设备列表打成 decode 错误。
fn optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
        .filter(|text| !text.is_empty()))
}

/// 宽松字符串列表：null → 空数组，单字符串 → 一条，数组只保留字符串项。
fn string_list<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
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
                if let Some(text) = item.as_str() {
                    out.push(text.to_string());
                }
            }
        }
        Some(_) => {}
    }
    Ok(out)
}

impl Device {
    /// 公钥解码成 32 字节；长度不对返回 None（服务端已校验，这里只是防御）。
    pub fn public_key(&self) -> Option<[u8; 32]> {
        public_key_from_base64(&self.pubkey)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Waiting,
    Answered,
    Closed,
    Expired,
}

impl SessionState {
    /// 服务端原样的状态字面量：日志里用它，避免出现 Rust 变体名与 API 字段两种写法。
    pub fn as_str(self) -> &'static str {
        match self {
            SessionState::Waiting => "waiting",
            SessionState::Answered => "answered",
            SessionState::Closed => "closed",
            SessionState::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
    pub id: String,
    pub state: SessionState,
    pub initiator_device_id: String,
    pub target_device_id: String,
    pub candidates: Vec<String>,
    /// 关闭或过期后服务端不再返回。
    #[serde(default)]
    pub offer: Option<String>,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub answer_candidates: Option<Vec<String>>,
    /// 服务端为这次会话选中的中继（地址、房间、按房间派生的短期 token）。
    #[serde(default)]
    pub relay: Option<SessionRelay>,
    pub created_at: i64,
    pub deadline: i64,
    pub ttl_seconds: u32,
}

/// 会话里的中继信息。token 是短期凭据，Debug 不打印它。
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionRelay {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub url: String,
    pub addr: String,
    /// 本次会话专属房间（服务端生成，两端一致）。
    pub room: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub expires_at: Option<i64>,
}

impl std::fmt::Debug for SessionRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRelay")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("addr", &self.addr)
            .field("room", &self.room)
            .field("has_token", &self.token.is_some())
            .finish()
    }
}

impl Session {
    /// 拿到 offer 的原始字节（base64 解码）。
    pub fn offer_bytes(&self) -> Option<Vec<u8>> {
        self.offer.as_deref().and_then(|b| decode_b64(b).ok())
    }

    pub fn answer_bytes(&self) -> Option<Vec<u8>> {
        self.answer.as_deref().and_then(|b| decode_b64(b).ok())
    }
}

/// TURN 的 ICE 服务器配置（Cloudflare Realtime TURN 的短期凭据）。
/// credential 是短期秘密：Debug 手写成脱敏的，日志里只列 urls，不能靠 {:?} 顺手带出去。
#[derive(Clone, PartialEq, Eq, Deserialize)]
pub struct IceServers {
    pub urls: Vec<String>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
}

impl IceServers {
    /// 日志安全的描述：只列 URL。
    pub fn urls_text(&self) -> String {
        self.urls.join(",")
    }
}

impl std::fmt::Debug for IceServers {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("IceServers")
            .field("urls", &self.urls)
            .field("username", &self.username.is_some())
            .field("credential", &self.credential.is_some())
            .finish()
    }
}

/// 服务端 GET /api/relay 的三种形状；解析成枚举，调用方不会在 off 模式下顺手读 None 当地址用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelayConfig {
    /// 服务端没配中继：只走打洞/直连。
    Off,
    /// 部署者自建 relay：url 是给人看的地址，addr 是媒体转发地址。
    Vps { url: String, addr: String },
    /// Cloudflare Realtime TURN：短期凭据 + 到期时间（**毫秒**时间戳）。
    Turn {
        ice_servers: IceServers,
        expires_at: i64,
    },
    /// 服务端将来新增的模式：不当作错误，交给调用方告警。
    Unknown { mode: String },
}

/// GET /api/relays 下发的一条中继目录项；服务端没有该接口时回落 GET /api/relay 的单配置。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct RelayInfo {
    pub id: String,
    pub name: String,
    pub mode: String,
    pub url: String,
    pub addr: String,
    /// 中继要求的静态 token；服务端只对有权使用它的账号下发，None 表示无鉴权。
    #[serde(default)]
    pub token: Option<String>,
    /// 越大越优先；服务端不返回该字段时按 0 处理。
    #[serde(default)]
    pub priority: i64,
    #[serde(default)]
    pub region: Option<String>,
}

impl RelayInfo {
    /// 能直接接入的 vps 地址；TURN/未知模式返回 None。
    pub fn vps_endpoint(&self) -> Option<(&str, Option<&str>)> {
        if self.mode != "vps" {
            return None;
        }
        let addr = self.addr.trim();
        if addr.is_empty() {
            return None;
        }
        Some((addr, self.token.as_deref()))
    }
}

impl RelayConfig {
    /// 服务端原样的模式字符串（日志与 IPC 里用它）。
    pub fn mode(&self) -> &str {
        match self {
            RelayConfig::Off => "off",
            RelayConfig::Vps { .. } => "vps",
            RelayConfig::Turn { .. } => "turn",
            RelayConfig::Unknown { mode } => mode,
        }
    }

    /// 从响应 JSON 解析。缺字段是 Decode（服务端契约变了），未知模式不是错误。
    pub fn from_json(value: &serde_json::Value) -> Result<Self, SignalError> {
        let mode = value
            .get("mode")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SignalError::Decode("中继配置里没有 mode".into()))?;
        match mode {
            "off" => Ok(RelayConfig::Off),
            "vps" => {
                let relay = value
                    .get("relay")
                    .ok_or_else(|| SignalError::Decode("vps 模式没有 relay 字段".into()))?;
                let url = relay
                    .get("url")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| SignalError::Decode("relay.url 缺失".into()))?;
                let addr = relay
                    .get("addr")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| SignalError::Decode("relay.addr 缺失".into()))?;
                Ok(RelayConfig::Vps {
                    url: url.to_string(),
                    addr: addr.to_string(),
                })
            }
            "turn" => {
                let ice = value
                    .get("iceServers")
                    .cloned()
                    .ok_or_else(|| SignalError::Decode("turn 模式没有 iceServers 字段".into()))?;
                let ice_servers: IceServers =
                    serde_json::from_value(ice).map_err(|e| SignalError::Decode(e.to_string()))?;
                let expires_at = value
                    .get("expiresAt")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| SignalError::Decode("turn 模式没有 expiresAt".into()))?;
                Ok(RelayConfig::Turn {
                    ice_servers,
                    expires_at,
                })
            }
            other => Ok(RelayConfig::Unknown {
                mode: other.to_string(),
            }),
        }
    }
}

/// 创建会话的入参。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NewSession {
    pub initiator_device_id: String,
    pub target_device_id: String,
    pub candidates: Vec<String>,
    /// 不透明载荷（base64）。服务器不解析，只搬运。
    pub offer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_seconds: Option<u32>,
}

pub struct SignalClient {
    base: String,
    token: String,
    csrf: String,
    user: User,
    agent: ureq::Agent,
}

impl std::fmt::Debug for SignalClient {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("SignalClient")
            .field("base", &self.base)
            .field("user", &self.user)
            .finish_non_exhaustive()
    }
}
impl SignalClient {
    /// 用已保存的会话（Cookie + CSRF + 登录时的 user）恢复客户端：不验证 Cookie 是否仍有效，首次请求 401 即会话过期。
    pub fn from_session(base: &str, token: &str, csrf: &str, user: User) -> Self {
        Self {
            base: base.trim_end_matches('/').to_string(),
            token: token.to_string(),
            csrf: csrf.to_string(),
            user,
            agent: new_agent(),
        }
    }

    /// 会话令牌（Cookie 值）。**秘密**：只许写进受保护的身份目录，不许进日志/stdout。
    pub fn session_token(&self) -> &str {
        &self.token
    }

    /// CSRF 令牌。**秘密**：用途同上。
    pub fn session_csrf(&self) -> &str {
        &self.csrf
    }

    pub fn login(
        base: &str,
        email: &str,
        password: &str,
        totp: Option<&str>,
    ) -> Result<Self, SignalError> {
        let agent = new_agent();
        let mut body = serde_json::json!({ "email": email, "password": password });
        if let Some(code) = totp {
            body["totp"] = serde_json::Value::String(code.to_string());
        }
        let (resp, headers) = call_raw(
            &agent,
            "POST",
            base,
            "/api/auth/login",
            None,
            None,
            Some(body),
        )?;
        let token = extract_session_cookie(&headers)
            .ok_or_else(|| SignalError::Decode("登录成功但没有下发会话 Cookie".into()))?;
        let csrf = resp
            .get("session")
            .and_then(|s| s.get("csrf"))
            .and_then(|v| v.as_str())
            .ok_or_else(|| SignalError::Decode("登录成功但响应里没有 csrf".into()))?
            .to_string();
        let user: User = parse_field(&resp, "user")?;
        tracing::info!(event = "signal_login", user = %user.id, "已登录信令服务器");
        Ok(Self {
            base: base.trim_end_matches("/").to_string(),
            token,
            csrf,
            user,
            agent,
        })
    }

    pub fn register(base: &str, email: &str, password: &str) -> Result<User, SignalError> {
        Self::register_with(base, email, password, None, None, None)
    }

    /// 注册（可带邀请码与邮箱验证码）。成功返回账号；**不**自动登录——
    /// 服务端注册接口不下发会话 Cookie，调用方随后按正常登录拿会话。
    pub fn register_with(
        base: &str,
        email: &str,
        password: &str,
        invite_code: Option<&str>,
        email_challenge_id: Option<&str>,
        email_code: Option<&str>,
    ) -> Result<User, SignalError> {
        let agent = new_agent();
        let mut body = serde_json::json!({ "email": email, "password": password });
        if let Some(code) = invite_code.filter(|value| !value.trim().is_empty()) {
            body["inviteCode"] = serde_json::Value::String(code.trim().to_string());
        }
        if let Some(challenge) = email_challenge_id.filter(|value| !value.trim().is_empty()) {
            body["emailChallengeId"] = serde_json::Value::String(challenge.trim().to_string());
        }
        if let Some(code) = email_code.filter(|value| !value.trim().is_empty()) {
            body["emailCode"] = serde_json::Value::String(code.trim().to_string());
        }
        let (resp, _) = call_raw(
            &agent,
            "POST",
            base,
            "/api/auth/register",
            None,
            None,
            Some(body),
        )?;
        parse_field(&resp, "user")
    }

    /// GET /api/auth/config（匿名）：注册开关、邀请码、邮箱验证要求。
    pub fn auth_config(base: &str) -> Result<AuthConfig, SignalError> {
        let agent = new_agent();
        let (resp, _) = call_raw(&agent, "GET", base, "/api/auth/config", None, None, None)?;
        serde_json::from_value(resp)
            .map_err(|e| SignalError::Decode(format!("注册配置解析失败：{e}")))
    }

    /// POST /api/auth/register/email-code：发送注册验证码（需要服务端配置邮件）。
    pub fn request_registration_email_code(
        base: &str,
        email: &str,
        invite_code: Option<&str>,
    ) -> Result<RegistrationEmailCode, SignalError> {
        let agent = new_agent();
        let mut body = serde_json::json!({ "email": email });
        if let Some(code) = invite_code.filter(|value| !value.trim().is_empty()) {
            body["inviteCode"] = serde_json::Value::String(code.trim().to_string());
        }
        let (resp, _) = call_raw(
            &agent,
            "POST",
            base,
            "/api/auth/register/email-code",
            None,
            None,
            Some(body),
        )?;
        serde_json::from_value(resp)
            .map_err(|e| SignalError::Decode(format!("验证码响应解析失败：{e}")))
    }

    /// POST /api/auth/password/request：永远 200，服务端不暴露邮箱是否存在。
    pub fn request_password_reset(base: &str, email: &str) -> Result<(), SignalError> {
        let agent = new_agent();
        let body = serde_json::json!({ "email": email });
        let _ = call_raw(
            &agent,
            "POST",
            base,
            "/api/auth/password/request",
            None,
            None,
            Some(body),
        )?;
        Ok(())
    }

    pub fn user(&self) -> &User {
        &self.user
    }

    pub fn base(&self) -> &str {
        &self.base
    }
    pub fn logout(&self) -> Result<(), SignalError> {
        self.request(
            "POST",
            "/api/auth/logout",
            Some(serde_json::json!({})),
            true,
        )?;
        Ok(())
    }

    /// 拉中继配置（GET /api/relay，Cookie 鉴权）：调用方只该告警、不该阻塞，中继只是回退手段。
    pub fn relay_config(&self) -> Result<RelayConfig, SignalError> {
        let resp = self.request("GET", "/api/relay", None, false)?;
        RelayConfig::from_json(&resp)
    }

    /// 拉取按账号 ACL 下发的中继目录（GET /api/relays）：服务端回 404 时转成空列表，调用方回落单配置接口。
    pub fn relays(&self) -> Result<Vec<RelayInfo>, SignalError> {
        match self.request("GET", "/api/relays", None, false) {
            Ok(resp) => {
                let list = resp
                    .get("relays")
                    .cloned()
                    .ok_or_else(|| SignalError::Decode("响应里没有 relays".into()))?;
                serde_json::from_value(list)
                    .map_err(|e| SignalError::Decode(format!("中继目录解析失败：{e}")))
            }
            Err(SignalError::Api { status: 404, .. }) => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    }

    pub fn devices(&self) -> Result<Vec<Device>, SignalError> {
        let resp = self.request("GET", "/api/devices", None, false)?;
        let list = resp
            .get("devices")
            .cloned()
            .ok_or_else(|| SignalError::Decode("响应里没有 devices".into()))?;
        serde_json::from_value(list).map_err(|e| SignalError::Decode(e.to_string()))
    }

    /// 账号设备表的一页（GET /api/account/devices，Cookie 鉴权）：分页、带吊销态与公钥指纹，但不给可拨地址；
    /// 翻页由 `account::list_account_devices` 负责。`include_revoked=false` 时只列未吊销设备，默认含已吊销。
    pub fn account_device_page(
        &self,
        page: u32,
        page_size: u32,
        include_revoked: bool,
    ) -> Result<AccountDevicePage, SignalError> {
        // 参数全部夹紧再说：服务端也会夹紧，但请求里带上 page=0/pageSize=0 只会让日志难读。
        let path = format!(
            "/api/account/devices?page={}&pageSize={}&includeRevoked={}",
            page.max(1),
            page_size.max(1),
            if include_revoked { 1 } else { 0 }
        );
        let resp = self.request("GET", &path, None, false)?;
        serde_json::from_value(resp)
            .map_err(|e| SignalError::Decode(format!("账号设备表解析失败：{e}")))
    }

    /// 单台设备（GET /api/devices/{id}）：拿「能不能拨、拨哪里」。
    /// 已吊销与不属于自己都回 404 device_not_found（不区分，避免泄露存在性），调用方据实说「暂无可拨地址」。
    pub fn device(&self, id: &str) -> Result<Device, SignalError> {
        let resp = self.request("GET", &format!("/api/devices/{}", id.trim()), None, false)?;
        parse_field(&resp, "device")
    }

    pub fn add_device(&self, name: &str, public_key: &[u8; 32]) -> Result<Device, SignalError> {
        let body = serde_json::json!({
            "name": name,
            "pubkey": encode_b64(public_key),
        });
        let resp = self.request("POST", "/api/devices", Some(body), true)?;
        parse_field(&resp, "device")
    }

    pub fn rename_device(&self, id: &str, name: &str) -> Result<Device, SignalError> {
        let body = serde_json::json!({ "name": name });
        let resp = self.request("PATCH", &format!("/api/devices/{id}"), Some(body), true)?;
        parse_field(&resp, "device")
    }

    pub fn revoke_device(&self, id: &str) -> Result<(), SignalError> {
        self.request("DELETE", &format!("/api/devices/{id}"), None, true)?;
        Ok(())
    }

    pub fn bind_device_session(&self, id: &str) -> Result<(), SignalError> {
        self.request(
            "POST",
            &format!("/api/devices/{id}/login-session"),
            None,
            true,
        )?;
        Ok(())
    }

    pub fn create_session(&self, req: &NewSession) -> Result<Session, SignalError> {
        let body = serde_json::to_value(req).map_err(|e| SignalError::Decode(e.to_string()))?;
        let resp = self.request("POST", "/api/sessions", Some(body), true)?;
        parse_field(&resp, "session")
    }

    pub fn session(&self, id: &str) -> Result<Session, SignalError> {
        let resp = self.request("GET", &format!("/api/sessions/{id}"), None, false)?;
        parse_field(&resp, "session")
    }
    /// 目标设备应答。answer 是不透明载荷（base64），candidates 是目标方候选地址。
    pub fn answer_session(
        &self,
        id: &str,
        device_id: &str,
        answer_b64: &str,
        candidates: &[String],
    ) -> Result<Session, SignalError> {
        let body = serde_json::json!({
            "deviceId": device_id,
            "answer": answer_b64,
            "candidates": candidates,
        });
        let resp = self.request(
            "POST",
            &format!("/api/sessions/{id}/answer"),
            Some(body),
            true,
        )?;
        parse_field(&resp, "session")
    }

    /// 任一方关闭会话（重复关闭是幂等的）。
    pub fn close_session(&self, id: &str) -> Result<Session, SignalError> {
        let resp = self.request("DELETE", &format!("/api/sessions/{id}"), None, true)?;
        parse_field(&resp, "session")
    }

    /// 打开设备长连接（账号模式下收会话通知用）。
    pub fn open_socket(&self, device_id: &str) -> Result<DeviceSocket, SignalError> {
        DeviceSocket::connect(&self.base, &self.token, device_id)
    }

    /// 发一次请求并解析成 JSON 对象。
    fn request(
        &self,
        method: &str,
        path: &str,
        body: Option<serde_json::Value>,
        csrf: bool,
    ) -> Result<serde_json::Value, SignalError> {
        let token = Some(self.token.as_str());
        let csrf_token = if csrf { Some(self.csrf.as_str()) } else { None };
        let (resp, _) = call_raw(
            &self.agent,
            method,
            &self.base,
            path,
            token,
            csrf_token,
            body,
        )?;
        Ok(resp)
    }
}
fn new_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()
}

pub fn encode_b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

pub fn decode_b64(text: &str) -> Result<Vec<u8>, SignalError> {
    base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .map_err(|e| SignalError::Decode(format!("base64 解码失败: {e}")))
}

pub fn public_key_from_base64(text: &str) -> Option<[u8; 32]> {
    let bytes = decode_b64(text).ok()?;
    <[u8; 32]>::try_from(bytes.as_slice()).ok()
}

fn parse_field<T: serde::de::DeserializeOwned>(
    resp: &serde_json::Value,
    field: &str,
) -> Result<T, SignalError> {
    let value = resp
        .get(field)
        .cloned()
        .ok_or_else(|| SignalError::Decode(format!("响应里没有 {field}")))?;
    serde_json::from_value(value).map_err(|e| SignalError::Decode(e.to_string()))
}

/// 从 Set-Cookie 里抠出会话令牌。只看名字匹配的那个 Cookie。
fn extract_session_cookie(headers: &[(String, String)]) -> Option<String> {
    for (name, value) in headers {
        if !name.eq_ignore_ascii_case("set-cookie") {
            continue;
        }
        for part in value.split(";") {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix("orm_session=") {
                if !rest.is_empty() {
                    return Some(rest.to_string());
                }
            }
        }
    }
    None
}
/// 真正发请求。返回（JSON 正文, 响应头）。
#[allow(clippy::too_many_arguments)]
fn call_raw(
    agent: &ureq::Agent,
    method: &str,
    base: &str,
    path: &str,
    token: Option<&str>,
    csrf: Option<&str>,
    body: Option<serde_json::Value>,
) -> Result<(serde_json::Value, Vec<(String, String)>), SignalError> {
    let url = format!("{}{}", base.trim_end_matches("/"), path);
    let mut req = agent.request(method, &url);
    if let Some(token) = token {
        req = req.set("Cookie", &format!("orm_session={token}"));
    }
    if let Some(csrf) = csrf {
        req = req.set("X-CSRF-Token", csrf);
    }
    let result = match body {
        Some(json) => req.send_json(json),
        None => req.call(),
    };
    let resp = match result {
        Ok(resp) => resp,
        Err(ureq::Error::Status(status, resp)) => {
            // 服务端的错误体是 {ok:false,error,message}，解析出来原样带给上层。
            let body: serde_json::Value = resp.into_json().unwrap_or(serde_json::Value::Null);
            let code = body
                .get("error")
                .and_then(|v| v.as_str())
                .unwrap_or("http_error")
                .to_string();
            let message = body
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("服务器拒绝了请求")
                .to_string();
            let retry_after_seconds = body
                .get("retryAfterSeconds")
                .and_then(|v| v.as_u64())
                .map(|v| v as u32);
            return Err(SignalError::Api {
                status,
                code,
                message,
                retry_after_seconds,
            });
        }
        Err(err) => return Err(SignalError::Transport(err.to_string())),
    };
    let status = resp.status();
    let headers: Vec<(String, String)> = resp
        .headers_names()
        .into_iter()
        .filter_map(|name| resp.header(&name).map(|value| (name, value.to_string())))
        .collect();
    if status == 204 {
        return Ok((serde_json::Value::Object(Default::default()), headers));
    }
    let value: serde_json::Value = resp
        .into_json()
        .map_err(|e| SignalError::Decode(format!("响应不是 JSON: {e}")))?;
    Ok((value, headers))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_public_key_roundtrips() {
        let key = [7u8; 32];
        let encoded = encode_b64(&key);
        assert_eq!(public_key_from_base64(&encoded), Some(key));
    }

    #[test]
    fn wrong_length_public_key_is_rejected() {
        assert_eq!(public_key_from_base64(&encode_b64(&[1u8; 31])), None);
        assert_eq!(public_key_from_base64("not base64 at all!"), None);
    }

    #[test]
    fn device_accepts_endpoint_key_variants() {
        // 服务端 E 正在加字段：三种 addr 键名、三种 endpoints 键名都要认。
        for key in ["addr", "last_addr", "lastAddr"] {
            let mut json = base_device_json();
            json.as_object_mut().expect("对象").remove("addr");
            json[key] = serde_json::json!("a:1");
            let device: Device = serde_json::from_value(json).expect(key);
            assert_eq!(device.addr.as_deref(), Some("a:1"), "键名 {key}");
        }
        for key in ["endpoints", "candidates", "addrs"] {
            let mut json = base_device_json();
            json.as_object_mut().expect("对象").remove("endpoints");
            json[key] = serde_json::json!(["203.0.113.9:9700", " 203.0.113.10:9700 "]);
            let device: Device = serde_json::from_value(json).expect(key);
            assert_eq!(device.endpoints.len(), 2, "键名 {key}");
        }
    }

    #[test]
    fn device_accepts_server_addr_and_legacy_last_addr_together() {
        // 服务端 E 的形状：addr 与 last_addr 同时出现，不能报 duplicate field。
        let mut json = base_device_json();
        json["addr"] = serde_json::json!("203.0.113.9:9700");
        json["last_addr"] = serde_json::json!("203.0.113.9:9700");
        json["endpoints"] = serde_json::json!(["203.0.113.9:9700", "203.0.113.10:9700"]);
        let device: Device = serde_json::from_value(json).expect("两种键并存");
        assert_eq!(device.addr.as_deref(), Some("203.0.113.9:9700"));
        assert_eq!(device.endpoints.len(), 2);

        // 只有兼容别名时也要取到。
        let mut json = base_device_json();
        json.as_object_mut().expect("对象").remove("addr");
        json["last_addr"] = serde_json::json!("198.51.100.7:9700");
        let device: Device = serde_json::from_value(json).expect("只有 last_addr");
        assert_eq!(device.addr.as_deref(), Some("198.51.100.7:9700"));
    }

    #[test]
    fn device_endpoints_tolerate_null_and_junk_items() {
        let mut json = base_device_json();
        json["endpoints"] = serde_json::Value::Null;
        let device: Device = serde_json::from_value(json.clone()).expect("null 当成没有");
        assert!(device.endpoints.is_empty());

        json["endpoints"] = serde_json::json!(["ok:1", 42, null, {"x": 1}]);
        let device: Device = serde_json::from_value(json).expect("坏条目跳过而不是整体失败");
        assert_eq!(device.endpoints, vec!["ok:1".to_string()]);
    }

    fn base_device_json() -> serde_json::Value {
        serde_json::json!({
            "id": "d1",
            "name": "工位主机",
            "pubkey": encode_b64(&[7u8; 32]),
            "createdAt": 1,
            "lastSeen": null,
            "online": true,
            "addr": null,
            "endpoints": [],
        })
    }

    #[test]
    fn restored_session_keeps_token_out_of_debug() {
        let user = User {
            id: "u1".into(),
            email: "u@example.com".into(),
        };
        let client =
            SignalClient::from_session("http://127.0.0.1:8799/", "tok-secret", "csrf-secret", user);
        assert_eq!(client.base(), "http://127.0.0.1:8799");
        assert_eq!(client.session_token(), "tok-secret");
        assert_eq!(client.session_csrf(), "csrf-secret");
        let debug = format!("{client:?}");
        assert!(
            !debug.contains("tok-secret"),
            "Debug 泄露了 Cookie: {debug}"
        );
        assert!(!debug.contains("csrf-secret"), "Debug 泄露了 CSRF: {debug}");
    }

    #[test]
    fn session_decodes_short_lived_relay() {
        let session: super::Session = serde_json::from_value(serde_json::json!({
            "id": "s1",
            "state": "waiting",
            "initiatorDeviceId": "a",
            "targetDeviceId": "b",
            "candidates": [],
            "relay": {
                "id": "r1",
                "name": "edge",
                "mode": "vps",
                "url": "relay.example:9802",
                "addr": "203.0.113.7:9802",
                "room": "s-abc",
                "token": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                "expiresAt": 1700000000000i64
            },
            "createdAt": 1,
            "deadline": 2,
            "ttlSeconds": 300
        }))
        .unwrap();
        let relay = session.relay.expect("relay 字段应解码");
        assert_eq!(relay.room, "s-abc");
        assert_eq!(relay.expires_at, Some(1700000000000));
        assert!(relay.token.is_some());
        let debug = format!("{relay:?}");
        assert!(
            debug.contains("has_token: true"),
            "Debug 应说明有凭据: {debug}"
        );
        assert!(
            !debug.contains("0123456789abcdef"),
            "Debug 不能打印短期 token: {debug}"
        );
    }

    #[test]
    fn session_decodes_answer_fields() {
        let json = serde_json::json!({
            "id": "s1",
            "state": "answered",
            "initiatorDeviceId": "a",
            "targetDeviceId": "b",
            "candidates": ["udp:1.2.3.4:5000"],
            "offer": encode_b64(b"offer-bytes"),
            "answer": encode_b64(b"answer-bytes"),
            "answerCandidates": ["udp:5.6.7.8:6000"],
            "createdAt": 1,
            "deadline": 2,
            "ttlSeconds": 45,
        });
        let session: Session = serde_json::from_value(json).expect("decode session");
        assert_eq!(session.state, SessionState::Answered);
        assert_eq!(
            session.offer_bytes().as_deref(),
            Some(b"offer-bytes".as_slice())
        );
        assert_eq!(
            session.answer_bytes().as_deref(),
            Some(b"answer-bytes".as_slice())
        );
        assert_eq!(session.answer_candidates.unwrap().len(), 1);
    }

    #[test]
    fn closed_session_without_payload_decodes() {
        let json = serde_json::json!({
            "id": "s2",
            "state": "closed",
            "initiatorDeviceId": "a",
            "targetDeviceId": "b",
            "candidates": [],
            "createdAt": 1,
            "deadline": 2,
            "ttlSeconds": 60,
        });
        let session: Session = serde_json::from_value(json).expect("decode session");
        assert_eq!(session.state, SessionState::Closed);
        assert!(session.offer_bytes().is_none());
    }

    #[test]
    fn relay_config_parses_all_three_modes() {
        let off = serde_json::json!({"mode":"off","relay":null});
        assert_eq!(RelayConfig::from_json(&off).unwrap(), RelayConfig::Off);

        let vps = serde_json::json!({
            "mode":"vps",
            "relay":{"url":"relay.example.com:9802","addr":"203.0.113.7:9802"}
        });
        assert_eq!(
            RelayConfig::from_json(&vps).unwrap(),
            RelayConfig::Vps {
                url: "relay.example.com:9802".into(),
                addr: "203.0.113.7:9802".into(),
            }
        );

        let turn = serde_json::json!({
            "mode":"turn",
            "iceServers":{
                "urls":["stun:stun.cloudflare.com:3478","turn:turn.cloudflare.com:3478?transport=udp"],
                "username":"user-token",
                "credential":"secret-credential"
            },
            "expiresAt":1795709626336i64
        });
        let parsed = RelayConfig::from_json(&turn).unwrap();
        match &parsed {
            RelayConfig::Turn {
                ice_servers,
                expires_at,
            } => {
                assert_eq!(*expires_at, 1795709626336);
                assert_eq!(ice_servers.urls.len(), 2);
                assert_eq!(ice_servers.username.as_deref(), Some("user-token"));
            }
            other => panic!("应解析成 Turn: {other:?}"),
        }
        // 凭据绝不能出现在 Debug 输出里：日志与报错都可能随手打印它。
        let debug = format!("{parsed:?}");
        assert!(
            !debug.contains("secret-credential"),
            "Debug 泄露了凭据: {debug}"
        );
        assert!(!debug.contains("user-token"), "Debug 泄露了用户名: {debug}");
    }

    #[test]
    fn relay_config_keeps_unknown_mode_and_rejects_missing_fields() {
        let future = serde_json::json!({"mode":"webrtc","whatever":1});
        assert_eq!(
            RelayConfig::from_json(&future).unwrap(),
            RelayConfig::Unknown {
                mode: "webrtc".into()
            }
        );
        assert_eq!(
            RelayConfig::from_json(&serde_json::json!({"relay":null}))
                .unwrap_err()
                .code(),
            "decode"
        );
        assert_eq!(
            RelayConfig::from_json(&serde_json::json!({"mode":"vps","relay":{}}))
                .unwrap_err()
                .code(),
            "decode"
        );
        assert_eq!(
            RelayConfig::from_json(&serde_json::json!({"mode":"turn","iceServers":{"urls":[]}}))
                .unwrap_err()
                .code(),
            "decode"
        );
    }

    #[test]
    fn session_cookie_is_extracted() {
        let headers = vec![
            ("content-type".to_string(), "application/json".to_string()),
            (
                "set-cookie".to_string(),
                "orm_session=abc123; Path=/; Max-Age=3600; HttpOnly; Secure; SameSite=Lax"
                    .to_string(),
            ),
        ];
        assert_eq!(extract_session_cookie(&headers).as_deref(), Some("abc123"));
        assert_eq!(extract_session_cookie(&[]), None);
    }

    #[test]
    fn api_error_keeps_code_and_retry_hint() {
        let err = SignalError::Api {
            status: 429,
            code: "rate_limited".to_string(),
            message: "太频繁".to_string(),
            retry_after_seconds: Some(12),
        };
        assert_eq!(err.code(), "rate_limited");
        assert_eq!(err.retry_after_seconds(), Some(12));
        assert_eq!(err.to_string(), "太频繁");
    }

    #[test]
    fn transport_error_has_display_text() {
        let err = SignalError::Transport("dns failure".to_string());
        assert_eq!(err.code(), "transport");
        assert!(err.to_string().contains("dns failure"));
    }

    /// 契约样例：服务端发 camelCase，信号层不能按 snake_case 猜，也不能少收 revoked/email/指纹。
    #[test]
    fn account_device_page_parses_documented_shape() {
        let body = serde_json::json!({
            "ok": true,
            "scope": "self",
            "devices": [{
                "id": "3f0c9a52-0000-4000-8000-000000000001",
                "name": "工作机",
                "pubkeyFingerprint": "sha256:9f2c1a",
                "createdAt": 1795690000000i64,
                "lastSeen": 1795690100000i64,
                "online": true,
                "revoked": false,
                "revokedAt": null,
                "email": "dev@hrafnspan.local"
            }, {
                "id": "3f0c9a52-0000-4000-8000-000000000002",
                "name": "旧机器",
                "pubkeyFingerprint": "sha256:aa00bb",
                "createdAt": 1795680000000i64,
                "lastSeen": null,
                "online": false,
                "revoked": true,
                "revokedAt": 1795690200000i64,
                "email": null
            }],
            "page": 1,
            "pageSize": 50,
            "total": 2,
            "hasMore": false
        });
        let page: AccountDevicePage = serde_json::from_value(body).expect("契约样例必须能解析");
        assert_eq!(page.scope, "self");
        assert_eq!(page.page, 1);
        assert_eq!(page.page_size, 50);
        assert_eq!(page.total, 2);
        assert!(!page.has_more);
        assert_eq!(page.devices.len(), 2);
        assert_eq!(page.devices[0].pubkey_fingerprint, "sha256:9f2c1a");
        assert_eq!(page.devices[0].last_seen, Some(1795690100000));
        assert!(!page.devices[0].revoked);
        assert_eq!(
            page.devices[0].email.as_deref(),
            Some("dev@hrafnspan.local")
        );
        // 已吊销设备也在表里（这正是这张表存在的理由之一），吊销时间必须收得到。
        assert!(page.devices[1].revoked);
        assert_eq!(page.devices[1].revoked_at, Some(1795690200000));
        assert_eq!(page.devices[1].last_seen, None);
        assert_eq!(page.devices[1].email, None);
    }
    #[test]
    fn relay_directory_item_decodes_with_optional_token() {
        let relay: RelayInfo = serde_json::from_value(serde_json::json!({
            "id": "5d0f",
            "name": "华东中转",
            "mode": "vps",
            "url": "relay.example.com:9802",
            "addr": " 203.0.113.7:9802 ",
            "token": "0123456789abcdef",
            "priority": 50,
            "region": "ap-east"
        }))
        .expect("目录项");
        assert_eq!(
            relay.vps_endpoint(),
            Some(("203.0.113.7:9802", Some("0123456789abcdef")))
        );
        assert_eq!(relay.priority, 50);
        assert_eq!(relay.region.as_deref(), Some("ap-east"));

        // 无 token / 缺字段都要能解析，客户端不能因为少一个字段就整份目录失败。
        let plain: RelayInfo = serde_json::from_value(serde_json::json!({
            "id": "legacy",
            "name": "默认中继",
            "mode": "vps",
            "url": "relay.example.com:9802",
            "addr": "203.0.113.7:9802"
        }))
        .expect("无 token 目录项");
        assert_eq!(plain.vps_endpoint(), Some(("203.0.113.7:9802", None)));
        assert_eq!(plain.priority, 0);

        // TURN/未知模式不能被当成可拨地址。
        let turn: RelayInfo = serde_json::from_value(serde_json::json!({
            "id": "turn",
            "name": "TURN",
            "mode": "turn",
            "url": "turn.example.com:3478",
            "addr": "203.0.113.8:3478"
        }))
        .expect("TURN 目录项");
        assert_eq!(turn.vps_endpoint(), None);
    }
}
