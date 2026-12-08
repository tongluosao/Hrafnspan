//! 安全桌面（UAC / 登录界面）采集能力的 agent 侧只读接线：服务是否在跑、最新抓图、能否取出 PNG。
//! 采集与注入在 LocalSystem 派生的 hrafnspan-elevate.exe：用户令牌打不开 Winlogon 桌面。

// 取图入口尚未接入协议（现只用 describe_state + spawn_notice_watcher），先允许未使用。
#![allow(dead_code)]

use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// 一次成功落盘的安全桌面采集（PNG 已确认存在）。
#[derive(Debug, Clone)]
pub struct SecureCapture {
    pub png: PathBuf,
    /// ISO-8601 UTC 时间，生产端写入。
    pub when: String,
    pub on_secure_desktop: bool,
    pub blank: bool,
    pub width: u32,
    pub height: u32,
    /// `dxgi` 或 `gdi`：静态桌面会被复制接口跳过。
    pub backend: String,
    /// 注入结果；`None` 表示这次没请求注入。
    pub click_ok: Option<bool>,
    pub click_backend: Option<String>,
    /// 按键注入结果；`None` 表示这次没请求按键。
    /// UAC 对话框上的 Esc 等价「否」，所以 `key=esc-ok` 就是用户拒绝了这次提权。
    pub key_ok: Option<bool>,
    pub key_spec: Option<String>,
}

impl SecureCapture {
    /// 采集耗时多久以前（拿不到时间戳时返回 `None`）。
    pub fn age(&self) -> Option<Duration> {
        let then = parse_iso_utc(&self.when)?;
        // 时钟回拨/未来时间戳时 duration_since 会报错，这里当作「未知年龄」而不是失败。
        SystemTime::now().duration_since(then).ok()
    }

    /// 一句话描述，给日志/客户端状态条用。
    pub fn summary(&self) -> String {
        format!(
            "{}x{} {} {} png={} click={} key={}",
            self.width,
            self.height,
            self.backend,
            if self.on_secure_desktop {
                "secure-desktop"
            } else {
                "desktop"
            },
            self.png.display(),
            match self.click_ok {
                Some(true) => "ok",
                Some(false) => "failed",
                None => "none",
            },
            match (&self.key_spec, self.key_ok) {
                (Some(spec), Some(true)) => format!("{spec}-ok"),
                (Some(spec), _) => format!("{spec}-failed"),
                (None, _) => "none".to_string(),
            }
        )
    }
}

/// 提权服务是否就绪（已安装且在运行）。`false` 时安全桌面采集不可用。
pub fn available() -> bool {
    hrafnspan_elevate::feed::ready()
}

/// 不可用时的中文原因，可用时返回 `None`。
pub fn unavailable_reason() -> Option<&'static str> {
    use hrafnspan_elevate::feed::{service_state, ServiceState};
    match service_state() {
        ServiceState::Running => None,
        ServiceState::Absent => Some("提权服务未安装：管理员程序窗口与 UAC 安全桌面无法采集"),
        ServiceState::Stopped => Some("提权服务已安装但未运行：请启动 HrafnspanElevation 服务"),
        ServiceState::Unknown(_) => Some("无法查询提权服务状态（权限不足或服务控制管理器异常）"),
    }
}

/// 给会话状态/诊断输出的一句话。
pub fn describe_state() -> String {
    match unavailable_reason() {
        None => format!(
            "安全桌面采集：可用（服务运行中，{}）",
            capture_dir().display()
        ),
        Some(why) => format!("安全桌面采集：不可用（{why}）"),
    }
}

/// 采集目录（与生产端一致）。
pub fn capture_dir() -> PathBuf {
    hrafnspan_elevate::feed::out_dir()
}

/// 最近一次安全桌面采集。
pub fn latest() -> Option<SecureCapture> {
    hrafnspan_elevate::feed::latest(&capture_dir()).map(convert)
}

/// 最近一次采集的 PNG 字节（带上限校验，避免把超大文件塞进传输通道）。
pub fn latest_png(max_bytes: usize) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(rec) = latest() else {
        return Ok(None);
    };
    let meta = std::fs::metadata(&rec.png)?;
    if meta.len() as usize > max_bytes {
        anyhow::bail!(
            "安全桌面抓图过大：{} 字节 > 上限 {}（{}）",
            meta.len(),
            max_bytes,
            rec.png.display()
        );
    }
    let bytes = std::fs::read(&rec.png)?;
    if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        anyhow::bail!("安全桌面抓图不是 PNG：{}", rec.png.display());
    }
    Ok(Some(bytes))
}

