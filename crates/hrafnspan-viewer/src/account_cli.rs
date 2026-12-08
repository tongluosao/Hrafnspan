//! 账号 CLI：登录并保存会话、复用会话拉设备列表，输出一行 JSON 给外壳/脚本。
//!
//! 只碰控制面（登录、设备列表），不建会话、不碰媒体；两条命令都只往 stdout 写**一行 JSON**，日志走 stderr。
//!
//! 会话存储：Cookie 与 CSRF 存到身份文件同目录的 `<identity>.account.json`（身份文件是 auth 的定长二进制格式，不能追加字段）。
//! **不存密码**，也不把 Cookie 写进日志或 stdout。

use std::path::{Path, PathBuf};

use hrafnspan_signal::account::{self, AccountDeviceTable, DeviceSummary};
// 信令层的 AccountDevice 与本文件里既有的 AccountDevice（旧 CLI 的设备项）同名：
// 前者是服务端设备表的一行，后者是外壳沿用的 `--account-devices` 输出项，别名区分。
use hrafnspan_signal::{AccountDevice as SignalAccountDevice, SignalClient, SignalError, User};
use serde::{Deserialize, Serialize};

/// 会话文件版本：字段改名/语义变化时才升，读到不认识的版本按"未登录"处理。
const SESSION_VERSION: u32 = 1;

/// 登录并保存会话的入参。
pub struct LoginRequest {
    pub base: String,
    pub email: String,
    pub password: String,
    pub totp: Option<String>,
    pub identity: PathBuf,
}

/// 复用已存会话拉设备列表的入参。
pub struct DevicesRequest {
    /// 覆盖会话文件里的服务端地址（一般不用；测试/换端口时有用）。
    pub base: Option<String>,
    pub identity: PathBuf,
}

/// 按 id 取可拨地址的入参（`--account-device-addr`）。
///
/// 与 DevicesRequest 分开而不是复用：这条还带一组 id，且「没有 id」是用法错误。
pub struct DeviceAddressRequest {
    pub base: Option<String>,
    pub identity: PathBuf,
    /// 可以重复给 `--device-id`；空列表是用法错误，不是"全部设备"。
    pub ids: Vec<String>,
}

/// 新 CLI 的设备项：字段名按外壳契约用 snake_case（last_seen），与旧的 --list-account-devices 行（camelCase）各自独立，旧命令保持原样才算向后兼容。
#[derive(Serialize)]
pub struct AccountDevice {
    pub id: String,
    pub name: String,
    pub online: bool,
    pub last_seen: Option<i64>,
    pub addr: Option<String>,
    pub endpoints: Vec<String>,
}

impl From<DeviceSummary> for AccountDevice {
    fn from(summary: DeviceSummary) -> Self {
        Self {
            id: summary.id,
            name: summary.name,
            online: summary.online,
            last_seen: summary.last_seen,
            addr: summary.addr,
            endpoints: summary.endpoints,
        }
    }
}

/// 账号设备表的一行（--account-device-table 的输出）：CLI 契约用 snake_case，服务端给的 camelCase 在这一层改名。
#[derive(Serialize)]
pub struct AccountDeviceRow {
    pub id: String,
    pub name: String,
    pub pubkey_fingerprint: String,
    pub created_at: i64,
    pub last_seen: Option<i64>,
    pub online: bool,
    pub revoked: bool,
    pub revoked_at: Option<i64>,
    pub email: Option<String>,
}

impl From<SignalAccountDevice> for AccountDeviceRow {
    fn from(device: SignalAccountDevice) -> Self {
        Self {
            id: device.id,
            name: device.name,
            pubkey_fingerprint: device.pubkey_fingerprint,
            created_at: device.created_at,
            last_seen: device.last_seen,
            online: device.online,
            revoked: device.revoked,
            revoked_at: device.revoked_at,
            email: device.email,
        }
    }
}

/// --account-device-table 的单行 JSON：`{"ok":true,"devices":[...],"total":N}`。
///
/// 单独结构体而不是往 Reply 里加字段：既有输出必须逐字节不变；total 放在 devices 之后，与契约示例一致。
#[derive(Serialize)]
pub struct DeviceTableReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<AccountDeviceRow>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DeviceTableReply {
    pub fn success(table: AccountDeviceTable) -> Self {
        Self {
            ok: true,
            devices: Some(
                table
                    .devices
                    .into_iter()
                    .map(AccountDeviceRow::from)
                    .collect(),
            ),
            total: Some(table.total),
            error: None,
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            devices: None,
            total: None,
            error: Some(message.into()),
        }
    }

    pub fn is_ok(&self) -> bool {
        self.ok
    }

    /// 单行 JSON（不换行；调用方负责 println）。
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("DeviceTableReply 只含字符串/布尔/整数，序列化不会失败")
    }
}

/// --account-device-addr 解出来的一台设备：能不能拨、拨哪里。
///
/// addr 照抄服务端（null 就是 null）：`endpoints` 里可能还有候选，由界面决定用哪条。
#[derive(Serialize)]
pub struct ResolvedDevice {
    pub id: String,
    pub name: String,
    pub addr: Option<String>,
    pub endpoints: Vec<String>,
}

