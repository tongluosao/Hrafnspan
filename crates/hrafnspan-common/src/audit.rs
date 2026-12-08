//! 会话审计：每次连接结束追加一行 JSON，回答「谁在什么时候连过这台机器」；日志会轮转且默认不落盘，审计是独立的、记事本可读的小文件。
//! 只记元数据：对端地址、传输方式、时长、帧数、字节数、结束原因；画面、输入、剪贴板、文件名一律不进审计。

use std::io::Write;
use std::path::{Path, PathBuf};

/// 单条会话记录。字段顺序固定，便于人眼比对与 diff。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionRecord {
    /// 会话开始的 Unix 秒（UTC）。
    pub started_unix: u64,
    /// 会话时长（毫秒）。
    pub duration_ms: u64,
    /// 对端网络地址（`ip:port`）。
    pub peer: String,
    /// 传输方式：`tcp` / `tls` / `relay` / `quic`。
    pub transport: String,
    pub frames: u64,
    pub bytes: u64,
    /// 结束原因：`peer_closed` / `error` / `stopped` / `unknown`。
    pub end: String,
}

/// 审计文件所在目录（`<data-dir>/audit`）。
pub fn audit_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("audit")
}

/// 追加一条会话记录，返回写入的文件路径；单文件超过 [`MAX_AUDIT_BYTES`] 时轮转成 `.1`，只保留一代。
pub fn append_session(dir: &Path, rec: &SessionRecord) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("sessions.jsonl");
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > MAX_AUDIT_BYTES {
            let _ = std::fs::rename(&path, dir.join("sessions.1.jsonl"));
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(to_json_line(rec).as_bytes())?;
    file.write_all(b"\n")?;
    Ok(path)
}

/// 审计文件的大小上限（1 MiB ≈ 数千条会话）。
pub const MAX_AUDIT_BYTES: u64 = 1024 * 1024;

/// 序列化成一行 JSON（不依赖 serde：这个格式只有一个方向，手写更小也更好测）。
pub fn to_json_line(rec: &SessionRecord) -> String {
    format!(
        "{{\"started_unix\":{},\"duration_ms\":{},\"peer\":{},\"transport\":{},\"frames\":{},\"bytes\":{},\"end\":{}}}",
        rec.started_unix,
        rec.duration_ms,
        quote(&rec.peer),
        quote(&rec.transport),
        rec.frames,
        rec.bytes,
        quote(&rec.end)
    )
}

/// JSON 字符串字面量：手写而不是 `format!("{:?}")`——Debug 会输出 `\u{1b}` 这类非 JSON 语法，审计文件必须能被普通 JSON 工具直接读。
fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

// 读回：审计要能在没有 JSON 工具、甚至只有记事本的机器上回答「谁连过、连了多久、怎么结束」。自带解析器与汇总器，不引入 serde（common 是底层 crate）。

/// 一行审计记录的解析结果与汇总。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditLog {
    /// 按写入顺序排列的记录（轮转文件在前、当前文件在后）。
    pub records: Vec<SessionRecord>,
    /// 解析不了的行数：文件被人手改过、或被别的程序追加过内容时不为 0。
    pub skipped: usize,
}

/// 读一个审计目录（`sessions.1.jsonl` + `sessions.jsonl`）；目录不存在时返回空记录而不是错误。
pub fn read_log(dir: &Path) -> AuditLog {
    let mut records = Vec::new();
    let mut skipped = 0usize;
    // 轮转文件在前：它是更早的那一段。
    for name in ["sessions.1.jsonl", "sessions.jsonl"] {
        let path = dir.join(name);
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match parse_line(line) {
                Some(rec) => records.push(rec),
                // 坏行不能拖垮整份审计：跳过并计数，把"有记录读不出来"这件事说出来。
                None => skipped += 1,
            }
        }
    }
    AuditLog { records, skipped }
}

/// 解析一行审计记录，字段缺失或类型不对返回 `None`；只认自家写出的固定字段，顺序无所谓。
pub fn parse_line(line: &str) -> Option<SessionRecord> {
    Some(SessionRecord {
        started_unix: field_u64(line, "started_unix")?,
        duration_ms: field_u64(line, "duration_ms")?,
        peer: field_str(line, "peer")?,
        transport: field_str(line, "transport")?,
        frames: field_u64(line, "frames")?,
        bytes: field_u64(line, "bytes")?,
        end: field_str(line, "end")?,
    })
}

/// 汇总结果：用来看"最近都发生了什么"，而不是逐条翻 JSONL。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuditSummary {
    pub sessions: usize,
    pub duration_ms: u64,
    pub frames: u64,
    pub bytes: u64,
    /// 按次数降序、同次数按名字升序。
    pub by_transport: Vec<(String, usize)>,
    pub by_end: Vec<(String, usize)>,
    pub by_peer: Vec<(String, usize)>,
}

