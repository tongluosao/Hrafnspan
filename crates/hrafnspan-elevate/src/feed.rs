//! 消费侧：把提权助手（SYSTEM 身份）落下的 JSONL 日志与 PNG 读出来供主 agent 转发，
//! 并报告提权服务的安装/运行状态，便于界面说明「UAC 安全桌面采集可用 / 需要安装服务」。

use std::path::{Path, PathBuf};

/// 采集目录：与 `svc::WatchConfig` 的默认值保持一致。
pub fn out_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("HRAFNSPAN_ELEVATE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    PathBuf::from(std::env::var("PROGRAMDATA").unwrap_or_else(|_| "C:\\ProgramData".into()))
        .join("Hrafnspan")
        .join("uac")
}

/// 服务与助手共用的日志文件名。
pub fn log_path(dir: &Path) -> PathBuf {
    dir.join("elevate.jsonl")
}

/// 一条成功落盘的安全桌面采集。
#[derive(Debug, Clone)]
pub struct CaptureRecord {
    /// PNG 绝对路径（已确认文件存在）。
    pub png: PathBuf,
    /// ISO-8601 UTC 时间（生产端写入）。
    pub when: String,
    pub on_secure_desktop: bool,
    pub blank: bool,
    pub width: u32,
    pub height: u32,
    pub backend: String,
    /// 注入结果：`None` 表示没有请求注入。
    pub click_ok: Option<bool>,
    pub click_backend: Option<String>,
    /// 按键注入结果：`None` 表示没有请求按键（默认如此——服务不会替用户关 UAC）。
    pub key_ok: Option<bool>,
    /// 按下的键（`esc`/`alt-n`/…）。
    pub key_spec: Option<String>,
}

/// 读取目录里的全部采集记录（按日志顺序，旧的在前）：日志追加写、可能被并发进程持有，按行容错解析，坏行跳过。
pub fn captures(dir: &Path) -> Vec<CaptureRecord> {
    let path = log_path(dir);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("event").and_then(|e| e.as_str()) != Some("secure_capture") {
            continue;
        }
        let Some(png) = v.get("png").and_then(|p| p.as_str()) else {
            continue;
        };
        let png = PathBuf::from(png);
        if !png.is_file() {
            continue;
        }
        out.push(CaptureRecord {
            png,
            when: v
                .get("when")
                .and_then(|w| w.as_str())
                .unwrap_or("")
                .to_string(),
            on_secure_desktop: v
                .get("on_secure_desktop")
                .and_then(|b| b.as_bool())
                .unwrap_or(false),
            blank: v.get("blank").and_then(|b| b.as_bool()).unwrap_or(true),
            width: v.get("width").and_then(|n| n.as_u64()).unwrap_or(0) as u32,
            height: v.get("height").and_then(|n| n.as_u64()).unwrap_or(0) as u32,
            backend: v
                .get("backend")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string(),
            click_ok: v
                .get("click")
                .and_then(|c| c.get("ok"))
                .and_then(|b| b.as_bool()),
            click_backend: v
                .get("click")
                .and_then(|c| c.get("backend"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
            key_ok: v
                .get("key")
                .and_then(|k| k.get("ok"))
                .and_then(|b| b.as_bool()),
            key_spec: v
                .get("key")
                .and_then(|k| k.get("spec"))
                .and_then(|s| s.as_str())
                .map(|s| s.to_string()),
        });
    }
    out
}

/// 最新一条采集（没有则 `None`）。
pub fn latest(dir: &Path) -> Option<CaptureRecord> {
    captures(dir).pop()
}

/// 提权服务的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceState {
    /// 没有安装（客户端应提示用户运行安装程序或提权脚本）。
    Absent,
    Stopped,
    Running,
    /// 查询失败（比如没有 `SC_MANAGER_CONNECT`，或服务控制管理器响应异常）。
    Unknown(u32),
}

#[cfg(windows)]
mod win {
    use super::{ServiceState, SERVICE_NAME};
    use windows::core::PCWSTR;
    use windows::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_STATUS,
    };

    pub fn state() -> ServiceState {
        // SAFETY: 全部句柄在下面成对关闭；字符串用宽字符并在调用期间保持存活。
        unsafe {
            let scm = match OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) {
                Ok(h) => h,
                Err(e) => return ServiceState::Unknown(e.code().0 as u32),
            };
            let name: Vec<u16> = SERVICE_NAME
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_STATUS);
            let svc = match svc {
                Ok(h) => h,
                Err(e) => {
                    let _ = CloseServiceHandle(scm);
                    let code = e.code().0 as u32;
                    // ERROR_SERVICE_DOES_NOT_EXIST(1060) => 没装
                    return if code & 0xFFFF == 1060 {
                        ServiceState::Absent
                    } else {
                        ServiceState::Unknown(code)
                    };
                }
            };
            let mut status = SERVICE_STATUS::default();
            let ok = QueryServiceStatus(svc, &mut status).is_ok();
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            if !ok {
                return ServiceState::Unknown(0);
            }
            if status.dwCurrentState == SERVICE_RUNNING {
                ServiceState::Running
            } else {
                ServiceState::Stopped
            }
        }
    }
}

