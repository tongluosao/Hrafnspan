//! 光标轨迹旁路：把录制期间的光标位置与形状写进 sidecar，回放时再合成回画面。
//!
//! 不烧进主码流：烧进去就无法在回放里关掉，逐帧步进还会重复叠在旧位置；主码流保持真实屏幕内容，
//! 光标作为独立轨道按时间戳合成——想关就关。
//!
//! 格式：同名 `.cursor.jsonl`，一行一个 JSON 对象（追加写，崩溃只丢最后一行）：
//! - `{"type":"header","version":1,"width":W,"height":H}`
//! - `{"type":"shape","id":N,"w":W,"h":H,"hx":X,"hy":Y,"bgra":"十六进制"}`
//! - `{"type":"sample","ts":微秒,"x":X,"y":Y,"visible":true,"shape":N}`
//!
//! 形状只在变化时写一次，位置每秒几十条；时间戳与主文件帧头同一个时钟（采集时间），回放可直接用 ts_us 查。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use hrafnspan_proto::CursorShape;
use serde::{Deserialize, Serialize};

use crate::RecordError;

/// 录像主文件对应的光标轨迹路径：`session.h264` → `session.cursor.jsonl`。
pub fn cursor_path(path: &Path) -> PathBuf {
    let mut out = path.to_path_buf();
    out.set_extension("cursor.jsonl");
    out
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum CursorLine {
    Header {
        version: u32,
        width: u32,
        height: u32,
    },
    Shape {
        id: u32,
        w: u16,
        h: u16,
        hx: i16,
        hy: i16,
        bgra: String,
    },
    Sample {
        ts: u64,
        x: i32,
        y: i32,
        visible: bool,
        shape: u32,
    },
}

/// 写光标轨迹。失败只记日志、不影响录制（与其它录制旁路一致）。
pub struct CursorRecorder {
    out: BufWriter<File>,
    known: HashMap<u64, u32>,
    shapes: u64,
    samples: u64,
}

impl CursorRecorder {
    pub fn create(path: &Path, width: u32, height: u32) -> Result<Self, RecordError> {
        let file = File::create(path)?;
        let mut out = BufWriter::new(file);
        let header = CursorLine::Header {
            version: 1,
            width,
            height,
        };
        write_line(&mut out, &header)?;
        Ok(Self {
            out,
            known: HashMap::new(),
            shapes: 0,
            samples: 0,
        })
    }

    /// 记录一个形状。已经写过的形状返回 `false`（不重复占空间）。
    pub fn shape(&mut self, hash: u64, shape: &CursorShape) -> Result<bool, RecordError> {
        if self.known.contains_key(&hash) {
            return Ok(false);
        }
        self.known.insert(hash, shape.id);
        let line = CursorLine::Shape {
            id: shape.id,
            w: shape.width,
            h: shape.height,
            hx: shape.hotspot_x,
            hy: shape.hotspot_y,
            bgra: hex_encode(&shape.bgra),
        };
        write_line(&mut self.out, &line)?;
        self.shapes += 1;
        Ok(true)
    }

    /// 记录一次位置采样。
    pub fn sample(
        &mut self,
        ts_us: u64,
        x: i32,
        y: i32,
        visible: bool,
        shape: u32,
    ) -> Result<(), RecordError> {
        let line = CursorLine::Sample {
            ts: ts_us,
            x,
            y,
            visible,
            shape,
        };
        write_line(&mut self.out, &line)?;
        self.samples += 1;
        Ok(())
    }

    pub fn counts(&self) -> (u64, u64) {
        (self.shapes, self.samples)
    }

    /// 把缓冲区刷到磁盘（会话结束时调用）。
    pub fn flush(&mut self) -> Result<(), RecordError> {
        self.out.flush()?;
        Ok(())
    }
}

fn write_line<W: Write>(out: &mut W, line: &CursorLine) -> Result<(), RecordError> {
    let mut bytes =
        serde_json::to_vec(line).map_err(|e| RecordError::InvalidIndex(e.to_string()))?;
    bytes.push(b'\n');
    out.write_all(&bytes)?;
    Ok(())
}

/// 一次光标位置采样。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorSample {
    pub ts_us: u64,
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape: u32,
}

/// 读回来的光标轨迹。
pub struct CursorTrack {
    pub width: u32,
    pub height: u32,
    shapes: HashMap<u32, CursorShape>,
    samples: Vec<CursorSample>,
}

impl CursorTrack {
    pub fn shapes(&self) -> usize {
        self.shapes.len()
    }

    pub fn samples(&self) -> usize {
        self.samples.len()
    }

    pub fn shape(&self, id: u32) -> Option<&CursorShape> {
        self.shapes.get(&id)
    }

    /// 查询某个时间点应显示的光标：取不晚于 `ts_us` 的最近一条可见采样。
    ///
    /// 单步/跳转会让时间戳前后跳，所以这里必须二分查找而不是顺序推进。
    pub fn at(&self, ts_us: u64) -> Option<&CursorSample> {
        let idx = match self.samples.binary_search_by_key(&ts_us, |s| s.ts_us) {
            Ok(mut i) => {
                // 可能有多条同一时间戳的采样，取最后一条。
                while i + 1 < self.samples.len() && self.samples[i + 1].ts_us == ts_us {
                    i += 1;
                }
                i
            }
            Err(0) => return None,
            Err(i) => i - 1,
        };
        // 隐藏状态要往前找到最近一条可见的，而不是把光标画在"上次的位置"上。
        let mut i = idx;
        loop {
            let sample = &self.samples[i];
            if sample.visible {
                return Some(sample);
            }
            if i == 0 {
                return None;
            }
            i -= 1;
        }
    }
}