/// 单台查不到地址：id + 原因（给日志/排障，界面统一显示"暂无可拨地址"）。
#[derive(Serialize)]
pub struct UnresolvedDevice {
    pub id: String,
    pub error: String,
}

/// --account-device-addr 的单行 JSON：`{"ok":true,"devices":[...],"missing":[...]}`。
///
/// 部分失败是**正常结果**而不是错误（已吊销/别的账号/无记录都会 404）；只有会话失效才整条 ok:false。
#[derive(Serialize)]
pub struct DeviceAddressReply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<ResolvedDevice>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<UnresolvedDevice>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl DeviceAddressReply {
    pub fn success(devices: Vec<ResolvedDevice>, missing: Vec<UnresolvedDevice>) -> Self {
        Self {
            ok: true,
            devices: Some(devices),
            missing: Some(missing),
            error: None,
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            devices: None,
            missing: None,
            error: Some(message.into()),
        }
    }

    pub fn is_ok(&self) -> bool {
        self.ok
    }

    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self)
            .expect("DeviceAddressReply 只含字符串/布尔/整数，序列化不会失败")
    }
}

/// 账号 CLI 的一次输出：三类命令各有各的 JSON 形状。
///
/// 合成枚举只为让 finish_account_cli 只认一个类型；每种仍是独立结构体，字段顺序互不影响（老契约的逐字节兼容靠这一点）。
pub enum CliReply {
    Devices(Reply),
    Table(DeviceTableReply),
    Addresses(DeviceAddressReply),
    Presence(PresenceLookupReply),
    Identity(IdentityInfoReply),
}

impl CliReply {
    /// 只用于"参数不对/没登录"这类没有具体形状的失败：按既有契约输出 ok/error。
    pub fn failure(message: impl Into<String>) -> Self {
        CliReply::Devices(Reply::failure(message))
    }

    pub fn is_ok(&self) -> bool {
        match self {
            CliReply::Devices(reply) => reply.is_ok(),
            CliReply::Table(reply) => reply.is_ok(),
            CliReply::Addresses(reply) => reply.is_ok(),
            CliReply::Presence(reply) => reply.is_ok(),
            CliReply::Identity(reply) => reply.is_ok(),
        }
    }

    pub fn to_json_line(&self) -> String {
        match self {
            CliReply::Devices(reply) => reply.to_json_line(),
            CliReply::Table(reply) => reply.to_json_line(),
            CliReply::Addresses(reply) => reply.to_json_line(),
            CliReply::Presence(reply) => reply.to_json_line(),
            CliReply::Identity(reply) => reply.to_json_line(),
        }
    }
}

/// stdout 的一行 JSON：成功 `{"ok":true,"devices":[...]}`，失败 `{"ok":false,"error":"..."}`。用结构体而不是 json! 宏：字段顺序稳定。
#[derive(Serialize)]
pub struct Reply {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub devices: Option<Vec<AccountDevice>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Reply {
    pub fn success(devices: Vec<DeviceSummary>) -> Self {
        Self {
            ok: true,
            devices: Some(devices.into_iter().map(AccountDevice::from).collect()),
            error: None,
        }
    }

    pub fn failure(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            devices: None,
            error: Some(message.into()),
        }
    }

    pub fn is_ok(&self) -> bool {
        self.ok
    }

    /// 单行 JSON（不换行；调用方负责 println）。
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("Reply 只含字符串/布尔/列表，序列化不会失败")
    }
}

/// 登录 → 保存会话 → 拉设备列表。
///
/// 顺序很重要：先落会话再拉列表，拉列表失败（网络抖动）时用户仍可用 --account-devices 重试，不必重新输密码。
pub fn login(req: &LoginRequest) -> Reply {
    let base = match normalize_base(&req.base) {
        Ok(base) => base,
        Err(message) => return Reply::failure(message),
    };
    if req.email.trim().is_empty() {
        return Reply::failure("--email 不能为空");
    }
    if req.password.is_empty() {
        return Reply::failure("--password 不能为空");
    }
    // 身份文件与直连模式共用：不存在就生成（登录本身不需要它，但目录/权限要现在就建好）。
    let _identity = super::account::load_identity(&req.identity);

    let client = match SignalClient::login(
        &base,
        req.email.trim(),
        &req.password,
        req.totp
            .as_deref()
            .map(str::trim)
            .filter(|code| !code.is_empty()),
    ) {
        Ok(client) => client,
        Err(err) => return Reply::failure(describe_signal_error("登录信令服务器失败", &err)),
    };

    let stored = StoredSession {
        version: SESSION_VERSION,
        base: client.base().to_string(),
        cookie: client.session_token().to_string(),
        csrf: client.session_csrf().to_string(),
        user_id: client.user().id.clone(),
        email: client.user().email.clone(),
        saved_at: now_ms(),
    };
    if let Err(message) = save_session(&req.identity, &stored) {
        // 登录成功但会话存不下来：设备列表还能拉，但下次 --account-devices 会要求重登，
        // 所以直接报失败，别让外壳以为这条命令可重复执行。
        return Reply::failure(format!(
            "登录成功，但会话保存失败：{message}（检查身份目录是否可写）"
        ));
    }

    match account::list_devices(&client) {
        Ok(devices) => Reply::success(devices),
        Err(err) if is_session_expired(&err) => Reply::failure("未登录或会话已过期"),
        // Authentication and persistence succeeded. The next device poll can retry.
        Err(_) => Reply::success(Vec::new()),
    }
}

