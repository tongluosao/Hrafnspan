//! 文件传输的本地实现：文件名清理、落盘、发送分块。
//!
//! 只做**本地**的事：把传输流变成磁盘上的文件（或反过来）；线上格式在 hrafnspan-proto，会话编排在 agent / client。
//!
//! 安全边界：文件名来自对端，属不可信输入。协议层已拒绝路径分隔符，本模块**再独立校验一次**并把落盘
//! 目录固定在接收方指定的位置——任何一层被绕过都不该写到目录外。
//!
//! 先写 .part 再改名：收完才 rename，中途失败直接删掉 .part，不给用户留"看起来完整"的文件。

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use hrafnspan_proto::{MAX_FILE_CHUNK, MAX_FILE_NAME, MAX_FILE_SIZE};
use sha2::{Digest, Sha256};
use thiserror::Error;

/// 文件层错误。全部可恢复（调用方决定是否取消传输），不 panic。
#[derive(Debug, Error)]
pub enum FileError {
    #[error("文件名非法: {0}")]
    InvalidName(String),
    #[error("文件过大: {0} 字节")]
    TooLarge(u64),
    #[error("已有传输在进行中")]
    Busy,
    #[error("没有进行中的传输")]
    NoActive,
    #[error("传输编号不匹配: 期望 {expected}, 实际 {actual}")]
    WrongTransfer { expected: u32, actual: u32 },
    #[error("收到的数据超过声明大小: 声明 {expected}, 已收 {written} 再加 {incoming}")]
    Overflow {
        expected: u64,
        written: u64,
        incoming: u64,
    },
    #[error("实际大小与声明不符: 声明 {expected}, 实收 {written}")]
    SizeMismatch { expected: u64, written: u64 },
    #[error("内容校验失败: 声明 SHA-256 {expected}, 实际 {actual}")]
    DigestMismatch { expected: String, actual: String },
    #[error("文件 IO 失败: {0}")]
    Io(String),
}

impl From<std::io::Error> for FileError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// 32 字节摘要转十六进制（错误信息里给人看）。
fn hex(bytes: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// 摘要前 16 个十六进制字符（64 位）作 .part 文件名的内容标签；完整 64 字符会让文件名逼近 255 字节上限。
fn digest_tag(digest: &[u8; 32]) -> String {
    hex(digest)[..16].to_string()
}

/// Windows 保留设备名。带扩展名同样会被解析成设备（CON.txt 就是 CON），
/// 所以只比较主干名。
const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// 清理对端给出的文件名，返回可安全落盘的单个组件：带路径时只取最后一段，其余一律拒绝（静默改名会让用户找不到文件）。
pub fn sanitize_file_name(raw: &str) -> Result<String, FileError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FileError::InvalidName("文件名为空".into()));
    }
    // 只保留最后一段，去掉任何目录成分
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.is_empty() || base == "." || base == ".." {
        return Err(FileError::InvalidName(format!("{raw} 不是有效文件名")));
    }
    if base.len() > MAX_FILE_NAME {
        return Err(FileError::InvalidName(format!(
            "文件名过长（{} 字节，上限 {MAX_FILE_NAME}）",
            base.len()
        )));
    }
    if base.chars().any(|c| (c as u32) < 0x20) {
        return Err(FileError::InvalidName("文件名含控制字符".into()));
    }
    // Windows 禁止的字符。冒号也在此列：NTFS 的备用数据流（a.txt:evil）
    // 会让文件写到看不见的地方。
    if let Some(bad) = base
        .chars()
        .find(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(FileError::InvalidName(format!("文件名含非法字符 {bad}")));
    }
    // Windows 会静默去掉结尾的点和空格
    if base.ends_with('.') || base.ends_with(' ') {
        return Err(FileError::InvalidName("文件名不得以点或空格结尾".into()));
    }
    let stem = base.split('.').next().unwrap_or(base).to_ascii_uppercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(FileError::InvalidName(format!("{base} 是系统保留名")));
    }
    Ok(base.to_string())
}

/// 规范化协议里的相对目录：按 / 分段逐段套用文件名规则，空串表示直接落在接收目录；
/// 任一段是 . / .. / 保留设备名 / 非法字符都整条拒绝——目录穿越成功一次就够了。
pub fn sanitize_dir_path(raw: &str) -> Result<String, FileError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    let mut out: Vec<String> = Vec::new();
    for seg in raw.split('/') {
        if seg.is_empty() {
            return Err(FileError::InvalidName(format!("目录里有空路径分量: {raw}")));
        }
        // sanitize_file_name 会剥掉 a/b 的前缀，这里要求「整段原样通过」的语义，
        // 所以先自己拦分隔符与 . / ..，再交给它处理保留名与非法字符。
        if seg == "." || seg == ".." || seg.contains(['\\', ':', '/']) {
            return Err(FileError::InvalidName(format!(
                "非法目录分量: {seg}（不允许 . / .. / 分隔符 / 冒号）"
            )));
        }
        let cleaned = sanitize_file_name(seg)?;
        if cleaned != seg {
            return Err(FileError::InvalidName(format!("目录分量需要清理: {seg}")));
        }
        out.push(cleaned);
    }
    Ok(out.join("/"))
}

/// 在目录下找一个不冲突的路径：name.txt 已存在就试 name (1).txt。
///
/// 不覆盖已有文件是硬规则：接收方不该因为对端重发同名文件就丢掉本地数据。
pub fn unique_path(dir: &Path, name: &str) -> PathBuf {
    let base = Path::new(name);
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(name)
        .to_string();
    let ext = base
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_string);

    let mut candidate = dir.join(name);
    let mut n = 1u32;
    while candidate.exists() {
        let file_name = match &ext {
            Some(ext) => format!("{stem} ({n}).{ext}"),
            None => format!("{stem} ({n})"),
        };
        candidate = dir.join(file_name);
        n += 1;
        // 防御性上限：目录里塞满同名文件时不要无限循环
        if n > 100_000 {
            break;
        }
    }
    candidate
}

/// 半成品文件名：`<原名>.<内容标签>.part`；名字里带摘要是断点续传的前提（同名不同内容不许拼）。
fn part_path(dir: &Path, name: &str, digest: &[u8; 32]) -> PathBuf {
    dir.join(format!("{name}.{}.part", digest_tag(digest)))
}

/// 接收清单文件名（放在**接收根目录**下）：记录该目录已完整收过哪些文件，是目录级断点续传的依据。
const MANIFEST_FILE: &str = ".hrafnspan-received.json";

/// 清单最多保留多少条，超出时丢最早插入的（BTreeMap 首键），避免清单无限膨胀。
const MANIFEST_MAX_ENTRIES: usize = 8192;