/// 轮询采集目录：发现新的抓图就沿既有 Notice 通道告知控制端。
/// 复用 CaptureUnavailable——协议语义正是「采集暂时不可用」，不必新增字段，老控制端只会多一条通告。
pub fn spawn_notice_watcher(
    tx: tokio::sync::mpsc::Sender<hrafnspan_proto::Message>,
    interval: std::time::Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut seen: Option<PathBuf> = None;
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let Some(rec) = latest() else { continue };
            if seen.as_deref() == Some(rec.png.as_path()) {
                continue;
            }
            seen = Some(rec.png.clone());
            let notice = hrafnspan_proto::Notice::new(
                hrafnspan_proto::NoticeLevel::Info,
                hrafnspan_proto::NoticeCode::CaptureUnavailable,
                notice_text(&rec),
            );
            if tx
                .send(hrafnspan_proto::Message::Notice(notice))
                .await
                .is_err()
            {
                break;
            }
        }
    })
}

/// 通告文本：控制端只展示，所以把它写成一句能直接念给人听的话。
fn notice_text(rec: &SecureCapture) -> String {
    if rec.on_secure_desktop {
        format!("安全桌面（UAC/登录界面）已采集：{}", rec.summary())
    } else {
        format!("桌面已采集：{}", rec.summary())
    }
}

fn convert(r: hrafnspan_elevate::feed::CaptureRecord) -> SecureCapture {
    SecureCapture {
        png: r.png,
        when: r.when,
        on_secure_desktop: r.on_secure_desktop,
        blank: r.blank,
        width: r.width,
        height: r.height,
        backend: r.backend,
        click_ok: r.click_ok,
        click_backend: r.click_backend,
        key_ok: r.key_ok,
        key_spec: r.key_spec,
    }
}

/// 解析生产端写入的 `YYYY-MM-DDTHH:MM:SSZ`（只用于算年龄，失败就返回 `None`）。
fn parse_iso_utc(text: &str) -> Option<SystemTime> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 || bytes[4] != b'-' || bytes[10] != b'T' || bytes[13] != b':' {
        return None;
    }
    let num = |from: usize, to: usize| text.get(from..to)?.parse::<i64>().ok();
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, s) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    // days_from_civil 的逆运算：用连续日期数换算回 Unix 秒。
    let days = days_from_civil(y, mo as u32, d as u32);
    let secs = days * 86_400 + h * 3_600 + mi * 60 + s;
    if secs < 0 {
        return None;
    }
    Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs as u64))
}

/// Howard Hinnant 的 days_from_civil（与 `svc.rs` 的 civil_from_days 互逆）。
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = ((m + 9) % 12) as i64;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_producer_timestamp() {
        let t = parse_iso_utc("2026-12-01T00:00:00Z").expect("可解析");
        let secs = t.duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        // 2026-12-01T00:00:00Z 对应的 Unix 秒数。
        assert_eq!(secs, 1_796_083_200);
    }

    #[test]
    fn rejects_garbage_timestamps() {
        assert!(parse_iso_utc("").is_none());
        assert!(parse_iso_utc("2026/12/01 00:00:00").is_none());
        assert!(parse_iso_utc("0000-00-00T00:00:00Z").is_none());
    }

    #[test]
    fn notice_text_marks_secure_desktop() {
        let rec = SecureCapture {
            png: PathBuf::from("C:/x/a.png"),
            when: "2026-12-01T00:00:00Z".into(),
            on_secure_desktop: true,
            blank: false,
            width: 2560,
            height: 1600,
            backend: "gdi".into(),
            click_ok: Some(true),
            click_backend: Some("sendinput".into()),
            key_ok: Some(true),
            key_spec: Some("esc".into()),
        };
        let text = notice_text(&rec);
        assert!(text.contains("安全桌面"), "{text}");
        assert!(text.contains("2560x1600"), "{text}");
        assert!(text.contains("click=ok"), "{text}");
        assert!(text.contains("key=esc-ok"), "{text}");
    }

    #[test]
    fn state_description_is_never_empty() {
        assert!(!describe_state().is_empty());
    }
}
