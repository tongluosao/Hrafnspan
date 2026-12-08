//! 自动更新的信任链：签名清单、版本单调、摘要校验、下载落地。
//!
//! 三条最易错的规则：1) **先验签，再看内容**——签名不对的清单连版本号都不该影响决策；
//! 2) **签的是我们自己序列化的字节**，不是"规范化后的 JSON"（键序/空白不唯一，两套实现对不上）；
//! 3) **版本只能升不能降**——攻击者可能持有旧的、签名仍有效的清单，放行回滚等于把用户升级回漏洞版本。

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// 增量更新（块级差分）：发布端生成差分包，客户端用旧包重建新包。
///
/// 单独一个模块是因为它不碰签名与网络——只做纯字节变换，能用大量单测钉住。
pub mod delta;

/// 内置发布公钥（Ed25519，32 字节十六进制）；私钥离线保存，泄露的处置只能是发新版本 + 换这个常量。
/// 目前留空：空值让 `verify` 直接拒绝（有意的 fail-closed），避免"忘了配公钥"变成"谁都能推更新"。
pub const DEFAULT_PUBKEY_HEX: &str = "";

/// 清单里允许的最大说明长度（防止有人塞几十 MB 的 notes 把内存打满）。
pub const MAX_NOTES_LEN: usize = 8192;
/// 单次拉取清单的字节上限。
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error("清单格式错误: {0}")]
    Format(String),
    #[error("签名无效")]
    BadSignature,
    #[error("没有配置更新公钥（拒绝任何更新）")]
    NoPublicKey,
    #[error("版本号无法解析: {0}")]
    BadVersion(String),
    #[error("只接受 https:// 的更新地址（收到 {0}）")]
    InsecureUrl(String),
    #[error("拉取失败: {0}")]
    Fetch(String),
    #[error("包摘要不符: 期望 {expected}，实际 {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("包大小不符: 期望 {expected} 字节，实际 {actual} 字节")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("IO 失败: {0}")]
    Io(#[from] std::io::Error),
}

/// 语义化版本（只支持 `major.minor.patch`）：这里只需比较大小，发布清单永远是正式版本，不必引入 semver。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl Version {
    pub fn parse(raw: &str) -> Result<Self, UpdateError> {
        let mut parts = raw.trim().split('.');
        let mut next = |what: &str| -> Result<u64, UpdateError> {
            parts
                .next()
                .ok_or_else(|| UpdateError::BadVersion(format!("{raw} 缺少 {what}")))?
                .parse::<u64>()
                .map_err(|_| UpdateError::BadVersion(raw.to_string()))
        };
        let v = Self {
            major: next("主版本")?,
            minor: next("次版本")?,
            patch: next("修订号")?,
        };
        if parts.next().is_some() {
            return Err(UpdateError::BadVersion(format!("{raw} 有多余的段")));
        }
        Ok(v)
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// 增量更新的描述（清单 body 的 delta 字段）：差分包自带 sha256 + size，且**同样被签名覆盖**（它在签名结构里）。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DeltaSpec {
    /// 基线版本（只用于日志与排障，真正的判据是 base_sha256）。
    pub from_version: String,
    /// 基线包的 SHA-256（客户端本地缓存的旧包要能对得上）。
    pub base_sha256: String,
    /// 差分包地址（http(s):// 或 file://，后者只给测试用）。
    pub url: String,
    /// 差分包的 SHA-256。
    pub sha256: String,
    /// 差分包的字节数。
    pub size: u64,
}

impl DeltaSpec {
    fn validate(&self) -> Result<(), UpdateError> {
        Version::parse(&self.from_version)?;
        for (name, value) in [
            ("base_sha256", &self.base_sha256),
            ("delta.sha256", &self.sha256),
        ] {
            if value.len() != 64 || !value.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err(UpdateError::Format(format!("{name} 必须是 64 位十六进制")));
            }
        }
        if self.size == 0 {
            return Err(UpdateError::Format("差分包大小不能为 0".into()));
        }
        if self.url.trim().is_empty() {
            return Err(UpdateError::Format("差分地址为空".into()));
        }
        Ok(())
    }
}
/// 被签名的部分：字段顺序就是签名覆盖的字节顺序，**不要重排**。
///
/// 重排字段会让所有已发布的签名失效，而且看起来像"签名坏了"，很难查。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ManifestBody {
    /// 这个包对应的版本（`1.4.0`）。
    pub version: String,
    /// 低于这个版本必须走完整安装包，不能增量升级。
    pub min_supported: String,
    /// 包地址（http(s):// 或 file://，后者只给测试用）。
    pub url: String,
    /// 包的 SHA-256，小写十六进制。
    pub sha256: String,
    /// 包的字节数。
    pub size: u64,
    /// 发布时间（RFC 3339）。
    pub published: String,
    /// 更新说明（给用户看）。
    pub notes: String,
    /// 增量更新信息（可选）。**必须是最后一个字段**：签名覆盖按声明顺序序列化的字节，往前插字段会让已发布的签名全部失效；
    /// skip_serializing_if 保证没有增量信息时序列化结果与旧版一致。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<DeltaSpec>,
}

impl ManifestBody {
    /// 签名覆盖的字节：本结构体按声明顺序序列化。
    ///
    /// 发布端与客户端共用这一份代码，因此不存在"两边规范化不一致"的问题。
    pub fn signing_bytes(&self) -> Result<Vec<u8>, UpdateError> {
        serde_json::to_vec(self).map_err(|e| UpdateError::Format(e.to_string()))
    }