/// 读取光标轨迹。文件不存在返回 `Ok(None)`（老录像没有这个旁路）。
pub fn load_cursor(path: &Path) -> Result<Option<CursorTrack>, RecordError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(RecordError::Io(err.to_string())),
    };
    let mut width = 0u32;
    let mut height = 0u32;
    let mut shapes = HashMap::new();
    let mut samples = Vec::new();
    let mut bad_lines = 0u32;
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: CursorLine = match serde_json::from_str(line) {
            Ok(parsed) => parsed,
            Err(_) => {
                // 崩溃时最后一行可能只写了一半，跳过它继续用前面的数据。
                bad_lines += 1;
                continue;
            }
        };
        match parsed {
            CursorLine::Header {
                version,
                width: w,
                height: h,
            } => {
                if version != 1 {
                    return Err(RecordError::InvalidIndex(format!(
                        "不认识的光标轨迹版本: {version}"
                    )));
                }
                width = w;
                height = h;
            }
            CursorLine::Shape {
                id,
                w,
                h,
                hx,
                hy,
                bgra,
            } => {
                let bytes = match hex_decode(&bgra) {
                    Some(bytes) => bytes,
                    None => {
                        bad_lines += 1;
                        continue;
                    }
                };
                if bytes.len() != usize::from(w) * usize::from(h) * 4 {
                    bad_lines += 1;
                    continue;
                }
                shapes.insert(
                    id,
                    CursorShape {
                        id,
                        width: w,
                        height: h,
                        hotspot_x: hx,
                        hotspot_y: hy,
                        bgra: bytes,
                    },
                );
            }
            CursorLine::Sample {
                ts,
                x,
                y,
                visible,
                shape,
            } => samples.push(CursorSample {
                ts_us: ts,
                x,
                y,
                visible,
                shape,
            }),
        }
    }
    if bad_lines > 0 {
        tracing::warn!(
            event = "cursor_track_bad_lines",
            path = %path.display(),
            bad = bad_lines,
            "光标轨迹里有无法解析的行，已跳过"
        );
    }
    if width == 0 || height == 0 {
        return Ok(None);
    }
    samples.sort_by_key(|s| s.ts_us);
    Ok(Some(CursorTrack {
        width,
        height,
        shapes,
        samples,
    }))
}

fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0xf)] as char);
    }
    out
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = hex_value(pair[0])?;
        let lo = hex_value(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(id: u32) -> CursorShape {
        CursorShape {
            id,
            width: 2,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: vec![1, 2, 3, 255, 4, 5, 6, 128],
        }
    }

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-cursor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cursor_track_round_trips_and_queries_by_time() {
        let dir = temp_dir();
        let path = dir.join("a.cursor.jsonl");
        {
            let mut rec = CursorRecorder::create(&path, 640, 360).unwrap();
            assert!(rec.shape(7, &shape(3)).unwrap(), "首个形状应当写入");
            assert!(!rec.shape(7, &shape(3)).unwrap(), "同内容形状不应重复写");
            rec.sample(0, 10, 20, true, 3).unwrap();
            rec.sample(50_000, 30, 40, true, 3).unwrap();
            rec.sample(60_000, 30, 40, false, 3).unwrap();
            rec.sample(70_000, 35, 45, true, 3).unwrap();
            assert_eq!(rec.counts(), (1, 4));
            rec.flush().unwrap();
        }
        let track = load_cursor(&path).unwrap().expect("轨迹应能读回");
        assert_eq!((track.width, track.height), (640, 360));
        assert_eq!(track.shapes(), 1);
        assert_eq!(track.samples(), 4);
        assert_eq!(track.at(0).map(|s| (s.x, s.y)), Some((10, 20)));
        assert_eq!(track.at(55_000).map(|s| (s.x, s.y)), Some((30, 40)));
        // 隐藏期间（60_000）沿用上一条可见采样，而不是画在隐藏位置。
        assert_eq!(track.at(65_000).map(|s| (s.x, s.y)), Some((30, 40)));
        assert_eq!(track.at(70_000).map(|s| (s.x, s.y)), Some((35, 45)));
        assert_eq!(track.shape(3).map(|s| s.width), Some(2));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_cursor_file_is_not_an_error() {
        let dir = temp_dir();
        assert!(load_cursor(&dir.join("nope.cursor.jsonl"))
            .unwrap()
            .is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_last_line_is_skipped() {
        let dir = temp_dir();
        let path = dir.join("b.cursor.jsonl");
        {
            let mut rec = CursorRecorder::create(&path, 100, 100).unwrap();
            rec.sample(1000, 1, 2, true, 0).unwrap();
            rec.flush().unwrap();
        }
        // 模拟崩溃：最后一行只写了一半。
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str("{\"type\":\"sample\",\"ts\":2000");
        std::fs::write(&path, text).unwrap();
        let track = load_cursor(&path).unwrap().expect("应能读回已有部分");
        assert_eq!(track.samples(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hex_round_trips() {
        let bytes = vec![0u8, 1, 15, 16, 255, 128];
        assert_eq!(hex_decode(&hex_encode(&bytes)).unwrap(), bytes);
        assert!(hex_decode("abc").is_none());
        assert!(hex_decode("zz").is_none());
    }
}
