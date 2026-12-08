//! 把录下来的裸 H.264 基本流封成 MP4：把 sidecar 索引翻译成 MP4 的几张表，从而可拖进度条。
//!
//! 不引第三方封装库：盒子只有十来个，且导出失败只记 warn，不影响会话。
//!
//! 约束：音轨支持 AAC-LC（`mp4a`+`esds`）与 Opus（`Opus`+`dOps`，纯 Rust），都只支持
//! 「连续音频 + 固定帧长」（帧长变化需重算 stts）；Opus 轨刻度固定 48000、视频轨 1 ms，
//! 各带 mdhd；一份录制内分辨率变化只保留第一组 SPS/PPS，后半段会花屏（应另起文件）。

use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

#[cfg(windows)]
use crate::aac::encode_pcm_to_aac;
use crate::{read_index, RecordError, RecordIndex};

/// MP4 的时间刻度：1 毫秒一个单位。
const TIMESCALE: u32 = 1000;

/// 没有后继时间戳可比较时给样本的默认时长（毫秒，约 30 fps）；stts 不能缺这条，否则视频轨被判成空轨。
const DEFAULT_SAMPLE_MS: u32 = 33;

/// 导出结果（日志与验证脚本用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mp4Summary {
    pub bytes: u64,
    pub samples: u32,
    pub keyframes: u32,
    pub duration_ms: u32,
    /// 混入的音频帧数（没有音频轨时为 0）。
    pub audio_samples: u32,
}

/// 要混进 MP4 的音频轨：只带已编好的 AAC 帧与参数，不在这一层碰 PCM 与编码器。
pub struct Mp4Audio<'a> {
    pub frames: &'a [Vec<u8>],
    pub asc: [u8; 2],
    pub sample_rate: u32,
    pub channels: u16,
    pub samples_per_frame: u32,
}

impl Mp4Audio<'_> {
    /// 音频总时长（毫秒）：按帧长累加，与视频时长各自独立。
    pub fn duration_ms(&self) -> u32 {
        if self.sample_rate == 0 || self.samples_per_frame == 0 {
            return 0;
        }
        let samples = self.frames.len() as u64 * u64::from(self.samples_per_frame);
        (samples * 1000 / u64::from(self.sample_rate)) as u32
    }
}

/// Opus 在 MP4 里的时间刻度：必须 48000，才能把「每包 960」写进 stts 而不引入取整误差（Opus 允许 2.5/5/10/20/40/60 ms 帧长）。
pub const OPUS_TIMESCALE: u32 = 48_000;

/// Opus 一包 20 ms 对应的采样数（48000 × 0.02）。
pub const OPUS_FRAME_SAMPLES: u32 = 960;

/// libopus 在 48 kHz、20 ms 帧下的算法延迟（pre-skip 常见值 312 = 6.5 ms）；只是 dOps 的告知值，未写 edit list。
pub const OPUS_DEFAULT_PRE_SKIP: u16 = 312;

/// 要混进 MP4 的 Opus 音轨：每元素是一整包 Opus 数据（原样搬运，不解码不转码）。
#[derive(Clone, Copy)]
pub struct Mp4Opus<'a> {
    /// 逐包 Opus 数据（20 ms 一包，与线上协议一致）。
    pub packets: &'a [Vec<u8>],
    /// dOps.InputSampleRate：送进编码器之前的原始采样率（本项目 48000）。
    pub input_sample_rate: u32,
    /// 声道数（1 或 2；>2 需要 ChannelMappingTable，暂不支持）。
    pub channels: u8,
    /// 每包采样数（48 kHz 刻度，20 ms = 960）。
    pub frame_samples: u32,
    /// dOps.PreSkip：解码端应丢弃的开头采样数。
    pub pre_skip: u16,
    /// dOps.OutputGain：8.8 定点增益，0 表示不增不减。
    pub output_gain: i16,
    /// 丢掉开头这么多包（音画对齐用），默认 0 = 一包不丢；由 aligned_to 按视频索引的 pre_roll_ms 算出。
    pub skip_leading: usize,
}

impl<'a> Mp4Opus<'a> {
    /// 按本项目的约定（48 kHz、20 ms/包）构造，dOps 用默认 pre-skip、无增益。
    pub fn new(packets: &'a [Vec<u8>], channels: u8) -> Self {
        Self {
            packets,
            input_sample_rate: OPUS_TIMESCALE,
            channels,
            frame_samples: OPUS_FRAME_SAMPLES,
            pre_skip: OPUS_DEFAULT_PRE_SKIP,
            output_gain: 0,
            skip_leading: 0,
        }
    }

    /// 真正要封装的包（skip_leading 为 0 时就是全部）；stts/stsc/stsz 与 mdat 必须走同一份，否则音画不同步。
    pub fn trimmed(&self) -> &'a [Vec<u8>] {
        let skip = self.skip_leading.min(self.packets.len());
        &self.packets[skip..]
    }

    /// 按视频索引的起录空档裁掉音轨开头，让声音与画面同点开始；空档按整包（20 ms）四舍五入，比整条音轨还长则报错。
    pub fn aligned_to(&self, index: &RecordIndex) -> Result<Self, RecordError> {
        let frame_ms = crate::opus::OPUS_FRAME_MS;
        let skip = ((index.pre_roll_ms + frame_ms / 2) / frame_ms) as usize;
        if skip == 0 {
            return Ok(*self);
        }
        if skip >= self.packets.len() {
            return Err(RecordError::InvalidIndex(format!(
                "音轨只有 {} 包（{} ms），比画面起录空档 {} ms 还短，无法对齐（丢包？）",
                self.packets.len(),
                self.packets.len() as u64 * frame_ms,
                index.pre_roll_ms
            )));
        }
        Ok(Self {
            skip_leading: skip,
            ..*self
        })
    }

    /// 音轨总时长（毫秒）：按包数 × 每包采样数换算，与视频时长各自独立。
    ///
    /// 丢包不在这里补：包数就是真实存在的包，补静音是调用方（录制/转码）的事。
    pub fn duration_ms(&self) -> u32 {
        (self.media_duration() * 1000 / u64::from(OPUS_TIMESCALE)) as u32
    }

    /// 音轨时长（48 kHz 采样数，mdhd/stts 的单位），按 trimmed 算——裁掉前导包后 mdhd/tkhd 必须跟着短。
    fn media_duration(&self) -> u64 {
        self.trimmed().len() as u64 * u64::from(self.frame_samples)
    }
}

/// 第二条轨的内容：AAC 与 Opus 只在 stsd/stts 写法上不同，其余盒子完全一样，故用枚举共享一套 build_moov。
#[derive(Clone, Copy)]
enum AudioTrackRef<'a> {
    Aac(&'a Mp4Audio<'a>),
    Opus(&'a Mp4Opus<'a>),
}

impl AudioTrackRef<'_> {
    fn frames(&self) -> &[Vec<u8>] {
        match self {
            Self::Aac(audio) => audio.frames,
            Self::Opus(audio) => audio.trimmed(),
        }
    }

    fn bytes(&self) -> u64 {
        self.frames().iter().map(|f| f.len() as u64).sum()
    }

    fn duration_ms(&self) -> u32 {
        match self {
            Self::Aac(audio) => audio.duration_ms(),
            Self::Opus(audio) => audio.duration_ms(),
        }
    }

    /// 这条轨自己的时间刻度（mdhd.timescale）。
    fn timescale(&self) -> u32 {
        match self {
            Self::Aac(audio) => audio.sample_rate.max(1),
            Self::Opus(_) => OPUS_TIMESCALE,
        }
    }

    /// 这条轨在**自己的刻度**下的总时长（mdhd.duration）。
    fn media_duration(&self) -> u64 {
        match self {
            Self::Aac(audio) => audio.frames.len() as u64 * u64::from(audio.samples_per_frame),
            Self::Opus(audio) => audio.media_duration(),
        }
    }
}

/// 从基本流 + 索引导出一份 MP4。
pub fn export_mp4(raw: &Path, index_path: &Path, out: &Path) -> Result<Mp4Summary, RecordError> {
    let index = read_index(index_path)?;
    export_mp4_with_index(raw, &index, out)
}

/// 已经读过索引时用这个，省一次解析。
pub fn export_mp4_with_index(
    raw: &Path,
    index: &RecordIndex,
    out: &Path,
) -> Result<Mp4Summary, RecordError> {
    export_mp4_impl(raw, index, None, out)
}

/// 把一段交错 PCM（i16）编成 AAC 并混进已有视频 MP4；AAC 编码走 Media Foundation，只在 Windows 可用。
#[cfg(windows)]
/// 入口是 PCM 而非 Opus 包：解码与补静音属调用方，容器层只接受成形的 PCM，record 因此不依赖音频解码器。
pub fn mux_pcm_audio(
    video_path: &Path,
    video_index: &Path,
    pcm: &[i16],
    channels: u16,
    sample_rate: u32,
    out: &Path,
) -> Result<Mp4Summary, RecordError> {
    if pcm.is_empty() {
        return Err(RecordError::Io("没有可混流的音频采样".into()));
    }
    let track = encode_pcm_to_aac(pcm, channels, sample_rate, 128)?;
    let frames: Vec<Vec<u8>> = track.frames.iter().map(|f| f.data.clone()).collect();
    let audio = Mp4Audio {
        frames: &frames,
        asc: track.asc,
        sample_rate: track.sample_rate,
        channels: track.channels,
        samples_per_frame: track.samples_per_frame,
    };
    let index = read_index(video_index)?;
    export_mp4_with_audio(video_path, &index, &audio, out)
}
/// 视频 + AAC 双轨导出：音频帧接在视频样本之后写进同一个 mdat。
pub fn export_mp4_with_audio(
    raw: &Path,
    index: &RecordIndex,
    audio: &Mp4Audio<'_>,
    out: &Path,
) -> Result<Mp4Summary, RecordError> {
    export_mp4_impl(raw, index, Some(AudioTrackRef::Aac(audio)), out)
}

