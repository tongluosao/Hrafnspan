//! 画面期（episode）发现：一个 nonce 对应一次「安全桌面出现到消失」。
//! 服务与 agent 是两个进程，靠 out_dir 下的 episode.json（64 字节 JSON）约定本轮的共享内存名/管道名；
//! 服务在派生助手之前写好，agent 轮询读取；原子替换保证读者永远看不到半个 JSON。

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

/// episode.json 的文件名。
pub const EPISODE_FILE: &str = "episode.json";

/// 超过这个时间没更新的 episode.json 视为上次崩溃留下的垃圾（12 小时足够覆盖任何真实会话）。
pub const STALE_AFTER: Duration = Duration::from_secs(12 * 60 * 60);

/// 一个画面期的公开信息（服务写、agent 读）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EpisodeInfo {
    pub session: u32,
    pub nonce: u64,
    pub pid: u32,
    pub secure: bool,
    pub started_at: String,
}

/// 落盘格式：nonce 用十六进制字符串，人看得懂、也不会被 JSON 的数字精度坑到。
#[derive(Serialize, Deserialize)]
struct Wire {
    session: u32,
    nonce: String,
    pid: u32,
    started_at: String,
    secure: bool,
}

impl From<&EpisodeInfo> for Wire {
    fn from(info: &EpisodeInfo) -> Self {
        Self {
            session: info.session,
            nonce: format!("{:x}", info.nonce),
            pid: info.pid,
            started_at: info.started_at.clone(),
            secure: info.secure,
        }
    }
}

impl TryFrom<Wire> for EpisodeInfo {
    type Error = anyhow::Error;

    fn try_from(wire: Wire) -> Result<Self> {
        let nonce = u64::from_str_radix(wire.nonce.trim(), 16).map_err(|e| {
            anyhow!(
                "episode.json 里的 nonce 不是十六进制：{:?}（{e}）",
                wire.nonce
            )
        })?;
        Ok(Self {
            session: wire.session,
            nonce,
            pid: wire.pid,
            secure: wire.secure,
            started_at: wire.started_at,
        })
    }
}

/// episode.json 的路径。
pub fn path(out_dir: &Path) -> PathBuf {
    out_dir.join(EPISODE_FILE)
}

/// 生成一个 64 位 nonce：优先 BCryptGenRandom，失败才退到时间戳异或 PID（这里只需「不与上一轮相同」）。
pub fn new_nonce() -> u64 {
    use windows::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    let mut buf = [0u8; 8];
    // SAFETY: buf 是本函数栈上的 8 字节缓冲，长度与声明一致。
    let status = unsafe { BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG) };
    let nonce = u64::from_le_bytes(buf);
    if status.0 == 0 && nonce != 0 {
        return nonce;
    }
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    // 同一纳秒内被调两次的兜底：拿一个进程内自增计数异或进去。
    static FALLBACK_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = FALLBACK_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    (ts.rotate_left(17) ^ u64::from(std::process::id()) ^ seq).max(1)
}

/// 原子写 episode.json：先写 .tmp 再 rename 覆盖，否则 agent 可能读到打开后仍为空的一瞬间。
pub fn write(out_dir: &Path, info: &EpisodeInfo) -> Result<()> {
    std::fs::create_dir_all(out_dir)
        .map_err(|e| anyhow!("建目录 {} 失败：{e}", out_dir.display()))?;
    let target = path(out_dir);
    let tmp = out_dir.join(format!("{EPISODE_FILE}.tmp"));
    let body = serde_json::to_vec(&Wire::from(info))
        .map_err(|e| anyhow!("序列化 episode.json 失败：{e}"))?;
    std::fs::write(&tmp, &body).map_err(|e| anyhow!("写 {} 失败：{e}", tmp.display()))?;
    std::fs::rename(&tmp, &target).map_err(|e| {
        anyhow!(
            "把 {} 重命名成 {} 失败：{e}",
            tmp.display(),
            target.display()
        )
    })?;
    Ok(())
}