/// 每收完多少个文件落一次清单：逐个整份重写在大目录下是 O(n^2) 磁盘写，攒批最坏丢最近 31 条。
const MANIFEST_FLUSH_EVERY: u32 = 32;

/// 清单里的一条：文件落在哪、多大、内容摘要。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct ManifestEntry {
    /// 相对接收根目录的最终路径（重名时可能带 " (1)" 后缀）。
    path: String,
    size: u64,
    /// 内容摘要的十六进制形式（和协议里的 [u8; 32] 对应）。
    sha256: String,
}

/// 接收清单。version 留着以后改结构时判断新旧格式。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct Manifest {
    #[serde(default = "manifest_version")]
    version: u32,
    #[serde(default)]
    entries: std::collections::BTreeMap<String, ManifestEntry>,
}

fn manifest_version() -> u32 {
    1
}

impl Default for Manifest {
    fn default() -> Self {
        Self {
            version: manifest_version(),
            entries: std::collections::BTreeMap::new(),
        }
    }
}

/// 把清单里的相对路径还原成接收根目录下的路径；任何一段非法就整条拒绝。
///
/// 清单文件在磁盘上，可能被手工改过或被别的程序写过，所以这里不信任它的内容。
fn safe_relative(root: &Path, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let mut out = root.to_path_buf();
    for seg in rel.split('/') {
        if seg.is_empty() {
            return None;
        }
        let cleaned = sanitize_file_name(seg).ok()?;
        if cleaned != seg {
            return None;
        }
        out.push(cleaned);
    }
    Some(out)
}

#[derive(Debug)]
struct Active {
    transfer_id: u32,
    /// 对端声明的文件名（落盘时可能被 unique_path 改名，界面要显示这个原始名）。
    name: String,
    part: PathBuf,
    final_path: PathBuf,
    file: File,
    expected: u64,
    written: u64,
    /// 边写边算：等收完再读一遍磁盘既慢又占 IO，而且读到的已经不是收到的字节了。
    hasher: Sha256,
    /// 清单键（只有带目录的传输才有）。收完后用它把这条记录写进清单。
    manifest_key: Option<String>,
    /// 本地已经有完整同内容文件：不写盘，走完 FileVerify/FileFinish 就结束。
    skipped: bool,
    /// skipped 时清单里记录的内容摘要（十六进制），用来回应发送方的 FileVerify。
    known_digest: Option<String>,
}

/// 一次传输的落盘目标：接收根目录、要不要建目录、以及目录续传用的清单键。
///
/// 打成结构体是因为 begin_in 已经六个参数了，再摊平就是八个——难读也过不了 clippy。
struct Target {
    root: PathBuf,
    is_root: bool,
    /// 只有带目录的传输才有清单键；单文件传输保持"重名另存一份"的旧语义。
    manifest_key: Option<String>,
}

/// 接收方：把一块块数据写成文件；一次只允许一个传输（控制面本来就顺序，并发只会抢 IO）。
#[derive(Debug)]
pub struct FileReceiver {
    dir: PathBuf,
    active: Option<Active>,
    /// 已收文件的清单，首次用到时才读盘。
    manifest: Option<Manifest>,
    /// 距上次落盘攒了多少条改动。
    manifest_dirty: u32,
}

impl FileReceiver {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            active: None,
            manifest: None,
            manifest_dirty: 0,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// 是否正在接收。
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// 已接收字节数（无传输时为 0）。
    pub fn written(&self) -> u64 {
        self.active.as_ref().map(|a| a.written).unwrap_or(0)
    }

    /// 当前接收传输的（文件名、已收字节、对端声明的大小），无传输时为 None；手机端据此显示「上次没下完」的进度。
    pub fn active_progress(&self) -> Option<(String, u64, u64)> {
        self.active
            .as_ref()
            .map(|a| (a.name.clone(), a.written, a.expected))
    }

    /// 开始接收，返回（最终落盘路径，续传起点字节数）；起点不为 0 时上层必须把它回给发送方（FileAccept）。
    pub fn begin(
        &mut self,
        transfer_id: u32,
        name: &str,
        size: u64,
        digest: [u8; 32],
    ) -> Result<(PathBuf, u64), FileError> {
        let target = Target {
            root: self.dir.clone(),
            is_root: true,
            manifest_key: None,
        };
        self.begin_in(target, transfer_id, name, size, digest)
    }

    /// 带相对目录的开始：先按 dir_rel 建子目录，再在子目录里走同一套落盘逻辑。
    ///
    /// 目录在发送方就规范化过一遍，这里仍然重新规范化：协议校验是防线之一，不是唯一防线。
    pub fn begin_tree(
        &mut self,
        transfer_id: u32,
        dir_rel: &str,
        name: &str,
        size: u64,
        digest: [u8; 32],
    ) -> Result<(PathBuf, u64), FileError> {
        let dir_rel = sanitize_dir_path(dir_rel)?;
        let mut target = self.dir.clone();
        if !dir_rel.is_empty() {
            for seg in dir_rel.split('/') {
                target.push(seg);
            }
        }
        // 空 dir_rel（目录树的根层文件）同样要保证接收目录存在：
        // begin_in 在 is_root = false 时不会自己建目录。
        std::fs::create_dir_all(&target)?;
        // 清单键用"相对路径/文件名"：同一棵树里不同目录可以有同名文件。
        let key = if dir_rel.is_empty() {
            name.to_string()
        } else {
            format!("{dir_rel}/{name}")
        };
        let target = Target {
            root: target,
            is_root: false,
            manifest_key: Some(key),
        };
        self.begin_in(target, transfer_id, name, size, digest)
    }