/// 视频 + Opus 双轨导出：Opus 包原样写进 mdat，第二轨用「Opus」sample entry +「dOps」。
///
/// 不依赖系统编解码器，Windows / Linux / Android 产出字节一致的 moov。
/// 样本表：每包一个样本，stts 恒定 (包数, 960)（20 ms @ 48 kHz），音轨刻度 48000；
/// 包间缺口不补样本（不伪造数据），要严格对齐由调用方先补静音包。
pub fn export_mp4_with_opus(
    raw: &Path,
    index: &RecordIndex,
    audio: &Mp4Opus<'_>,
    out: &Path,
) -> Result<Mp4Summary, RecordError> {
    // 先按视频的起录空档裁掉音轨开头，再校验：音画从同一点开始，总时长也跟着对上。
    // 这一步放在封装入口而不是调用方，是为了让「手机端/桌面端各自实现一遍对齐」
    // 这件事没有发生的机会——索引里有 pre_roll_ms，对齐就是封装层自己的职责。
    let aligned = audio.aligned_to(index)?;
    if aligned.skip_leading > 0 {
        tracing::info!(
            event = "record_mp4_align",
            skipped_packets = aligned.skip_leading,
            pre_roll_ms = index.pre_roll_ms,
            kept_packets = aligned.trimmed().len(),
            "按画面起录点裁掉音轨开头（音画对齐）"
        );
    }
    validate_opus(&aligned)?;
    export_mp4_impl(raw, index, Some(AudioTrackRef::Opus(&aligned)), out)
}

/// Opus 轨的合法性检查放在写文件之前：BoxBuf 的写入口不返回 Result，
/// 等到 stsz 里出现 0 字节样本，播放器只会报「损坏」，很难倒查到是我们自己收了个空包。
fn validate_opus(audio: &Mp4Opus<'_>) -> Result<(), RecordError> {
    // 从要真正写入的那一段开始查：被裁掉的前导包不参与样本表，
    // 拿全量去查会放过「裁完是空轨」这种最坏情况。
    if audio.trimmed().is_empty() {
        return Err(RecordError::InvalidIndex(
            "Opus 音轨没有任何包（录制不完整？）".to_string(),
        ));
    }
    if audio.channels == 0 || audio.channels > 2 {
        // ChannelMappingFamily=0 只覆盖单声道/立体声；>2 声道要 ChannelMappingTable，
        // 我们没有写它，硬编出来的文件播放器会解成噪声。
        return Err(RecordError::InvalidIndex(format!(
            "Opus-in-MP4 只支持 1/2 声道，收到 {} 声道",
            audio.channels
        )));
    }
    if audio.frame_samples == 0 {
        return Err(RecordError::InvalidIndex("Opus 每包采样数为 0".to_string()));
    }
    if let Some(empty) = audio.trimmed().iter().position(|p| p.is_empty()) {
        return Err(RecordError::InvalidIndex(format!(
            "第 {empty} 个 Opus 包是空的（空样本会让 stsz 声明一个 0 字节样本）"
        )));
    }
    // mdhd.duration 是 32 位：48000 x 24 小时约 4.1e9，刚好在边界上；
    // 超了就直接报错，免得截断成一个看起来正常但短了很多的时长。
    if audio.media_duration() > u64::from(u32::MAX) {
        return Err(RecordError::InvalidIndex(
            "Opus 音轨时长超出 32 位样本计数（需要 64 位 mdhd，当前不支持）".to_string(),
        ));
    }
    Ok(())
}

fn export_mp4_impl(
    raw: &Path,
    index: &RecordIndex,
    audio: Option<AudioTrackRef<'_>>,
    out: &Path,
) -> Result<Mp4Summary, RecordError> {
    if index.segments.is_empty() {
        return Err(RecordError::InvalidIndex("索引里没有任何帧".to_string()));
    }
    // 输出和源是同一个文件时立刻拒绝：打开输出会把源截断，接着逐个样本 read_exact 全部
    // 报「failed to fill whole buffer」，调用方只看到一个莫名其妙的 IO 错误，源文件已经没了。
    if out.exists() {
        if let (Ok(raw_canon), Ok(out_canon)) =
            (std::fs::canonicalize(raw), std::fs::canonicalize(out))
        {
            if raw_canon == out_canon {
                return Err(RecordError::InvalidIndex(
                    "输出路径与原始码流相同（会截断源文件）".to_string(),
                ));
            }
        }
    }
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }

    let mut source = File::open(raw)?;
    // 第一遍：数出每个样本的字节数、关键帧位置、参数集，以及总时长。
    let mut plan = SamplePlan::default();
    let mut buf: Vec<u8> = Vec::new();
    for segment in &index.segments {
        buf.resize(segment.len as usize, 0);
        source.seek(SeekFrom::Start(segment.offset))?;
        source.read_exact(&mut buf)?;
        let nals = split_annex_b(&buf);
        if nals.is_empty() {
            // 空帧在基本流里不合法，但在录制侧不会出现（write_frame 只写非空负载）；
            // 真出现就跳过并记账，而不是整体失败。
            plan.skipped += 1;
            continue;
        }
        let mut sample_bytes = 0u32;
        for (start, len) in &nals {
            let header = buf[*start];
            let nal_type = header & 0x1f;
            match nal_type {
                7 if plan.sps.is_none() => plan.sps = Some(buf[*start..*start + *len].to_vec()),
                8 if plan.pps.is_none() => plan.pps = Some(buf[*start..*start + *len].to_vec()),
                7 | 8 => {}
                _ => sample_bytes += 4 + *len as u32,
            }
        }
        if sample_bytes == 0 {
            // 只有参数集、没有图像数据：不构成一个样本。
            plan.skipped += 1;
            continue;
        }
        let dts_ms = (segment.ts_us / 1000) as u32;
        plan.push_sample(sample_bytes, segment.key, dts_ms);
    }

    let Some(sps) = plan.sps.clone() else {
        return Err(RecordError::InvalidIndex(
            "码流里没有 SPS，无法封装 MP4（录制不完整？）".to_string(),
        ));
    };
    let Some(pps) = plan.pps.clone() else {
        return Err(RecordError::InvalidIndex(
            "码流里没有 PPS，无法封装 MP4（录制不完整？）".to_string(),
        ));
    };
    if plan.samples.is_empty() {
        // 只有参数集、没有图像数据：写出来的 trak 样本数为 0，播放器会当成坏文件。
        return Err(RecordError::InvalidIndex(
            "索引里没有可封装的视频帧".to_string(),
        ));
    }
    let (width, height) = sps_dimensions(&sps).unwrap_or((index.width, index.height));

    // 第二遍：把样本按 4 字节长度前缀重写进 mdat。
    let mut file = BufWriter::new(File::create(out)?);
    write_ftyp(&mut file)?;
    let ftyp_len = ftyp_len();
    let mdat_payload_offset = ftyp_len + 8;
    let video_bytes: u64 = plan.samples.iter().map(|s| u64::from(s.size)).sum();
    let audio_bytes: u64 = audio.map(|a| a.bytes()).unwrap_or(0);
    let mdat_payload_size = video_bytes + audio_bytes;
    write_box_header(&mut file, 8 + mdat_payload_size, b"mdat")?;
    let mut written: u64 = 0;
    for segment in &index.segments {
        buf.resize(segment.len as usize, 0);
        source.seek(SeekFrom::Start(segment.offset))?;
        source.read_exact(&mut buf)?;
        let nals = split_annex_b(&buf);
        let mut any = false;
        for (start, len) in &nals {
            let nal_type = buf[*start] & 0x1f;
            if nal_type == 7 || nal_type == 8 {
                continue;
            }
            file.write_all(&(*len as u32).to_be_bytes())?;
            file.write_all(&buf[*start..*start + *len])?;
            any = true;
        }
        if any {
            written += 1;
        }
        if written == plan.samples.len() as u64 {
            break;
        }
    }
    // 音频帧紧跟在视频样本之后：一个 mdat、两条轨各指向自己那段偏移。
    let audio_offset = mdat_payload_offset + video_bytes;
    if let Some(audio) = audio {
        for frame in audio.frames() {
            file.write_all(frame)?;
        }
    }
    let moov = build_moov(
        &plan,
        width,
        height,
        &sps,
        &pps,
        mdat_payload_offset,
        audio.map(|a| (a, audio_offset)),
    );
    file.write_all(&moov)?;
    file.flush()?;
    drop(file);

    if plan.skipped > 0 {
        tracing::warn!(skipped = plan.skipped, "导出 MP4 时跳过了不含图像数据的帧");
    }
    let bytes = std::fs::metadata(out)?.len();
    let audio_samples = audio.map(|a| a.frames().len() as u32).unwrap_or(0);
    let duration_ms = plan
        .duration_ms()
        .max(audio.map(|track| track.duration_ms()).unwrap_or(0));
    let summary = Mp4Summary {
        bytes,
        samples: plan.samples.len() as u32,
        keyframes: plan.samples.iter().filter(|s| s.key).count() as u32,
        duration_ms,
        audio_samples,
    };
    tracing::info!(
        event = "record_mp4",
        path = %out.display(),
        samples = summary.samples,
        keyframes = summary.keyframes,
        width,
        height,
        duration_ms = summary.duration_ms,
        bytes = summary.bytes,
        audio_samples = summary.audio_samples,
        "已导出 MP4"
    );
    Ok(summary)
}

#[derive(Clone, Copy, Debug)]
struct Sample {
    size: u32,
    key: bool,
    dts_ms: u32,
}

#[derive(Default)]
struct SamplePlan {
    samples: Vec<Sample>,
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
    skipped: u32,
}

impl SamplePlan {
    fn push_sample(&mut self, size: u32, key: bool, dts_ms: u32) {
        self.samples.push(Sample { size, key, dts_ms });
    }

    fn duration_ms(&self) -> u32 {
        match (self.samples.first(), self.samples.last()) {
            (Some(first), Some(last)) => last.dts_ms.saturating_sub(first.dts_ms),
            _ => 0,
        }
    }

