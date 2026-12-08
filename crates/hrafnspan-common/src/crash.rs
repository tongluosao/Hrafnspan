//! 崩溃现场记录：panic 时把消息、位置、线程名与反解调用栈落盘。
//! 默认目录 %LOCALAPPDATA%<APP>/crashes，可用 HRAFNSPAN_CRASH_DIR 覆盖；文件名带 UTC 时间戳与进程号，连续崩溃不会互相覆盖。
//! 记录失败绝不再 panic：崩溃路径里二次 panic 会直接 abort，现场就丢了。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

/// 单个崩溃文件的大小上限，防止在循环里打出几个 GB 的反解栈。
const MAX_REPORT_BYTES: usize = 1 << 20;

/// 同一秒内多次崩溃时的序号。时间戳精确到秒，光靠它 + pid 会在循环崩溃里互相覆盖。
static CRASH_SEQ: AtomicU32 = AtomicU32::new(0);

/// 崩溃记录目录：所有组件共用（文件名含 pid 与序号），排障只看一处；报告正文含进程路径可区分是哪个程序。
pub fn crash_dir(app: &str) -> PathBuf {
    if let Ok(dir) = std::env::var("HRAFNSPAN_CRASH_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    match std::env::var("LOCALAPPDATA") {
        Ok(base) if !base.trim().is_empty() => PathBuf::from(base).join(app).join("crashes"),
        _ => std::env::temp_dir().join(app).join("crashes"),
    }
}

/// 已上报过的报告改名为 `<原名>.sent`：靠文件名记住状态，不需要额外的数据库。
pub const SENT_SUFFIX: &str = ".sent";

/// 列出待上报的崩溃报告，最新的在前；只取 `.log` 且不以 `.sent` 结尾的文件，上报失败不动原文件（下次连接再试）。
pub fn list_pending(dir: &Path) -> Vec<PathBuf> {
    let mut out: Vec<(SystemTime, PathBuf)> = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !name.ends_with(".log") || name.ends_with(SENT_SUFFIX) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        out.push((modified, path));
    }
    // 新的先报：一次连上只发前几份时，最有价值的是最近这次崩溃。
    out.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    out.into_iter().map(|(_, p)| p).collect()
}

/// 标记一份报告已上报。改名而不是删除：原件要留给用户自己看。
pub fn mark_sent(path: &Path) -> std::io::Result<PathBuf> {
    let mut name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(SENT_SUFFIX);
    let target = path.with_file_name(name);
    fs::rename(path, &target)?;
    Ok(target)
}

/// 控制端接收崩溃报告的目录（%LOCALAPPDATA%<APP>/crashes-received），与被控端自己的 crashes 分开，避免同名互相覆盖。
pub fn received_dir(app: &str) -> PathBuf {
    match std::env::var("LOCALAPPDATA") {
        Ok(base) if !base.trim().is_empty() => {
            PathBuf::from(base).join(app).join("crashes-received")
        }
        _ => std::env::temp_dir().join(app).join("crashes-received"),
    }
}

/// 把一段崩溃描述写成文件，返回落盘路径。
pub fn write_crash_report(dir: &Path, payload: &str) -> std::io::Result<PathBuf> {
    fs::create_dir_all(dir)?;
    let pid = std::process::id();
    let stamp = format_utc(SystemTime::now());
    let seq = CRASH_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = dir.join(format!("crash-{stamp}-{pid}-{seq:03}.log"));
    let body = if payload.len() > MAX_REPORT_BYTES {
        // 只在字符边界上截断，避免把 UTF-8 切成半个字导致写文件日志乱码。
        let mut cut = MAX_REPORT_BYTES;
        while cut > 0 && !payload.is_char_boundary(cut) {
            cut -= 1;
        }
        format!("{}\n[崩溃描述超过上限，已截断]\n", &payload[..cut])
    } else {
        payload.to_string()
    };
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    file.write_all(body.as_bytes())?;
    file.sync_all()?;
    Ok(path)
}

/// 安装 panic 钩子。重复调用是空操作；原来的钩子仍会被调用，控制台输出不丢。
pub fn install_panic_hook(app: &'static str) {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(move || {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let report = describe_panic(info);
            match write_crash_report(&crash_dir(app), &report) {
                Ok(path) => eprintln!("崩溃记录已写入：{}", path.display()),
                Err(err) => eprintln!("崩溃记录写入失败：{err}"),
            }
            previous(info);
        }));
    });
}

