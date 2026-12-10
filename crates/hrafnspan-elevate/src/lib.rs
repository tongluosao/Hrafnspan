//! 安全桌面（UAC / 登录界面的 Winlogon 桌面）上的持续串流与注入。
//!
//! 用户令牌打不开 Winlogon 桌面（OpenDesktop 直接 ERROR_ACCESS_DENIED=5），只有 SYSTEM 上下文能开：
//! 服务轮询安全桌面并写 episode.json（session/nonce）→ 复制 winlogon.exe 令牌（不是 WTSQueryUserToken）
//! 以 CreateProcessAsUserW 把助手派生到 winsta0\\Winlogon → 助手持续采帧写共享内存（shm）并从命名管道（ctl）收注入。
//! 消费侧只需 episode.json 的 session/nonce，段名与管道名由 shm::shm_name / ctl::pipe_name 算出。
//! 所有 Win32 失败路径都把 GetLastError / HRESULT 原样带出去，不做「看起来成功」的兜底。

pub mod ctl;
pub mod desk;
pub mod desktop_input;
pub mod episode;
pub mod feed;
pub mod helper;
pub mod inject;
pub mod png;
pub mod privs;
pub mod sas;
pub mod shm;
pub mod shot;
pub mod svc;
pub mod token;

/// 默认落盘目录：`%PROGRAMDATA%\\Hrafnspan\\uac`（SYSTEM 一定写得进去；用户会话未必）。
pub fn default_out_dir() -> std::path::PathBuf {
    std::env::var_os("HRAFNSPAN_ELEVATE_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("PROGRAMDATA")
                .map(|p| std::path::PathBuf::from(p).join("Hrafnspan").join("uac"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// 追加一行 JSON 日志，并同时打到 stderr：服务进程没有 stdout 接收者，验收证据必须落到可读文件。
pub fn log_line(path: &std::path::Path, value: serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let line = format!("{value}\n");
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    eprint!("{line}");
}