    fn validate(&self) -> Result<(), UpdateError> {
        if self.notes.len() > MAX_NOTES_LEN {
            return Err(UpdateError::Format("更新说明过长".into()));
        }
        if self.sha256.len() != 64 || !self.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(UpdateError::Format("sha256 必须是 64 位十六进制".into()));
        }
        Version::parse(&self.version)?;
        Version::parse(&self.min_supported)?;
        if let Some(delta) = &self.delta {
            delta.validate()?;
        }
        Ok(())
    }
}

/// 带签名的清单。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Manifest {
    #[serde(flatten)]
    pub body: ManifestBody,
    /// Ed25519 签名，128 位十六进制（64 字节）。
    pub signature: String,
}

impl Manifest {
    pub fn version(&self) -> Result<Version, UpdateError> {
        Version::parse(&self.body.version)
    }
}

/// 解析清单文本。
///
/// 只做结构与字段校验；**不验签**。调用方必须接着调 `verify`。
pub fn parse_manifest(text: &[u8]) -> Result<Manifest, UpdateError> {
    let manifest: Manifest = serde_json::from_slice(text)
        .map_err(|e| UpdateError::Format(format!("不是合法清单: {e}")))?;
    manifest.body.validate()?;
    Ok(manifest)
}

/// 用公钥验签；公钥为空时拒绝（fail-closed）。
pub fn verify(manifest: &Manifest, pubkey_hex: &str) -> Result<(), UpdateError> {
    let key = if pubkey_hex.trim().is_empty() {
        DEFAULT_PUBKEY_HEX
    } else {
        pubkey_hex.trim()
    };
    if key.is_empty() {
        return Err(UpdateError::NoPublicKey);
    }
    let key_bytes = hex_to_array::<32>(key).ok_or(UpdateError::BadSignature)?;
    let sign_bytes = hex_to_array::<64>(&manifest.signature).ok_or(UpdateError::BadSignature)?;
    let verifying = ed25519_dalek::VerifyingKey::from_bytes(&key_bytes)
        .map_err(|_| UpdateError::BadSignature)?;
    let signature = ed25519_dalek::Signature::from_bytes(&sign_bytes);
    let message = manifest.body.signing_bytes()?;
    verifying
        .verify_strict(&message, &signature)
        .map_err(|_| UpdateError::BadSignature)
}

/// 由 32 字节种子得到公钥（十六进制）。发布流程与测试共用。
pub fn pubkey_for_seed(seed_hex: &str) -> Result<String, UpdateError> {
    let seed = hex_to_array::<32>(seed_hex)
        .ok_or_else(|| UpdateError::Format("种子必须是 32 字节十六进制".into()))?;
    Ok(hex_lower(
        ed25519_dalek::SigningKey::from_bytes(&seed)
            .verifying_key()
            .as_bytes(),
    ))
}

/// 用种子签一份清单。私钥只在这里以字节形式出现，不落盘、不进日志。
pub fn sign_body(seed_hex: &str, body: &ManifestBody) -> Result<Manifest, UpdateError> {
    body.validate()?;
    let seed = hex_to_array::<32>(seed_hex)
        .ok_or_else(|| UpdateError::Format("种子必须是 32 字节十六进制".into()))?;
    let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
    let message = body.signing_bytes()?;
    use ed25519_dalek::Signer;
    let signature = signing.sign(&message);
    Ok(Manifest {
        body: body.clone(),
        signature: hex_lower(&signature.to_bytes()),
    })
}

/// 生成一个种子（十六进制）。**只用于测试与首次初始化**：熵来自时间与 pid，非密码学安全；正式密钥应离线用 `openssl rand -hex 32` 生成。
pub fn generate_seed_hex() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mixed = format!(
        "{nanos}:{}:{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let first = Sha256::digest(mixed.as_bytes());
    let second = Sha256::digest(first);
    hex_lower(&second)
}

/// 检查结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// 已是最新（或服务器上的版本更旧）。
    UpToDate { current: Version, remote: Version },
    /// 有可用更新。
    Available {
        current: Version,
        remote: Version,
        /// 低于这个版本必须重装完整包。
        min_supported: Version,
    },
    /// 拒绝回滚：远端版本低于当前版本，或低于"见过的最高版本"。
    DowngradeBlocked {
        current: Version,
        remote: Version,
        seen: Version,
    },
    /// 远端要求的最低版本比当前还高：不是升级，是要重装。
    TooOld {
        current: Version,
        min_supported: Version,
    },
}

/// 决策：版本单调 + 最低兼容版本；`last_seen` 是这台机器见过的最高版本（未升级成功也要记），用来挡降级攻击。
pub fn decide(
    current: Version,
    manifest: &Manifest,
    last_seen: Option<Version>,
) -> Result<Decision, UpdateError> {
    let remote = manifest.version()?;
    let min_supported = Version::parse(&manifest.body.min_supported)?;
    let seen = last_seen.unwrap_or(current);
    if remote < current || remote < seen {
        return Ok(Decision::DowngradeBlocked {
            current,
            remote,
            seen,
        });
    }
    if min_supported > current {
        return Ok(Decision::TooOld {
            current,
            min_supported,
        });
    }
    if remote == current {
        return Ok(Decision::UpToDate { current, remote });
    }
    Ok(Decision::Available {
        current,
        remote,
        min_supported,
    })
}