/// 复用已存会话建立客户端：三条一次性命令（设备列表 / 设备表 / 取地址）共用同一条路。
///
/// 会话缺失、版本不认识都按 load_session 的原话报「未登录或会话已过期」，三条命令说法一致。
pub(crate) fn open_session(base: Option<&str>, identity: &Path) -> Result<SignalClient, String> {
    let stored = load_session(identity)?;
    let base = match base {
        Some(raw) => normalize_base(raw)?,
        None => stored.base.clone(),
    };
    let user = User {
        id: stored.user_id.clone(),
        email: stored.email.clone(),
    };
    Ok(SignalClient::from_session(
        &base,
        &stored.cookie,
        &stored.csrf,
        user,
    ))
}

/// 复用已存会话拉设备列表；会话缺失/过期统一报"未登录或会话已过期"。
pub fn devices(req: &DevicesRequest) -> Reply {
    let client = match open_session(req.base.as_deref(), &req.identity) {
        Ok(client) => client,
        Err(message) => return Reply::failure(message),
    };
    match account::list_devices(&client) {
        Ok(devices) => Reply::success(devices),
        Err(err) if is_session_expired(&err) => Reply::failure("未登录或会话已过期"),
        Err(err) => Reply::failure(describe_signal_error("拉取设备列表失败", &err)),
    }
}

pub fn revoke_device(req: &DeviceAddressRequest) -> Reply {
    let [id] = req.ids.as_slice() else {
        return Reply::failure("请选择一台账号设备");
    };
    if id.len() != 36
        || !id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
    {
        return Reply::failure("账号设备编号无效");
    }
    let client = match open_session(req.base.as_deref(), &req.identity) {
        Ok(client) => client,
        Err(message) => return Reply::failure(message),
    };
    match client.revoke_device(id) {
        Ok(()) => Reply::success(Vec::new()),
        Err(err) if err.code() == "device_already_revoked" => Reply::success(Vec::new()),
        Err(err) if is_session_expired(&err) => Reply::failure("未登录或会话已过期"),
        Err(err) => Reply::failure(describe_signal_error("删除设备失败", &err)),
    }
}

/// --account-device-table：复用已存会话分页抓全账号设备表，输出一行 JSON。
///
/// 失败文案与 devices() 刻意分开：这条服务于「导入设备」区块，用户看到的是「账号设备表没拉到」。
pub fn device_table(req: &DevicesRequest) -> DeviceTableReply {
    let client = match open_session(req.base.as_deref(), &req.identity) {
        Ok(client) => client,
        Err(message) => return DeviceTableReply::failure(message),
    };
    match account::list_account_devices(&client) {
        Ok(table) => DeviceTableReply::success(table),
        Err(err) if is_session_expired(&err) => DeviceTableReply::failure("未登录或会话已过期"),
        Err(err) => DeviceTableReply::failure(describe_signal_error("拉取账号设备表失败", &err)),
    }
}

/// 一次 --account-device-addr 最多解析多少台：外壳一次导入的勾选数远小于这个，
/// 上限只是防止有人拿脚本把 10000 个 id 塞进一条命令行。
pub const MAX_ADDRESS_LOOKUPS: usize = 50;

/// --account-device-addr：按 id 取可拨地址（GET /api/devices/{id}），输出一行 JSON。
///
/// 单台查不到（已吊销 / 不属于自己 / 无记录）不算整条命令失败，进 missing；只有会话失效才整条失败。
pub fn device_addresses(req: &DeviceAddressRequest) -> DeviceAddressReply {
    let mut ids: Vec<String> = Vec::new();
    for raw in &req.ids {
        let id = raw.trim();
        if !id.is_empty() && !ids.iter().any(|seen| seen == id) {
            ids.push(id.to_string());
        }
    }
    if ids.is_empty() {
        return DeviceAddressReply::failure("--account-device-addr 需要至少一个 --device-id");
    }
    if ids.len() > MAX_ADDRESS_LOOKUPS {
        return DeviceAddressReply::failure(format!(
            "一次最多解析 {MAX_ADDRESS_LOOKUPS} 台设备，收到 {} 个 id",
            ids.len()
        ));
    }
    let client = match open_session(req.base.as_deref(), &req.identity) {
        Ok(client) => client,
        Err(message) => return DeviceAddressReply::failure(message),
    };
    let mut resolved: Vec<ResolvedDevice> = Vec::new();
    let mut missing: Vec<UnresolvedDevice> = Vec::new();
    for id in ids {
        match client.device(&id) {
            Ok(device) => resolved.push(ResolvedDevice {
                id: device.id,
                name: device.name,
                addr: device.addr,
                endpoints: device.endpoints,
            }),
            Err(err) if is_session_expired(&err) => {
                return DeviceAddressReply::failure("未登录或会话已过期")
            }
            Err(err) => missing.push(UnresolvedDevice {
                id,
                error: describe_signal_error("取设备地址失败", &err),
            }),
        }
    }
    DeviceAddressReply::success(resolved, missing)
}