    /// stts 的时长表：每个样本一条，连续相同的帧间隔合并成一段。
    ///
    /// 最后一个样本也必须有时长：只写相邻差值会让单帧录制得到空 stts（解复用器读不出时长，
    /// MF 报「没有视频轨」），多帧时尾部帧显示时长变 0。末样本沿用前一间隔，只有一帧时退回 33 ms。
    fn stts_entries(&self) -> Vec<(u32, u32)> {
        let mut deltas: Vec<u32> = Vec::with_capacity(self.samples.len());
        for pair in self.samples.windows(2) {
            deltas.push(pair[1].dts_ms.saturating_sub(pair[0].dts_ms).max(1));
        }
        if !self.samples.is_empty() {
            deltas.push(deltas.last().copied().unwrap_or(DEFAULT_SAMPLE_MS));
        }
        let mut out: Vec<(u32, u32)> = Vec::new();
        for delta in deltas {
            match out.last_mut() {
                Some(last) if last.1 == delta => last.0 += 1,
                _ => out.push((1, delta)),
            }
        }
        out
    }

    /// 视频轨真实时长（毫秒）= stts 所有样本时长之和；不能用「末帧减首帧」（少一帧，单帧录制为 0）。
    fn timed_duration_ms(&self) -> u32 {
        self.stts_entries()
            .iter()
            .map(|(count, delta)| count.saturating_mul(*delta))
            .sum()
    }
}

/// 按 Annex-B 起始码切出 NAL 的 (有效负载起点, 长度)；起始码有 3 字节（00 00 01）与 4 字节（00 00 00 01）两种。
pub fn split_annex_b(buf: &[u8]) -> Vec<(usize, usize)> {
    let mut starts: Vec<(usize, usize)> = Vec::new(); // (payload_start, start_code_len)
    let mut i = 0usize;
    while i + 3 <= buf.len() {
        if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            let code = if i >= 1 && buf[i - 1] == 0 { 4 } else { 3 };
            let payload = i + 3;
            let code_start = payload - code;
            starts.push((payload, code_start));
            i = payload;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (idx, (payload, _code_start)) in starts.iter().enumerate() {
        let end = match starts.get(idx + 1) {
            Some((_payload, next_code_start)) => *next_code_start,
            None => buf.len(),
        };
        if *payload < end {
            out.push((*payload, end - *payload));
        }
    }
    out
}

/// 从 SPS 里读出画面尺寸（GBS 解码，只解到尺寸就停）；与索引宽高不一致时以 SPS 为准。
pub fn sps_dimensions(sps: &[u8]) -> Option<(u32, u32)> {
    // 前面的 NAL 头与 profile/level 三个字节要跳过，再剥掉防竞争字节 00 00 03。
    if sps.len() < 4 {
        return None;
    }
    let mut rbsp = Vec::with_capacity(sps.len());
    let mut zeros = 0u8;
    for &b in &sps[1..] {
        if zeros == 2 && b == 3 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    let mut reader = BitReader::new(&rbsp);
    let profile = reader.bits(8)?;
    let _constraints = reader.bits(8)?;
    let _level = reader.bits(8)?;
    let _seq_id = reader.ue()?;
    // chroma_format_idc 决定裁剪窗口的单位（4:2:0 的上下裁剪单位是 2 行），
    // 所以它必须活到裁剪计算那一步，不能只在 high profile 分支里用。
    let mut chroma = 1u32;
    let (mut w, mut h) = if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = reader.ue()?;
        if chroma == 3 {
            let _ = reader.bits(1)?;
        }
        let _bit_depth_luma = reader.ue()?;
        let _bit_depth_chroma = reader.ue()?;
        let _qpprime = reader.bits(1)?;
        if reader.bits(1)? == 1 {
            let count = if chroma != 3 { 8 } else { 12 };
            for _ in 0..count {
                let _ = reader.ue()?;
            }
        }
        (0u32, 0u32)
    } else {
        (0u32, 0u32)
    };
    let _log2_max_frame_num = reader.ue()?;
    let poc_type = reader.ue()?;
    match poc_type {
        0 => {
            let _ = reader.ue()?;
        }
        1 => {
            let _ = reader.bits(1)?;
            let _ = reader.se()?;
            let _ = reader.se()?;
            let count = reader.ue()?;
            for _ in 0..count {
                let _ = reader.se()?;
            }
        }
        _ => {}
    }
    let _ref_frames = reader.ue()?;
    let _gaps = reader.bits(1)?;
    let width_mbs = reader.ue()?.saturating_add(1);
    let height_map_units = reader.ue()?.saturating_add(1);
    let frame_mbs_only = reader.bits(1)?;
    if frame_mbs_only == 0 {
        let _ = reader.bits(1)?;
    }
    // 帧高 = (2 - frame_mbs_only) * PicHeightInMapUnits * 16；这里最容易写成
    // frame_mbs_only + 1，那会把 360 行的画面算成 736 行（宏块数翻倍）。
    let frame_factor = 2 - frame_mbs_only;
    let _direct8x8 = reader.bits(1)?;
    // 裁剪窗口：四个偏移量，单位不同（左/右是像素列，上/下是像素行）。
    let crop = reader.bits(1)?;
    let mut crop_left = 0u32;
    let mut crop_right = 0u32;
    let mut crop_top = 0u32;
    let mut crop_bottom = 0u32;
    if crop == 1 {
        crop_left = reader.ue()?;
        crop_right = reader.ue()?;
        crop_top = reader.ue()?;
        crop_bottom = reader.ue()?;
    }
    w += width_mbs.saturating_mul(16);
    h += height_map_units
        .saturating_mul(16)
        .saturating_mul(frame_factor);
    if crop == 1 {
        // 裁剪单位按色度采样算：4:0:0 与 4:4:4 是 1x(2-fm)，4:2:2 是 2x(2-fm)，
        // 4:2:0 是 2x2(2-fm)。写死成 2x2 的话 4:2:2 会多裁一半。
        let (unit_x, unit_y) = match chroma {
            0 | 3 => (1, frame_factor),
            2 => (2, frame_factor),
            _ => (2, 2 * frame_factor),
        };
        w = w.saturating_sub(unit_x * (crop_left + crop_right));
        h = h.saturating_sub(unit_y * (crop_top + crop_bottom));
    }
    if w == 0 || h == 0 {
        None
    } else {
        Some((w, h))
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            let byte = *self.data.get(self.bit / 8)?;
            let shift = 7 - (self.bit % 8);
            value = (value << 1) | u32::from((byte >> shift) & 1);
            self.bit += 1;
        }
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.bits(zeros)?;
        Some((1u32 << zeros) - 1 + rest)
    }

    fn se(&mut self) -> Option<i32> {
        let value = self.ue()? as i32;
        Some(if value % 2 == 0 {
            -(value / 2)
        } else {
            value / 2 + 1
        })
    }
}

// ftyp 总长 = 8 字节头 + 24 字节内容（major 4 + minor 4 + 4 个兼容品牌各 4）。
// 这个数字同时决定 mdat 载荷的起始偏移（stco 指向它），写错会让播放器读到错位的样本。
const FTYP_SIZE: u64 = 32;

fn ftyp_len() -> u64 {
    FTYP_SIZE
}

fn write_ftyp<W: Write>(w: &mut W) -> Result<(), RecordError> {
    write_box_header(w, FTYP_SIZE, b"ftyp")?;
    w.write_all(b"isom")?;
    w.write_all(&0x200u32.to_be_bytes())?;
    w.write_all(b"isom")?;
    w.write_all(b"iso2")?;
    w.write_all(b"avc1")?;
    w.write_all(b"mp41")?;
    Ok(())
}

fn write_box_header<W: Write>(w: &mut W, size: u64, kind: &[u8; 4]) -> Result<(), RecordError> {
    let size = u32::try_from(size)
        .map_err(|_| RecordError::Io("MP4 盒子超过 4 GiB，当前不支持 64 位盒子".to_string()))?;
    w.write_all(&size.to_be_bytes())?;
    w.write_all(kind)?;
    Ok(())
}

/// 一个盒子的持有点：先记子盒子，最后统一回填大小。
struct BoxBuf {
    kind: [u8; 4],
    body: Vec<u8>,
}

impl BoxBuf {
    fn new(kind: &[u8; 4]) -> Self {
        Self {
            kind: *kind,
            body: Vec::new(),
        }
    }

    fn u8(&mut self, v: u8) {
        self.body.push(v);
    }

    fn u16(&mut self, v: u16) {
        self.body.extend_from_slice(&v.to_be_bytes());
    }

    fn u32(&mut self, v: u32) {
        self.body.extend_from_slice(&v.to_be_bytes());
    }

    fn bytes(&mut self, v: &[u8]) {
        self.body.extend_from_slice(v);
    }

    fn zeros(&mut self, n: usize) {
        self.body.resize(self.body.len() + n, 0);
    }

    fn child(&mut self, child: BoxBuf) {
        let size = 8 + child.body.len() as u32;
        self.u32(size);
        self.bytes(&child.kind);
        self.bytes(&child.body);
    }

    fn into_bytes(mut self) -> Vec<u8> {
        let size = 8 + self.body.len() as u32;
        let mut out = Vec::with_capacity(size as usize);
        out.extend_from_slice(&size.to_be_bytes());
        out.extend_from_slice(&self.kind);
        out.append(&mut self.body);
        out
    }
}

