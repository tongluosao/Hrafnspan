//! 会话录制：把收到的 H.264 码流原样落成可播放的文件。
//!
//! 三件难事：**帧边界**（Annex-B 没有长度前缀，故额外写 sidecar 索引记录逐帧偏移与长度，否则没法跳转/定位）、
//! **时间轴**（用采集时间戳 capture_ts_us 而非到达时间，否则网络抖动会被烤进文件）、
//! **失败处理**（磁盘写满、目录没了只记 warn 并停止录制，画面继续）。
//!
//! 文件格式：主文件是裸 H.264 基本流（Annex-B，VLC / mpv / ffmpeg 可直接播放），
//! sidecar 是同名 `.json`，含分辨率、帧数、时长与逐帧偏移。

#[cfg(windows)]
pub mod aac;
pub mod cursor;
pub mod journal;
pub mod mp4;
#[cfg(windows)]
pub mod mp4read;
pub mod opus;
#[cfg(windows)]
pub mod probe;

#[cfg(windows)]
pub use aac::{encode_pcm_to_aac, AacFrame, AacTrack, AAC_FRAME_SAMPLES};
pub use cursor::{cursor_path, load_cursor, CursorRecorder, CursorSample, CursorTrack};
pub use journal::{has_journal, journal_path, read_journal, repair_index, JournalWriter};
#[cfg(windows)]
pub use mp4::mux_pcm_audio;
pub use mp4::{
    export_mp4, export_mp4_with_audio, export_mp4_with_index, export_mp4_with_opus,
    mp4_audio_sample_count, mp4_sample_count, mp4_tracks, mp4_video_sample_count, Mp4Audio,
    Mp4Opus, Mp4Summary, Mp4TrackInfo, OPUS_DEFAULT_PRE_SKIP, OPUS_FRAME_SAMPLES, OPUS_TIMESCALE,
};
#[cfg(windows)]
pub use mp4read::{
    avcc_to_annexb, normalize_annexb, open_mp4, open_mp4_recording, MovieAudio, MovieFrame,
    Mp4Movie, MOVIE_AUDIO_CHUNK_MS,
};
pub use opus::{
    audio_index_path, read_audio_index, OpusEntry, OpusRecorder, OpusSummary, OpusTrackIndex,
    OPUS_FRAME_MS,
};
#[cfg(windows)]
pub use probe::{probe_mp4, Mp4Probe};

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// 录制相关的错误。
#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error("文件操作失败: {0}")]
    Io(String),
    #[error("编码格式不支持录制: {0}")]
    UnsupportedCodec(String),
    #[error("录制索引非法: {0}")]
    InvalidIndex(String),
}

impl From<std::io::Error> for RecordError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

/// 一帧在文件里的位置。
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct FrameEntry {
    /// 帧号（线上协议里的 frame_id）。
    pub id: u32,
    /// 在基本流文件里的字节偏移。
    pub offset: u64,
    /// 这一帧的字节数。
    pub len: u32,
    /// 采集时间戳（微秒，相对会话开始）。
    pub ts_us: u64,
    /// 是否关键帧（可从这里起播）。
    pub key: bool,
}

/// sidecar 索引文件内容。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordIndex {
    pub version: u32,
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub frames: u64,
    pub bytes: u64,
    /// 录制时长（毫秒），按第一帧到最后一帧的采集时间戳算。
    pub duration_ms: u64,
    /// 起录点到第一个**写入**帧之间的空档（毫秒），音画对齐就靠它。
    ///
    /// 录制从关键帧才开始，而音频旁路从「开始录制」就在收包：这段空档会被烤进两条轨各自的 0 点，
    /// 于是声音内容比画面**超前**整整一个 GOP 的等待。封装时按它裁掉音轨开头同样长的包
    /// （见 crate::mp4::export_mp4_with_opus）。
    ///
    /// 老索引没有这一项、journal 重建的索引也算不出它，都按 0 处理——宁可不动，也不要用错的数字去裁。
    #[serde(default)]
    pub pre_roll_ms: u64,
    pub segments: Vec<FrameEntry>,
}

