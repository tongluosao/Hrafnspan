//! 日志初始化。
//!
//! 环境变量 HRAFNSPAN_LOG 控制过滤器（默认 info）；输出到 stderr 避免污染 stdout 上的结构化数据；只允许初始化一次。

use std::io::IsTerminal;
use std::sync::Once;

use tracing_subscriber::EnvFilter;

static INIT: Once = Once::new();

/// 初始化全局日志，重复调用是安全的空操作。
/// 服务模式用：同时写文件（SCM 拉起时没有控制台，stderr 会被丢弃），路径 %LOCALAPPDATA%<app>/logs/service.log，超过 4 MiB 轮转成 service.log.1（只留一代）。
/// 返回日志文件路径，供调用方上报「日志在哪」。
pub fn init_logging_to_file(app: &str) -> Option<std::path::PathBuf> {
    let dir = log_dir(app)?;
    if std::fs::create_dir_all(&dir).is_err() {
        init_logging();
        return None;
    }
    // 同一台机器上可能有多个进程都写文件日志（服务与它的 helper），
    // 用环境变量区分文件名，避免两个进程往同一个文件里交错写。
    let file_name =
        std::env::var("HRAFNSPAN_LOG_FILE").unwrap_or_else(|_| "service.log".to_string());
    let path = dir.join(file_name);
    rotate_if_large(&path);
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(_) => {
            init_logging();
            return None;
        }
    };
    let shared = SharedFile(std::sync::Arc::new(std::sync::Mutex::new(file)));
    INIT.call_once(|| {
        let filter =
            EnvFilter::try_from_env("HRAFNSPAN_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
        let writer = shared;
        // 文件日志不带颜色：转存、grep、CI 里读的都是纯文本。
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(true)
            .with_thread_ids(true)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .try_init();
    });
    Some(path)
}

const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

fn log_dir(app: &str) -> Option<std::path::PathBuf> {
    // 测试环境用 HRAFNSPAN_LOG_DIR 隔离日志，避免写用户真实 APPDATA。
    if let Some(dir) = std::env::var_os("HRAFNSPAN_LOG_DIR") {
        return Some(std::path::PathBuf::from(dir));
    }
    let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)?;
    Some(base.join(app).join("logs"))
}

fn rotate_if_large(path: &std::path::Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= MAX_LOG_BYTES {
        return;
    }
    let _ = std::fs::rename(path, path.with_extension("log.1"));
}

/// 可克隆的文件写入器：tracing 的 MakeWriter 每次要一个新 writer，而文件句柄要共享。
#[derive(Clone)]
struct SharedFile(std::sync::Arc<std::sync::Mutex<std::fs::File>>);

impl std::io::Write for SharedFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // 同时写 stderr：控制台模式下日志不该因为「也写文件」而在眼前消失，
        // 而 SCM 模式下 stderr 没有接收者，写失败也不影响文件那一路。
        let _ = std::io::stderr().write_all(buf);
        match self.0.lock() {
            Ok(mut f) => f.write(buf),
            // 锁中毒说明别的线程 panic 过；这里返回「全部写入」而不是错误，
            // 否则每行日志都会在 stderr 上刷一条二次错误。
            Err(_) => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.0.lock() {
            Ok(mut f) => f.flush(),
            Err(_) => Ok(()),
        }
    }
}

pub fn init_logging() {
    INIT.call_once(|| {
        let filter =
            EnvFilter::try_from_env("HRAFNSPAN_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
        // 只在 stderr 真的是终端时才上色：重定向到文件或 CI 捕获时保持纯文本。
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(true)
            .with_thread_ids(true)
            .with_ansi(std::io::stderr().is_terminal())
            .with_writer(std::io::stderr)
            .try_init();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_is_idempotent() {
        init_logging();
        init_logging();
        tracing::info!("日志初始化测试");
    }
}