fn build_moov(
    plan: &SamplePlan,
    width: u32,
    height: u32,
    sps: &[u8],
    pps: &[u8],
    data_offset: u64,
    audio: Option<(AudioTrackRef<'_>, u64)>,
) -> Vec<u8> {
    // 每条轨用自己的时长：tkhd/mdhd 声明的时间轴必须覆盖自己的样本表（stts）。
    // 视频取 stts 的时长和（不是「末帧减首帧」，那会少一帧），音频按采样数换算。
    let video_duration = plan.timed_duration_ms().max(1);
    let audio_duration = audio.map(|(a, _)| a.duration_ms().max(1));
    // mvhd 的时长要覆盖最长的轨：只写视频时长的话，音频比视频长时最后几百毫秒会被播放器裁掉。
    let duration = audio_duration.unwrap_or(video_duration).max(video_duration);

    let mut moov = BoxBuf::new(b"moov");
    {
        let mut mvhd = BoxBuf::new(b"mvhd");
        mvhd.u32(0); // version + flags
        mvhd.u32(0); // creation_time
        mvhd.u32(0); // modification_time
        mvhd.u32(TIMESCALE);
        mvhd.u32(duration);
        mvhd.u32(0x0001_0000); // rate 1.0
        mvhd.u16(0x0100); // volume 1.0
        mvhd.zeros(10);
        // 单位矩阵正好 9 个 32 位整数（a,b,u / c,d,v / x,y,w）。多写一个就会把后面的
        // pre_defined 挤掉，整个 mvhd 只有 88 字节（应为 108），系统解复用器直接拒绝该文件。
        mvhd.u32(0x0001_0000);
        mvhd.u32(0);
        mvhd.u32(0);
        mvhd.u32(0);
        mvhd.u32(0x0001_0000);
        mvhd.u32(0);
        mvhd.u32(0);
        mvhd.u32(0);
        mvhd.u32(0x4000_0000);
        mvhd.zeros(24); // pre_defined
        mvhd.u32(if audio.is_some() { 3 } else { 2 }); // next_track_id
        moov.child(mvhd);
    }
    {
        let mut trak = BoxBuf::new(b"trak");
        {
            let mut tkhd = BoxBuf::new(b"tkhd");
            tkhd.u32(3); // version 0 + enabled | in_movie
            tkhd.u32(0);
            tkhd.u32(0);
            tkhd.u32(1); // track_id
            tkhd.u32(0);
            tkhd.u32(video_duration);
            tkhd.zeros(8);
            tkhd.u16(0); // layer
            tkhd.u16(0); // alternate_group
            tkhd.u16(0); // volume
            tkhd.u16(0);
            // tkhd 的矩阵同样只能有 9 个整数；多写一个宽高就会被挤到错位（tkhd 会变成 96 字节）。
            tkhd.u32(0x0001_0000);
            tkhd.u32(0);
            tkhd.u32(0);
            tkhd.u32(0);
            tkhd.u32(0x0001_0000);
            tkhd.u32(0);
            tkhd.u32(0);
            tkhd.u32(0);
            tkhd.u32(0x4000_0000);
            tkhd.u32(width << 16);
            tkhd.u32(height << 16);
            trak.child(tkhd);
        }
        {
            let mut mdia = BoxBuf::new(b"mdia");
            {
                let mut mdhd = BoxBuf::new(b"mdhd");
                mdhd.u32(0);
                mdhd.u32(0);
                mdhd.u32(0);
                mdhd.u32(TIMESCALE);
                mdhd.u32(video_duration);
                mdhd.u16(0x55c4); // language: und
                mdhd.u16(0);
                mdia.child(mdhd);
            }
            {
                let mut hdlr = BoxBuf::new(b"hdlr");
                hdlr.u32(0);
                hdlr.u32(0);
                hdlr.bytes(b"vide");
                hdlr.zeros(12);
                hdlr.bytes(b"VideoHandler\0");
                mdia.child(hdlr);
            }
            {
                let mut minf = BoxBuf::new(b"minf");
                {
                    let mut vmhd = BoxBuf::new(b"vmhd");
                    vmhd.u32(1);
                    vmhd.u16(0);
                    vmhd.u16(0);
                    vmhd.u16(0);
                    vmhd.u16(0);
                    minf.child(vmhd);
                }
                {
                    let mut dinf = BoxBuf::new(b"dinf");
                    let mut dref = BoxBuf::new(b"dref");
                    dref.u32(0);
                    dref.u32(1);
                    let mut url = BoxBuf::new(b"url ");
                    url.u32(1); // 自包含：媒体就在本文件里
                    dref.child(url);
                    dinf.child(dref);
                    minf.child(dinf);
                }
                minf.child(build_stbl(plan, width, height, sps, pps, data_offset));
                mdia.child(minf);
            }
            trak.child(mdia);
        }
        moov.child(trak);
    }
    if let Some((audio, audio_offset)) = audio {
        // 音频轨用自己的时长（采样率刻度），与视频轨的 1 ms 刻度互不影响。
        moov.child(build_audio_trak(
            audio,
            audio_offset,
            audio_duration.unwrap_or(video_duration),
        ));
    }
    moov.into_bytes()
}

/// 音频轨：tkhd/mdia 的时长刻度是采样数（mdhd.timescale = 采样率，或 Opus 的 48000），
/// 与视频轨的 1 ms 刻度不同——这正是同一个文件里两条轨要各自带 mdhd 的原因。
fn build_audio_trak(audio: AudioTrackRef<'_>, data_offset: u64, duration_ms: u32) -> BoxBuf {
    // mdhd 用自己的刻度（AAC 用采样率、Opus 固定 48000），tkhd 用影片刻度（1 ms）。
    let rate = audio.timescale();
    let media_duration = audio.media_duration() as u32;

    let mut trak = BoxBuf::new(b"trak");
    {
        let mut tkhd = BoxBuf::new(b"tkhd");
        tkhd.u32(3); // version 0 + enabled | in_movie
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(2); // track_id：视频是 1，音频固定 2
        tkhd.u32(0);
        tkhd.u32(duration_ms);
        tkhd.zeros(8);
        tkhd.u16(0); // layer
        tkhd.u16(0); // alternate_group
        tkhd.u16(0x0100); // volume 1.0（音频轨才有意义）
        tkhd.u16(0);
        // tkhd 的矩阵同样只能有 9 个整数；多写一个宽高就会被挤到错位（tkhd 会变成 96 字节）。
        tkhd.u32(0x0001_0000);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(0x0001_0000);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(0);
        tkhd.u32(0x4000_0000);
        tkhd.u32(0); // width：音频轨没有画面尺寸
        tkhd.u32(0);
        trak.child(tkhd);
    }
    {
        let mut mdia = BoxBuf::new(b"mdia");
        {
            let mut mdhd = BoxBuf::new(b"mdhd");
            mdhd.u32(0);
            mdhd.u32(0);
            mdhd.u32(0);
            mdhd.u32(rate);
            mdhd.u32(media_duration);
            mdhd.u16(0x55c4); // language: und
            mdhd.u16(0);
            mdia.child(mdhd);
        }
        {
            let mut hdlr = BoxBuf::new(b"hdlr");
            hdlr.u32(0);
            hdlr.u32(0);
            hdlr.bytes(b"soun");
            hdlr.zeros(12);
            hdlr.bytes(b"SoundHandler\0");
            mdia.child(hdlr);
        }
        {
            let mut minf = BoxBuf::new(b"minf");
            {
                // smhd：balance 与 reserved 都必须写，少一个播放器就会把整条轨当损坏。
                let mut smhd = BoxBuf::new(b"smhd");
                smhd.u32(0);
                smhd.u16(0);
                smhd.u16(0);
                minf.child(smhd);
            }
            {
                let mut dinf = BoxBuf::new(b"dinf");
                let mut dref = BoxBuf::new(b"dref");
                dref.u32(0);
                dref.u32(1);
                let mut url = BoxBuf::new(b"url ");
                url.u32(1);
                dref.child(url);
                dinf.child(dref);
                minf.child(dinf);
            }
            minf.child(match audio {
                AudioTrackRef::Aac(audio) => build_audio_stbl(audio, data_offset),
                AudioTrackRef::Opus(audio) => build_opus_stbl(audio, data_offset),
            });
            mdia.child(minf);
        }
        trak.child(mdia);
    }
    trak
}

fn build_audio_stbl(audio: &Mp4Audio<'_>, data_offset: u64) -> BoxBuf {
    let mut stbl = BoxBuf::new(b"stbl");
    {
        let mut stsd = BoxBuf::new(b"stsd");
        stsd.u32(0);
        stsd.u32(1);
        let mut mp4a = BoxBuf::new(b"mp4a");
        mp4a.zeros(6);
        mp4a.u16(1); // data_reference_index
        mp4a.zeros(8); // version + revision + vendor
        mp4a.u16(audio.channels);
        mp4a.u16(16); // samplesize
        mp4a.u16(0); // pre_defined
        mp4a.u16(0); // reserved
        mp4a.u32(audio.sample_rate << 16); // 16.16 定点
        mp4a.child(build_esds(audio));
        stsd.child(mp4a);
        stbl.child(stsd);
    }
    {
        // 帧长固定（Opus 20 ms -> AAC 1024 采样），所以 stts 只有一段。
        let mut stts = BoxBuf::new(b"stts");
        stts.u32(0);
        stts.u32(1);
        stts.u32(audio.frames.len() as u32);
        stts.u32(audio.samples_per_frame);
        stbl.child(stts);
    }
    {
        let mut stsc = BoxBuf::new(b"stsc");
        stsc.u32(0);
        stsc.u32(1);
        stsc.u32(1);
        stsc.u32(audio.frames.len() as u32);
        stsc.u32(1);
        stbl.child(stsc);
    }
    {
        let mut stsz = BoxBuf::new(b"stsz");
        stsz.u32(0);
        stsz.u32(0);
        stsz.u32(audio.frames.len() as u32);
        for frame in audio.frames {
            stsz.u32(frame.len() as u32);
        }
        stbl.child(stsz);
    }
    {
        let mut stco = BoxBuf::new(b"stco");
        stco.u32(0);
        stco.u32(1);
        stco.u32(data_offset as u32);
        stbl.child(stco);
    }
    stbl
}

/// Opus 轨的 stbl：`Opus` sample entry + `dOps`，一包一个样本；与 AAC 轨只差 sample entry（dOps vs esds）与 stts 常量（960 vs 1024）。
fn build_opus_stbl(audio: &Mp4Opus<'_>, data_offset: u64) -> BoxBuf {
    // 样本表只描述真正写进 mdat 的那一段：裁掉的前导包既不在 stsz 里，
    // 也不能出现在 stts/stsc 的计数里。
    let packets = audio.trimmed();
    let mut stbl = BoxBuf::new(b"stbl");
    {
        let mut stsd = BoxBuf::new(b"stsd");
        stsd.u32(0);
        stsd.u32(1);
        let mut entry = BoxBuf::new(b"Opus");
        // AudioSampleEntry 的 28 字节固定头，顺序一个都不能换：
        // reserved(6) + data_reference_index(2) + version/revision/vendor(8) +
        // channelcount(2) + samplesize(2) + pre_defined(2) + reserved(2) + samplerate(4)。
        entry.zeros(6);
        entry.u16(1);
        entry.zeros(8);
        entry.u16(u16::from(audio.channels));
        entry.u16(16); // samplesize：Opus 解码输出固定 16 位
        entry.u16(0);
        entry.u16(0);
        // samplerate 固定写 48000<<16（16.16 定点）：它是这条轨的媒体时钟；
        // dOps.InputSampleRate 是编码前的原始采样率，两者不是一回事。
        entry.u32(OPUS_TIMESCALE << 16);
        entry.child(build_dops(audio));
        stsd.child(entry);
        stbl.child(stsd);
    }
    {
        // 20 ms 一包 -> 每样本恒定 960 个 48 kHz 采样，一条 stts 记录就够。
        let mut stts = BoxBuf::new(b"stts");
        stts.u32(0);
        stts.u32(1);
        stts.u32(packets.len() as u32);
        stts.u32(audio.frame_samples);
        stbl.child(stts);
    }
    {
        let mut stsc = BoxBuf::new(b"stsc");
        stsc.u32(0);
        stsc.u32(1);
        stsc.u32(1);
        stsc.u32(packets.len() as u32);
        stsc.u32(1);
        stbl.child(stsc);
    }
    {
        let mut stsz = BoxBuf::new(b"stsz");
        stsz.u32(0);
        stsz.u32(0);
        stsz.u32(packets.len() as u32);
        for packet in packets {
            stsz.u32(packet.len() as u32);
        }
        stbl.child(stsz);
    }
    {
        let mut stco = BoxBuf::new(b"stco");
        stco.u32(0);
        stco.u32(1);
        stco.u32(data_offset as u32);
        stbl.child(stco);
    }
    stbl
}

/// dOps：字段与 Ogg 的 OpusHead 一一对应，但**全部大端**（RFC 7845 的 OpusHead 是小端）。
/// 写成小端时盒子仍可遍历，只有解码器会读到荒谬的 PreSkip/采样率。
fn build_dops(audio: &Mp4Opus<'_>) -> BoxBuf {
    let mut dops = BoxBuf::new(b"dOps");
    // 字段顺序与 Ogg 的 OpusHead 一致：Version / OutputChannelCount / PreSkip /
    // InputSampleRate / OutputGain(i16，8.8 定点) / ChannelMappingFamily。
    // BoxBuf 只有无符号写入，增益按补码原样送出去。
    dops.u8(0);
    dops.u8(audio.channels);
    dops.u16(audio.pre_skip);
    dops.u32(audio.input_sample_rate);
    dops.u16(audio.output_gain as u16);
    // ChannelMappingFamily = 0：单/双声道，不带 StreamCount/CoupledCount/映射表。
    dops.u8(0);
    dops
}

/// esds：把 ASC 包进 MPEG-4 描述符树；描述符长度是 7 位 + 续位的变长编码，这里长度都 < 128，统一写单字节。
fn build_esds(audio: &Mp4Audio<'_>) -> BoxBuf {
    let asc = &audio.asc;
    let mut dsi = Vec::new();
    dsi.push(0x05); // DecoderSpecificInfo
    dsi.push(asc.len() as u8);
    dsi.extend_from_slice(asc);

    let mut decoder_config = Vec::new();
    decoder_config.push(0x40); // objectTypeIndication: MPEG-4 Audio (AAC)
    decoder_config.push(0x15); // streamType audio, upStream 0, reserved 1
    decoder_config.extend_from_slice(&[0, 0, 0]); // bufferSizeDB
    let max_bitrate = (audio.sample_rate / 8).saturating_mul(u32::from(audio.channels));
    decoder_config.extend_from_slice(&max_bitrate.to_be_bytes());
    decoder_config.extend_from_slice(&max_bitrate.to_be_bytes());
    decoder_config.extend_from_slice(&dsi);

    let mut dec_specific = Vec::new();
    dec_specific.push(0x04); // DecoderConfigDescriptor
    dec_specific.push(decoder_config.len() as u8);
    dec_specific.extend_from_slice(&decoder_config);

    // SLConfigDescriptor：长度 1、值 2（没有预定义的关系）。
    let sl = [0x06u8, 1, 0x02];

    let mut es = Vec::new();
    es.extend_from_slice(&[0x00, 0x01]); // ES_ID
    es.push(0x00); // 无 URL、无 OCR、依赖关系无关紧要
    es.extend_from_slice(&dec_specific);
    es.extend_from_slice(&sl);

    let mut body = Vec::new();
    body.extend_from_slice(&[0, 0, 0, 0]); // version + flags
    body.push(0x03); // ES_Descriptor
    body.push(es.len() as u8);
    body.extend_from_slice(&es);

    let mut esds = BoxBuf::new(b"esds");
    esds.bytes(&body);
    esds
}

fn build_stbl(
    plan: &SamplePlan,
    width: u32,
    height: u32,
    sps: &[u8],
    pps: &[u8],
    data_offset: u64,
) -> BoxBuf {
    let mut stbl = BoxBuf::new(b"stbl");
    {
        let mut stsd = BoxBuf::new(b"stsd");
        stsd.u32(0);
        stsd.u32(1);
        let mut avc1 = BoxBuf::new(b"avc1");
        avc1.zeros(6);
        avc1.u16(1); // data_reference_index
        avc1.zeros(16);
        avc1.u16(width as u16);
        avc1.u16(height as u16);
        avc1.u32(0x0048_0000); // 72 dpi
        avc1.u32(0x0048_0000);
        avc1.u32(0);
        avc1.u16(1); // frame_count
        avc1.zeros(32); // compressor name
        avc1.u16(0x0018); // depth
        avc1.u16(0xffff); // pre_defined = -1
        let mut avcc = BoxBuf::new(b"avcC");
        avcc.u8(1);
        avcc.u8(*sps.get(1).unwrap_or(&0x64));
        avcc.u8(*sps.get(2).unwrap_or(&0));
        avcc.u8(*sps.get(3).unwrap_or(&0x1f));
        avcc.u8(0xfc | 3); // lengthSizeMinusOne = 3 -> 4 字节长度前缀
        avcc.u8(0xe0 | 1); // numOfSequenceParameterSets = 1
        avcc.u16(sps.len() as u16);
        avcc.bytes(sps);
        avcc.u8(1); // numOfPictureParameterSets
        avcc.u16(pps.len() as u16);
        avcc.bytes(pps);
        avc1.child(avcc);
        stsd.child(avc1);
        stbl.child(stsd);
    }
    {
        let entries = plan.stts_entries();
        let mut stts = BoxBuf::new(b"stts");
        stts.u32(0);
        stts.u32(entries.len() as u32);
        for (count, delta) in entries {
            stts.u32(count);
            stts.u32(delta.max(1));
        }
        stbl.child(stts);
    }
    {
        let keys: Vec<u32> = plan
            .samples
            .iter()
            .enumerate()
            .filter(|(_, s)| s.key)
            .map(|(i, _)| i as u32 + 1)
            .collect();
        if !keys.is_empty() {
            let mut stss = BoxBuf::new(b"stss");
            stss.u32(0);
            stss.u32(keys.len() as u32);
            for k in keys {
                stss.u32(k);
            }
            stbl.child(stss);
        }
    }
    {
        // 单块：全部样本首尾相连放在 mdat 里，stsc 只需要一条记录。
        let mut stsc = BoxBuf::new(b"stsc");
        stsc.u32(0);
        stsc.u32(1);
        stsc.u32(1);
        stsc.u32(plan.samples.len() as u32);
        stsc.u32(1);
        stbl.child(stsc);
    }
    {
        let mut stsz = BoxBuf::new(b"stsz");
        stsz.u32(0);
        stsz.u32(0); // 0 表示逐个列大小
        stsz.u32(plan.samples.len() as u32);
        for sample in &plan.samples {
            stsz.u32(sample.size);
        }
        stbl.child(stsz);
    }
    {
        let mut stco = BoxBuf::new(b"stco");
        stco.u32(0);
        stco.u32(1);
        stco.u32(data_offset as u32);
        stbl.child(stco);
    }
    stbl
}

/// 读回 MP4 里声明的样本数（验证脚本用：不解码，只证明结构自洽）。
pub fn mp4_sample_count(path: &Path) -> Result<u32, RecordError> {
    let data = std::fs::read(path)?;
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        let size = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let kind = &data[offset + 4..offset + 8];
        if size < 8 {
            break;
        }
        if kind == b"moov" {
            let end = (offset + size).min(data.len());
            return find_stsz_count(&data[offset + 8..end]);
        }
        offset += size;
    }
    Err(RecordError::InvalidIndex(
        "MP4 里找不到 moov 盒子".to_string(),
    ))
}