/// 录制结束时返回的摘要（用于日志与验证脚本）。
#[derive(Clone, Debug)]
pub struct RecordSummary {
    pub path: PathBuf,
    pub index_path: PathBuf,
    pub frames: u64,
    pub bytes: u64,
    pub duration_ms: u64,
    pub keyframes: u64,
    /// 起录点到首个关键帧的空档（毫秒）：封装时音轨按它裁掉开头，日志里也报它，
    /// 出「声音比画面早」问题时先看这个数。
    pub pre_roll_ms: u64,
}

impl RecordSummary {
    /// 平均码率（kbps），用于判断"录下来的到底是不是这个码率"。
    pub fn kbps(&self) -> u64 {
        if self.duration_ms == 0 {
            return 0;
        }
        // bytes * 8 / ms = kbps（1 毫秒 = 1/1000 秒，正好对上）。
        self.bytes.saturating_mul(8) / self.duration_ms
    }
}

/// H.264 基本流录制器。
pub struct H264Recorder {
    path: PathBuf,
    index_path: PathBuf,
    file: BufWriter<File>,
    width: u32,
    height: u32,
    entries: Vec<FrameEntry>,
    bytes: u64,
    first_ts_us: Option<u64>,
    /// 第一帧到达的本地时刻：光标时间戳用它换算，避免把"建文件到首帧"的空档算进去。
    first_frame_at: Option<Instant>,
    /// 起录后**见到**的第一帧（含被关键帧门挡住的那些）的采集时间戳；与 first_ts_us 的差就是音画对齐的空档。
    first_seen_ts_us: Option<u64>,
    last_ts_us: u64,
    keyframes: u64,
    started: Instant,
    /// 还在等第一个关键帧：会话中途开始录制时，起录点几乎总落在一个 GOP 中间，
    /// 那些帧引用了没录进来的参考帧，写进文件就是开头一段花屏（解码器直接报错）。
    wait_key: bool,
    /// 起录点到第一个关键帧之间丢掉了多少帧（只用于日志）。
    skipped_before_key: u64,
    /// 出错后置位：后续写入直接跳过，避免每帧都刷一条错误日志把磁盘占满。
    broken: bool,
    /// 边录边写的帧索引：进程被杀后靠它重建 sidecar 索引。
    journal: Option<journal::JournalWriter>,
}