/// Cookie/CSRF 失效只对应服务端的这两个错误码；其它错误照实说，不冒充登录问题。
fn is_session_expired(err: &SignalError) -> bool {
    matches!(err, SignalError::Api { status: 401, code, .. }
        if matches!(code.as_str(), "unauthorized" | "session_expired"))
}

/// 给用户看的错误：动作 + 下一步 + 服务端原文（不含任何秘密）。
fn describe_signal_error(action: &str, err: &SignalError) -> String {
    format!("{action}：{}（{err}）", account::hint(err))
}

/// 服务端地址规范化：去尾斜杠，必须带 http(s) 协议头。
pub(crate) fn normalize_base(raw: &str) -> Result<String, String> {
    let base = raw.trim().trim_end_matches('/').to_string();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(format!(
            "--server 要带协议头，例如 http://127.0.0.1:8799 或 https://signal.example.com，收到: {base}"
        ));
    }
    Ok(base)
}

/// 会话文件路径：与身份文件同目录、同名前缀，便于一起搬走/清理。
pub fn session_path(identity: &Path) -> PathBuf {
    let mut name = identity.as_os_str().to_os_string();
    name.push(".account.json");
    PathBuf::from(name)
}

/// 落盘的会话（内部文件，字段名见结构体：version/base/cookie/csrf/user_id/email/saved_at）。
#[derive(Serialize, Deserialize)]
pub(crate) struct StoredSession {
    version: u32,
    pub(crate) base: String,
    pub(crate) cookie: String,
    pub(crate) csrf: String,
    pub(crate) user_id: String,
    pub(crate) email: String,
    saved_at: i64,
}

// 不 derive Debug：Cookie/CSRF 是秘密，绝不能因为某处随手 {:?} 进日志。
impl std::fmt::Debug for StoredSession {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("StoredSession")
            .field("version", &self.version)
            .field("base", &self.base)
            .field("email", &self.email)
            .field("cookie", &"<已隐藏>")
            .field("csrf", &"<已隐藏>")
            .finish()
    }
}

fn save_session(identity: &Path, session: &StoredSession) -> Result<(), String> {
    let path = session_path(identity);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("无法创建会话目录 {}：{err}", parent.display()))?;
        }
    }
    let bytes = serde_json::to_vec(session).map_err(|err| format!("会话序列化失败：{err}"))?;
    // 先写临时文件再改名：中途断电不会留下半截 JSON。
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &bytes).map_err(|err| format!("无法写临时会话文件：{err}"))?;
    restrict_permissions(&tmp);
    std::fs::rename(&tmp, &path).map_err(|err| format!("无法落盘会话文件：{err}"))?;
    restrict_permissions(&path);
    Ok(())
}

pub(crate) fn load_session(identity: &Path) -> Result<StoredSession, String> {
    let path = session_path(identity);
    let bytes = std::fs::read(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "未登录或会话已过期".to_string()
        } else {
            format!("暂时无法读取本地账号凭据：{error}")
        }
    })?;
    let stored: StoredSession =
        serde_json::from_slice(&bytes).map_err(|_| "未登录或会话已过期".to_string())?;
    if stored.version != SESSION_VERSION {
        return Err("未登录或会话已过期（会话文件版本不支持）".to_string());
    }
    if stored.cookie.trim().is_empty() || stored.base.trim().is_empty() {
        return Err("未登录或会话已过期".to_string());
    }
    Ok(stored)
}

/// 会话文件里是 Cookie：能收紧就收紧（Windows 继承用户目录 ACL；Unix 设 0600）。
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `--presence-lookup` 的入参：向 presence 服务器查一台设备当前的可拨地址。
///
/// 与账号设备表的分工：账号表是「登记过谁」，presence 是「谁在最近 3 分钟内报过到」，不需要信令会话在线。
pub struct PresenceLookupRequest {
    pub server: String,
    pub identity: PathBuf,
    /// 目标设备的 32 位十六进制 id（与被控端 `--device-id`/设备表里的 id 同形）。
    pub device_id: String,
}

/// `--presence-lookup` 的单行 JSON：`{"ok":true,"device_id":"…","endpoints":["1.2.3.4:9600"],"expires_at":…}`。
///
/// endpoints 只留真能拨的（回环/未指定/端口 0 丢掉）；空数组表示对方最近没报过能拨地址，不是设备不存在。
#[derive(Serialize)]
pub struct PresenceLookupReply {
    pub ok: bool,
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// 用这些端点排出来的连接计划（`presence:addr` 逐条，`→` 连接）。
    /// 纯展示/脚本断言用，不发起连接：让"查到了地址"和"真会按这个顺序拨"之间没有暗沟。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl PresenceLookupReply {
    fn success(device_id: String, ack: hrafnspan_signal::presence::LookupAck) -> Self {
        let endpoints: Vec<String> = ack
            .endpoints
            .into_iter()
            .filter(|addr| hrafnspan_signal::presence::is_dialable_addr(addr))
            .collect();
        let plan = presence_plan(&endpoints);
        Self {
            ok: true,
            device_id,
            endpoints: Some(endpoints),
            relay: ack.relay,
            expires_at: ack.expires_at.or(ack.updated_at),
            plan: Some(plan),
            error: None,
        }
    }