/// 读回 MP4 里视频轨声明的样本数（验证脚本与单测用）；按 hdlr 的 handler_type 找轨，不靠「moov 里第一个 stsz」。
pub fn mp4_video_sample_count(path: &Path) -> Result<u32, RecordError> {
    let data = std::fs::read(path)?;
    find_stsz_count(find_track_stbl(&data, b"vide", "视频")?)
}

/// 读回 MP4 里音频轨声明的样本数（验证脚本与单测用）。
///
/// 不能复用 mp4_sample_count：那个取的是 moov 里第一个 stsz（也就是视频轨）。
pub fn mp4_audio_sample_count(path: &Path) -> Result<u32, RecordError> {
    let data = std::fs::read(path)?;
    find_stsz_count(find_track_stbl(&data, b"soun", "音频")?)
}

/// 按 handler_type 找一条轨的 stbl 体（找不到时用 `label` 拼可读错误）。
fn find_track_stbl<'a>(
    data: &'a [u8],
    handler: &[u8; 4],
    label: &str,
) -> Result<&'a [u8], RecordError> {
    let moov = find_child(data, b"moov")
        .ok_or_else(|| RecordError::InvalidIndex("MP4 里找不到 moov 盒子".to_string()))?;
    for (kind, body) in children(moov) {
        if &kind != b"trak" {
            continue;
        }
        let Some(mdia) = find_child(body, b"mdia") else {
            continue;
        };
        let Some(hdlr) = find_child(mdia, b"hdlr") else {
            continue;
        };
        // hdlr 体：version/flags(4) + pre_defined(4) + handler_type(4)
        if hdlr.len() < 12 || &hdlr[8..12] != handler {
            continue;
        }
        let Some(minf) = find_child(mdia, b"minf") else {
            continue;
        };
        let Some(stbl) = find_child(minf, b"stbl") else {
            continue;
        };
        return Ok(stbl);
    }
    Err(RecordError::InvalidIndex(format!("MP4 里没有{label}轨")))
}