/// 把 panic 信息整理成可长期保存的文本。
pub fn describe_panic(info: &std::panic::PanicHookInfo<'_>) -> String {
    let message = panic_message(info);
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>");
    describe_report(&message, &location, thread_name)
}

/// 真正的文本组装。拆成纯函数是为了能单测：装全局钩子再制造 panic 会和并行测试互相干扰。
fn describe_report(message: &str, location: &str, thread_name: &str) -> String {
    let message = message.to_string();
    let mut out = String::new();
    out.push_str("=== hrafnspan 崩溃记录 ===\n");
    out.push_str(&format!("时间(UTC): {}\n", format_utc(SystemTime::now())));
    out.push_str(&format!(
        "进程: {} (pid {})\n",
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "<unknown>".into()),
        std::process::id()
    ));
    out.push_str(&format!(
        "版本: {} {}\n",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION")
    ));
    out.push_str(&format!("线程: {thread_name}\n"));
    out.push_str(&format!("位置: {location}\n"));
    out.push_str(&format!("消息: {message}\n"));
    out.push_str("--- 反解调用栈 ---\n");
    out.push_str(&std::backtrace::Backtrace::force_capture().to_string());
    out
}

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "<非字符串消息>".to_string()
    }
}

/// UTC 时间格式化成 20261120-091500，直接进文件名（不含冒号，Windows/跨平台都能用）。
fn format_utc(at: SystemTime) -> String {
    let secs = at
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// 把"1970-01-01 起的天数"换算成公历年月日（Howard Hinnant 的 civil_from_days）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-crash-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn format_utc_matches_known_instants() {
        assert_eq!(format_utc(UNIX_EPOCH), "19700101-000000");
        assert_eq!(
            format_utc(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "20231114-221320"
        );
        // 闰日：2024-02-29T12:34:56Z = 1709210096
        assert_eq!(
            format_utc(UNIX_EPOCH + Duration::from_secs(1_709_210_096)),
            "20240229-123456"
        );
    }

    #[test]
    fn crash_dir_honours_env_override() {
        let base = temp_dir("dir");
        std::env::set_var("HRAFNSPAN_CRASH_DIR", &base);
        assert_eq!(crash_dir("hrafnspan"), base);
        std::env::remove_var("HRAFNSPAN_CRASH_DIR");
    }

    #[test]
    fn writes_report_and_never_overwrites_previous() {
        let dir = temp_dir("write").join("crashes");
        let first = write_crash_report(&dir, "第一次崩溃\n").unwrap();
        let second = write_crash_report(&dir, "第二次崩溃\n").unwrap();
        assert!(first.exists() && second.exists());
        let text = fs::read_to_string(&first).unwrap();
        assert!(text.contains("第一次崩溃"));
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }

    #[test]
    fn oversized_payload_is_truncated_on_char_boundary() {
        let dir = temp_dir("big");
        let payload = "崩".repeat(MAX_REPORT_BYTES);
        let path = write_crash_report(&dir, &payload).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.len() <= MAX_REPORT_BYTES + 64);
        assert!(text.contains("已截断"));
    }

    #[test]
    fn describe_report_keeps_message_location_thread_and_backtrace() {
        let text = describe_report("模拟崩溃：会话码 42", "src/main.rs:12:5", "session-loop");
        assert!(text.contains("模拟崩溃：会话码 42"), "{text}");
        assert!(text.contains("位置: src/main.rs:12:5"), "{text}");
        assert!(text.contains("线程: session-loop"), "{text}");
        assert!(text.contains("反解调用栈"), "{text}");
        assert!(text.contains("时间(UTC): "), "{text}");
    }

    #[test]
    fn sequential_crashes_in_same_second_get_distinct_files() {
        let dir = temp_dir("seq");
        let a = write_crash_report(&dir, "a").unwrap();
        let b = write_crash_report(&dir, "b").unwrap();
        assert_ne!(a, b, "同一秒内两次崩溃不能写进同一个文件");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
    }
}