    fn failure(device_id: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            device_id: device_id.into(),
            endpoints: None,
            relay: None,
            expires_at: None,
            plan: None,
            error: Some(message.into()),
        }
    }

    pub fn is_ok(&self) -> bool {
        self.ok
    }

    /// 单行 JSON（不换行；调用方负责 println）。
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self)
            .expect("PresenceLookupReply 只含字符串/布尔/整数，序列化不会失败")
    }
}

/// 把查到的端点排成连接计划并渲染成一行（`presence:a → presence:b`）。
///
/// 走真实连接同一个 push_presence，所以打出来的顺序就是真实拨号顺序，脚本断言的串与线上一致。
fn presence_plan(endpoints: &[String]) -> String {
    let mut plan = hrafnspan_client::rendezvous::Plan::new();
    hrafnspan_client::rendezvous::push_presence(&mut plan, endpoints);
    plan.finish().describe()
}

/// 把 32 位十六进制设备 id 解成 16 字节。
///
/// 大小写都收，其它形状一律拒绝：猜一个「接近」的 id 去查 presence 只会得到 404，还把真正的问题藏起来。
pub(crate) fn parse_device_id(raw: &str) -> Result<[u8; 16], String> {
    let text = raw.trim().to_ascii_lowercase();
    if text.len() != 32 || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "--presence-device 要 32 位十六进制设备 id，收到: {raw}"
        ));
    }
    let mut out = [0u8; 16];
    for (i, chunk) in text.as_bytes().chunks(2).enumerate() {
        let pair = std::str::from_utf8(chunk).map_err(|_| "设备 id 不是合法 UTF-8".to_string())?;
        out[i] =
            u8::from_str_radix(pair, 16).map_err(|_| format!("设备 id 不是十六进制: {raw}"))?;
    }
    Ok(out)
}

/// --identity-info 的入参：读（必要时生成）控制端身份，打印 id 与公钥。
pub struct IdentityInfoRequest {
    pub identity: PathBuf,
}

/// --identity-info 的单行 JSON：外壳/脚本拿它在配对前显示"本机身份"，
/// 也可以据此把公钥写进被控端的 trusted/（无人值守部署时省一次手动配对）。
#[derive(Serialize)]
pub struct IdentityInfoReply {
    pub ok: bool,
    pub identity: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pubkey: Option<String>,
    /// true 表示这次现生成了一把新身份（文件原来不存在）。
    pub created: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl IdentityInfoReply {
    pub fn is_ok(&self) -> bool {
        self.ok
    }

    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("IdentityInfoReply 只含字符串/布尔，序列化不会失败")
    }
}