/// 把清单里的地址解析成本地路径（`file://` 只给测试与离线场景用）。
pub fn file_url_to_path(url: &str) -> Option<std::path::PathBuf> {
    let rest = url.strip_prefix("file://")?;
    // file:///D:/x 与 file://D:/x 都接受；去掉开头的斜杠再交给 Path。
    let trimmed = rest.strip_prefix('/').unwrap_or(rest);
    Some(std::path::PathBuf::from(trimmed))
}

/// 拉清单：`file://` 直接读盘，`https://` 走系统 TLS。
///
/// `allow_insecure` 只对本地测试有意义：它允许 `http://`，日志会警告。
pub fn fetch_manifest(url: &str, allow_insecure: bool) -> Result<Vec<u8>, UpdateError> {
    if let Some(path) = file_url_to_path(url) {
        return Ok(std::fs::read(path)?);
    }
    let https = url.starts_with("https://");
    if !https && !(allow_insecure && url.starts_with("http://")) {
        return Err(UpdateError::InsecureUrl(url.to_string()));
    }
    if !https {
        tracing::warn!(url, "允许了明文 http 拉取更新清单（只应在本地测试出现）");
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(20))
        .redirects(3)
        .build();
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| UpdateError::Fetch(e.to_string()))?;
    if resp.status() != 200 {
        return Err(UpdateError::Fetch(format!("HTTP {}", resp.status())));
    }
    let mut buf = Vec::new();
    use std::io::Read;
    resp.into_reader()
        .take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > MAX_MANIFEST_BYTES {
        return Err(UpdateError::Format("清单超过大小上限".into()));
    }
    Ok(buf)
}

/// 下载安装包到 `dest`，边下边算 SHA-256，最后比对摘要与大小。
///
/// 先写 `dest.part` 再改名：中途失败不会留下"看起来完整"的半包。
pub fn download(
    url: &str,
    dest: &Path,
    expected_sha256: &str,
    expected_size: u64,
    allow_insecure: bool,
) -> Result<(), UpdateError> {
    if let Some(path) = file_url_to_path(url) {
        let data = std::fs::read(path)?;
        return write_and_verify(&data, dest, expected_sha256, expected_size);
    }
    let https = url.starts_with("https://");
    if !https && !(allow_insecure && url.starts_with("http://")) {
        return Err(UpdateError::InsecureUrl(url.to_string()));
    }
    let agent = ureq::AgentBuilder::new()
        .timeout(std::time::Duration::from_secs(300))
        .redirects(3)
        .build();
    let resp = agent
        .get(url)
        .call()
        .map_err(|e| UpdateError::Fetch(e.to_string()))?;
    if resp.status() != 200 {
        return Err(UpdateError::Fetch(format!("HTTP {}", resp.status())));
    }
    let mut reader = resp.into_reader();
    let mut buf = Vec::with_capacity(expected_size as usize);
    use std::io::Read;
    reader.read_to_end(&mut buf)?;
    write_and_verify(&buf, dest, expected_sha256, expected_size)
}

fn write_and_verify(
    data: &[u8],
    dest: &Path,
    expected_sha256: &str,
    expected_size: u64,
) -> Result<(), UpdateError> {
    let actual = hex_lower(&Sha256::digest(data));
    if actual != expected_sha256.to_ascii_lowercase() {
        return Err(UpdateError::DigestMismatch {
            expected: expected_sha256.to_string(),
            actual,
        });
    }
    if data.len() as u64 != expected_size {
        return Err(UpdateError::SizeMismatch {
            expected: expected_size,
            actual: data.len() as u64,
        });
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let part = dest.with_extension("part");
    std::fs::write(&part, data)?;
    std::fs::rename(&part, dest)?;
    Ok(())
}

/// 计算字节的 SHA-256（小写十六进制）。发布端生成清单、客户端校验产物、差分工具都走它。
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex_lower(&Sha256::digest(bytes))
}

/// 小写十六进制。
pub fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn hex_to_array<const N: usize>(raw: &str) -> Option<[u8; N]> {
    let raw = raw.trim();
    if raw.len() != N * 2 {
        return None;
    }
    let mut out = [0u8; N];
    let bytes = raw.as_bytes();
    for i in 0..N {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

// === 落地阶段：pending.json（已下载并校验、等待安装器接管） ===

/// pending 清单的文件名（放在 updates 目录根下）。
pub const PENDING_FILE: &str = "pending.json";

/// 已"检查 + 下载 + 校验"完成但未安装的一次更新：**存完整签名清单而非摘要**，应用前要再用内置公钥验一次签。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PendingUpdate {
    /// 带签名的清单（签名覆盖 body，字段顺序与发布端一致）。
    pub manifest: Manifest,
    /// 已下载并校验过的安装包绝对路径。
    pub package: String,
}

impl PendingUpdate {
    /// 这次更新要装到的版本。
    pub fn version(&self) -> Result<Version, UpdateError> {
        self.manifest.version()
    }

    /// 安装包路径。
    pub fn package_path(&self) -> &Path {
        Path::new(&self.package)
    }
}

/// 从 URL 推出一个安全的文件名（去掉查询串、路径分隔符和奇怪字符）。
fn package_file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let last = path.rsplit(['/', '\\']).next().unwrap_or("");
    let mut name: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() || name.chars().all(|c| c == '.' || c == '_') {
        name = "package.bin".to_string();
    }
    // 太长会撞上 MAX_PATH；尾巴保留扩展名更容易看懂。
    if name.len() > 96 {
        let keep_ext = name.rsplit_once('.').map(|(_, e)| e.to_string());
        name.truncate(96);
        if let Some(ext) = keep_ext {
            if ext.len() < 16 && !name.ends_with(&format!(".{ext}")) {
                name.push('.');
                name.push_str(&ext);
            }
        }
    }
    name
}