    /// 真正的落盘逻辑；root 是接收根目录，is_root 决定是否再 create_dir_all。
    fn begin_in(
        &mut self,
        target: Target,
        transfer_id: u32,
        name: &str,
        size: u64,
        digest: [u8; 32],
    ) -> Result<(PathBuf, u64), FileError> {
        let Target {
            root,
            is_root,
            manifest_key,
        } = target;
        if self.active.is_some() {
            return Err(FileError::Busy);
        }
        if size > MAX_FILE_SIZE {
            return Err(FileError::TooLarge(size));
        }
        let name = sanitize_file_name(name)?;
        if is_root {
            std::fs::create_dir_all(&root)?;
        }
        // 目录级断点续传的"已完成"分支：清单里记过这个文件、大小与摘要都对上、
        // 磁盘上那份文件也还在且大小一致，就直接回 offset = size。
        // 发送方拿到 offset == size 会立刻走 FileVerify + FileFinish，一个字节都不用再传。
        if let Some(key) = manifest_key.clone() {
            if let Some((final_path, digest_hex)) = self.manifest_hit(&key, size, &digest) {
                let file = File::open(&final_path)?;
                tracing::info!(
                    event = "file_skip_received",
                    transfer_id,
                    path = %final_path.display(),
                    size,
                    "本地已存在同一份文件，跳过重传"
                );
                self.active = Some(Active {
                    transfer_id,
                    name: name.clone(),
                    part: final_path.clone(),
                    final_path: final_path.clone(),
                    file,
                    expected: size,
                    written: size,
                    hasher: Sha256::new(),
                    manifest_key: Some(key),
                    skipped: true,
                    known_digest: Some(digest_hex),
                });
                return Ok((final_path, size));
            }
        }
        // unique_path 与 part_path 都基于同一个目录：子目录里同样不许覆盖、不许串摘要。
        let final_path = unique_path(&root, &name);
        let part = part_path(&root, &name, &digest);
        let mut hasher = Sha256::new();
        let mut written = 0u64;
        // 只有内容标签对得上、长度不超过本次声明的 .part 才能接着写。
        let existing = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        if existing > 0 && existing <= size {
            let mut old = File::open(&part)?;
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = old.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            written = existing;
            tracing::info!(
                event = "file_resume",
                transfer_id,
                offset = existing,
                path = %final_path.display(),
                "发现同名同摘要的半成品，接着写"
            );
        } else if existing > size {
            // 比声明还大：不可能是同一份内容，删掉重来。
            let _ = std::fs::remove_file(&part);
        }
        // 同名但内容不同的旧半成品永远等不到续传，留着只会占空间。
        self.remove_stale_parts_in(&root, &name, &digest);
        // 续传用 append 句柄（只会从末尾写）；全新传输用 create 截断建新文件。
        // 不能对 append 句柄 set_len：Windows 上它只有 FILE_APPEND_DATA 权限，截断会被拒绝（os error 5）。
        let file = if written == 0 {
            File::create(&part)?
        } else {
            std::fs::OpenOptions::new().append(true).open(&part)?
        };
        tracing::debug!(
            event = "file_begin",
            transfer_id,
            path = %final_path.display(),
            size,
            offset = written,
            "开始接收文件"
        );
        self.active = Some(Active {
            transfer_id,
            name,
            part,
            final_path: final_path.clone(),
            file,
            expected: size,
            written,
            hasher,
            manifest_key,
            skipped: false,
            known_digest: None,
        });
        Ok((final_path, written))
    }

    /// 删掉同名的其它内容标签的半成品（它们对应的是另一份文件，续不上）。
    fn remove_stale_parts_in(&self, root: &Path, name: &str, digest: &[u8; 32]) {
        let keep = format!(".{}.part", digest_tag(digest));
        let Ok(entries) = std::fs::read_dir(root) else {
            return;
        };
        let prefix = format!("{name}.");
        for entry in entries.flatten() {
            let file_name = entry.file_name().to_string_lossy().to_string();
            if file_name.starts_with(&prefix)
                && file_name.ends_with(".part")
                && !file_name.ends_with(&keep)
            {
                let _ = std::fs::remove_file(entry.path());
                tracing::debug!(file = %file_name, "清理无法续传的旧半成品");
            }
        }
    }

    /// 写入一块数据。块必须属于当前传输，且累计不超过声明大小。
    pub fn write(&mut self, transfer_id: u32, data: &[u8]) -> Result<(), FileError> {
        let active = self.active.as_mut().ok_or(FileError::NoActive)?;
        if active.transfer_id != transfer_id {
            return Err(FileError::WrongTransfer {
                expected: active.transfer_id,
                actual: transfer_id,
            });
        }
        if active.skipped {
            // 正常情况发送方拿到 offset == size 就不会再发数据；这里只是容错：
            // 文件已经在本地完整存在，多出来的块没有地方可写，也不该把它写坏。
            tracing::debug!(
                event = "file_skip_chunk",
                transfer_id,
                len = data.len(),
                "文件已完整存在，忽略多余的块"
            );
            return Ok(());
        }
        let incoming = data.len() as u64;
        if active.written + incoming > active.expected {
            return Err(FileError::Overflow {
                expected: active.expected,
                written: active.written,
                incoming,
            });
        }
        active.file.write_all(data)?;
        active.hasher.update(data);
        active.written += incoming;
        Ok(())
    }

    /// 收完：校验总大小与可选 SHA-256，落盘改名，返回最终路径与实际字节数。
    /// `expected_digest` 为 `Some` 时必须与实收一致，否则删掉 .part 并报错（长度相同内容不同只有摘要能发现）。
    pub fn finish(
        &mut self,
        transfer_id: u32,
        expected_digest: Option<[u8; 32]>,
    ) -> Result<(PathBuf, u64), FileError> {
        let active = self.active.take().ok_or(FileError::NoActive)?;
        if active.transfer_id != transfer_id {
            // 编号对不上：把状态原样还回去，让它还能被正确的 finish 收掉。
            let expected = active.transfer_id;
            self.active = Some(active);
            return Err(FileError::WrongTransfer {
                expected,
                actual: transfer_id,
            });
        }
        // 清单命中的"已完成"文件：发送方只是来确认一下，磁盘上那份就是它要的。
        if active.skipped {
            if let Some(expected_digest) = expected_digest {
                let want = hex(&expected_digest);
                if active.known_digest.as_deref() != Some(want.as_str()) {
                    return Err(FileError::DigestMismatch {
                        expected: want,
                        actual: active.known_digest.unwrap_or_default(),
                    });
                }
            }
            tracing::info!(
                event = "file_skipped",
                transfer_id,
                path = %active.final_path.display(),
                size = active.written,
                "文件已完整存在，无需重传"
            );
            return Ok((active.final_path, active.written));
        }
        active.file.sync_all()?;
        if active.written != active.expected {
            let _ = std::fs::remove_file(&active.part);
            return Err(FileError::SizeMismatch {
                expected: active.expected,
                written: active.written,
            });
        }
        // 边写边算的那份摘要 clone 出来收尾，错误路径上还能继续用它。
        let actual: [u8; 32] = active.hasher.clone().finalize().into();
        if let Some(expected_digest) = expected_digest {
            if actual != expected_digest {
                let _ = std::fs::remove_file(&active.part);
                return Err(FileError::DigestMismatch {
                    expected: hex(&expected_digest),
                    actual: hex(&actual),
                });
            }
            tracing::info!(
                event = "file_digest",
                transfer_id,
                ok = true,
                "文件内容校验通过"
            );
        }
        std::fs::rename(&active.part, &active.final_path)?;
        tracing::info!(
            event = "file_received",
            transfer_id,
            path = %active.final_path.display(),
            written = active.written,
            "文件接收完成"
        );
        // 收完才写清单：清单里出现一条就必须对应磁盘上真实完整的文件。
        if let Some(key) = active.manifest_key.clone() {
            self.record_manifest(key, &active.final_path, active.written, hex(&actual));
        }
        Ok((active.final_path, active.written))
    }