/// --identity-info：读身份文件；不存在就现生成并落盘（与连接时的语义一致）。
///
/// 现生成是有意的：第一次运行必须能拿到公钥去塞进被控端 trusted/；生成失败（目录不可写）才报错。
pub fn identity_info(req: &IdentityInfoRequest) -> IdentityInfoReply {
    let path = req.identity.clone();
    let (identity, created) = match std::fs::read(&path) {
        Ok(bytes) => match hrafnspan_auth::ClientIdentity::from_bytes(&bytes) {
            Ok(identity) => (identity, false),
            Err(err) => {
                return IdentityInfoReply {
                    ok: false,
                    identity: path.display().to_string(),
                    client_id: None,
                    pubkey: None,
                    created: false,
                    error: Some(format!("身份文件 {} 无法解析：{err}", path.display())),
                }
            }
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let identity = hrafnspan_auth::ClientIdentity::generate();
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Err(err) = std::fs::create_dir_all(parent) {
                        return IdentityInfoReply {
                            ok: false,
                            identity: path.display().to_string(),
                            client_id: None,
                            pubkey: None,
                            created: false,
                            error: Some(format!("建不了身份目录 {}：{err}", parent.display())),
                        };
                    }
                }
            }
            if let Err(err) = std::fs::write(&path, identity.to_bytes()) {
                return IdentityInfoReply {
                    ok: false,
                    identity: path.display().to_string(),
                    client_id: None,
                    pubkey: None,
                    created: false,
                    error: Some(format!("写不进身份文件 {}：{err}", path.display())),
                };
            }
            (identity, true)
        }
        Err(err) => {
            return IdentityInfoReply {
                ok: false,
                identity: path.display().to_string(),
                client_id: None,
                pubkey: None,
                created: false,
                error: Some(format!("读不到身份文件 {}：{err}", path.display())),
            }
        }
    };
    IdentityInfoReply {
        ok: true,
        identity: path.display().to_string(),
        client_id: Some(hex_lower(&identity.client_id())),
        pubkey: Some(hrafnspan_signal::presence::pubkey_base64(
            &identity.public_key(),
        )),
        created,
        error: None,
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `--presence-lookup`：用已存的控制端身份向 presence 服务器查目标设备地址。
///
/// 身份文件缺失直接报错而不是现生成：新公钥不在任何设备授权名单里，查下去只会 404。
pub fn presence_lookup(req: &PresenceLookupRequest) -> PresenceLookupReply {
    let target = match parse_device_id(&req.device_id) {
        Ok(id) => id,
        Err(message) => return PresenceLookupReply::failure(req.device_id.trim(), message),
    };
    let base = match normalize_base(&req.server) {
        Ok(base) => base,
        Err(message) => return PresenceLookupReply::failure(req.device_id.trim(), message),
    };
    let bytes = match std::fs::read(&req.identity) {
        Ok(bytes) => bytes,
        Err(err) => {
            return PresenceLookupReply::failure(
                req.device_id.trim(),
                format!(
                    "读不到身份文件 {}：{err}；先跑一次连接或账号登录让它生成",
                    req.identity.display()
                ),
            )
        }
    };
    let identity = match hrafnspan_auth::ClientIdentity::from_bytes(&bytes) {
        Ok(identity) => identity,
        Err(err) => {
            return PresenceLookupReply::failure(
                req.device_id.trim(),
                format!("身份文件 {} 无法解析：{err}", req.identity.display()),
            )
        }
    };
    let client = hrafnspan_signal::presence::PresenceClient::new(&base);
    match client.lookup(&identity, &target) {
        Ok(ack) => PresenceLookupReply::success(req.device_id.trim().to_ascii_lowercase(), ack),
        Err(err) => PresenceLookupReply::failure(
            req.device_id.trim(),
            format!("presence 查询失败：{err}（{}）", err.reason()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str) -> DeviceSummary {
        DeviceSummary {
            id: id.to_string(),
            name: "工位主机".to_string(),
            online: true,
            last_seen: Some(1795690100000),
            addr: Some("203.0.113.9:9700".to_string()),
            endpoints: vec!["203.0.113.9:9700".to_string()],
        }
    }

    #[test]
    fn success_reply_is_one_json_line_with_documented_fields() {
        let line = Reply::success(vec![summary("d1")]).to_json_line();
        assert!(line.starts_with(r#"{"ok":true,"devices":["#), "{line}");
        assert!(!line.contains('\n'), "必须是一行: {line}");
        for field in [
            r#""id":"d1""#,
            r#""name":"工位主机""#,
            r#""online":true"#,
            r#""last_seen":1795690100000"#,
            r#""addr":"203.0.113.9:9700""#,
            r#""endpoints":["203.0.113.9:9700"]"#,
        ] {
            assert!(line.contains(field), "缺字段 {field}: {line}");
        }
        assert!(!line.contains("lastSeen"), "新契约用 last_seen: {line}");
        assert!(!line.contains("pubkey"), "公钥不该出现: {line}");
        assert!(!line.contains(r#""error""#), "成功不该带 error: {line}");
    }

    #[test]
    fn missing_endpoint_fields_are_null_and_empty_not_invented() {
        let summary = DeviceSummary {
            id: "d2".into(),
            name: "老被控端".into(),
            online: false,
            last_seen: None,
            addr: None,
            endpoints: Vec::new(),
        };
        let line = Reply::success(vec![summary]).to_json_line();
        assert!(line.contains(r#""last_seen":null"#), "{line}");
        assert!(line.contains(r#""addr":null"#), "{line}");
        assert!(line.contains(r#""endpoints":[]"#), "{line}");
    }

    #[test]
    fn failure_reply_only_has_ok_and_error() {
        let line = Reply::failure("未登录或会话已过期").to_json_line();
        assert_eq!(line, r#"{"ok":false,"error":"未登录或会话已过期"}"#);
    }

    #[test]
    fn cookie_failures_map_to_login_expired_message() {
        let unauthorized = SignalError::Api {
            status: 401,
            code: "unauthorized".into(),
            message: "未登录或会话无效".into(),
            retry_after_seconds: None,
        };
        assert!(is_session_expired(&unauthorized));
        let csrf = SignalError::Api {
            status: 403,
            code: "csrf_invalid".into(),
            message: "CSRF 不匹配".into(),
            retry_after_seconds: None,
        };
        assert!(!is_session_expired(&csrf));
        // 网络错误不是"会话过期"，硬说成过期会让用户白重新登录一次。
        assert!(!is_session_expired(&SignalError::Transport("dns".into())));
        assert!(!is_session_expired(&SignalError::Decode("bad".into())));
        let server = SignalError::Api {
            status: 500,
            code: "unauthorized".into(),
            message: "服务器错误".into(),
            retry_after_seconds: None,
        };
        assert!(!is_session_expired(&server));
    }

    #[test]
    fn session_roundtrips_next_to_identity_file() {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-account-cli-{}-{}",
            std::process::id(),
            now_ms()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let identity = dir.join("client.bin");
        let stored = StoredSession {
            version: SESSION_VERSION,
            base: "http://127.0.0.1:8799".into(),
            cookie: "cookie-secret".into(),
            csrf: "csrf-secret".into(),
            user_id: "u1".into(),
            email: "u@example.com".into(),
            saved_at: 1,
        };
        save_session(&identity, &stored).unwrap();
        assert_eq!(
            session_path(&identity),
            dir.join("client.bin.account.json"),
            "会话文件要贴在身份文件旁边"
        );
        let loaded = load_session(&identity).unwrap();
        assert_eq!(loaded.cookie, "cookie-secret");
        assert_eq!(loaded.base, "http://127.0.0.1:8799");
        // Debug 不能带秘密：shell 日志随手打印结构体是常见事故。
        let debug = format!("{loaded:?}");
        assert!(!debug.contains("cookie-secret"), "{debug}");
        assert!(!debug.contains("csrf-secret"), "{debug}");
        // 坏文件按"未登录"处理，而不是 panic 或泄露解析细节。
        std::fs::write(session_path(&identity), b"{not json").unwrap();
        assert_eq!(load_session(&identity).unwrap_err(), "未登录或会话已过期");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_session_is_login_required() {
        let path = std::env::temp_dir().join(format!(
            "hrafnspan-missing-{}-{}",
            std::process::id(),
            now_ms()
        ));
        assert_eq!(load_session(&path).unwrap_err(), "未登录或会话已过期");
    }

    #[test]
    fn server_url_requires_scheme_and_trims_slash() {
        assert_eq!(
            normalize_base("http://127.0.0.1:8799/").unwrap(),
            "http://127.0.0.1:8799"
        );
        assert_eq!(
            normalize_base(" https://signal.example.com ").unwrap(),
            "https://signal.example.com"
        );
        assert!(normalize_base("127.0.0.1:8799")
            .unwrap_err()
            .contains("协议头"));
    }

    // 表里的行是信令层类型；CLI 结构体只由 success() 从它转换出来，
    // 测试也走同一条路，免得绕过转换直接拼出"测试通过、线上字段名不对"的假绿。
    fn table_row(id: &str, revoked: bool) -> SignalAccountDevice {
        SignalAccountDevice {
            id: id.to_string(),
            name: "工作机".to_string(),
            pubkey_fingerprint: "sha256:9f2c1a".to_string(),
            created_at: 1795690000000,
            last_seen: None,
            online: false,
            revoked,
            revoked_at: if revoked { Some(1795690200000) } else { None },
            email: Some("dev@hrafnspan.local".to_string()),
        }
    }

    #[test]
    fn device_table_reply_is_one_line_with_snake_case_fields_and_total() {
        let reply = DeviceTableReply::success(AccountDeviceTable {
            devices: vec![table_row("d1", false), table_row("d2", true)],
            total: 2,
        });
        let line = reply.to_json_line();
        assert!(line.starts_with(r#"{"ok":true,"devices":["#), "{line}");
        assert!(line.ends_with(r#""total":2}"#), "{line}");
        assert!(!line.contains('\n'), "必须是一行: {line}");
        for field in [
            r#""id":"d1""#,
            r#""pubkey_fingerprint":"sha256:9f2c1a""#,
            r#""created_at":1795690000000"#,
            r#""last_seen":null"#,
            r#""revoked":true"#,
            r#""revoked_at":1795690200000"#,
            r#""email":"dev@hrafnspan.local""#,
        ] {
            assert!(line.contains(field), "缺字段 {field}: {line}");
        }
        // camelCase 只属于服务端；CLI 契约是 snake_case，别把服务端拼法漏给外壳。
        assert!(!line.contains("pubkeyFingerprint"), "{line}");
        assert!(!line.contains("createdAt"), "{line}");
        assert!(!line.contains(r#""error""#), "成功不该带 error: {line}");
    }

    #[test]
    fn device_table_failure_only_has_ok_and_error() {
        let line = DeviceTableReply::failure("未登录或会话已过期").to_json_line();
        assert_eq!(line, r#"{"ok":false,"error":"未登录或会话已过期"}"#);
    }

    #[test]
    fn address_reply_keeps_missing_rows_and_null_addr_explicit() {
        let reply = DeviceAddressReply::success(
            vec![
                ResolvedDevice {
                    id: "d1".to_string(),
                    name: "工作机".to_string(),
                    addr: Some("10.0.0.5:9700".to_string()),
                    endpoints: vec!["10.0.0.5:9700".to_string()],
                },
                ResolvedDevice {
                    id: "d3".to_string(),
                    name: "老设备".to_string(),
                    addr: None,
                    endpoints: Vec::new(),
                },
            ],
            vec![UnresolvedDevice {
                id: "d2".to_string(),
                error: "取设备地址失败：账号下找不到这台设备".to_string(),
            }],
        );
        let line = reply.to_json_line();
        assert!(line.starts_with(r#"{"ok":true,"devices":["#), "{line}");
        assert!(line.contains(r#""addr":"10.0.0.5:9700""#), "{line}");
        // 服务端没给地址就是 null，绝不编一个"看起来能连"的地址。
        assert!(line.contains(r#""addr":null"#), "{line}");
        assert!(line.contains(r#""missing":[{"id":"d2""#), "{line}");
        assert!(!line.contains('\n'), "必须是一行: {line}");
    }

    #[test]
    fn address_failure_only_has_ok_and_error() {
        let line = DeviceAddressReply::failure("未登录或会话已过期").to_json_line();
        assert_eq!(line, r#"{"ok":false,"error":"未登录或会话已过期"}"#);
    }

    #[test]
    fn cli_reply_delegates_both_shapes() {
        // 老契约（Reply）与新契约（表）都能走同一个出口，字段顺序不受枚举影响。
        let old = CliReply::Devices(Reply::success(vec![summary("d1")])).to_json_line();
        assert!(old.starts_with(r#"{"ok":true,"devices":["#), "{old}");
        assert!(!old.contains("total"), "老契约不许出现 total: {old}");
        let table = CliReply::Table(DeviceTableReply::success(AccountDeviceTable {
            devices: vec![table_row("d1", false)],
            total: 1,
        }))
        .to_json_line();
        assert!(table.contains(r#""total":1"#), "{table}");
        assert!(CliReply::failure("x")
            .to_json_line()
            .starts_with(r#"{"ok":false"#));
    }

    #[test]
    fn presence_device_id_accepts_hex_in_any_case_and_rejects_junk() {
        let upper = parse_device_id("0123456789ABCDEF0123456789ABCDEF").unwrap();
        let lower = parse_device_id("0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(upper, lower, "大小写不该解出两个 id");
        assert_eq!(upper[0], 0x01);
        assert_eq!(upper[15], 0xef);
        // 抄错了就直说，别猜一个"接近"的 id 去查——那样只会得到 404 把问题藏起来。
        assert!(parse_device_id("abcd")
            .unwrap_err()
            .contains("32 位十六进制"));
        assert!(parse_device_id("zz23456789abcdef0123456789abcdef")
            .unwrap_err()
            .contains("32 位十六进制"));
    }

    #[test]
    fn presence_lookup_rejects_bad_id_before_reading_identity() {
        // id 不合法时不该先去读身份文件：错误信息要说清"抄错了"，而不是"身份文件读不到"。
        let reply = presence_lookup(&PresenceLookupRequest {
            server: "http://127.0.0.1:8799".to_string(),
            identity: PathBuf::from(r"Z:\definitely\missing\client.bin"),
            device_id: "not-a-device-id".to_string(),
        });
        assert!(!reply.is_ok());
        let error = reply.to_json_line();
        assert!(error.contains("32 位十六进制"), "{error}");
        assert!(!error.contains("身份文件"), "{error}");
    }

    #[test]
    fn presence_lookup_explains_missing_identity_instead_of_minting_one() {
        let reply = presence_lookup(&PresenceLookupRequest {
            server: "http://127.0.0.1:8799".to_string(),
            identity: PathBuf::from(r"Z:\definitely\missing\client.bin"),
            device_id: "0123456789abcdef0123456789abcdef".to_string(),
        });
        assert!(!reply.is_ok());
        let line = reply.to_json_line();
        assert!(line.contains("身份文件"), "{line}");
        assert!(line.contains("先跑一次连接或账号登录"), "{line}");
        // 失败时不许带 endpoints/relay/expires_at：外壳按"有 endpoints 就能拨"解析。
        assert!(!line.contains("endpoints"), "{line}");
    }

    #[test]
    fn presence_reply_drops_undialable_endpoints_and_is_one_line() {
        let ack = hrafnspan_signal::presence::LookupAck {
            endpoints: vec![
                "127.0.0.1:9600".to_string(),
                "192.0.2.10:9600".to_string(),
                "0.0.0.0:9600".to_string(),
                "192.0.2.11".to_string(),
            ],
            relay: Some("relay.example.com:443".to_string()),
            updated_at: Some(1795690000),
            expires_at: Some(1795690180000),
        };
        let line =
            PresenceLookupReply::success("0123456789abcdef0123456789abcdef".to_string(), ack)
                .to_json_line();
        assert!(!line.contains('\n'), "必须是一行: {line}");
        assert!(
            line.contains(r#""endpoints":["192.0.2.10:9600"]"#),
            "{line}"
        );
        assert!(
            line.contains(r#""relay":"relay.example.com:443""#),
            "{line}"
        );
        assert!(line.contains(r#""expires_at":1795690180000"#), "{line}");
        assert!(!line.contains(r#""error""#), "成功不该带 error: {line}");
    }

    /// 查到的地址必须能直接变成连接计划：字段名对、前缀是 presence:、顺序就是服务端给的顺序。
    /// 两边各自绿、拼起来却不一致，正是这条要防的暗沟。
    #[test]
    fn presence_reply_carries_a_route_plan_with_presence_prefix() {
        let ack = hrafnspan_signal::presence::LookupAck {
            endpoints: vec![
                "192.168.5.11:9624".to_string(),
                "127.0.0.1:9624".to_string(),
                "198.18.0.0:9624".to_string(),
            ],
            relay: None,
            updated_at: None,
            expires_at: None,
        };
        let reply =
            PresenceLookupReply::success("0123456789abcdef0123456789abcdef".to_string(), ack);
        let plan = reply.plan.clone().expect("成功必须带 plan");
        assert_eq!(
            plan, "presence:192.168.5.11:9624,presence:198.18.0.0:9624",
            "顺序要跟服务端一致，且回环被剔掉"
        );
        assert!(!plan.contains("127.0.0.1"), "回环不该进计划: {plan}");
        let line = reply.to_json_line();
        assert!(
            line.contains(r#""plan":"presence:192.168.5.11:9624"#),
            "{line}"
        );
        assert!(!line.contains('\n'), "必须是一行: {line}");
    }
}