/// 逐个列出同一层里的盒子（size 头 + 类型 + 体）。
fn children(buf: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset + 8 <= buf.len() {
        let size = u32::from_be_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]) as usize;
        if size < 8 || offset + size > buf.len() {
            break;
        }
        let mut kind = [0u8; 4];
        kind.copy_from_slice(&buf[offset + 4..offset + 8]);
        out.push((kind, &buf[offset + 8..offset + size]));
        offset += size;
    }
    out
}

fn find_child<'a>(buf: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(buf)
        .into_iter()
        .find(|(k, _)| k == kind)
        .map(|(_, body)| body)
}

fn find_stsz_count(buf: &[u8]) -> Result<u32, RecordError> {
    let mut offset = 0usize;
    while offset + 8 <= buf.len() {
        let size = u32::from_be_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]) as usize;
        let kind = &buf[offset + 4..offset + 8];
        if size < 8 || offset + size > buf.len() {
            break;
        }
        if kind == b"stsz" {
            let body = &buf[offset + 8..offset + size];
            if body.len() < 12 {
                break;
            }
            let count = u32::from_be_bytes([body[8], body[9], body[10], body[11]]);
            return Ok(count);
        }
        if matches!(kind, b"trak" | b"mdia" | b"minf" | b"stbl") {
            return find_stsz_count(&buf[offset + 8..offset + size]);
        }
        offset += size;
    }
    Err(RecordError::InvalidIndex(
        "MP4 里找不到 stsz 盒子".to_string(),
    ))
}

// ---------------------------------------------------------------------------
// 纯 Rust 回读：不经过任何系统解复用器
// ---------------------------------------------------------------------------

/// 容器里声明的一条轨（只看结构，不解码）：MF 在 Win10 上不保证认 Opus-in-MP4，校验只依赖自家解析结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mp4TrackInfo {
    /// hdlr.handler_type：vide / soun。
    pub handler: [u8; 4],
    /// stsd 里第一个 sample entry 的类型：avc1 / mp4a / Opus。
    pub coding: [u8; 4],
    /// stsz 声明的样本数。
    pub sample_count: u32,
    /// mdhd.timescale（这条轨自己的时间刻度）。
    pub timescale: u32,
    /// mdhd.duration（这条轨自己的刻度）。
    pub duration: u32,
    /// stts 里所有样本时长之和（应当等于 duration）。
    pub stts_total: u32,
    /// stco 里第一个块偏移（样本数据在文件里的起点）。
    pub first_chunk_offset: u32,
}

impl Mp4TrackInfo {
    pub fn handler_str(&self) -> String {
        String::from_utf8_lossy(&self.handler).into_owned()
    }

    pub fn coding_str(&self) -> String {
        String::from_utf8_lossy(&self.coding).into_owned()
    }

    /// 按 mdhd 换算的毫秒时长。
    pub fn duration_ms(&self) -> u32 {
        if self.timescale == 0 {
            0
        } else {
            (u64::from(self.duration) * 1000 / u64::from(self.timescale)) as u32
        }
    }

    /// 按 stts 换算的毫秒时长（与 duration_ms 不一致就说明样本表本身写坏了）。
    pub fn stts_duration_ms(&self) -> u32 {
        if self.timescale == 0 {
            0
        } else {
            (u64::from(self.stts_total) * 1000 / u64::from(self.timescale)) as u32
        }
    }
}

/// 逐条读出 moov 里所有 trak 的结构（纯 Rust，跨平台）：轨道数、编码类型、时间刻度与 stts 总时长。
pub fn mp4_tracks(path: &Path) -> Result<Vec<Mp4TrackInfo>, RecordError> {
    let data = std::fs::read(path)?;
    let moov = find_child(&data, b"moov")
        .ok_or_else(|| RecordError::InvalidIndex("MP4 里找不到 moov 盒子".to_string()))?;
    let mut out = Vec::new();
    for (kind, body) in children(moov) {
        if &kind == b"trak" {
            out.push(parse_trak(body)?);
        }
    }
    if out.is_empty() {
        return Err(RecordError::InvalidIndex("MP4 里没有任何轨".to_string()));
    }
    Ok(out)
}

fn parse_trak(trak: &[u8]) -> Result<Mp4TrackInfo, RecordError> {
    let mut info = Mp4TrackInfo {
        handler: *b"????",
        coding: *b"????",
        sample_count: 0,
        timescale: 0,
        duration: 0,
        stts_total: 0,
        first_chunk_offset: 0,
    };
    let mdia = find_child(trak, b"mdia")
        .ok_or_else(|| RecordError::InvalidIndex("trak 里没有 mdia".to_string()))?;
    // hdlr 体：version/flags(4) + pre_defined(4) + handler_type(4)
    if let Some(hdlr) = find_child(mdia, b"hdlr") {
        if hdlr.len() >= 12 {
            info.handler.copy_from_slice(&hdlr[8..12]);
        }
    }
    // mdhd 体（version 0）：version/flags(4) + creation(4) + modification(4) + timescale(4) + duration(4)
    if let Some(mdhd) = find_child(mdia, b"mdhd") {
        if mdhd.len() >= 20 {
            info.timescale = be_u32(&mdhd[12..16]);
            info.duration = be_u32(&mdhd[16..20]);
        }
    }
    let minf = find_child(mdia, b"minf")
        .ok_or_else(|| RecordError::InvalidIndex("mdia 里没有 minf".to_string()))?;
    let stbl = find_child(minf, b"stbl")
        .ok_or_else(|| RecordError::InvalidIndex("minf 里没有 stbl".to_string()))?;
    if let Some(stsd) = find_child(stbl, b"stsd") {
        // stsd 体：version/flags(4) + entry_count(4) + 第一个 entry（size(4) + type(4) ...）
        if stsd.len() >= 16 {
            info.coding.copy_from_slice(&stsd[12..16]);
        }
    }
    if let Some(stsz) = find_child(stbl, b"stsz") {
        // stsz 体：version/flags(4) + sample_size(4) + sample_count(4)
        if stsz.len() >= 12 {
            info.sample_count = be_u32(&stsz[8..12]);
        }
    }
    if let Some(stts) = find_child(stbl, b"stts") {
        info.stts_total = stts_total(stts)?;
    }
    if let Some(stco) = find_child(stbl, b"stco") {
        // stco 体：version/flags(4) + entry_count(4) + 第一个 chunk_offset(4)
        if stco.len() >= 12 {
            info.first_chunk_offset = be_u32(&stco[8..12]);
        }
    }
    Ok(info)
}

fn be_u32(buf: &[u8]) -> u32 {
    u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]])
}

