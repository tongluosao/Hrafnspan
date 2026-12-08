//! 录制崩溃兜底：帧索引边写边落盘（journal）。
//!
//! 正常收尾时 sidecar 索引在 finish 里一次性写出；进程被杀/蓝屏/断电时那份索引不存在，几十 MB 裸 H.264
//! 只能当垃圾扔。这里把每帧的（偏移、长度、时间戳、是否关键帧）追加到 <base>.orj，崩溃后可用 record-repair 重建。
//!
//! 用二进制而非每帧一行 JSON：60fps 下文本要多写好几倍字节，而这是每帧都要付的钱；28 字节/帧 = 1.7 KB/s。
//!
//! 落盘策略：每 30 帧 flush 一次（60fps 约半秒）；断电只丢最后不到一秒的索引，重建时按码流实际长度截断。

use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};

use crate::{sidecar_path, FrameEntry, RecordError, RecordIndex};

/// journal 魔数（ASCII ORJ1，逐字节比较，不涉及端序）。
const MAGIC: [u8; 4] = *b"ORJ1";
const VERSION: u32 = 1;
const HEADER_LEN: usize = 20;
const RECORD_LEN: usize = 28;
/// 每写这么多帧 flush 一次：60fps 约半秒。
const FLUSH_EVERY: u32 = 30;

/// journal 路径：把扩展名换成 .orj（与 sidecar 索引的命名规则对称）。
pub fn journal_path(stream: &Path) -> PathBuf {
    let mut out = stream.to_path_buf();
    out.set_extension("orj");
    out
}

/// 边录边写的帧索引。
pub struct JournalWriter {
    file: BufWriter<File>,
    path: PathBuf,
    pending: u32,
}