impl H264Recorder {
    /// 创建录制文件（主文件 + sidecar 路径）。
    pub fn create(path: &Path, width: u32, height: u32) -> Result<Self, RecordError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = File::create(path)?;
        let index_path = sidecar_path(path);
        // journal 失败不阻塞录制：没有它只是崩溃后不能重建索引，录制本身照旧。
        let journal = match journal::JournalWriter::create(path, width, height) {
            Ok(writer) => Some(writer),
            Err(err) => {
                tracing::warn!(error = %err, "帧索引 journal 建不起来：崩溃后无法重建索引（录制继续）");
                None
            }
        };
        tracing::info!(
            path = %path.display(),
            width,
            height,
            "开始录制会话（裸 H.264 + sidecar 索引）"
        );
        Ok(Self {
            path: path.to_path_buf(),
            index_path,
            file: BufWriter::new(file),
            width,
            height,
            entries: Vec::new(),
            bytes: 0,
            first_ts_us: None,
            first_frame_at: None,
            first_seen_ts_us: None,
            last_ts_us: 0,
            keyframes: 0,
            started: Instant::now(),
            wait_key: true,
            skipped_before_key: 0,
            broken: false,
            journal,
        })
    }

    /// 分辨率变化时更新索引里的尺寸（文件里不需要改任何字节：H.264 的 SPS 自带尺寸）。
    pub fn set_size(&mut self, width: u32, height: u32) {
        self.width = width;
        self.height = height;
    }

    /// 写入一帧（Annex-B 访问单元）。
    ///
    /// 写失败不会返回错误给调用方去中断会话：录制是旁路，失败了就停掉并记一条 warn。
    pub fn write_frame(
        &mut self,
        frame_id: u32,
        capture_ts_us: u64,
        keyframe: bool,
        payload: &[u8],
    ) -> Result<(), RecordError> {
        if self.broken {
            return Ok(());
        }
        // 先标定「起录时刻」在采集时钟上的位置：被关键帧门挡住的帧不写文件，但它们
        // 到达的时刻正是音频旁路开始收包的时刻，音画对齐要用这个差值（见 pre_roll_ms）。
        if self.first_seen_ts_us.is_none() {
            self.first_seen_ts_us = Some(capture_ts_us);
        }
        // 从关键帧开始录：起录点之前的帧没有 SPS/PPS 与参考帧，写进去只会让
        // 文件开头解不出来（record-check 会直接报"第 N 帧没有解出画面"）。
        if self.wait_key {
            if !keyframe {
                self.skipped_before_key += 1;
                return Ok(());
            }
            self.wait_key = false;
            if self.skipped_before_key > 0 {
                tracing::info!(
                    skipped = self.skipped_before_key,
                    "录制从关键帧开始：丢掉起录点到首个 IDR 之间的帧"
                );
            }
        }
        let offset = self.bytes;
        if let Err(err) = self.file.write_all(payload) {
            self.broken = true;
            tracing::warn!(error = %err, "录制写入失败，停止录制（会话继续）");
            return Err(RecordError::Io(err.to_string()));
        }
        self.bytes += payload.len() as u64;
        if keyframe {
            self.keyframes += 1;
        }
        if self.first_ts_us.is_none() {
            self.first_ts_us = Some(capture_ts_us);
            self.first_frame_at = Some(Instant::now());
        }
        self.last_ts_us = self.last_ts_us.max(capture_ts_us);
        let entry = FrameEntry {
            id: frame_id,
            offset,
            len: payload.len() as u32,
            ts_us: capture_ts_us,
            key: keyframe,
        };
        // 先把索引落到 journal，再记内存里那份：崩溃时磁盘上已有的才是真的。
        let journal_err = match self.journal.as_mut() {
            Some(writer) => writer.append(&entry).err(),
            None => None,
        };
        if let Some(err) = journal_err {
            tracing::warn!(error = %err, "帧索引 journal 写入失败：崩溃后备份不可用（录制继续）");
            self.journal = None;
        }
        self.entries.push(entry);
        Ok(())
    }

    pub fn frames(&self) -> u64 {
        self.entries.len() as u64
    }

    /// 起录点到首个关键帧之间丢掉了多少帧（0 表示本来就从关键帧开始）。
    pub fn skipped_before_key(&self) -> u64 {
        self.skipped_before_key
    }

    /// 起录点到首个写入帧之间的空档（毫秒）：首个写入帧必然是关键帧，所以它就是「关键帧等待」的长度，0 表示正好撞上关键帧。
    /// 起点取「见到的第一帧」而不是构造录制器的时刻（录制器只有采集时钟），代价是最多少算一个帧间隔。
    pub fn pre_roll_ms(&self) -> u64 {
        match (self.first_ts_us, self.first_seen_ts_us) {
            // 用 saturating：时钟回绕或首帧乱序时给 0（不裁），
            // 绝不能让一个回绕出来的天文数字把整条音轨裁没。
            (Some(first), Some(seen)) => first.saturating_sub(seen) / 1000,
            _ => 0,
        }
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// 距开始录制过了多久（毫秒）。
    /// 当前时刻在录制时间轴上的位置（微秒）。
    ///
    /// 光标旁路要和主文件帧头用同一个时钟，否则回放时光标会比画面早/晚几百毫秒；
    /// 第一帧到达前没有采集时间戳可用，以 0 为基准。
    pub fn cursor_timestamp_us(&self) -> u64 {
        match (self.first_ts_us, self.first_frame_at) {
            (Some(ts), Some(at)) => ts + at.elapsed().as_micros() as u64,
            // 首帧还没到：此时没有任何画面能对齐，返回 0 让调用方丢掉这条采样。
            _ => 0,
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// 收尾：flush 主文件、写 sidecar 索引、返回摘要。
    pub fn finish(mut self) -> Result<RecordSummary, RecordError> {
        self.file.flush()?;
        let duration_ms = match self.first_ts_us {
            Some(first) => self.last_ts_us.saturating_sub(first) / 1000,
            None => 0,
        };
        let index = RecordIndex {
            version: 1,
            codec: "h264".to_string(),
            width: self.width,
            height: self.height,
            frames: self.entries.len() as u64,
            bytes: self.bytes,
            duration_ms,
            pre_roll_ms: self.pre_roll_ms(),
            segments: self.entries.clone(),
        };
        let text = serde_json::to_string_pretty(&index)
            .map_err(|e| RecordError::InvalidIndex(e.to_string()))?;
        std::fs::write(&self.index_path, text)?;
        // 索引落盘之后 journal 就多余了：删掉它，免得下次录同一路径时被当成
        // 「崩溃残留」误修。删失败只记一条 warn，不影响已经写好的索引。
        if let Some(mut writer) = self.journal.take() {
            if let Err(err) = writer.flush() {
                tracing::warn!(error = %err, "收尾时 journal flush 失败（索引已写好）");
            }
            let journal_file = writer.path().to_path_buf();
            drop(writer);
            if let Err(err) = std::fs::remove_file(&journal_file) {
                tracing::warn!(
                    error = %err,
                    path = %journal_file.display(),
                    "删不掉 journal（索引已写好，可手动删除）"
                );
            }
        }
        Ok(RecordSummary {
            path: self.path.clone(),
            index_path: self.index_path.clone(),
            frames: index.frames,
            bytes: index.bytes,
            duration_ms,
            keyframes: self.keyframes,
            pre_roll_ms: index.pre_roll_ms,
        })
    }
}

/// 异常退出（会话中断、进程正常退出但没走 finish）时尽力把 journal 刷下去。
impl Drop for H264Recorder {
    fn drop(&mut self) {
        if let Some(writer) = self.journal.as_mut() {
            if let Err(err) = writer.flush() {
                tracing::warn!(error = %err, "退出时 journal flush 失败");
            }
        }
    }
}

/// 主文件对应的 sidecar 路径：把扩展名换成 `.json`（没有扩展名就追加 `.json`）。
pub fn sidecar_path(path: &Path) -> PathBuf {
    let mut out = path.to_path_buf();
    out.set_extension("json");
    out
}

/// 读取 sidecar 索引（验证与回放用）。
pub fn read_index(path: &Path) -> Result<RecordIndex, RecordError> {
    let text = std::fs::read_to_string(path)?;
    let index: RecordIndex =
        serde_json::from_str(&text).map_err(|e| RecordError::InvalidIndex(e.to_string()))?;
    if index.version != 1 {
        return Err(RecordError::InvalidIndex(format!(
            "不认识的索引版本: {}",
            index.version
        )));
    }
    // 索引与文件必须自洽：偏移越界说明文件被截断或被改过，早报错比回放时花屏好。
    let mut expected = 0u64;
    for entry in &index.segments {
        if entry.offset != expected {
            return Err(RecordError::InvalidIndex(format!(
                "帧 {} 的偏移是 {}，应为 {}",
                entry.id, entry.offset, expected
            )));
        }
        if entry.len == 0 {
            return Err(RecordError::InvalidIndex(format!(
                "帧 {} 长度为 0",
                entry.id
            )));
        }
        expected += u64::from(entry.len);
    }
    if index.bytes != expected {
        return Err(RecordError::InvalidIndex(format!(
            "索引声明 {} 字节，逐帧累加为 {}",
            index.bytes, expected
        )));
    }
    Ok(index)
}

/// 打开一个录像：解析索引，把码流整个读进内存——录像典型几十 MB，随机跳到任意帧用整份内存比逐帧 IO 简单。
pub struct Recording {
    pub stream_path: PathBuf,
    pub index: RecordIndex,
    pub data: Vec<u8>,
}

impl Recording {
    /// `path` 可以是 `.json` 索引，也可以是同名的 `.h264/.pN` 码流。
    pub fn open(path: &Path) -> Result<Recording, RecordError> {
        let index_path = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            path.to_path_buf()
        } else {
            sidecar_path(path)
        };
        let index = read_index(&index_path)?;
        let stream_path = index_path.with_extension("h264");
        let data = std::fs::read(&stream_path)
            .map_err(|e| RecordError::Io(format!("{}: {e}", stream_path.display())))?;
        if (data.len() as u64) < index.bytes {
            return Err(RecordError::InvalidIndex(format!(
                "码流只有 {} 字节，索引声明 {}",
                data.len(),
                index.bytes
            )));
        }
        Ok(Recording {
            stream_path,
            index,
            data,
        })
    }

    /// 打开录像；索引不在但有 journal 时先按 journal 重建再打开（录制进程被强杀/断电时 sidecar 未落盘）。
    /// 返回的 bool 表示是否发生过恢复（true = 索引是本次重建出来的）。
    pub fn open_recovering(path: &Path) -> Result<(Recording, bool), RecordError> {
        let stream_path = if path.extension().and_then(|e| e.to_str()) == Some("json") {
            path.with_extension("h264")
        } else {
            path.to_path_buf()
        };
        let index_path = sidecar_path(&stream_path);
        // 只在"索引确实缺失 + journal 在"时动手：索引存在却读不出来是文件坏了，
        // 那种情况该报错让人看，而不是拿 journal 覆盖一份可能有用的索引。
        if !index_path.exists() && has_journal(&stream_path) {
            repair_index(&stream_path, true)?;
            return Ok((Recording::open(&stream_path)?, true));
        }
        Ok((Recording::open(path)?, false))
    }

    /// 第 `n` 帧的索引项与码流切片。
    pub fn frame(&self, n: usize) -> Option<(&FrameEntry, &[u8])> {
        let entry = self.index.segments.get(n)?;
        let start = entry.offset as usize;
        let end = start.checked_add(entry.len as usize)?;
        self.data.get(start..end).map(|bytes| (entry, bytes))
    }

    /// 落在时间戳 `ts_us` 之前（含）的最后一帧下标，用于拖动进度条后的跳转。
    pub fn index_for_time_us(&self, ts_us: u64) -> usize {
        let mut best = 0usize;
        for (i, f) in self.index.segments.iter().enumerate() {
            if f.ts_us <= ts_us {
                best = i;
            } else {
                break;
            }
        }
        best
    }

    /// 从第 `from` 帧开始往前找最近的（含自身）关键帧：H.264 不能从 P 帧起播。
    pub fn keyframe_at_or_before(&self, from: usize) -> Option<usize> {
        self.index
            .segments
            .iter()
            .take(from + 1)
            .rposition(|f| f.key)
    }

    pub fn duration_ms(&self) -> u64 {
        self.index.duration_ms
    }
}

/// 回放用的音频轨：与视频同名的 `.opus` + `.audio.json`。
///
/// 没有音频的录像（--audio off 或全程静音）这两份文件都不存在，所以返回 Option。
pub struct AudioRecording {
    pub stream_path: PathBuf,
    pub index: OpusTrackIndex,
    pub data: Vec<u8>,
}

impl AudioRecording {
    /// 按视频码流路径找同名的音频轨。
    pub fn open_for(video_stream: &Path) -> Result<Option<AudioRecording>, RecordError> {
        let stream_path = video_stream.with_extension("opus");
        let index_path = audio_index_path(&stream_path);
        if !stream_path.exists() || !index_path.exists() {
            return Ok(None);
        }
        let index = read_audio_index(&index_path)?;
        let data = std::fs::read(&stream_path)
            .map_err(|e| RecordError::Io(format!("{}: {e}", stream_path.display())))?;
        Ok(Some(AudioRecording {
            stream_path,
            index,
            data,
        }))
    }

    /// 第 `n` 包的索引项与字节切片。
    pub fn packet(&self, n: usize) -> Option<(&OpusEntry, &[u8])> {
        let entry = self.index.segments.get(n)?;
        let start = entry.offset as usize;
        let end = start.checked_add(entry.len as usize)?;
        self.data.get(start..end).map(|bytes| (entry, bytes))
    }

    pub fn packets(&self) -> usize {
        self.index.segments.len()
    }
}