    /// 连接断了（不是用户取消）：收摊但**保留 .part**——重连后凭同一整文件摘要找回半成品继续写。
    pub fn abandon(&mut self) -> Option<(std::path::PathBuf, u64)> {
        // 断线正是目录续传最需要清单的时刻：先把最近一批记录落盘再收摊。
        self.save_manifest();
        let active = self.active.take()?;
        let Active {
            transfer_id,
            part,
            written,
            file,
            ..
        } = active;
        // 先落盘：abandon 之后进程可能就被杀了（服务重启 / 断电）。
        let _ = file.sync_all();
        drop(file);
        tracing::info!(
            event = "file_abandon",
            transfer_id,
            written,
            path = %part.display(),
            "连接结束，保留半成品以便续传"
        );
        Some((part, written))
    }

    /// 中止：删掉 .part，磁盘上不留半成品。
    pub fn cancel(&mut self, reason: &str) {
        if let Some(active) = self.active.take() {
            drop(active.file);
            let _ = std::fs::remove_file(&active.part);
            tracing::warn!(
                event = "file_cancel",
                transfer_id = active.transfer_id,
                written = active.written,
                reason,
                "文件传输已中止"
            );
        }
    }

    /// 取清单；第一次用到时才读盘（不开目录传输就完全不碰这个文件）。
    fn manifest(&mut self) -> &mut Manifest {
        let dir = self.dir.clone();
        self.manifest
            .get_or_insert_with(|| Self::load_manifest(&dir))
    }

    fn load_manifest(dir: &Path) -> Manifest {
        let path = dir.join(MANIFEST_FILE);
        let Ok(bytes) = std::fs::read(&path) else {
            return Manifest::default();
        };
        match serde_json::from_slice::<Manifest>(&bytes) {
            Ok(manifest) => manifest,
            Err(err) => {
                // 清单是优化不是正确性前提：解析不了就当空清单，最多重传一遍。
                tracing::warn!(
                    event = "file_manifest_bad",
                    path = %path.display(),
                    error = %err,
                    "接收清单无法解析，按空清单处理"
                );
                Manifest::default()
            }
        }
    }

    /// 查清单，命中返回（最终路径，摘要十六进制）；清单大小与摘要、磁盘文件存在、磁盘大小三条都满足才算命中。
    fn manifest_hit(
        &mut self,
        key: &str,
        size: u64,
        digest: &[u8; 32],
    ) -> Option<(PathBuf, String)> {
        let digest_hex = hex(digest);
        let entry = self.manifest().entries.get(key)?.clone();
        if entry.size != size || entry.sha256 != digest_hex {
            return None;
        }
        let rel = safe_relative(&self.dir, &entry.path)?;
        let meta = std::fs::metadata(&rel).ok()?;
        if !meta.is_file() || meta.len() != size {
            return None;
        }
        Some((rel, digest_hex))
    }

    /// 记一条已收文件；攒够 MANIFEST_FLUSH_EVERY 条落一次盘。
    fn record_manifest(&mut self, key: String, path: &Path, size: u64, digest_hex: String) {
        let Ok(rel) = path.strip_prefix(&self.dir) else {
            return;
        };
        let rel = rel.to_string_lossy().replace('\\', "/");
        let manifest = self.manifest();
        manifest.entries.insert(
            key,
            ManifestEntry {
                path: rel,
                size,
                sha256: digest_hex,
            },
        );
        // 超出上限时从字典序最早的键开始丢：BTreeMap 的首键就是最稳定、最便宜的选择，
        // 精确的 LRU 需要额外维护顺序，而清单丢一条的代价只是重传一个文件。
        while manifest.entries.len() > MANIFEST_MAX_ENTRIES {
            let Some(first) = manifest.entries.keys().next().cloned() else {
                break;
            };
            manifest.entries.remove(&first);
        }
        self.manifest_dirty = self.manifest_dirty.saturating_add(1);
        if self.manifest_dirty >= MANIFEST_FLUSH_EVERY {
            self.save_manifest();
        }
    }

    /// 原子写清单（临时文件 + rename），失败只告警。
    fn save_manifest(&mut self) {
        if self.manifest.is_none() || self.manifest_dirty == 0 {
            return;
        }
        let json = match self.manifest.as_ref() {
            Some(manifest) => serde_json::to_vec_pretty(manifest),
            None => return,
        };
        let entries = self.manifest.as_ref().map(|m| m.entries.len()).unwrap_or(0);
        let bytes = match json {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::warn!(event = "file_manifest_save_failed", error = %err, "接收清单序列化失败");
                return;
            }
        };
        let path = self.dir.join(MANIFEST_FILE);
        let tmp = self.dir.join(format!("{MANIFEST_FILE}.tmp"));
        let result = std::fs::create_dir_all(&self.dir)
            .and_then(|_| std::fs::write(&tmp, &bytes))
            .and_then(|_| std::fs::rename(&tmp, &path));
        match result {
            Ok(()) => {
                self.manifest_dirty = 0;
                tracing::debug!(
                    event = "file_manifest_saved",
                    entries,
                    path = %path.display(),
                    "接收清单已保存"
                );
            }
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                tracing::warn!(
                    event = "file_manifest_save_failed",
                    path = %path.display(),
                    error = %err,
                    "接收清单保存失败，下次仍可重传"
                );
            }
        }
    }
}

impl Drop for FileReceiver {
    /// 进程/会话中途消失时也别留半成品：Drop 里兜底删 .part。
    ///
    /// 正常路径由 finish / cancel 处理；这里只是保证"任何退出方式"都不留垃圾。
    fn drop(&mut self) {
        // 会话结束（含进程被关）时把清单落盘：下次连上来才知道哪些文件已经收过。
        self.save_manifest();
        if let Some(active) = self.active.take() {
            drop(active.file);
            let _ = std::fs::remove_file(&active.part);
        }
    }
}