impl JournalWriter {
    pub fn create(stream: &Path, width: u32, height: u32) -> Result<Self, RecordError> {
        let path = journal_path(stream);
        let mut file = BufWriter::new(File::create(&path)?);
        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(&MAGIC);
        header[4..8].copy_from_slice(&VERSION.to_le_bytes());
        header[8..12].copy_from_slice(&width.to_le_bytes());
        header[12..16].copy_from_slice(&height.to_le_bytes());
        // 第 16 字节是编码标记：0 = H.264 Annex-B（将来 h265 用 1）。
        file.write_all(&header)?;
        file.flush()?;
        Ok(Self {
            file,
            path,
            pending: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn append(&mut self, entry: &FrameEntry) -> Result<(), RecordError> {
        let mut rec = [0u8; RECORD_LEN];
        rec[0..4].copy_from_slice(&entry.id.to_le_bytes());
        rec[4..12].copy_from_slice(&entry.offset.to_le_bytes());
        rec[12..16].copy_from_slice(&entry.len.to_le_bytes());
        rec[16..24].copy_from_slice(&entry.ts_us.to_le_bytes());
        rec[24] = u8::from(entry.key);
        self.file.write_all(&rec)?;
        self.pending += 1;
        if self.pending >= FLUSH_EVERY {
            self.flush()?;
        }
        Ok(())
    }

    pub fn flush(&mut self) -> Result<(), RecordError> {
        self.file.flush()?;
        self.pending = 0;
        Ok(())
    }
}

/// 从 journal 读回来的内容。
#[derive(Clone, Debug)]
pub struct JournalContents {
    pub width: u32,
    pub height: u32,
    pub entries: Vec<FrameEntry>,
    /// 尾巴上有半条记录（崩溃时正在写）：不算错，只是那条丢弃。
    pub partial_tail: bool,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(raw)
}

/// journal 是否存在（录制正常收尾后会被删掉）。
pub fn has_journal(stream: &Path) -> bool {
    journal_path(stream).exists()
}

pub fn read_journal(stream: &Path) -> Result<JournalContents, RecordError> {
    let path = journal_path(stream);
    let mut bytes = Vec::new();
    File::open(&path)
        .map_err(|e| RecordError::Io(format!("{}: {e}", path.display())))?
        .read_to_end(&mut bytes)?;
    if bytes.len() < HEADER_LEN {
        return Err(RecordError::InvalidIndex(format!(
            "journal 太短（{} 字节）：录制可能刚开始就崩了",
            bytes.len()
        )));
    }
    if bytes[0..4] != MAGIC {
        return Err(RecordError::InvalidIndex(
            "不是 Hrafnspan 的录制 journal（魔数不符）".to_string(),
        ));
    }
    let version = u32_at(&bytes, 4);
    if version != VERSION {
        return Err(RecordError::InvalidIndex(format!(
            "不认识的 journal 版本: {version}"
        )));
    }
    let width = u32_at(&bytes, 8);
    let height = u32_at(&bytes, 12);
    let body = &bytes[HEADER_LEN..];
    let usable = body.len() / RECORD_LEN;
    let partial_tail = body.len() % RECORD_LEN != 0;
    let mut entries = Vec::with_capacity(usable);
    for i in 0..usable {
        let rec = &body[i * RECORD_LEN..(i + 1) * RECORD_LEN];
        entries.push(FrameEntry {
            id: u32_at(rec, 0),
            offset: u64_at(rec, 4),
            len: u32_at(rec, 12),
            ts_us: u64_at(rec, 16),
            key: rec[24] & 1 == 1,
        });
    }
    Ok(JournalContents {
        width,
        height,
        entries,
        partial_tail,
    })
}

/// 用 journal 重建 sidecar 索引（返回索引与被丢弃的条目数）。
/// 偏移必须首尾相接才算连续：任何跳空都说明后面的记录对应字节没写完，从那里截断。
pub fn repair_index(stream: &Path, write_index: bool) -> Result<(RecordIndex, u64), RecordError> {
    let journal = read_journal(stream)?;
    let size = std::fs::metadata(stream)
        .map_err(|e| RecordError::Io(format!("{}: {e}", stream.display())))?
        .len();
    let total = journal.entries.len() as u64;
    let mut entries: Vec<FrameEntry> = Vec::with_capacity(journal.entries.len());
    let mut expected: u64 = 0;
    for entry in &journal.entries {
        let end = entry.offset.saturating_add(u64::from(entry.len));
        if entry.offset != expected || end > size {
            break;
        }
        entries.push(*entry);
        expected = end;
    }
    let dropped = total - entries.len() as u64;
    let first_ts = entries.first().map(|e| e.ts_us);
    let last_ts = entries.last().map(|e| e.ts_us).unwrap_or(0);
    let duration_ms = match first_ts {
        Some(first) => last_ts.saturating_sub(first) / 1000,
        None => 0,
    };
    let index = RecordIndex {
        version: 1,
        codec: "h264".to_string(),
        width: journal.width,
        height: journal.height,
        frames: entries.len() as u64,
        bytes: expected,
        duration_ms,
        // journal 里只有已写入的帧，起录点那一刻没留下记录：算不出空档就按 0 处理
        // （不裁音轨）。恢复出来的录像宁可音画有可能超前，也不能拿猜的数字去裁。
        pre_roll_ms: 0,
        segments: entries,
    };
    if write_index {
        let path = sidecar_path(stream);
        let text = serde_json::to_string_pretty(&index)
            .map_err(|e| RecordError::InvalidIndex(e.to_string()))?;
        std::fs::write(&path, text)?;
    }
    Ok((index, dropped))
}
#[cfg(test)]
mod journal_tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-orj-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn entry(id: u32, offset: u64, len: u32, ts_us: u64, key: bool) -> FrameEntry {
        FrameEntry {
            id,
            offset,
            len,
            ts_us,
            key,
        }
    }

    #[test]
    fn writes_and_reads_roundtrip() {
        let dir = temp_dir("roundtrip");
        let stream = dir.join("a.h264");
        let mut writer = JournalWriter::create(&stream, 1280, 720).unwrap();
        writer.append(&entry(1, 0, 10, 1000, true)).unwrap();
        writer.append(&entry(2, 10, 20, 40000, false)).unwrap();
        writer.flush().unwrap();
        let read = read_journal(&stream).unwrap();
        assert_eq!(read.width, 1280);
        assert_eq!(read.height, 720);
        assert_eq!(read.entries.len(), 2);
        assert!(!read.partial_tail);
        assert!(read.entries[0].key);
        assert_eq!(read.entries[1].offset, 10);
        assert_eq!(read.entries[1].ts_us, 40000);
    }

    #[test]
    fn partial_tail_is_ignored() {
        let dir = temp_dir("tail");
        let stream = dir.join("b.h264");
        // 码流里真的写了 4 字节，否则重建时会因为「文件不存在」失败。
        std::fs::write(&stream, vec![0u8; 4]).unwrap();
        let mut writer = JournalWriter::create(&stream, 640, 360).unwrap();
        writer.append(&entry(1, 0, 4, 0, true)).unwrap();
        writer.flush().unwrap();
        // 模拟崩溃时正写到一半：尾巴上多出半条记录。
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(journal_path(&stream))
            .unwrap();
        file.write_all(&[1, 2, 3, 4, 5, 6, 7]).unwrap();
        file.flush().unwrap();
        let read = read_journal(&stream).unwrap();
        assert!(read.partial_tail);
        assert_eq!(read.entries.len(), 1);
        let (index, dropped) = repair_index(&stream, false).unwrap();
        assert_eq!(index.frames, 1);
        assert_eq!(dropped, 0);
    }

    #[test]
    fn repair_drops_entries_beyond_stream_end() {
        let dir = temp_dir("beyond");
        let stream = dir.join("c.h264");
        // 码流只有 80 字节：第三条记录声明写到 120，必须被截掉。
        std::fs::write(&stream, vec![0u8; 80]).unwrap();
        let mut writer = JournalWriter::create(&stream, 640, 360).unwrap();
        writer.append(&entry(1, 0, 40, 1000, true)).unwrap();
        writer.append(&entry(2, 40, 40, 41000, false)).unwrap();
        writer.append(&entry(3, 80, 40, 81000, false)).unwrap();
        writer.flush().unwrap();
        let (index, dropped) = repair_index(&stream, true).unwrap();
        assert_eq!(index.frames, 2);
        assert_eq!(index.bytes, 80);
        assert_eq!(index.duration_ms, 40);
        assert_eq!(dropped, 1);
        // 写出来的索引要能按正常路径读回（回放/导出都走 read_index）。
        let back = crate::read_index(&sidecar_path(&stream)).unwrap();
        assert_eq!(back.frames, 2);
        assert_eq!(back.segments[1].offset, 40);
    }

    #[test]
    fn repair_stops_at_offset_gap() {
        let dir = temp_dir("gap");
        let stream = dir.join("d.h264");
        std::fs::write(&stream, vec![0u8; 40]).unwrap();
        let mut writer = JournalWriter::create(&stream, 640, 360).unwrap();
        writer.append(&entry(1, 0, 10, 0, true)).unwrap();
        // 跳空：真正的写入不会被跳过，出现跳空说明中间那段没落盘。
        writer.append(&entry(2, 20, 10, 1000, false)).unwrap();
        writer.flush().unwrap();
        let (index, dropped) = repair_index(&stream, false).unwrap();
        assert_eq!(index.frames, 1);
        assert_eq!(dropped, 1);
    }

    #[test]
    fn wrong_magic_is_rejected() {
        let dir = temp_dir("magic");
        let stream = dir.join("e.h264");
        std::fs::write(&stream, vec![0u8; 8]).unwrap();
        std::fs::write(journal_path(&stream), vec![0u8; HEADER_LEN]).unwrap();
        let err = read_journal(&stream).unwrap_err().to_string();
        assert!(err.contains("魔数"), "错误信息要指向魔数: {err}");
    }

    #[test]
    fn recorder_without_finish_leaves_recoverable_journal() {
        let dir = temp_dir("crash");
        let stream = dir.join("session.h264");
        {
            let mut rec = crate::H264Recorder::create(&stream, 320, 240).unwrap();
            rec.write_frame(1, 0, true, &[0xAA, 0xBB]).unwrap();
            rec.write_frame(2, 40_000, false, &[0xCC; 3]).unwrap();
            rec.write_frame(3, 80_000, false, &[0xDD; 4]).unwrap();
            // 不调用 finish：模拟进程被杀（Drop 会尽力 flush，这里正好验证它）。
        }
        assert!(has_journal(&stream));
        let (index, dropped) = repair_index(&stream, true).unwrap();
        assert_eq!(dropped, 0);
        assert_eq!(index.frames, 3);
        assert_eq!(index.bytes, 9);
        assert_eq!(index.width, 320);
        assert_eq!(index.duration_ms, 80);
        let back = crate::read_index(&sidecar_path(&stream)).unwrap();
        assert_eq!(back.segments[2].len, 4);
    }

    #[test]
    fn finish_removes_journal() {
        let dir = temp_dir("finish");
        let stream = dir.join("done.h264");
        let mut rec = crate::H264Recorder::create(&stream, 640, 360).unwrap();
        rec.write_frame(1, 0, true, &[0x11; 5]).unwrap();
        rec.finish().unwrap();
        assert!(!has_journal(&stream));
        assert!(sidecar_path(&stream).exists());
    }
}