/// 去掉 Windows 的长路径前缀（\\?\），让路径能被普通 Win32 API 与命令行直接使用。
fn strip_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    }
}

/// 写 pending.json：**落盘前再算一次摘要**，防止"下载之后、写 pending 之前"包被换掉。
///
/// 先写 .part 再改名：中途断电不会留下"看起来完整"的 pending 文件。
pub fn write_pending(
    dir: &Path,
    manifest: &Manifest,
    package: &Path,
) -> Result<PathBuf, UpdateError> {
    let data = std::fs::read(package)?;
    let actual = hex_lower(&Sha256::digest(&data));
    if actual != manifest.body.sha256.to_ascii_lowercase() {
        return Err(UpdateError::DigestMismatch {
            expected: manifest.body.sha256.clone(),
            actual,
        });
    }
    if data.len() as u64 != manifest.body.size {
        return Err(UpdateError::SizeMismatch {
            expected: manifest.body.size,
            actual: data.len() as u64,
        });
    }
    let absolute = std::fs::canonicalize(package).unwrap_or_else(|_| package.to_path_buf());
    let pending = PendingUpdate {
        manifest: manifest.clone(),
        // canonicalize 在 Windows 上会给出 \\?\C:\... 前缀和 8.3 短名；这里去掉前缀，
        // 保留规范化的长名——后者更适合交给 CreateProcess 去启动安装器。
        package: strip_verbatim(&absolute.to_string_lossy()),
    };
    let text = serde_json::to_vec_pretty(&pending)
        .map_err(|e| UpdateError::Format(format!("pending 序列化失败: {e}")))?;
    std::fs::create_dir_all(dir)?;
    let dest = dir.join(PENDING_FILE);
    let part = dest.with_extension("part");
    std::fs::write(&part, text)?;
    std::fs::rename(&part, &dest)?;
    Ok(dest)
}