impl AuditSummary {
    /// 平均时长；没有记录时为 0。
    pub fn average_duration_ms(&self) -> u64 {
        if self.sessions == 0 {
            0
        } else {
            self.duration_ms / self.sessions as u64
        }
    }
}

/// 汇总一批记录；排序确定（次数降序 + 名字升序），否则两次运行输出不同、脚本无法断言。
pub fn summarize(records: &[SessionRecord]) -> AuditSummary {
    let mut out = AuditSummary {
        sessions: records.len(),
        ..AuditSummary::default()
    };
    let mut transport: Vec<(String, usize)> = Vec::new();
    let mut end: Vec<(String, usize)> = Vec::new();
    let mut peer: Vec<(String, usize)> = Vec::new();
    for rec in records {
        out.duration_ms = out.duration_ms.saturating_add(rec.duration_ms);
        out.frames = out.frames.saturating_add(rec.frames);
        out.bytes = out.bytes.saturating_add(rec.bytes);
        bump(&mut transport, &rec.transport);
        bump(&mut end, &rec.end);
        bump(&mut peer, &rec.peer);
    }
    sort_counts(&mut transport);
    sort_counts(&mut end);
    sort_counts(&mut peer);
    out.by_transport = transport;
    out.by_end = end;
    out.by_peer = peer;
    out
}

fn bump(counts: &mut Vec<(String, usize)>, key: &str) {
    match counts.iter_mut().find(|(k, _)| k == key) {
        Some((_, n)) => *n += 1,
        None => counts.push((key.to_string(), 1)),
    }
}

fn sort_counts(counts: &mut [(String, usize)]) {
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
}