#[cfg(not(windows))]
mod win {
    use super::ServiceState;
    pub fn state() -> ServiceState {
        ServiceState::Absent
    }
}

/// 提权服务名（与 `svc.rs` 一致）。
pub const SERVICE_NAME: &str = "HrafnspanElevation";

/// 查询提权服务当前状态。
pub fn service_state() -> ServiceState {
    win::state()
}

/// 安全桌面采集是否可能可用：服务必须处于 `Running`。
pub fn ready() -> bool {
    service_state() == ServiceState::Running
}

/// 当前是否有一个**可以立刻读帧**的画面期：episode.json 存在 **且** 共享内存段打得开，agent 据此决定是否现在去 connect 管道。
pub fn episode_ready(out_dir: &Path, session: u32) -> bool {
    let Some(info) = crate::episode::current(out_dir, session) else {
        return false;
    };
    crate::shm::FrameReader::open(session, info.nonce).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_tolerates_missing_log() {
        let dir = std::env::temp_dir().join("hrafnspan-elevate-feed-none");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(captures(&dir).is_empty());
        assert!(latest(&dir).is_none());
    }

    #[test]
    fn episode_ready_is_false_without_episode() {
        let dir = std::env::temp_dir().join("hrafnspan-elevate-feed-episode");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // 没有 episode.json：连"这一轮是什么"都不知道，必须报 false。
        assert!(!episode_ready(&dir, 1));
        // 有 episode.json 但没有对应的共享内存段：报 false（服务还没建好或已崩）。
        crate::episode::write(
            &dir,
            &crate::episode::EpisodeInfo {
                session: 1,
                nonce: 0x5EED_1234,
                pid: 999_999,
                secure: true,
                started_at: "2026-01-01T00:00:00Z".to_string(),
            },
        )
        .unwrap();
        assert!(!episode_ready(&dir, 1));
        // 会话不符同样 false：别的会话的画面期不该让本会话去连。
        assert!(!episode_ready(&dir, 2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn episode_ready_is_true_only_when_episode_and_shm_agree() {
        let dir = std::env::temp_dir().join("hrafnspan-elevate-feed-episode-true");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sid = crate::shm::current_user_sid().expect("本机应能取到自己的 SID");
        // 用时间加 pid 拼一个不撞的 nonce：命名对象是全局的，两个测试并发时不能同名。
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            ^ u64::from(std::process::id());
        let session = 1;
        let mut writer =
            crate::shm::FrameWriter::create(session, nonce, 8, 4, &sid).expect("建段失败");
        crate::episode::write(
            &dir,
            &crate::episode::EpisodeInfo {
                session,
                nonce,
                pid: std::process::id(),
                secure: true,
                started_at: "2026-01-01T00:00:00Z".to_string(),
            },
        )
        .unwrap();
        // 段存在且可打开 → 契约要求 true（agent 据此去 connect 管道）。
        assert!(episode_ready(&dir, session));
        let pixels = vec![0x11u8; 8 * 4 * 4];
        writer.write(&pixels, 1).unwrap();
        drop(writer);
        // 写完就关掉：段名还在（同名对象直到最后一个句柄关闭），但读者能打开吗？
        // Windows 语义：最后一个句柄关闭后对象消失，所以这里必须回到 false。
        assert!(!episode_ready(&dir, session), "段已销毁就必须报 false");
        crate::episode::clear(&dir);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn captures_parses_records_and_skips_dead_pngs() {
        let dir = std::env::temp_dir().join("hrafnspan-elevate-feed-parse");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        std::fs::write(&png, b"not really png").unwrap();
        // 用 serde_json 生成日志行，和生产端一致；手写 format! 会漏掉 Windows 路径里的反斜杠转义。
        let good = serde_json::json!({
            "event": "secure_capture",
            "when": "2026-12-01T00:00:00Z",
            "on_secure_desktop": true,
            "blank": false,
            "width": 2560,
            "height": 1600,
            "backend": "gdi",
            "png": png.display().to_string(),
            "click": { "ok": true, "backend": "sendinput" },
        });
        let dead = serde_json::json!({
            "event": "secure_capture",
            "png": "Z:/nope/missing.png",
        });
        let line = format!("{good}\n{dead}\nnot json\n");
        std::fs::write(log_path(&dir), line).unwrap();
        let got = captures(&dir);
        assert_eq!(got.len(), 1, "只有 PNG 存在的记录才算");
        assert_eq!(got[0].width, 2560);
        assert!(got[0].on_secure_desktop);
        assert_eq!(got[0].click_ok, Some(true));
        assert_eq!(got[0].backend, "gdi");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