/// 读当前 episode；文件不存在、损坏、会话不符、或太旧都返回 None。
pub fn current(out_dir: &Path, session: u32) -> Option<EpisodeInfo> {
    let target = path(out_dir);
    let meta = std::fs::metadata(&target).ok()?;
    let modified = meta.modified().ok()?;
    let age = std::time::SystemTime::now()
        .duration_since(modified)
        .unwrap_or(Duration::ZERO);
    if is_expired(age) {
        return None;
    }
    let body = std::fs::read(&target).ok()?;
    let wire: Wire = serde_json::from_slice(&body).ok()?;
    let info = EpisodeInfo::try_from(wire).ok()?;
    (info.session == session).then_some(info)
}

/// 删除 episode.json（不存在也算成功）。
pub fn clear(out_dir: &Path) {
    let target = path(out_dir);
    if let Err(e) = std::fs::remove_file(&target) {
        if e.kind() != std::io::ErrorKind::NotFound {
            eprintln!(
                "[elevate] 删除 {} 失败：{e}（agent 可能还会看到上一轮的 nonce）",
                target.display()
            );
        }
    }
}

fn is_expired(age: Duration) -> bool {
    age > STALE_AFTER
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-episode-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample(session: u32, nonce: u64) -> EpisodeInfo {
        EpisodeInfo {
            session,
            nonce,
            pid: 4242,
            secure: true,
            started_at: "2026-01-02T03:04:05Z".to_string(),
        }
    }

    #[test]
    fn json_roundtrip_keeps_nonce_exactly() {
        let dir = temp_dir("roundtrip");
        // 高位全 1 的 nonce 最容易在"当成有符号数/浮点"的实现里坏掉。
        let info = sample(7, 0xFFFF_FFFF_FFFF_FFFF);
        write(&dir, &info).unwrap();
        assert_eq!(current(&dir, 7), Some(info.clone()));
        // 会话不符：同一台机器上另一个会话不该看到这一段。
        assert_eq!(current(&dir, 8), None);
        clear(&dir);
        assert_eq!(current(&dir, 7), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_is_atomic_and_leaves_no_tmp() {
        let dir = temp_dir("atomic");
        let info = sample(1, 0xABC);
        write(&dir, &info).unwrap();
        assert!(
            !dir.join(format!("{EPISODE_FILE}.tmp")).exists(),
            "临时文件必须已被 rename 掉"
        );
        // 覆盖写：第二轮的值必须整体替换，不能出现两次写拼在一起。
        let second = sample(1, 0xDEF);
        write(&dir, &second).unwrap();
        assert_eq!(current(&dir, 1), Some(second));
        let body = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(body.starts_with('{'), "文件内容应是纯 JSON：{body}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_or_missing_file_is_none() {
        let dir = temp_dir("corrupt");
        assert_eq!(current(&dir, 1), None);
        std::fs::write(path(&dir), b"not json").unwrap();
        assert_eq!(current(&dir, 1), None);
        std::fs::write(
            path(&dir),
            br#"{"session":1,"nonce":"zz","pid":1,"started_at":"x","secure":true}"#,
        )
        .unwrap();
        assert_eq!(current(&dir, 1), None, "nonce 不是十六进制必须当成无效");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_files_are_ignored() {
        // 纯函数判定，不依赖改文件时间（那要额外依赖）。
        assert!(!is_expired(Duration::from_secs(60)));
        assert!(!is_expired(STALE_AFTER));
        assert!(is_expired(STALE_AFTER + Duration::from_secs(1)));
    }

    #[test]
    fn nonces_do_not_repeat() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..64 {
            let n = new_nonce();
            assert_ne!(n, 0, "nonce 不能是 0（0 会被当成未初始化）");
            assert!(seen.insert(n), "同一进程里连生成 64 个 nonce 都不该撞");
        }
    }
}