/// 递归收集目录下的文件，产出 (绝对路径, 相对目录)。
///
/// 相对目录用 / 分隔、空串表示根：协议里只传相对位置，绝不让发送方决定绝对路径。
pub fn collect_files(
    root: &Path,
    rel: &str,
    out: &mut Vec<(PathBuf, String)>,
) -> Result<(), FileError> {
    if out.len() >= MAX_DIR_FILES {
        return Ok(());
    }
    let mut entries: Vec<std::fs::DirEntry> = std::fs::read_dir(root)
        .map_err(|e| FileError::Io(format!("读取目录失败 {}: {e}", root.display())))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            // 符号链接可能指回上层目录，跟着走就是无限递归。
            tracing::debug!(path = %path.display(), "跳过符号链接");
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if ft.is_dir() {
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            collect_files(&path, &child_rel, out)?;
        } else if ft.is_file() {
            out.push((path, rel.to_string()));
        }
    }
    Ok(())
}

/// 递归发送目录时的文件数上限。
///
/// 只为防止误选到 `C:\` 这种目录把会话拖死；正常目录远到不了这个量级。
pub const MAX_DIR_FILES: usize = 10_000;

/// 发送方：把本地文件切成块；摘要必须在发 FileStart 之前算完（接收方要用它认续传），代价是一次顺序预读。
#[derive(Debug)]
pub struct FileSender {
    name: String,
    size: u64,
    file: File,
    sent: u64,
    digest: [u8; 32],
}