/// 把毫秒说成人话：`1h 02m 03s` / `12m 05s` / `900ms`。
pub fn human_duration(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let total_secs = ms / 1000;
    let (h, m, s) = (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m {s:02}s")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Unix 秒 → `YYYY-MM-DDTHH:MM:SSZ`（UTC）；不引 chrono，日期换算用「以 1970-01-01 为原点的民用历算法」。
pub fn format_utc(unix: u64) -> String {
    let days = (unix / 86_400) as i64;
    let secs = unix % 86_400;
    let (y, m, d) = civil_from_days(days);
    let (hh, mm, ss) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// 1970-01-01 起的天数 → (年, 月, 日)。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// 取 `"key":<number>` 的整数值。
fn field_u64(line: &str, key: &str) -> Option<u64> {
    let rest = after_key(line, key)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse().ok()
}

/// 取 `"key":"..."` 的字符串值（处理 `\" \\ \n \r \t \uXXXX`）。
fn field_str(line: &str, key: &str) -> Option<String> {
    let rest = after_key(line, key)?;
    let mut chars = rest.chars();
    if chars.next()? != '"' {
        return None;
    }
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => return Some(out),
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'u' => {
                    let hex: String = (0..4).filter_map(|_| chars.next()).collect();
                    let code = u32::from_str_radix(&hex, 16).ok()?;
                    out.push(char::from_u32(code)?);
                }
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
}

/// 定位 `"key":` 之后的位置（跳过空白）。
fn after_key<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let needle = format!("\"{key}\":");
    let idx = line.find(&needle)? + needle.len();
    Some(line[idx..].trim_start())
}
#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SessionRecord {
        SessionRecord {
            started_unix: 1_700_000_000,
            duration_ms: 12_345,
            peer: "192.0.2.7:51544".into(),
            transport: "tls".into(),
            frames: 900,
            bytes: 8_123_456,
            end: "peer_closed".into(),
        }
    }

    #[test]
    fn line_is_valid_json_with_expected_fields() {
        let line = to_json_line(&sample());
        let value: serde_json::Value = serde_json::from_str(&line).expect("必须是合法 JSON");
        assert_eq!(value["started_unix"], 1_700_000_000u64);
        assert_eq!(value["duration_ms"], 12_345u64);
        assert_eq!(value["peer"], "192.0.2.7:51544");
        assert_eq!(value["transport"], "tls");
        assert_eq!(value["frames"], 900u64);
        assert_eq!(value["bytes"], 8_123_456u64);
        assert_eq!(value["end"], "peer_closed");
    }

    #[test]
    fn quotes_and_control_chars_are_escaped() {
        let mut rec = sample();
        rec.peer = "a\"b\\c\n\u{1}".into();
        let line = to_json_line(&rec);
        let value: serde_json::Value =
            serde_json::from_str(&line).expect("转义后仍必须是合法 JSON");
        assert_eq!(value["peer"], "a\"b\\c\n\u{1}");
    }

    #[test]
    fn append_writes_one_line_per_session_and_rotates() {
        let dir = std::env::temp_dir().join(format!("hrafnspan-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = append_session(&dir, &sample()).unwrap();
        assert_eq!(path, dir.join("sessions.jsonl"));
        append_session(&dir, &sample()).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2, "两条会话应该是两行");

        // 造一个"超大"文件，下一次追加应该先把旧的轮转掉。
        std::fs::write(&path, vec![b'x'; (MAX_AUDIT_BYTES + 1) as usize]).unwrap();
        append_session(&dir, &sample()).unwrap();
        assert!(dir.join("sessions.1.jsonl").exists(), "旧文件应被轮转");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap().lines().count(),
            1,
            "轮转后新文件只剩刚写的这一条"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn line_round_trips_through_parser() {
        let rec = sample();
        let back = parse_line(&to_json_line(&rec)).expect("自家写的行必须能读回来");
        assert_eq!(back, rec);
    }

    #[test]
    fn parser_handles_escapes_and_field_order() {
        // 字段顺序打乱也要能读：审计文件可能被人手动重排或由别的工具写过。
        let line = r#"{"end":"a\"b\\c\nd","peer":"10.0.0.7:9","bytes":42,"frames":3,"transport":"quic","duration_ms":1200,"started_unix":1700000000}"#;
        let rec = parse_line(line).unwrap();
        assert_eq!(rec.end, "a\"b\\c\nd");
        assert_eq!(rec.peer, "10.0.0.7:9");
        assert_eq!(rec.bytes, 42);
        assert_eq!(rec.frames, 3);
        assert_eq!(rec.transport, "quic");
        assert_eq!(rec.duration_ms, 1200);
    }

    #[test]
    fn broken_lines_are_counted_not_fatal() {
        let dir = std::env::temp_dir().join(format!("hrafnspan-audit-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut text = String::new();
        text.push_str(&to_json_line(&sample()));
        text.push('\n');
        text.push_str("{\"started_unix\":oops}\n");
        // 空行也要能跳过，不是每条记录都写完整（手写或中断都可能留下空行）。
        text.push('\n');
        text.push_str(&to_json_line(&sample()));
        text.push('\n');
        std::fs::write(dir.join("sessions.jsonl"), text).unwrap();
        let log = read_log(&dir);
        assert_eq!(log.records.len(), 2, "两条好行都要留下");
        assert_eq!(log.skipped, 1, "坏行只计数，不能让整份审计读不出来");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_directory_reads_as_empty() {
        let dir = std::env::temp_dir().join("hrafnspan-audit-does-not-exist-xyz");
        let log = read_log(&dir);
        assert!(log.records.is_empty());
        assert_eq!(log.skipped, 0);
    }

    #[test]
    fn rotation_file_is_read_before_current() {
        let dir =
            std::env::temp_dir().join(format!("hrafnspan-audit-order-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = sample();
        old.peer = "old".into();
        let mut new = sample();
        new.peer = "new".into();
        std::fs::write(dir.join("sessions.1.jsonl"), to_json_line(&old) + "\n").unwrap();
        std::fs::write(dir.join("sessions.jsonl"), to_json_line(&new) + "\n").unwrap();
        let log = read_log(&dir);
        assert_eq!(log.records[0].peer, "old");
        assert_eq!(log.records[1].peer, "new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn summary_counts_and_sorts_deterministically() {
        let mut a = sample();
        a.transport = "quic".into();
        a.duration_ms = 1000;
        a.frames = 10;
        let mut b = sample();
        b.transport = "tls".into();
        b.duration_ms = 3000;
        b.frames = 20;
        let mut c = b.clone();
        c.peer = "192.0.2.9:1".into();
        let s = summarize(&[a, b, c]);
        assert_eq!(s.sessions, 3);
        assert_eq!(s.duration_ms, 7000);
        assert_eq!(s.frames, 50);
        assert_eq!(s.average_duration_ms(), 2333);
        // 先按次数降序：tls 两条在前；次数相同再按名字升序（确定性，便于脚本比对）。
        assert_eq!(
            s.by_transport,
            vec![("tls".to_string(), 2), ("quic".to_string(), 1)]
        );
        assert_eq!(s.by_peer[0], ("192.0.2.7:51544".to_string(), 2));
        assert_eq!(s.by_peer[1], ("192.0.2.9:1".to_string(), 1));
    }

    #[test]
    fn human_duration_covers_all_three_ranges() {
        assert_eq!(human_duration(900), "900ms");
        assert_eq!(human_duration(45_000), "45s");
        assert_eq!(human_duration(125_000), "2m 05s");
        assert_eq!(human_duration(3_723_000), "1h 02m 03s");
    }

    #[test]
    fn format_utc_matches_known_timestamps() {
        assert_eq!(format_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        // 闰年 2 月 29 日：日期换算最容易在这里差一天。
        assert_eq!(format_utc(1_709_164_800), "2024-02-29T00:00:00Z");
    }
}
