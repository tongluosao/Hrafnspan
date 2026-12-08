//! 录制音频旁路：把收到的 Opus 包原样落成裸流 + 索引。
//!
//! 单独成文件而非直接塞进 MP4：两条流都不用转码就能存，且**转码失败不会连视频一起丢**——
//! Opus 裸流（`.opus`）任何播放器/ffmpeg 都能处理，AAC + MP4 封装是会话结束后才做的可失败步骤。
//!
//! 时间轴：Opus 包自带序号 seq（每包 20 ms），时间戳按 seq 算而不是按到达时刻（否则网络抖动会被烤进文件）；
//! 第一包 dts = 0，之后第 n 包 = (seq - first_seq) * 20 ms。丢包不补，是否补静音由转码那一步决定。

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{sidecar_path, RecordError};

/// 每包多少毫秒（Opus 在本项目里固定 20 ms）。
pub const OPUS_FRAME_MS: u64 = 20;

/// 一个音频包在文件里的位置。
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct OpusEntry {
    /// 线上协议的音频序号。
    pub seq: u32,
    /// 在 `.opus` 文件里的字节偏移。
    pub offset: u64,
    /// 这一包的字节数。
    pub len: u32,
    /// 相对第一包的播放时刻（毫秒）。
    pub dts_ms: u64,
}

/// 音频轨索引（与视频索引分开写：一条坏了不影响另一条）。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpusTrackIndex {
    pub version: u32,
    pub codec: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub frame_ms: u32,
    pub packets: u64,
    pub bytes: u64,
    pub duration_ms: u64,
    pub first_seq: u32,
    /// 序号缺口数（丢包数）。老索引没有这一项，反序列化时按 0 处理。
    #[serde(default)]
    pub gaps: u64,
    pub segments: Vec<OpusEntry>,
}

/// 音频录制结束后的摘要。
#[derive(Clone, Debug)]
pub struct OpusSummary {
    pub path: PathBuf,
    pub index_path: PathBuf,
    pub packets: u64,
    pub bytes: u64,
    pub duration_ms: u64,
    /// 序号缺口数（丢包数），用于判断这条轨是否完整。
    pub gaps: u64,
}

/// Opus 裸流录制器。
pub struct OpusRecorder {
    path: PathBuf,
    index_path: PathBuf,
    file: BufWriter<File>,
    bytes: u64,
    first_seq: Option<u32>,
    /// 期望的下一个序号（用来统计缺口）。
    next_seq: u32,
    gaps: u64,
    entries: Vec<OpusEntry>,
    broken: bool,
}

impl OpusRecorder {
    /// 创建音频录制文件（主文件 + 同名 `.audio.json` 索引）。
    pub fn create(path: &Path) -> Result<Self, RecordError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let index_path = audio_index_path(path);
        tracing::info!(path = %path.display(), "开始录制音频旁路（Opus 裸流 + 索引）");
        Ok(Self {
            path: path.to_path_buf(),
            index_path,
            file: BufWriter::new(file),
            bytes: 0,
            first_seq: None,
            next_seq: 0,
            gaps: 0,
            entries: Vec::new(),
            broken: false,
        })
    }

    /// 写入一个 Opus 包。
    ///
    /// 与视频录制同样的原则：失败只停掉录制，不把会话搞挂。
    pub fn write_packet(&mut self, seq: u32, data: &[u8]) -> Result<(), RecordError> {
        if self.broken {
            return Ok(());
        }
        if data.is_empty() {
            return Ok(());
        }
        let first = *self.first_seq.get_or_insert(seq);
        // 序号回绕/乱序：只统计真实的前进缺口，回退的包照写（顺序以后按 seq 排）。
        if seq > self.next_seq && self.next_seq >= first {
            self.gaps += u64::from(seq - self.next_seq);
        }
        if seq >= self.next_seq {
            self.next_seq = seq + 1;
        }
        let offset = self.bytes;
        if let Err(err) = self.file.write_all(data) {
            self.broken = true;
            tracing::warn!(error = %err, "音频录制写入失败，停止音频录制（会话继续）");
            return Err(RecordError::Io(err.to_string()));
        }
        self.bytes += data.len() as u64;
        self.entries.push(OpusEntry {
            seq,
            offset,
            len: data.len() as u32,
            dts_ms: u64::from(seq.saturating_sub(first)) * OPUS_FRAME_MS,
        });
        Ok(())
    }

    pub fn packets(&self) -> u64 {
        self.entries.len() as u64
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 收尾：flush、写索引、返回摘要。
    pub fn finish(mut self) -> Result<OpusSummary, RecordError> {
        self.file.flush()?;
        let first_seq = self.first_seq.unwrap_or(0);
        // 没有包时不要报 20 ms：空轨的时长必须是 0，否则 MP4 里会出现一条空轨。
        let duration_ms = match self.entries.last() {
            Some(last) => last.dts_ms + OPUS_FRAME_MS,
            None => 0,
        };
        let index = OpusTrackIndex {
            version: 1,
            codec: "opus".to_string(),
            sample_rate: 48_000,
            channels: 2,
            frame_ms: OPUS_FRAME_MS as u32,
            packets: self.entries.len() as u64,
            bytes: self.bytes,
            duration_ms,
            first_seq,
            gaps: self.gaps,
            segments: self.entries.clone(),
        };
        let text = serde_json::to_string_pretty(&index)
            .map_err(|e| RecordError::InvalidIndex(e.to_string()))?;
        std::fs::write(&self.index_path, text)?;
        Ok(OpusSummary {
            path: self.path.clone(),
            index_path: self.index_path.clone(),
            packets: index.packets,
            bytes: index.bytes,
            duration_ms,
            gaps: self.gaps,
        })
    }
}