impl FileSender {
    pub fn open(path: &Path) -> Result<Self, FileError> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(FileError::InvalidName(format!(
                "{} 不是普通文件",
                path.display()
            )));
        }
        if meta.len() > MAX_FILE_SIZE {
            return Err(FileError::TooLarge(meta.len()));
        }
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| FileError::InvalidName("文件名无法转为 UTF-8".into()))?
            .to_string();
        // 发送前也清理一次：本机文件名可能带 Windows 不接受的字符组合，
        // 与其让对端拒绝，不如在这里就报错。
        let name = sanitize_file_name(&name)?;
        let mut scan = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = scan.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest: [u8; 32] = hasher.finalize().into();
        drop(scan);
        let file = File::open(path)?;
        tracing::debug!(
            event = "file_send_open",
            path = %path.display(),
            size = meta.len(),
            digest = %hex(&digest),
            "准备发送文件"
        );
        Ok(Self {
            name,
            size: meta.len(),
            file,
            sent: 0,
            digest,
        })
    }

    /// 从 `offset` 处开始发（断点续传）：接收方已经有的字节不再重发。
    pub fn seek_to(&mut self, offset: u64) -> Result<(), FileError> {
        if offset > self.size {
            return Err(FileError::Overflow {
                expected: self.size,
                written: offset,
                incoming: 0,
            });
        }
        self.file.seek(SeekFrom::Start(offset))?;
        self.sent = offset;
        Ok(())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// 整文件 SHA-256（打开时就已算好，与发到第几块无关）。
    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }

    /// 取下块数据，None 表示已到文件末尾；块大小固定为 MAX_FILE_CHUNK（最后一块可能更短）。
    pub fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, FileError> {
        self.next_chunk_sized(MAX_FILE_CHUNK)
    }

    /// Read a bounded chunk so live sessions can pace at sub-frame granularity.
    pub fn next_chunk_sized(&mut self, limit: usize) -> Result<Option<Vec<u8>>, FileError> {
        let mut buf = vec![0u8; limit.clamp(1, MAX_FILE_CHUNK)];
        let mut filled = 0usize;
        while filled < buf.len() {
            match self.file.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(FileError::Io(e.to_string())),
            }
        }
        if filled == 0 {
            return Ok(None);
        }
        buf.truncate(filled);
        self.sent += filled as u64;
        Ok(Some(buf))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static COUNTER: AtomicU32 = AtomicU32::new(0);

    /// 每个测试一个独立目录，避免并行执行时互相踩。
    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "hrafnspan-files-{}-{}-{}",
            std::process::id(),
            tag,
            n
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).expect("创建临时目录失败");
        p
    }

    #[test]
    fn sanitize_accepts_normal_names() {
        for ok in ["a.txt", "报告 2026.pdf", "a b.txt", "x.tar.gz", "无扩展名"] {
            assert_eq!(
                sanitize_file_name(ok).expect("应当接受"),
                ok,
                "正常文件名不该被改写"
            );
        }
        // 拖拽路径只取最后一段
        assert_eq!(
            sanitize_file_name("C:/Users/me/文档/a.txt").expect("应当接受"),
            "a.txt"
        );
        // 前后空格要去掉（Windows 本来也不允许）
        assert_eq!(sanitize_file_name("  a.txt  ").expect("应当接受"), "a.txt");
        // 反斜杠路径只取最后一段：绝不按对端给的目录去写
        let backslash = char::from(92u8);
        assert_eq!(
            sanitize_file_name(&format!("a{backslash}b.txt")).expect("应当接受"),
            "b.txt"
        );
        assert_eq!(
            sanitize_file_name(&format!("..{backslash}evil.exe")).expect("应当接受"),
            "evil.exe"
        );
    }

    #[test]
    fn sanitize_rejects_dangerous_names() {
        let tab = char::from(9u8);
        let mut bad: Vec<String> = vec![
            String::new(),
            "   ".to_string(),
            ".".to_string(),
            "..".to_string(),
            "CON".to_string(),
            "con.txt".to_string(),
            "NUL.log".to_string(),
            "COM1".to_string(),
            "a:b.txt".to_string(),
            "a?.txt".to_string(),
            "a*.txt".to_string(),
            "a|b.txt".to_string(),
            "a<b.txt".to_string(),
            "a>b.txt".to_string(),
            "end.".to_string(),
            format!("tab{tab}name"),
            format!("quote{}name", char::from(34u8)),
        ];
        bad.push("x".repeat(MAX_FILE_NAME + 1));
        for name in bad {
            assert!(
                sanitize_file_name(&name).is_err(),
                "危险文件名必须被拒绝: {name:?}"
            );
        }
        // 恰好到上限应当接受
        assert!(sanitize_file_name(&"x".repeat(MAX_FILE_NAME)).is_ok());
        // 结尾空格只是被裁掉（Windows 本来也会吃掉），不算错误
        assert_eq!(sanitize_file_name("end ").expect("应当接受"), "end");
        // 但结尾的点必须报错：否则 "a." 落盘成 "a"，双方看到的名字不一致
        assert!(sanitize_file_name("a.").is_err());
    }

    #[test]
    fn unique_path_does_not_overwrite() {
        let dir = temp_dir("unique");
        let first = unique_path(&dir, "a.txt");
        assert_eq!(first, dir.join("a.txt"));
        std::fs::write(&first, b"x").unwrap();

        let second = unique_path(&dir, "a.txt");
        assert_eq!(second, dir.join("a (1).txt"));
        std::fs::write(&second, b"y").unwrap();

        let third = unique_path(&dir, "a.txt");
        assert_eq!(third, dir.join("a (2).txt"));

        // 无扩展名的文件也要能递增
        let noname = unique_path(&dir, "README");
        std::fs::write(&noname, b"z").unwrap();
        assert_eq!(unique_path(&dir, "README"), dir.join("README (1)"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn receiver_writes_exact_bytes() {
        let dir = temp_dir("recv");
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut rx = FileReceiver::new(dir.join("out"));
        let (target, offset) = rx
            .begin(
                9,
                "data.bin",
                payload.len() as u64,
                Sha256::digest(&payload).into(),
            )
            .expect("开始失败");
        assert_eq!(offset, 0, "全新传输必须从 0 开始");
        assert_eq!(target.file_name().unwrap(), "data.bin");
        assert!(rx.is_active());

        for chunk in payload.chunks(MAX_FILE_CHUNK) {
            rx.write(9, chunk).expect("写入失败");
        }
        let (path, written) = rx.finish(9, None).expect("完成失败");
        assert_eq!(written, payload.len() as u64);
        assert_eq!(std::fs::read(&path).unwrap(), payload);
        assert!(!rx.is_active());

        // .part 必须已经被改名，不能残留
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("part"))
            .collect();
        assert!(leftovers.is_empty(), "不应留下 .part 文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn receiver_rejects_overflow_and_wrong_id() {
        let dir = temp_dir("overflow");
        let mut rx = FileReceiver::new(dir.join("out"));
        rx.begin(1, "small.bin", 10, [0u8; 32]).expect("开始失败");

        // 编号不对
        assert!(matches!(
            rx.write(2, b"abc"),
            Err(FileError::WrongTransfer { .. })
        ));
        // 声明 10 字节，写 8 + 5 超了
        rx.write(1, &[0u8; 8]).expect("8 字节合法");
        assert!(matches!(
            rx.write(1, &[0u8; 5]),
            Err(FileError::Overflow { .. })
        ));
        // 超发被拒后已写字节不受影响
        assert_eq!(rx.written(), 8);

        // 实际不足就 finish 必须失败，并且不留文件
        assert!(matches!(
            rx.finish(1, None),
            Err(FileError::SizeMismatch { .. })
        ));
        let files: Vec<_> = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(files.is_empty(), "失败的传输不能留下文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn abandon_keeps_part_and_next_session_resumes() {
        let dir = temp_dir("abandon");
        let payload = vec![0x5au8; 200_000];
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let first_half = 90_000usize;

        let mut rx = FileReceiver::new(&dir);
        rx.begin(1, "a.bin", payload.len() as u64, digest)
            .expect("begin");
        rx.write(1, &payload[..first_half]).expect("write");
        // 连接被掐断：abandon 必须留下 .part，否则下次只能从头再来。
        let (part, written) = rx.abandon().expect("abandon returns the part");
        assert_eq!(written, first_half as u64);
        assert!(part.exists(), "abandon 之后半成品必须还在");
        assert_eq!(
            std::fs::metadata(&part).expect("part metadata").len(),
            first_half as u64
        );

        // 下一段会话（新的接收器）：同一个摘要要能把半成品认回来。
        let mut rx2 = FileReceiver::new(&dir);
        let (_path, offset) = rx2
            .begin(2, "a.bin", payload.len() as u64, digest)
            .expect("resume begin");
        assert_eq!(offset, first_half as u64, "必须从半成品末尾续传");
        rx2.write(2, &payload[first_half..]).expect("resume write");
        let (_final_path, total) = rx2.finish(2, Some(digest)).expect("finish");
        assert_eq!(total, payload.len() as u64);
        let got = std::fs::read(dir.join("a.bin")).expect("read final");
        assert_eq!(got, payload);
        assert!(
            std::fs::read_dir(&dir)
                .expect("read dir")
                .flatten()
                .all(|e| !e.file_name().to_string_lossy().ends_with(".part")),
            "收完之后不能留下 .part"
        );
    }

    #[test]
    fn cancel_removes_partial_file() {
        let dir = temp_dir("cancel");
        let mut rx = FileReceiver::new(dir.join("out"));
        rx.begin(5, "big.bin", 1_000_000, [0u8; 32])
            .expect("开始失败");
        rx.write(5, &[7u8; 4096]).expect("写入失败");
        rx.cancel("用户取消");
        assert!(!rx.is_active());
        let files: Vec<_> = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(files.is_empty(), "中止后不能留半成品");

        // 中止后可以开始新传输
        rx.begin(6, "next.bin", 1, [1u8; 32])
            .expect("新传输应当可以开始");
        // 直接 drop（模拟会话被杀）也不能留 .part
        drop(rx);
        let files: Vec<_> = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(files.is_empty(), "Drop 之后也不能留半成品");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sender_chunks_and_total_is_stable() {
        let dir = temp_dir("send");
        let path = dir.join("big.bin");
        // 2.5 块，能同时验证"中间块满"和"最后一块短"
        let total = MAX_FILE_CHUNK * 2 + MAX_FILE_CHUNK / 2;
        let payload: Vec<u8> = (0..total).map(|i| (i % 97) as u8).collect();
        std::fs::write(&path, &payload).unwrap();

        let mut tx = FileSender::open(&path).expect("打开失败");
        assert_eq!(tx.size(), total as u64);
        assert_eq!(tx.name(), "big.bin");

        let mut collected = Vec::new();
        let mut chunks = 0;
        while let Some(chunk) = tx.next_chunk().expect("读块失败") {
            assert!(chunk.len() <= MAX_FILE_CHUNK);
            if tx.sent() < total as u64 {
                assert_eq!(chunk.len(), MAX_FILE_CHUNK, "非末块必须是满块");
            }
            chunks += 1;
            collected.extend_from_slice(&chunk);
        }
        assert_eq!(chunks, 3);
        assert_eq!(collected, payload);
        assert_eq!(tx.sent(), total as u64);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn digest_roundtrip_and_mismatch_removes_part() {
        let dir = temp_dir("digest");
        let payload: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        // 发送端：分块读完后拿到的摘要必须等于直接对整块数据求的摘要
        let src = dir.join("src.bin");
        std::fs::write(&src, &payload).unwrap();
        let mut tx = FileSender::open(&src).expect("打开失败");
        while tx.next_chunk().expect("读块失败").is_some() {}
        let sent_digest = tx.digest();
        let expected: [u8; 32] = Sha256::digest(&payload).into();
        assert_eq!(sent_digest, expected, "发送端摘要必须等于内容摘要");

        // 接收端：摘要一致时落盘成功
        let mut rx = FileReceiver::new(dir.join("ok"));
        rx.begin(
            1,
            "src.bin",
            payload.len() as u64,
            Sha256::digest(&payload).into(),
        )
        .expect("开始失败");
        for chunk in payload.chunks(MAX_FILE_CHUNK) {
            rx.write(1, chunk).expect("写入失败");
        }
        let (path, written) = rx.finish(1, Some(expected)).expect("摘要一致应当成功");
        assert_eq!(written, payload.len() as u64);
        assert_eq!(std::fs::read(&path).unwrap(), payload);

        // 接收端：摘要不一致必须失败，且不留 .part（长度对但内容错，只有摘要能发现）
        let mut rx = FileReceiver::new(dir.join("bad"));
        rx.begin(
            2,
            "src.bin",
            payload.len() as u64,
            Sha256::digest(&payload).into(),
        )
        .expect("开始失败");
        for chunk in payload.chunks(MAX_FILE_CHUNK) {
            rx.write(2, chunk).expect("写入失败");
        }
        let mut wrong = expected;
        wrong[0] ^= 0xFF;
        assert!(matches!(
            rx.finish(2, Some(wrong)),
            Err(FileError::DigestMismatch { .. })
        ));
        let files: Vec<_> = std::fs::read_dir(dir.join("bad"))
            .unwrap()
            .filter_map(|e| e.ok())
            .collect();
        assert!(files.is_empty(), "校验失败不能留下文件");

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn resume_continues_from_existing_part() {
        let dir = temp_dir("resume");
        let payload: Vec<u8> = (0..300_000u32).map(|i| (i % 241) as u8).collect();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let out = dir.join("out");

        // 第一次只写前半截然后中断：模拟链路断开后留下 .part
        let half = payload.len() / 2;
        {
            let mut rx = FileReceiver::new(out.clone());
            let (_, offset) = rx
                .begin(1, "big.bin", payload.len() as u64, digest)
                .expect("开始失败");
            assert_eq!(offset, 0);
            // 断开时不能删 .part：续传正是靠它。这里用 mem::forget 跳过 Drop 的清理。
            rx.write(1, &payload[..half]).expect("写入失败");
            std::mem::forget(rx);
        }

        // 第二次：新的接收器必须发现半成品并从 half 接着写
        let mut rx = FileReceiver::new(out.clone());
        let (target, offset) = rx
            .begin(2, "big.bin", payload.len() as u64, digest)
            .expect("开始失败");
        assert_eq!(offset, half as u64, "必须从半成品末尾续传");
        assert_eq!(rx.written(), half as u64);
        rx.write(2, &payload[half..]).expect("写入失败");
        let (path, written) = rx.finish(2, Some(digest)).expect("续传后应当校验通过");
        assert_eq!(written, payload.len() as u64);
        assert_eq!(path, target);
        assert_eq!(std::fs::read(&path).unwrap(), payload);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_refuses_other_content() {
        let dir = temp_dir("resume-other");
        let out = dir.join("out");
        std::fs::create_dir_all(&out).unwrap();
        let digest_a: [u8; 32] = Sha256::digest(b"aaaa").into();
        let digest_b: [u8; 32] = Sha256::digest(b"bbbb").into();

        // 留下 A 的半成品
        {
            let mut rx = FileReceiver::new(out.clone());
            rx.begin(1, "x.bin", 8, digest_a).expect("开始失败");
            rx.write(1, b"aaaa").expect("写入失败");
            std::mem::forget(rx);
        }

        // 内容不同的 B：绝不能续，必须从 0 开始，且 A 的半成品被清掉
        let mut rx = FileReceiver::new(out.clone());
        let (_, offset) = rx.begin(2, "x.bin", 8, digest_b).expect("开始失败");
        assert_eq!(offset, 0, "内容不同的同名文件不得续传");
        let parts: Vec<_> = std::fs::read_dir(&out)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(parts.len(), 1, "应当只剩本次的半成品: {parts:?}");
        assert!(parts[0].ends_with(".part"));
        rx.cancel("测试结束");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sender_seek_makes_resume_cheap() {
        let dir = temp_dir("seek");
        let path = dir.join("big.bin");
        let total = MAX_FILE_CHUNK * 3;
        let payload: Vec<u8> = (0..total).map(|i| (i % 89) as u8).collect();
        std::fs::write(&path, &payload).unwrap();

        let mut tx = FileSender::open(&path).expect("打开失败");
        assert_eq!(tx.digest(), <[u8; 32]>::from(Sha256::digest(&payload)));
        // 从第二块开头续发：只需发后面的 2 块
        tx.seek_to(MAX_FILE_CHUNK as u64).expect("定位失败");
        assert_eq!(tx.sent(), MAX_FILE_CHUNK as u64);
        let mut collected = Vec::new();
        while let Some(chunk) = tx.next_chunk().expect("读块失败") {
            collected.extend_from_slice(&chunk);
        }
        assert_eq!(collected, payload[MAX_FILE_CHUNK..].to_vec());
        assert_eq!(tx.sent(), total as u64);
        // 摘要仍然是整文件的，不因为跳过了前半截而变
        assert_eq!(tx.digest(), <[u8; 32]>::from(Sha256::digest(&payload)));

        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn collect_files_walks_sorted_and_keeps_relative_dirs() {
        let dir = temp_dir("collect");
        std::fs::create_dir_all(dir.join("a").join("b")).unwrap();
        std::fs::write(dir.join("top.txt"), b"top").unwrap();
        std::fs::write(dir.join("a").join("mid.log"), b"mid").unwrap();
        std::fs::write(dir.join("a").join("b").join("deep.bin"), b"deep").unwrap();

        let mut out: Vec<(PathBuf, String)> = Vec::new();
        collect_files(&dir, "", &mut out).expect("收集失败");
        assert_eq!(out.len(), 3, "三个文件都要收进来: {out:?}");
        let rels: Vec<&str> = out.iter().map(|(_, r)| r.as_str()).collect();
        assert!(rels.contains(&""), "根层文件要用空串表示");
        assert!(rels.contains(&"a"), "一级子目录");
        assert!(rels.contains(&"a/b"), "二级子目录必须逐级累积");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sender_rejects_directory() {
        let dir = temp_dir("dir-reject");
        assert!(FileSender::open(&dir).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_dir_accepts_relative_dirs() {
        assert_eq!(sanitize_dir_path("").expect("空目录应当合法"), "");
        assert_eq!(sanitize_dir_path("a").expect("单段"), "a");
        assert_eq!(sanitize_dir_path("a/b/c").expect("多段"), "a/b/c");
        assert_eq!(
            sanitize_dir_path(" 报告/2026 ").expect("去空格"),
            "报告/2026"
        );
    }

    #[test]
    fn sanitize_dir_rejects_traversal() {
        let bad = [
            "/abs", "a/", "a//b", ".", "..", "a/../b", "a/./b", "a\\b", "C:/x", "a/CON", "a/end.",
            "a/b:c",
        ];
        for raw in bad {
            assert!(sanitize_dir_path(raw).is_err(), "必须拒绝: {raw}");
        }
    }

    #[test]
    fn begin_tree_writes_into_subdir() {
        let dir = temp_dir("tree");
        let payload: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let mut rx = FileReceiver::new(dir.join("recv"));
        let (path, offset) = rx
            .begin_tree(7, "projects/sub", "doc.bin", payload.len() as u64, digest)
            .expect("开始失败");
        assert_eq!(offset, 0);
        rx.write(7, &payload).expect("写入失败");
        let (final_path, written) = rx.finish(7, Some(digest)).expect("完成失败");
        assert_eq!(written, payload.len() as u64);
        assert_eq!(final_path, path);
        // 目录结构必须被还原，内容逐字节一致
        assert!(final_path.ends_with(std::path::Path::new("projects").join("sub").join("doc.bin")));
        assert_eq!(std::fs::read(&final_path).unwrap(), payload);

        // 同一目录再传一次：不许覆盖，编号递增
        let mut rx2 = FileReceiver::new(dir.join("recv"));
        rx2.begin_tree(
            8,
            "projects/sub",
            "doc.bin",
            4,
            Sha256::digest(b"next").into(),
        )
        .expect("开始失败");
        rx2.write(8, b"next").expect("写入失败");
        let (second, _) = rx2
            .finish(8, Some(Sha256::digest(b"next").into()))
            .expect("完成失败");
        assert_ne!(second, final_path);
        assert!(second.ends_with("doc (1).bin"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn begin_tree_rejects_traversal() {
        let dir = temp_dir("tree-evil");
        let mut rx = FileReceiver::new(dir.join("recv"));
        let digest: [u8; 32] = Sha256::digest(b"x").into();
        assert!(rx.begin_tree(1, "../escape", "a.bin", 1, digest).is_err());
        assert!(rx.begin_tree(1, "a/../../b", "a.bin", 1, digest).is_err());
        assert!(rx.begin_tree(1, "/abs", "a.bin", 1, digest).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tree_resume_skips_already_received_file() {
        let dir = temp_dir("tree-skip");
        let payload: Vec<u8> = (0..120_000u32).map(|i| (i % 241) as u8).collect();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let root = dir.join("recv");
        {
            let mut rx = FileReceiver::new(&root);
            let (_p, offset) = rx
                .begin_tree(1, "album/2026", "clip.bin", payload.len() as u64, digest)
                .expect("开始失败");
            assert_eq!(offset, 0);
            rx.write(1, &payload).expect("写入失败");
            rx.finish(1, Some(digest)).expect("完成失败");
        } // Drop 负责把清单落盘

        // 断线重连：同一目录同一份文件应当直接"已完成"，一个字节都不再传。
        let mut rx = FileReceiver::new(&root);
        let (path, offset) = rx
            .begin_tree(2, "album/2026", "clip.bin", payload.len() as u64, digest)
            .expect("续传开始失败");
        assert_eq!(
            offset,
            payload.len() as u64,
            "已收完的文件应当直接返回 size"
        );
        // 发送方拿到 offset == size 不会再发数据，finish 只是确认。
        let (done, written) = rx.finish(2, Some(digest)).expect("确认失败");
        assert_eq!(written, payload.len() as u64);
        assert_eq!(done, path);
        assert_eq!(std::fs::read(&done).unwrap(), payload);
        // 跳过重传不能多出一份 "clip (1).bin"
        let copies: Vec<String> = std::fs::read_dir(root.join("album").join("2026"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("clip"))
            .collect();
        assert_eq!(
            copies,
            vec!["clip.bin".to_string()],
            "跳过重传时不该复制文件"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tree_resume_does_not_skip_changed_content() {
        let dir = temp_dir("tree-skip-changed");
        let root = dir.join("recv");
        let first = b"same-size-v1".to_vec();
        let second = b"same-size-v2".to_vec();
        assert_eq!(first.len(), second.len());
        let d1: [u8; 32] = Sha256::digest(&first).into();
        let d2: [u8; 32] = Sha256::digest(&second).into();
        {
            let mut rx = FileReceiver::new(&root);
            rx.begin_tree(1, "", "a.bin", first.len() as u64, d1)
                .expect("begin");
            rx.write(1, &first).expect("write");
            rx.finish(1, Some(d1)).expect("finish");
        }
        let mut rx = FileReceiver::new(&root);
        let (_p, offset) = rx
            .begin_tree(2, "", "a.bin", second.len() as u64, d2)
            .expect("begin2");
        assert_eq!(offset, 0, "内容变了就不能跳过，必须重传");
        rx.write(2, &second).expect("write2");
        let (path, _) = rx.finish(2, Some(d2)).expect("finish2");
        assert!(
            path.ends_with("a (1).bin"),
            "新内容另存一份，不能覆盖旧文件"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tree_resume_rechecks_disk_before_skipping() {
        let dir = temp_dir("tree-skip-gone");
        let root = dir.join("recv");
        let payload = b"gone-case".to_vec();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        {
            let mut rx = FileReceiver::new(&root);
            rx.begin_tree(1, "d", "a.bin", payload.len() as u64, digest)
                .expect("begin");
            rx.write(1, &payload).expect("write");
            rx.finish(1, Some(digest)).expect("finish");
        }
        // 用户把文件删了：清单还记着，但不能凭清单就说"已完成"。
        std::fs::remove_file(root.join("d").join("a.bin")).expect("删文件");
        let mut rx = FileReceiver::new(&root);
        let (_p, offset) = rx
            .begin_tree(2, "d", "a.bin", payload.len() as u64, digest)
            .expect("begin2");
        assert_eq!(offset, 0, "文件不在了就必须真传");
        rx.write(2, &payload).expect("write2");
        rx.finish(2, Some(digest)).expect("finish2");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_manifest_falls_back_to_empty() {
        let dir = temp_dir("tree-manifest-bad");
        let root = dir.join("recv");
        std::fs::create_dir_all(&root).expect("建目录");
        std::fs::write(root.join(MANIFEST_FILE), b"{not json").expect("写坏清单");
        let payload = b"zz".to_vec();
        let digest: [u8; 32] = Sha256::digest(&payload).into();
        let mut rx = FileReceiver::new(&root);
        let (_p, offset) = rx
            .begin_tree(1, "d", "a.bin", payload.len() as u64, digest)
            .expect("坏清单不该让传输失败");
        assert_eq!(offset, 0);
        rx.write(1, &payload).expect("write");
        rx.finish(1, Some(digest)).expect("finish");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