/// 读 pending.json 并**重新做完全部校验**（验签、包存在、大小与摘要一致）：Ok(None) 表示没有待安装更新，任何失败都返回 Err。
pub fn read_pending(dir: &Path, pubkey_hex: &str) -> Result<Option<PendingUpdate>, UpdateError> {
    let path = dir.join(PENDING_FILE);
    let text = match std::fs::read(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let pending: PendingUpdate = serde_json::from_slice(&text)
        .map_err(|e| UpdateError::Format(format!("pending.json 不合法: {e}")))?;
    // 1) 验签：磁盘上的清单同样不可信。
    verify(&pending.manifest, pubkey_hex)?;
    pending.manifest.body.validate()?;
    // 2) 包必须落在 updates 目录里：pending.json 被改成指向 C:\Windows\System32\calc.exe
    //    时，安装器绝不能去执行它（这是"自动更新"这条链上最危险的一步）。
    let root_canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let root_text = strip_verbatim(&root_canon.to_string_lossy());
    let pkg_canon =
        std::fs::canonicalize(&pending.package).unwrap_or_else(|_| PathBuf::from(&pending.package));
    let pkg_text = strip_verbatim(&pkg_canon.to_string_lossy());
    if !path_is_under(&root_text, &pkg_text) {
        return Err(UpdateError::Format(format!(
            "pending 里的安装包不在 updates 目录内: {pkg_text}"
        )));
    }
    // 3) 包还在、还是那份字节。
    let data = std::fs::read(&pending.package)?;
    let actual = hex_lower(&Sha256::digest(&data));
    if actual != pending.manifest.body.sha256.to_ascii_lowercase() {
        return Err(UpdateError::DigestMismatch {
            expected: pending.manifest.body.sha256.clone(),
            actual,
        });
    }
    if data.len() as u64 != pending.manifest.body.size {
        return Err(UpdateError::SizeMismatch {
            expected: pending.manifest.body.size,
            actual: data.len() as u64,
        });
    }
    Ok(Some(pending))
}

/// updates 目录的默认位置：%LOCALAPPDATA%\Hrafnspan\updates。
///
/// 不放程序目录：普通用户对安装目录通常没有写权限，而更新是"当前用户"级别的事。
pub fn default_updates_dir() -> PathBuf {
    match std::env::var("LOCALAPPDATA") {
        Ok(local) if !local.trim().is_empty() => {
            Path::new(&local).join("Hrafnspan").join("updates")
        }
        _ => std::env::temp_dir().join("Hrafnspan").join("updates"),
    }
}

/// target 是否在 root 之下（按 Windows 的习惯做大小写不敏感比较）。
fn path_is_under(root: &str, target: &str) -> bool {
    let root = root.trim_end_matches(['\\', '/']).to_ascii_lowercase();
    let target = target.to_ascii_lowercase();
    target == root
        || target.starts_with(&format!("{root}\\"))
        || target.starts_with(&format!("{root}/"))
}

/// 清掉 pending.json（安装成功或确认放弃后调用）。
pub fn clear_pending(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(dir.join(PENDING_FILE)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// 本地基包缓存目录：updates/cache/<sha256>.zip；增量更新需要上一版完整包作基线，按摘要命名天然去重、可校验。
pub fn cache_dir(dir: &Path) -> PathBuf {
    dir.join("cache")
}

/// 把一个已经校验过的完整包放进缓存（已存在就复用），返回缓存路径。
pub fn cache_archive(dir: &Path, archive: &Path) -> Result<PathBuf, UpdateError> {
    let data = std::fs::read(archive)?;
    let digest = sha256_hex(&data);
    let cache = cache_dir(dir);
    std::fs::create_dir_all(&cache)?;
    let dest = cache.join(format!("{digest}.zip"));
    if dest.is_file() {
        return Ok(dest);
    }
    let part = dest.with_extension("part");
    std::fs::write(&part, &data)?;
    std::fs::rename(&part, &dest)?;
    Ok(dest)
}

/// 在缓存里找摘要匹配的基线包；找得到但字节不对就当作没有（并告警）。
fn find_cached_base(dir: &Path, want: &str) -> Option<PathBuf> {
    let want = want.to_ascii_lowercase();
    let path = cache_dir(dir).join(format!("{want}.zip"));
    if !path.is_file() {
        return None;
    }
    let data = std::fs::read(&path).ok()?;
    let actual = sha256_hex(&data);
    if actual != want {
        tracing::warn!(
            path = %path.display(),
            expected = %want,
            actual = %actual,
            "缓存的基线包摘要不符，改用完整包"
        );
        return None;
    }
    Some(path)
}

/// 用基线包 + 差分包重建目标包，并**在落盘前**校验摘要与大小。
fn stage_via_delta(
    dir: &Path,
    base: &Path,
    spec: &DeltaSpec,
    manifest: &Manifest,
    dest: &Path,
    allow_insecure: bool,
) -> Result<(), UpdateError> {
    std::fs::create_dir_all(dir)?;
    let delta_path = dir.join(format!("{}.delta", spec.sha256.to_ascii_lowercase()));
    download(
        &spec.url,
        &delta_path,
        &spec.sha256,
        spec.size,
        allow_insecure,
    )?;
    let base_bytes = std::fs::read(base)?;
    let delta_bytes = std::fs::read(&delta_path)?;
    let rebuilt = delta::apply_delta(&base_bytes, &delta_bytes)
        .map_err(|e| UpdateError::Format(format!("增量重建失败: {e}")))?;
    let actual = sha256_hex(&rebuilt);
    if actual != manifest.body.sha256.to_ascii_lowercase() {
        return Err(UpdateError::DigestMismatch {
            expected: manifest.body.sha256.clone(),
            actual,
        });
    }
    if rebuilt.len() as u64 != manifest.body.size {
        return Err(UpdateError::SizeMismatch {
            expected: manifest.body.size,
            actual: rebuilt.len() as u64,
        });
    }
    let part = dest.with_extension("part");
    std::fs::write(&part, &rebuilt)?;
    std::fs::rename(&part, dest)?;
    Ok(())
}

/// 一次"检查并暂存"请求。
#[derive(Debug, Clone)]
pub struct StageRequest<'a> {
    /// 当前版本（通常来自本程序的版本号）。
    pub current: Version,
    /// 清单地址（https:// 或 file://）。
    pub manifest_url: &'a str,
    /// 用来验签的公钥；空则 fail-closed。
    pub pubkey_hex: &'a str,
    /// updates 目录（pending.json 与各版本的包都放这里）。
    pub updates_dir: &'a Path,
    /// 这台机器见过的最高版本（挡降级重放）。
    pub last_seen: Option<Version>,
    /// 允许 http://（只给本地测试）。
    pub allow_insecure: bool,
}

/// check_and_stage 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageOutcome {
    /// 已经是最新。
    UpToDate { current: Version, remote: Version },
    /// 已下载、校验并写好 pending.json。
    Staged {
        version: Version,
        package: PathBuf,
        sha256: String,
    },
    /// 拒绝回滚。
    DowngradeBlocked {
        current: Version,
        remote: Version,
        seen: Version,
    },
    /// 需要完整重装。
    TooOld {
        current: Version,
        min_supported: Version,
    },
}

/// 后台检查：拉清单 → 验签 → 决策 → 下载校验 → 写 pending.json。
///
/// 不安装、不替换任何正在运行的文件；安装由下一次启动的安装器接管。
pub fn check_and_stage(req: &StageRequest<'_>) -> Result<StageOutcome, UpdateError> {
    let raw = fetch_manifest(req.manifest_url, req.allow_insecure)?;
    let manifest = parse_manifest(&raw)?;
    verify(&manifest, req.pubkey_hex)?;
    match decide(req.current, &manifest, req.last_seen)? {
        Decision::UpToDate { current, remote } => Ok(StageOutcome::UpToDate { current, remote }),
        Decision::DowngradeBlocked {
            current,
            remote,
            seen,
        } => Ok(StageOutcome::DowngradeBlocked {
            current,
            remote,
            seen,
        }),
        Decision::TooOld {
            current,
            min_supported,
        } => Ok(StageOutcome::TooOld {
            current,
            min_supported,
        }),
        Decision::Available { remote, .. } => {
            let dir = req.updates_dir.join(remote.to_string());
            let dest = dir.join(package_file_name(&manifest.body.url));
            // 先看能不能走增量：有差分包且本地缓存着对应的基线包才试。
            // 任何一步失败都只记日志并回退完整包——增量是优化，不是前置条件。
            let mut via_delta = false;
            if let Some(spec) = manifest.body.delta.as_ref() {
                if let Some(base) = find_cached_base(req.updates_dir, &spec.base_sha256) {
                    match stage_via_delta(&dir, &base, spec, &manifest, &dest, req.allow_insecure) {
                        Ok(()) => {
                            via_delta = true;
                            tracing::info!(
                                event = "staged_via_delta",
                                version = %remote,
                                from = %spec.from_version,
                                delta_bytes = spec.size,
                                "增量包重建成功，已暂存"
                            );
                        }
                        Err(e) => tracing::warn!(
                            event = "delta_stage_failed",
                            error = %e,
                            "增量更新失败，回退完整包"
                        ),
                    }
                } else {
                    tracing::info!(
                        event = "delta_base_missing",
                        from = %spec.from_version,
                        "本地没有可用的基线包，改用完整包"
                    );
                }
            }
            if !via_delta {
                download(
                    &manifest.body.url,
                    &dest,
                    &manifest.body.sha256,
                    manifest.body.size,
                    req.allow_insecure,
                )?;
            }
            // 无论走哪条路，都把这份完整包缓存成下一轮的基线；缓存失败不影响本次更新。
            if let Err(e) = cache_archive(req.updates_dir, &dest) {
                tracing::warn!(event = "delta_cache_failed", error = %e, "基包缓存失败（不影响本次更新）");
            }
            write_pending(req.updates_dir, &manifest, &dest)?;
            Ok(StageOutcome::Staged {
                version: remote,
                package: dest,
                sha256: manifest.body.sha256.clone(),
            })
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    fn keypair() -> (ed25519_dalek::SigningKey, String) {
        // 固定种子：测试要可重复，不能每次随机。
        let seed = [7u8; 32];
        let signing = ed25519_dalek::SigningKey::from_bytes(&seed);
        let pubkey = hex_lower(signing.verifying_key().as_bytes());
        (signing, pubkey)
    }

    fn body(version: &str) -> ManifestBody {
        ManifestBody {
            version: version.to_string(),
            min_supported: "0.1.0".to_string(),
            url: "https://example.invalid/hrafnspan-0.2.0.zip".to_string(),
            sha256: "a".repeat(64),
            size: 1024,
            published: "2026-11-22T00:00:00Z".to_string(),
            notes: "修复若干问题".to_string(),
            delta: None,
        }
    }

    fn sign(signing: &ed25519_dalek::SigningKey, body: ManifestBody) -> Manifest {
        let msg = body.signing_bytes().expect("序列化");
        let sig = signing.sign(&msg);
        Manifest {
            body,
            signature: hex_lower(&sig.to_bytes()),
        }
    }

    #[test]
    fn good_manifest_verifies() {
        let (signing, pubkey) = keypair();
        let manifest = sign(&signing, body("0.2.0"));
        verify(&manifest, &pubkey).expect("应当通过");
    }

    #[test]
    fn tampered_url_is_rejected() {
        let (signing, pubkey) = keypair();
        let mut manifest = sign(&signing, body("0.2.0"));
        manifest.body.url = "https://evil.invalid/payload.zip".to_string();
        assert!(matches!(
            verify(&manifest, &pubkey),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn tampered_version_is_rejected() {
        let (signing, pubkey) = keypair();
        let mut manifest = sign(&signing, body("0.2.0"));
        manifest.body.version = "9.9.9".to_string();
        assert!(matches!(
            verify(&manifest, &pubkey),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn another_key_is_rejected() {
        let (signing, _) = keypair();
        let manifest = sign(&signing, body("0.2.0"));
        let other = hex_lower(
            ed25519_dalek::SigningKey::from_bytes(&[9u8; 32])
                .verifying_key()
                .as_bytes(),
        );
        assert!(matches!(
            verify(&manifest, &other),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn empty_pubkey_is_fail_closed() {
        let (signing, _) = keypair();
        let manifest = sign(&signing, body("0.2.0"));
        assert!(matches!(
            verify(&manifest, ""),
            Err(UpdateError::NoPublicKey)
        ));
    }

    #[test]
    fn sign_body_roundtrips_through_pubkey_for_seed() {
        let seed = [3u8; 32];
        let seed_hex = hex_lower(&seed);
        let pubkey = pubkey_for_seed(&seed_hex).expect("公钥");
        let manifest = sign_body(&seed_hex, &body("0.2.0")).expect("签名");
        verify(&manifest, &pubkey).expect("验签");
        // 换一把种子签的同一份清单，用这把公钥必须验不过。
        let other = pubkey_for_seed(&hex_lower(&[4u8; 32])).expect("公钥");
        assert!(matches!(
            verify(&manifest, &other),
            Err(UpdateError::BadSignature)
        ));
    }

    #[test]
    fn generated_seed_is_64_hex_chars() {
        let seed = generate_seed_hex();
        assert_eq!(seed.len(), 64);
        assert!(seed.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn version_parse_and_order() {
        let a = Version::parse("0.1.0").expect("解析");
        let b = Version::parse("0.2.0").expect("解析");
        let c = Version::parse("1.0.0").expect("解析");
        assert!(a < b && b < c);
        assert!(Version::parse("1.2").is_err());
        assert!(Version::parse("1.2.3.4").is_err());
        assert!(Version::parse("x.y.z").is_err());
    }

    #[test]
    fn decide_allows_upgrade_and_blocks_downgrade() {
        let (signing, _) = keypair();
        let current = Version::parse("0.1.0").expect("解析");
        let up = decide(current, &sign(&signing, body("0.2.0")), None).expect("决策");
        assert!(matches!(up, Decision::Available { .. }));

        let same = decide(current, &sign(&signing, body("0.1.0")), None).expect("决策");
        assert!(matches!(same, Decision::UpToDate { .. }));

        // 服务器回滚到 0.0.9：拒绝。
        let down = decide(current, &sign(&signing, body("0.0.9")), None).expect("决策");
        assert!(matches!(down, Decision::DowngradeBlocked { .. }));

        // 本机见过 0.3.0（升级过又失败回退），远端只给 0.2.0：也拒绝。
        let seen = Version::parse("0.3.0").expect("解析");
        let replay = decide(current, &sign(&signing, body("0.2.0")), Some(seen)).expect("决策");
        assert!(matches!(replay, Decision::DowngradeBlocked { .. }));
    }

    #[test]
    fn decide_reports_too_old() {
        let (signing, _) = keypair();
        let current = Version::parse("0.1.0").expect("解析");
        let mut b = body("0.5.0");
        b.min_supported = "0.4.0".to_string();
        let decision = decide(current, &sign(&signing, b), None).expect("决策");
        assert!(matches!(decision, Decision::TooOld { .. }));
    }

    #[test]
    fn download_rejects_wrong_digest_and_leaves_no_file() {
        let dir = std::env::temp_dir().join("hrafnspan-update-test-digest");
        std::fs::create_dir_all(&dir).expect("建目录");
        let src = dir.join("pkg.bin");
        std::fs::write(&src, b"hello").expect("写源");
        let dest = dir.join("out.bin");
        let url = format!("file://{}", src.display());
        let err = download(&url, &dest, &"0".repeat(64), 5, false).expect_err("摘要不符必须失败");
        assert!(matches!(err, UpdateError::DigestMismatch { .. }));
        assert!(!dest.exists(), "失败时不能留下半包");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn download_verifies_and_renames() {
        let dir = std::env::temp_dir().join("hrafnspan-update-test-ok");
        std::fs::create_dir_all(&dir).expect("建目录");
        let src = dir.join("pkg.bin");
        std::fs::write(&src, b"hello").expect("写源");
        let dest = dir.join("out.bin");
        let url = format!("file://{}", src.display());
        let digest = hex_lower(&Sha256::digest(b"hello"));
        download(&url, &dest, &digest, 5, false).expect("应当成功");
        assert_eq!(std::fs::read(&dest).expect("读回"), b"hello");
        assert!(!dest.with_extension("part").exists(), "临时文件要清掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn http_is_rejected_without_opt_in() {
        let err = fetch_manifest("http://example.invalid/m.json", false).expect_err("明文必须拒绝");
        assert!(matches!(err, UpdateError::InsecureUrl(_)));
    }

    #[test]
    fn delta_field_is_covered_by_signature() {
        let (signing, pubkey) = keypair();
        let mut b = body("0.3.0");
        b.delta = Some(DeltaSpec {
            from_version: "0.2.0".to_string(),
            base_sha256: "b".repeat(64),
            url: "https://example.invalid/new.zip.ord".to_string(),
            sha256: "c".repeat(64),
            size: 4096,
        });
        let manifest = sign(&signing, b);
        verify(&manifest, &pubkey).expect("带 delta 的清单应当验签通过");
        // 改一位差分包摘要：签名必须失效（否则中间人可以换差分包）。
        let mut tampered = manifest.clone();
        if let Some(delta) = tampered.body.delta.as_mut() {
            delta.sha256 = "d".repeat(64);
        }
        assert!(
            verify(&tampered, &pubkey).is_err(),
            "改差分包摘要后签名必须失效"
        );
    }

    #[test]
    fn manifest_without_delta_keeps_old_bytes() {
        let b = body("0.2.0");
        let text = String::from_utf8(b.signing_bytes().expect("字节")).expect("utf8");
        assert!(
            !text.contains("delta"),
            "没有增量信息时不能出现 delta 字段（否则旧清单的签名字节会变）: {text}"
        );
    }

    #[test]
    fn oversized_notes_are_rejected() {
        let (signing, _) = keypair();
        let mut b = body("0.2.0");
        b.notes = "x".repeat(MAX_NOTES_LEN + 1);
        let manifest = sign(&signing, b);
        let text = serde_json::to_vec(&manifest).expect("序列化");
        assert!(parse_manifest(&text).is_err());
    }

    #[test]
    fn rounding_errors_do_not_hide_in_hex() {
        let (signing, _) = keypair();
        let manifest = sign(&signing, body("0.2.0"));
        let text = serde_json::to_vec(&manifest).expect("序列化");
        let parsed = parse_manifest(&text).expect("解析");
        // 重新序列化必须得到同一批签名字节：字段顺序不能变。
        assert_eq!(
            parsed.body.signing_bytes().expect("字节"),
            manifest.body.signing_bytes().expect("字节")
        );
    }

    /// 暂存目录：每个测试用不同名字，避免并行跑时互相覆盖。
    fn stage_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hrafnspan-update-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建目录");
        dir
    }

    /// 造一个"包 + 清单"的本地更新源，返回 (清单文件, 包文件, 公钥)。
    fn local_source(
        tag: &str,
        version: &str,
        payload: &[u8],
    ) -> (std::path::PathBuf, std::path::PathBuf, String) {
        let (signing, pubkey) = keypair();
        let dir = stage_dir(tag);
        let src = dir.join("payload.bin");
        std::fs::write(&src, payload).expect("写包");
        let mut b = body(version);
        b.url = format!("file://{}", src.display());
        b.sha256 = hex_lower(&Sha256::digest(payload));
        b.size = payload.len() as u64;
        let manifest = sign(&signing, b);
        let manifest_path = dir.join("manifest.json");
        std::fs::write(
            &manifest_path,
            serde_json::to_vec(&manifest).expect("序列化"),
        )
        .expect("写清单");
        (manifest_path, src, pubkey)
    }

    #[test]
    fn check_and_stage_writes_pending_then_reads_back() {
        let (manifest_path, _src, pubkey) = local_source("stage-ok", "0.2.0", b"hello pending");
        let updates = manifest_path.parent().expect("父目录").join("updates");
        let url = format!("file://{}", manifest_path.display());
        let req = StageRequest {
            current: Version::parse("0.1.0").expect("解析"),
            manifest_url: &url,
            pubkey_hex: &pubkey,
            updates_dir: &updates,
            last_seen: None,
            allow_insecure: false,
        };
        let outcome = check_and_stage(&req).expect("应当暂存成功");
        let staged_pkg = match &outcome {
            StageOutcome::Staged {
                version,
                package,
                sha256,
            } => {
                assert_eq!(version.to_string(), "0.2.0");
                assert_eq!(std::fs::read(package).expect("读包"), b"hello pending");
                assert_eq!(sha256.len(), 64);
                package.clone()
            }
            other => panic!("期望 Staged，实际 {other:?}"),
        };
        assert!(
            updates.join(PENDING_FILE).exists(),
            "pending.json 要落在 updates 根下"
        );
        let pending = read_pending(&updates, &pubkey)
            .expect("读 pending")
            .expect("应当有 pending");
        assert_eq!(pending.version().expect("版本").to_string(), "0.2.0");
        let expect = strip_verbatim(
            &std::fs::canonicalize(&staged_pkg)
                .expect("规范化")
                .to_string_lossy(),
        );
        assert_eq!(pending.package_path().to_string_lossy(), expect);
        let _ = std::fs::remove_dir_all(updates.parent().expect("父目录"));
    }

    #[test]
    fn pending_is_rejected_when_package_changes() {
        let (manifest_path, _src, pubkey) = local_source("stage-pkg", "0.2.0", b"hello pending");
        let updates = manifest_path.parent().expect("父目录").join("updates");
        let url = format!("file://{}", manifest_path.display());
        let req = StageRequest {
            current: Version::parse("0.1.0").expect("解析"),
            manifest_url: &url,
            pubkey_hex: &pubkey,
            updates_dir: &updates,
            last_seen: None,
            allow_insecure: false,
        };
        let outcome = check_and_stage(&req).expect("应当暂存成功");
        let pkg = match outcome {
            StageOutcome::Staged { package, .. } => package,
            other => panic!("期望 Staged，实际 {other:?}"),
        };
        // 下载之后有人把包换了：应用前必须发现。
        std::fs::write(&pkg, b"evil pending").expect("改包");
        let err = read_pending(&updates, &pubkey).expect_err("摘要不符必须拒绝");
        assert!(matches!(err, UpdateError::DigestMismatch { .. }));
        let _ = std::fs::remove_dir_all(updates.parent().expect("父目录"));
    }

    #[test]
    fn pending_is_rejected_when_manifest_is_edited() {
        let (manifest_path, _src, pubkey) = local_source("stage-man", "0.2.0", b"hello pending");
        let updates = manifest_path.parent().expect("父目录").join("updates");
        let url = format!("file://{}", manifest_path.display());
        let req = StageRequest {
            current: Version::parse("0.1.0").expect("解析"),
            manifest_url: &url,
            pubkey_hex: &pubkey,
            updates_dir: &updates,
            last_seen: None,
            allow_insecure: false,
        };
        check_and_stage(&req).expect("应当暂存成功");
        let pending_path = updates.join(PENDING_FILE);
        let text = std::fs::read(&pending_path).expect("读 pending");
        let mut value: serde_json::Value = serde_json::from_slice(&text).expect("解析 json");
        // pending.json 的结构是 { manifest: {...}, package }；manifest 内部又用 flatten
        // 把 body 的字段摊平，所以版本号在 manifest.version，而不是 manifest.body.version。
        value["manifest"]["version"] = serde_json::Value::String("9.9.9".to_string());
        std::fs::write(&pending_path, serde_json::to_vec(&value).expect("序列化")).expect("写回");
        let err = read_pending(&updates, &pubkey).expect_err("改过的清单必须拒绝");
        assert!(
            matches!(err, UpdateError::BadSignature),
            "实际错误: {err:?}"
        );
        let _ = std::fs::remove_dir_all(updates.parent().expect("父目录"));
    }

    #[test]
    fn clear_pending_is_idempotent() {
        let dir = stage_dir("stage-clear");
        clear_pending(&dir).expect("没有文件也算成功");
        std::fs::write(dir.join(PENDING_FILE), b"{}").expect("写占位");
        clear_pending(&dir).expect("删掉");
        assert!(!dir.join(PENDING_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