/// 音频旁路的索引路径：主文件换扩展名后追加 `.audio.json`。
pub fn audio_index_path(path: &Path) -> PathBuf {
    let mut out = sidecar_path(path);
    let stem = out
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    out.set_file_name(format!("{stem}.audio.json"));
    out
}

/// 读取音频索引（验证脚本用）。
pub fn read_audio_index(path: &Path) -> Result<OpusTrackIndex, RecordError> {
    let text = std::fs::read_to_string(path)?;
    let index: OpusTrackIndex =
        serde_json::from_str(&text).map_err(|e| RecordError::InvalidIndex(e.to_string()))?;
    if index.version != 1 {
        return Err(RecordError::InvalidIndex(format!(
            "不认识的音频索引版本: {}",
            index.version
        )));
    }
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-opusrec-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn records_packets_with_sequence_timeline() {
        let dir = temp_dir("basic");
        let path = dir.join("clip.opus");
        let mut rec = OpusRecorder::create(&path).unwrap();
        for seq in 0..5u32 {
            rec.write_packet(seq, &[0xAA; 40]).unwrap();
        }
        let sum = rec.finish().unwrap();
        assert_eq!(sum.packets, 5);
        assert_eq!(sum.bytes, 200);
        assert_eq!(sum.duration_ms, 100);
        assert_eq!(sum.gaps, 0);
        assert_eq!(std::fs::read(&path).unwrap().len(), 200);
        let index = read_audio_index(&sum.index_path).unwrap();
        assert_eq!(index.frame_ms, 20);
        assert_eq!(index.segments[3].dts_ms, 60);
        assert_eq!(index.segments[1].offset, 40);
    }

    #[test]
    fn gaps_are_counted_but_packets_are_all_kept() {
        let dir = temp_dir("gaps");
        let path = dir.join("clip.opus");
        let mut rec = OpusRecorder::create(&path).unwrap();
        // 丢掉 2、3 号包：时长仍按序号算，缺口单独统计。
        for seq in [0u32, 1, 4, 5] {
            rec.write_packet(seq, &[1u8; 10]).unwrap();
        }
        let sum = rec.finish().unwrap();
        assert_eq!(sum.packets, 4);
        assert_eq!(sum.gaps, 2);
        // 索引里也要留下同一个数字：验证脚本只读索引，不读日志。
        assert_eq!(sum.duration_ms, 120);
        let index = read_audio_index(&sum.index_path).unwrap();
        assert_eq!(index.packets, 4);
        assert_eq!(index.gaps, 2);
        assert_eq!(index.segments[2].dts_ms, 80);
    }

    #[test]
    fn empty_packets_are_ignored() {
        let dir = temp_dir("empty");
        let path = dir.join("clip.opus");
        let mut rec = OpusRecorder::create(&path).unwrap();
        rec.write_packet(7, &[]).unwrap();
        let sum = rec.finish().unwrap();
        assert_eq!(sum.packets, 0);
        assert_eq!(sum.duration_ms, 0);
    }
}