/// stts 里所有样本时长之和（count × delta 逐项累加）。
fn stts_total(stts: &[u8]) -> Result<u32, RecordError> {
    if stts.len() < 8 {
        return Err(RecordError::InvalidIndex("stts 太短".to_string()));
    }
    let entries = be_u32(&stts[4..8]) as usize;
    if stts.len() < 8 + entries * 8 {
        return Err(RecordError::InvalidIndex(format!(
            "stts 声明 {entries} 条记录，但盒子只有 {} 字节",
            stts.len()
        )));
    }
    let mut total: u64 = 0;
    for i in 0..entries {
        let at = 8 + i * 8;
        let count = u64::from(be_u32(&stts[at..at + 4]));
        let delta = u64::from(be_u32(&stts[at + 4..at + 8]));
        total += count * delta;
    }
    Ok(total.min(u64::from(u32::MAX)) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::H264Recorder;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-mp4-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 拼一帧 Annex-B：4 字节起始码 + NAL。
    fn nal(kind: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1, kind];
        out.extend_from_slice(payload);
        out
    }

    /// 造一段码流：SPS/PPS/IDR 打头，后面几张 P 帧。
    fn record_stream(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf, u32) {
        let raw = dir.join("clip.h264");
        let mut rec = H264Recorder::create(&raw, 640, 360).unwrap();
        // SPS 内容只要不是空就能进 avcC；尺寸解析失败会回退到索引里的宽高。
        let sps = nal(7, &[0x42, 0xc0, 0x1e, 0x80]);
        let pps = nal(8, &[0xce, 0x3c, 0x80]);
        let mut first = sps.clone();
        first.extend_from_slice(&pps);
        first.extend_from_slice(&nal(5, &[0x88, 0x84, 0x00, 0x33]));
        let mut ts = 0u64;
        rec.write_frame(0, ts, true, &first).unwrap();
        let mut frames = 1u32;
        for i in 1..=4u32 {
            ts += 33_333;
            let payload = nal(1, &[0x9a, i as u8, 0x11]);
            rec.write_frame(i, ts, false, &payload).unwrap();
            frames += 1;
        }
        let summary = rec.finish().unwrap();
        (raw, summary.index_path, frames)
    }

    #[test]
    fn splits_three_and_four_byte_start_codes() {
        let mut buf = vec![0u8, 0, 0, 1, 0x67];
        buf.extend_from_slice(&[1, 2, 3]);
        buf.extend_from_slice(&[0, 0, 1, 0x68, 9]);
        let nals = split_annex_b(&buf);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0].0, 4);
        assert_eq!(&buf[nals[0].0..nals[0].0 + nals[0].1], &[0x67, 1, 2, 3]);
        assert_eq!(&buf[nals[1].0..nals[1].0 + nals[1].1], &[0x68, 9]);
    }

    #[test]
    fn real_sps_parses_to_the_frame_size() {
        // 硬件编码器真实产出的 SPS（640x360 编码，宏块按 16 对齐后是 40x23，靠裁剪窗口减回 360 行）；
        // 帧高因子写成 frame_mbs_only + 1 会把 360 行声明成 728 行——播放器不报错，只是画面被压扁。
        let sps: [u8; 24] = [
            0x67, 0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40, 0x00, 0x00, 0x03,
            0x00, 0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22, 0x11, 0xa8,
        ];
        assert_eq!(sps_dimensions(&sps), Some((640, 360)));
    }

    #[test]
    fn exports_a_playable_shape() {
        let dir = temp_dir("shape");
        let (raw, index, frames) = record_stream(&dir);
        let out = dir.join("clip.mp4");
        let summary = export_mp4(&raw, &index, &out).unwrap();
        assert_eq!(summary.samples, frames);
        assert_eq!(summary.keyframes, 1);
        // 5 帧、每帧 33.333 ms：时长必须接近 133 ms 而不是 165（差一帧是这类表最容易犯的错）。
        assert_eq!(summary.duration_ms, 133);
        assert!(summary.bytes > 0);

        let data = std::fs::read(&out).unwrap();
        assert_eq!(&data[4..8], b"ftyp");
        let text = String::from_utf8_lossy(&data);
        for kind in ["mdat", "moov", "avcC", "stsz", "stts", "stss", "stco"] {
            assert!(text.contains(kind), "缺少盒子 {kind}");
        }
        assert_eq!(mp4_sample_count(&out).unwrap(), frames);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn refuses_to_overwrite_the_raw_stream() {
        // 录制默认写成 `x.mp4`，导出时 out 恰好等于 raw：原地截断会把刚录好的裸码流清零，最后只剩 40 字节文件。
        let dir = temp_dir("samepath");
        let (raw, index, _frames) = record_stream(&dir);
        let before = std::fs::read(&raw).unwrap();
        let err = export_mp4(&raw, &index, &raw).unwrap_err();
        assert!(
            format!("{err}").contains("相同"),
            "错误信息要指出输出与源相同: {err}"
        );
        assert_eq!(std::fs::read(&raw).unwrap(), before, "源文件不能被截断");
        std::fs::remove_dir_all(&dir).ok();
    }
    #[test]
    fn uniform_frame_spacing_collapses_to_one_stts_entry() {
        let mut plan = SamplePlan::default();
        for i in 0..5u32 {
            plan.push_sample(10, i == 0, i * 33);
        }
        // 5 个样本、4 个间隔全部是 33 ms：stts 只该有一段，而且计满 5 个样本
        // （只写 4 个是错的：最后一个样本没有时长，单样本录制时直接变成空表）。
        assert_eq!(plan.stts_entries(), vec![(5, 33)]);
        assert_eq!(plan.timed_duration_ms(), 165);
    }

    #[test]
    fn irregular_frame_spacing_keeps_separate_entries() {
        let mut plan = SamplePlan::default();
        for (i, dts) in [0u32, 33, 66, 250, 283].iter().enumerate() {
            plan.push_sample(10, i == 0, *dts);
        }
        // 末帧沿用前一个 33 ms 间隔，所以尾部那段是 2 个样本而不是 1 个。
        assert_eq!(plan.stts_entries(), vec![(2, 33), (1, 184), (2, 33)]);
        // 录制时长（末帧减首帧）与样本表覆盖的时长不是一回事：后者含尾帧自己的时长。
        assert_eq!(plan.duration_ms(), 283);
        assert_eq!(plan.timed_duration_ms(), 316);
    }

    #[test]
    fn single_sample_gets_a_duration_instead_of_an_empty_stts() {
        // 桌面静止时被控端只发首帧 IDR，录制里就只有 1 个样本。空的 stts 会让
        // Media Foundation 把整条视频轨判成不存在（回放报「MP4 里没有视频轨」）。
        let mut plan = SamplePlan::default();
        plan.push_sample(10, true, 3_580);
        assert_eq!(plan.stts_entries(), vec![(1, DEFAULT_SAMPLE_MS)]);
        assert_eq!(plan.timed_duration_ms(), DEFAULT_SAMPLE_MS);
    }

    /// 测试用：读视频轨的样本表，返回 (stsz 样本数, stts 时长计数之和, stts 时长之和, 首个 stco 偏移)。
    fn video_track_stats(data: &[u8]) -> (u32, u32, u32, u32) {
        let stbl = find_track_stbl(data, b"vide", "视频").expect("必须有视频轨");
        let count = find_stsz_count(stbl).expect("视频轨必须有 stsz");
        let mut stts_count = 0u32;
        let mut stts_total = 0u32;
        let mut first_chunk = 0u32;
        for (kind, body) in children(stbl) {
            match &kind {
                b"stts" => {
                    let entries = u32::from_be_bytes([body[4], body[5], body[6], body[7]]);
                    for i in 0..entries as usize {
                        let at = 8 + i * 8;
                        let n = u32::from_be_bytes([
                            body[at],
                            body[at + 1],
                            body[at + 2],
                            body[at + 3],
                        ]);
                        let d = u32::from_be_bytes([
                            body[at + 4],
                            body[at + 5],
                            body[at + 6],
                            body[at + 7],
                        ]);
                        stts_count += n;
                        stts_total += n * d;
                    }
                }
                b"stco" => {
                    first_chunk = u32::from_be_bytes([body[8], body[9], body[10], body[11]]);
                }
                _ => {}
            }
        }
        (count, stts_count, stts_total, first_chunk)
    }

    #[test]
    fn single_frame_export_keeps_a_usable_video_track() {
        let dir = temp_dir("oneframe");
        let raw = dir.join("still.h264");
        let mut rec = H264Recorder::create(&raw, 1920, 1080).unwrap();
        let mut first = nal(
            7,
            &[0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40],
        );
        first.extend_from_slice(&nal(8, &[0xce, 0x3c, 0x80]));
        first.extend_from_slice(&nal(5, &[0x88, 0x84, 0x00, 0x33]));
        rec.write_frame(0, 3_580_641, true, &first).unwrap();
        let summary = rec.finish().unwrap();
        let out = dir.join("still.mp4");
        let muxed = export_mp4(&raw, &summary.index_path, &out).unwrap();
        assert_eq!(muxed.samples, 1);

        let data = std::fs::read(&out).unwrap();
        let (samples, stts_count, stts_total, first_chunk) = video_track_stats(&data);
        assert_eq!(samples, 1, "视频轨必须声明 1 个样本");
        assert_eq!(stts_count, 1, "stts 必须覆盖这唯一的样本");
        assert_eq!(stts_total, DEFAULT_SAMPLE_MS);
        assert_eq!(first_chunk, 40, "第一个样本紧跟 ftyp 之后的 mdat 载荷");
        // 视频轨自己的时长必须等于样本时长，不能是 0，也不能借音频的时长。
        let moov = find_child(&data, b"moov").unwrap();
        let trak = children(moov)
            .into_iter()
            .find(|(kind, body)| {
                *kind == *b"trak"
                    && find_child(body, b"mdia")
                        .and_then(|mdia| find_child(mdia, b"hdlr"))
                        .is_some_and(|hdlr| &hdlr[8..12] == b"vide")
            })
            .map(|(_, body)| body)
            .expect("必须有视频 trak");
        let mdhd = find_child(find_child(trak, b"mdia").unwrap(), b"mdhd").unwrap();
        // mdhd 体：version/flags(4) + creation(4) + modification(4) + timescale(4) + duration(4)
        let duration = u32::from_be_bytes([mdhd[16], mdhd[17], mdhd[18], mdhd[19]]);
        assert_eq!(duration, DEFAULT_SAMPLE_MS, "mdhd 时长必须覆盖 stts");
        assert_eq!(mp4_video_sample_count(&out).unwrap(), 1);
        assert!(mp4_audio_sample_count(&out).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn missing_sps_is_rejected_with_a_readable_message() {
        let dir = temp_dir("nosps");
        let raw = dir.join("clip.h264");
        let mut rec = H264Recorder::create(&raw, 320, 240).unwrap();
        rec.write_frame(0, 0, true, &nal(5, &[0x88, 0x00])).unwrap();
        let summary = rec.finish().unwrap();
        let out = dir.join("clip.mp4");
        let err = export_mp4(&raw, &summary.index_path, &out).unwrap_err();
        assert!(
            err.to_string().contains("SPS"),
            "错误信息里要说清缺什么: {err}"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn muxes_an_audio_track_after_the_video_samples() {
        let dir = temp_dir("audio");
        let (raw, index, frames) = record_stream(&dir);
        let audio_frames: Vec<Vec<u8>> = (0..4u32)
            .map(|i| {
                // 每帧内容都不一样：写错偏移时靠这段字节就能在图里看出来。
                let mut f = vec![0xff, 0xf1, i as u8];
                f.extend_from_slice(&[0xaa; 40]);
                f
            })
            .collect();
        let index_data = read_index(&index).unwrap();
        let audio = Mp4Audio {
            frames: &audio_frames,
            asc: [0x11, 0x90],
            sample_rate: 48_000,
            channels: 2,
            samples_per_frame: 1024,
        };
        let out = dir.join("clip.mp4");
        let summary = export_mp4_with_audio(&raw, &index_data, &audio, &out).unwrap();

        assert_eq!(summary.samples, frames);
        assert_eq!(summary.audio_samples, 4);
        // 4 x 1024 采样 @48k = 85 ms，比视频的 133 ms 短，所以总时长仍由视频决定。
        assert_eq!(summary.duration_ms, 133);
        assert_eq!(mp4_audio_sample_count(&out).unwrap(), 4);
        // 视频轨的样本数必须还是原来的：混流最容易犯的错是两条轨共用第一个 stsz。
        assert_eq!(mp4_sample_count(&out).unwrap(), frames);

        let bytes = std::fs::read(&out).unwrap();
        for marker in [
            &b"mp4a"[..],
            &b"esds"[..],
            &b"smhd"[..],
            &b"SoundHandler"[..],
            &b"soun"[..],
        ] {
            assert!(
                bytes.windows(marker.len()).any(|w| w == marker),
                "MP4 里缺少 {}",
                String::from_utf8_lossy(marker)
            );
        }
        // 音频帧真的写进了文件（而不是只写了索引）。
        let probe = [0xff, 0xf1, 3, 0xaa, 0xaa];
        assert!(
            bytes.windows(probe.len()).any(|w| w == probe),
            "文件里找不到最后一帧音频数据"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn opus_track_writes_dops_and_960_sample_stts() {
        // 容器层的回归测试：不解码、不依赖 libopus，只验证 Opus 轨的盒子结构与样本表。
        // 真实 Opus 包的回读在 tests/opus_mp4.rs（那里用 hrafnspan-audio 真编 3 秒正弦）。
        let dir = temp_dir("opusbox");
        let (raw, index, frames) = record_stream(&dir);
        let packets: Vec<Vec<u8>> = (0..10u32)
            .map(|i| {
                let mut p = vec![0xfc, 0x01, i as u8];
                p.extend_from_slice(&vec![0x5a; 20 + i as usize]);
                p
            })
            .collect();
        let index_data = read_index(&index).unwrap();
        let audio = Mp4Opus::new(&packets, 2);
        let out = dir.join("clip-opus.mp4");
        let summary = export_mp4_with_opus(&raw, &index_data, &audio, &out).unwrap();

        assert_eq!(summary.samples, frames);
        assert_eq!(summary.audio_samples, 10);
        // 10 包 x 20 ms = 200 ms，比视频的 133 ms 长，总时长必须取音频。
        assert_eq!(summary.duration_ms, 200);
        // 视频轨的样本数不能被音频轨顶掉（两条轨各有一个 stsz）。
        assert_eq!(mp4_sample_count(&out).unwrap(), frames);
        assert_eq!(mp4_audio_sample_count(&out).unwrap(), 10);

        let data = std::fs::read(&out).unwrap();
        let text = String::from_utf8_lossy(&data);
        for marker in ["Opus", "dOps", "soun", "SoundHandler"] {
            assert!(text.contains(marker), "MP4 里缺少 {marker}");
        }
        assert!(
            !text.contains("mp4a"),
            "Opus 轨不该混进 AAC 的 sample entry"
        );

        // 轨道表：两条轨，音频轨时间刻度 48000、每样本 960。
        let tracks = mp4_tracks(&out).unwrap();
        assert_eq!(tracks.len(), 2);
        let video = tracks.iter().find(|t| &t.handler == b"vide").unwrap();
        assert_eq!(&video.coding, b"avc1");
        let audio = tracks.iter().find(|t| &t.handler == b"soun").unwrap();
        assert_eq!(&audio.coding, b"Opus");
        assert_eq!(audio.timescale, OPUS_TIMESCALE);
        assert_eq!(audio.sample_count, 10);
        assert_eq!(audio.duration, 10 * OPUS_FRAME_SAMPLES);
        assert_eq!(audio.stts_total, audio.duration);
        assert_eq!(audio.duration_ms(), 200);
        // 音频样本紧跟在视频样本之后：偏移必须等于视频字节数之和。
        assert_eq!(
            audio.first_chunk_offset,
            video.first_chunk_offset + video_stts_bytes(&data)
        );

        // dOps 是**大端**：Version 0、2 声道、pre-skip 312、输入采样率 48000、增益 0、映射族 0。
        let dops = dops_body(&data);
        assert_eq!(dops.len(), 11, "family=0 的 dOps 正好 11 字节");
        assert_eq!(dops[0], 0, "Version 必须是 0");
        assert_eq!(dops[1], 2, "OutputChannelCount");
        assert_eq!(u16::from_be_bytes([dops[2], dops[3]]), 312, "PreSkip");
        assert_eq!(
            u32::from_be_bytes([dops[4], dops[5], dops[6], dops[7]]),
            48_000,
            "InputSampleRate"
        );
        assert_eq!(i16::from_be_bytes([dops[8], dops[9]]), 0, "OutputGain");
        assert_eq!(dops[10], 0, "ChannelMappingFamily");

        // stts 只有一条记录，且计满 10 个样本。
        let stbl = find_track_stbl(&data, b"soun", "音频").unwrap();
        let stts = find_child(stbl, b"stts").unwrap();
        assert_eq!(be_u32(&stts[4..8]), 1, "恒定帧长只该有一段 stts");
        assert_eq!(be_u32(&stts[8..12]), 10);
        assert_eq!(be_u32(&stts[12..16]), OPUS_FRAME_SAMPLES);

        // 最后一个包的字节必须真的写进了文件（不是只写了索引）。
        let probe = &packets[9];
        assert!(
            data.windows(probe.len()).any(|w| w == probe.as_slice()),
            "文件里找不到最后一包 Opus 数据"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 从 Opus sample entry 里取出 dOps 盒体；它嵌在 AudioSampleEntry 的 28 字节固定头之后（外层还有 stsd 的 version/entry_count），不能顺顶层扫。
    fn dops_body(data: &[u8]) -> &[u8] {
        let stbl = find_track_stbl(data, b"soun", "音频").unwrap();
        let stsd = find_child(stbl, b"stsd").unwrap();
        assert_eq!(be_u32(&stsd[4..8]), 1, "stsd 只该有一个 entry");
        assert_eq!(&stsd[12..16], b"Opus");
        let entry_body = 16usize; // version/flags + entry_count + 本 entry 的 size/type
        let dops = entry_body + 28; // AudioSampleEntry 固定头
        let size = be_u32(&stsd[dops..dops + 4]) as usize;
        assert_eq!(&stsd[dops + 4..dops + 8], b"dOps");
        &stsd[dops + 8..dops + size]
    }

    /// 视频样本字节总数（从 stsz 逐项累加），用来核对音频块的起始偏移。
    fn video_stts_bytes(data: &[u8]) -> u32 {
        let stbl = find_track_stbl(data, b"vide", "视频").unwrap();
        let stsz = find_child(stbl, b"stsz").unwrap();
        let count = be_u32(&stsz[8..12]) as usize;
        assert_eq!(be_u32(&stsz[4..8]), 0, "stsz 应逐项给大小");
        (0..count)
            .map(|i| be_u32(&stsz[12 + i * 4..16 + i * 4]))
            .sum()
    }

    #[test]
    fn opus_track_is_rejected_when_invalid() {
        let dir = temp_dir("opusbad");
        let (raw, index, _) = record_stream(&dir);
        let index_data = read_index(&index).unwrap();
        let out = dir.join("bad.mp4");

        // 空包：stsz 会声明一个 0 字节样本，播放器只报「损坏」。
        let with_empty = vec![vec![0u8; 8], Vec::new()];
        let audio = Mp4Opus::new(&with_empty, 2);
        let err = export_mp4_with_opus(&raw, &index_data, &audio, &out).unwrap_err();
        assert!(err.to_string().contains("空"), "错误要指出空包: {err}");

        // 多声道：我们没写 ChannelMappingTable，只能 1/2 声道。
        let packets = vec![vec![0xfc; 8]];
        let audio = Mp4Opus::new(&packets, 6);
        let err = export_mp4_with_opus(&raw, &index_data, &audio, &out).unwrap_err();
        assert!(err.to_string().contains("声道"), "错误要指出声道: {err}");

        // 一包都没有：会出现一条空轨。
        let empty: Vec<Vec<u8>> = Vec::new();
        let audio = Mp4Opus::new(&empty, 2);
        let err = export_mp4_with_opus(&raw, &index_data, &audio, &out).unwrap_err();
        assert!(
            err.to_string().contains("没有任何包"),
            "错误要说清是空轨: {err}"
        );
        assert!(!out.exists(), "校验失败时不该留下半成品文件");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn audio_sample_count_is_zero_without_an_audio_track() {
        let dir = temp_dir("noaudio");
        let (raw, index, frames) = record_stream(&dir);
        let out = dir.join("clip.mp4");
        export_mp4(&raw, &index, &out).unwrap();
        assert_eq!(mp4_sample_count(&out).unwrap(), frames);
        assert!(mp4_audio_sample_count(&out).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 按 header 里声明的长度列出同层盒子。
    fn declared_sizes(buf: &[u8]) -> Vec<([u8; 4], usize)> {
        let mut out = Vec::new();
        let mut offset = 0usize;
        while offset + 8 <= buf.len() {
            let size = u32::from_be_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]) as usize;
            if size < 8 || offset + size > buf.len() {
                break;
            }
            let mut kind = [0u8; 4];
            kind.copy_from_slice(&buf[offset + 4..offset + 8]);
            out.push((kind, size));
            offset += size;
        }
        out
    }

    #[test]
    fn mvhd_and_tkhd_have_the_standard_sizes() {
        // 回归测试：这两个盒子的大小是死的（mvhd 108、tkhd 92）；单位矩阵写成 10 个整数或漏掉 mvhd 的
        // pre_defined 就会变 88/96——结构上能遍历，但系统解复用器直接拒绝整个文件（0xC00D36C4）。
        let dir = temp_dir("boxsizes");
        let (raw, index, _) = record_stream(&dir);
        let audio_frames: Vec<Vec<u8>> = (0..3).map(|_| vec![0xff, 0xf1, 0x00]).collect();
        let index_data = read_index(&index).unwrap();
        let audio = Mp4Audio {
            frames: &audio_frames,
            asc: [0x11, 0x90],
            sample_rate: 48_000,
            channels: 2,
            samples_per_frame: 1024,
        };
        let out = dir.join("clip.mp4");
        export_mp4_with_audio(&raw, &index_data, &audio, &out).unwrap();

        let data = std::fs::read(&out).unwrap();
        let moov = find_child(&data, b"moov").unwrap();
        let top = declared_sizes(moov);
        let mvhd = top.iter().find(|(k, _)| k == b"mvhd").unwrap();
        assert_eq!(mvhd.1, 108, "mvhd 必须是 108 字节");
        // 逐条轨核对 tkhd：两条轨都应该正好 92 字节。
        let mut offset = 0usize;
        let mut tkhds = Vec::new();
        while offset + 8 <= moov.len() {
            let size = u32::from_be_bytes([
                moov[offset],
                moov[offset + 1],
                moov[offset + 2],
                moov[offset + 3],
            ]) as usize;
            if size < 8 || offset + size > moov.len() {
                break;
            }
            if &moov[offset + 4..offset + 8] == b"trak" {
                let trak = &moov[offset + 8..offset + size];
                let (_, tkhd_size) = declared_sizes(trak)
                    .into_iter()
                    .find(|(k, _)| k == b"tkhd")
                    .unwrap();
                tkhds.push(tkhd_size);
            }
            offset += size;
        }
        assert_eq!(tkhds, vec![92usize, 92], "两条轨的 tkhd 都必须是 92 字节");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn sample_count_parser_rejects_a_file_without_moov() {
        let dir = temp_dir("nomoov");
        let out = dir.join("broken.mp4");
        std::fs::write(&out, b"not an mp4 at all").unwrap();
        assert!(mp4_sample_count(&out).is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
