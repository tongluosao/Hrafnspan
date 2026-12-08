//! 把封装好的 MP4 读回来：让回放直接吃"用户手里那个 mp4"（成品是可移植的 MP4，不能只靠自家索引播放）。
//!
//! 用系统自带的 Media Foundation 源读取器：
//! * 视频要**压缩样本**（输出类型设成 H.264），拿到的就是码流，交给现有解码器解，着色/光标合成/IPC 发布全部复用；
//! * MP4 里存的是 AVCC（4 字节长度前缀）而解码器吃 Annex-B，故逐 NAL 转换，关键帧前补 avcC 里的 SPS/PPS；
//! * 音频交给源读取器解成 PCM（它会自动插入 AAC 解码器），再按 20 ms 切块，与实时采集的 PCM 块同样处理。

#![cfg(windows)]

use std::path::Path;

use windows::core::PCWSTR;
use windows::Win32::Media::MediaFoundation::{
    IMFMediaType, IMFSample, MFAudioFormat_PCM, MFCreateMediaType, MFCreateSourceReaderFromURL,
    MFMediaType_Audio, MFMediaType_Video, MFSampleExtension_CleanPoint, MFShutdown, MFStartup,
    MFVideoFormat_H264, MFSTARTUP_NOSOCKET, MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS,
    MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_SUBTYPE, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ALL_STREAMS, MF_VERSION,
};

use crate::{FrameEntry, RecordError, RecordIndex, Recording};

/// 回放音频块的时长（毫秒）：与实时采集的 20 ms 一块保持一致。
pub const MOVIE_AUDIO_CHUNK_MS: u64 = 20;

/// MP4 里的一帧视频（已转成 Annex-B，可直接喂解码器）。
#[derive(Clone, Debug)]
pub struct MovieFrame {
    /// 媒体时间轴上的时间戳（微秒）。
    pub ts_us: u64,
    pub key: bool,
    /// Annex-B 码流；关键帧前面已经补上 SPS/PPS。
    pub data: Vec<u8>,
}

/// MP4 的音轨：已解成 PCM，按 20 ms 切块。
#[derive(Clone, Debug)]
pub struct MovieAudio {
    pub sample_rate: u32,
    pub channels: u8,
    /// (时间戳微秒, 交错 16 位采样)
    pub chunks: Vec<(u64, Vec<i16>)>,
}

impl MovieAudio {
    pub fn samples(&self) -> u64 {
        self.chunks.iter().map(|(_, s)| s.len() as u64).sum()
    }
    pub fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 || self.channels == 0 {
            return 0;
        }
        let frames = self.samples() / u64::from(self.channels);
        frames.saturating_mul(1000) / u64::from(self.sample_rate)
    }
}

/// 解出来的整份影片。
#[derive(Clone, Debug)]
pub struct Mp4Movie {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<MovieFrame>,
    pub audio: Option<MovieAudio>,
}

/// 打开 MP4 并解出视频码流与音频 PCM。
pub fn open_mp4(path: &Path) -> Result<Mp4Movie, RecordError> {
    // 源读取器只认 URL：裸路径里的 "D:" 会被当成协议名（0xC00D36C4）。
    let url = format!("file:///{}", path.display()).replace('\\', "/");
    let wide: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: MFStartup/MFShutdown 成对；url 在调用期间有效。
    unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET)
            .map_err(|e| RecordError::InvalidIndex(format!("MFStartup 失败: {e}")))?;
        let result = open_inner(PCWSTR(wide.as_ptr()));
        let _ = MFShutdown();
        result
    }
}

/// 打开 MP4 并包成与"旁路索引录像"同一种结构，回放主循环无需分叉。
pub fn open_mp4_recording(path: &Path) -> Result<(Recording, Option<MovieAudio>), RecordError> {
    let movie = open_mp4(path)?;
    let mut data: Vec<u8> = Vec::new();
    let mut segments = Vec::with_capacity(movie.frames.len());
    for (i, f) in movie.frames.iter().enumerate() {
        let offset = data.len() as u64;
        data.extend_from_slice(&f.data);
        segments.push(FrameEntry {
            id: i as u32,
            offset,
            len: f.data.len() as u32,
            ts_us: f.ts_us,
            key: f.key,
        });
    }
    let first = segments.first().map(|f| f.ts_us).unwrap_or(0);
    let last = segments.last().map(|f| f.ts_us).unwrap_or(0);
    let index = RecordIndex {
        version: 1,
        codec: "h264".to_string(),
        width: movie.width,
        height: movie.height,
        frames: segments.len() as u64,
        bytes: data.len() as u64,
        duration_ms: last.saturating_sub(first) / 1000,
        // 从 MP4 倒推索引时没有任何「起录点」信息：这条轨已经封装过了，
        // 再谈空档只会把已经对齐好的音画再裁一次。
        pre_roll_ms: 0,
        segments,
    };
    let rec = Recording {
        stream_path: path.to_path_buf(),
        index,
        data,
    };
    Ok((rec, movie.audio))
}

/// 找第一条视频/音频轨（流号 + 原生类型）。
fn find_stream(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
    want: &windows::core::GUID,
) -> Option<(u32, IMFMediaType)> {
    for stream in 0..16u32 {
        // SAFETY: 只读原生类型。
        let Ok(kind) = (unsafe { reader.GetNativeMediaType(stream, 0) }) else {
            continue;
        };
        // SAFETY: 只读属性。
        let Ok(major) = (unsafe { kind.GetGUID(&MF_MT_MAJOR_TYPE) }) else {
            continue;
        };
        if major == *want {
            return Some((stream, kind));
        }
    }
    None
}

fn open_inner(url: PCWSTR) -> Result<Mp4Movie, RecordError> {
    // SAFETY: 源读取器/媒体类型的常规调用；失败一律转成可读错误。
    unsafe {
        // 视频与音频各用一个读器：同一个读器读完一条轨就到 EOS，之后切换流选择再去读另一条，
        // 第一次 ReadSample 就会带着 MF_SOURCE_READERF_ENDOFSTREAM 返回（flags=2），整条音轨被误判成空。
        // 开两个读器代价很小（都是本地文件），逻辑也没有状态藕合。
        let vreader = MFCreateSourceReaderFromURL(url, None).map_err(|e| {
            RecordError::InvalidIndex(format!("系统打不开这个 MP4（可能没封装好）: {e}"))
        })?;
        let (vstream, _vnative) = find_stream(&vreader, &MFMediaType_Video)
            .ok_or_else(|| RecordError::InvalidIndex("MP4 里没有视频轨".into()))?;

        // 视频：要求源读取器输出压缩的 H.264 样本（不解码，解交给我们的解码器）。
        let out = MFCreateMediaType()
            .map_err(|e| RecordError::InvalidIndex(format!("创建媒体类型失败: {e}")))?;
        set_guid(&out, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        set_guid(&out, &MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
        let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
        vreader
            .SetStreamSelection(all, false)
            .map_err(|e| RecordError::InvalidIndex(format!("选择视频轨失败: {e}")))?;
        vreader
            .SetStreamSelection(vstream, true)
            .map_err(|e| RecordError::InvalidIndex(format!("选择视频轨失败: {e}")))?;
        vreader
            .SetCurrentMediaType(vstream, None, &out)
            .map_err(|e| {
                RecordError::InvalidIndex(format!("MP4 视频轨不能以 H.264 直通方式读取: {e}"))
            })?;

        let mut width = 0u32;
        let mut height = 0u32;
        // 尺寸优先看输出类型：读器会从 avcC 补出 frame size；拿不到再从 SPS 里解。
        if let Ok(mt) = vreader.GetCurrentMediaType(vstream) {
            if let Ok(size) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                width = (size >> 32) as u32;
                height = (size & 0xffff_ffff) as u32;
            }
        }
        let seq = read_sequence_header(&vreader, vstream);
        if width == 0 || height == 0 {
            if let Some((w, h)) = seq.as_deref().and_then(sps_dimensions) {
                width = w;
                height = h;
            }
        }
        if width == 0 || height == 0 {
            return Err(RecordError::InvalidIndex("MP4 视频轨没有尺寸信息".into()));
        }

        let mut frames: Vec<MovieFrame> = Vec::new();
        loop {
            let mut flags: u32 = 0;
            let mut ts: i64 = 0;
            let mut sample: Option<IMFSample> = None;
            vreader
                .ReadSample(
                    vstream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| RecordError::InvalidIndex(format!("读视频样本失败: {e}")))?;
            if let Some(sample) = sample.as_ref() {
                let raw = sample_bytes(sample)?;
                let key = sample
                    .GetUINT32(&MFSampleExtension_CleanPoint)
                    .map(|v| v != 0)
                    .unwrap_or(false)
                    || has_idr(&raw);
                let data = avcc_to_annexb(&raw, seq.as_deref().unwrap_or(&[]), key);
                if !data.is_empty() {
                    frames.push(MovieFrame {
                        ts_us: (ts.max(0) as u64) / 10,
                        key: key || frames.is_empty(),
                        data,
                    });
                }
            }
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                break;
            }
            if sample.is_none() && flags == 0 {
                // 视频轨是直通读，不会出现"等解码器"的空转；这里只防死循环。
                break;
            }
        }
        if frames.is_empty() {
            return Err(RecordError::InvalidIndex("MP4 里读不到视频帧".into()));
        }

        // 音频（可选）：换一个读器，让源读取器把 AAC 解成 48 kHz / 16 bit PCM。
        let audio = match MFCreateSourceReaderFromURL(url, None) {
            Ok(areader) => match read_audio(&areader) {
                Ok(a) if a.as_ref().is_some_and(|t| !t.chunks.is_empty()) => a,
                Ok(_) => {
                    tracing::info!("MP4 音轨为空，回放只有画面");
                    None
                }
                Err(err) => {
                    tracing::warn!(error = %err, "MP4 音轨解不出来，回放只有画面");
                    None
                }
            },
            Err(err) => {
                tracing::warn!(error = %err, "打不开音频读器，回放只有画面");
                None
            }
        };

        tracing::info!(
            frames = frames.len(),
            width,
            height,
            audio = audio.as_ref().map(|a| a.chunks.len()).unwrap_or(0),
            "MP4 解复用完成"
        );
        Ok(Mp4Movie {
            width,
            height,
            frames,
            audio,
        })
    }
}

/// 读音轨并解成 PCM 块；没有音频轨返回 Ok(None)。
fn read_audio(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
) -> Result<Option<MovieAudio>, RecordError> {
    let Some((stream, native)) = find_stream(reader, &MFMediaType_Audio) else {
        return Ok(None);
    };
    // SAFETY: 只读原生类型的属性。
    let (native_rate, native_ch) = unsafe {
        (
            native
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(48000)
                .max(8000),
            native
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .unwrap_or(2)
                .max(1),
        )
    };

    // SAFETY: 新建媒体类型并逐项设属性，均为常规调用。
    let out = unsafe {
        let out = MFCreateMediaType()
            .map_err(|e| RecordError::InvalidIndex(format!("创建媒体类型失败: {e}")))?;
        set_guid(&out, &MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        set_guid(&out, &MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
        out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, native_rate)
            .map_err(|e| RecordError::InvalidIndex(format!("设置采样率失败: {e}")))?;
        out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, native_ch)
            .map_err(|e| RecordError::InvalidIndex(format!("设置声道数失败: {e}")))?;
        out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
            .map_err(|e| RecordError::InvalidIndex(format!("设置位深失败: {e}")))?;
        out.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, native_ch * 2)
            .map_err(|e| RecordError::InvalidIndex(format!("设置块对齐失败: {e}")))?;
        out.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            native_rate * native_ch * 2,
        )
        .map_err(|e| RecordError::InvalidIndex(format!("设置平均码率失败: {e}")))?;
        out
    };
    let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
    // SAFETY: 只切流选择与输出类型。
    unsafe {
        reader
            .SetStreamSelection(all, false)
            .map_err(|e| RecordError::InvalidIndex(format!("选择音频轨失败: {e}")))?;
        reader
            .SetStreamSelection(stream, true)
            .map_err(|e| RecordError::InvalidIndex(format!("选择音频轨失败: {e}")))?;
        reader
            .SetCurrentMediaType(stream, None, &out)
            .map_err(|e| RecordError::InvalidIndex(format!("音频轨不能解成 PCM: {e}")))?;
    }

    let channels = native_ch as u8;
    let frames_per_chunk = (native_rate / (1000 / MOVIE_AUDIO_CHUNK_MS as u32)).max(1) as usize;
    let mut pending: Vec<i16> = Vec::new();
    let mut chunks: Vec<(u64, Vec<i16>)> = Vec::new();
    let mut base_ts_us: Option<u64> = None;
    // 解 AAC 需要"喂入—取出"两段：头几次 ReadSample 可能既没样本也没流标记（解码器还在等输入），
    // 这时不能直接跳出，否则整条音轨会被判成空。
    let mut empty_reads = 0u32;
    loop {
        let mut flags: u32 = 0;
        let mut ts: i64 = 0;
        let mut sample: Option<IMFSample> = None;
        // SAFETY: 常规 ReadSample 调用。
        unsafe {
            reader
                .ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .map_err(|e| RecordError::InvalidIndex(format!("读音频样本失败: {e}")))?;
        }
        if let Some(sample) = sample.as_ref() {
            let raw = sample_bytes(sample)?;
            let base = *base_ts_us.get_or_insert((ts.max(0) as u64) / 10);
            for chunk in raw.as_chunks::<2>().0 {
                pending.push(i16::from_le_bytes([chunk[0], chunk[1]]));
            }
            // 切块：每块 20 ms，时间戳按块序号推进（AAC 解码后时间戳可能不均匀，
            // 但声音是连续的，用块序号算不会把一小段静音累积成漂移）。
            while pending.len() >= frames_per_chunk * channels as usize {
                let take = frames_per_chunk * channels as usize;
                let samples: Vec<i16> = pending.drain(..take).collect();
                let idx = chunks.len() as u64;
                chunks.push((base + idx * MOVIE_AUDIO_CHUNK_MS * 1000, samples));
            }
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            break;
        }
        if sample.is_none() && flags == 0 {
            empty_reads += 1;
            if empty_reads > 256 {
                break;
            }
            continue;
        }
        empty_reads = 0;
    }
    if !pending.is_empty() {
        let idx = chunks.len() as u64;
        let base = base_ts_us.unwrap_or(0);
        chunks.push((base + idx * MOVIE_AUDIO_CHUNK_MS * 1000, pending));
    }
    Ok(Some(MovieAudio {
        sample_rate: native_rate,
        channels,
        chunks,
    }))
}

fn set_guid(
    mt: &IMFMediaType,
    key: &windows::core::GUID,
    value: &windows::core::GUID,
) -> Result<(), RecordError> {
    // SAFETY: mt 是有效媒体类型，key/value 是静态 GUID。
    unsafe { mt.SetGUID(key, value) }
        .map_err(|e| RecordError::InvalidIndex(format!("设置媒体类型属性失败: {e}")))
}

/// 从当前/原生类型上读 SPS/PPS（统一成 Annex-B）。
fn read_sequence_header(
    reader: &windows::Win32::Media::MediaFoundation::IMFSourceReader,
    stream: u32,
) -> Option<Vec<u8>> {
    let mut types: Vec<IMFMediaType> = Vec::new();
    // SAFETY: 只读属性。
    unsafe {
        if let Ok(mt) = reader.GetCurrentMediaType(stream) {
            types.push(mt);
        }
        if let Ok(mt) = reader.GetNativeMediaType(stream, 0) {
            types.push(mt);
        }
    }
    for mt in types {
        // SAFETY: 只读 blob，长度上限设防。
        let size = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.unwrap_or(0);
        if size == 0 || size > 64 * 1024 {
            continue;
        }
        let mut blob = vec![0u8; size as usize];
        let mut written = 0u32;
        // SAFETY: blob 容量为 size。
        if unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, Some(&mut written)) }
            .is_err()
        {
            continue;
        }
        blob.truncate(written.min(size) as usize);
        if blob.is_empty() {
            continue;
        }
        return Some(normalize_annexb(&blob));
    }
    None
}

/// 把 SPS/PPS 归一化成 Annex-B：可能是 Annex-B，也可能是 avcC 里的长度前缀格式。
pub fn normalize_annexb(blob: &[u8]) -> Vec<u8> {
    if blob.windows(3).any(|w| w == [0, 0, 1]) {
        // 已经是 Annex-B：只补足 4 字节起始码。
        let mut out = Vec::with_capacity(blob.len() + 8);
        let mut i = 0;
        while i < blob.len() {
            if i + 3 < blob.len() && blob[i] == 0 && blob[i + 1] == 0 && blob[i + 2] == 1 {
                out.extend_from_slice(&[0, 0, 0, 1]);
                i += 3;
            } else if i + 4 <= blob.len()
                && blob[i] == 0
                && blob[i + 1] == 0
                && blob[i + 2] == 0
                && blob[i + 3] == 1
            {
                out.extend_from_slice(&[0, 0, 0, 1]);
                i += 4;
            } else {
                out.push(blob[i]);
                i += 1;
            }
        }
        return out;
    }
    // avcC: version(1) profile(1) compat(1) level(1) 0xFF lenSize-1 numSps ...
    if blob.len() < 7 || blob[0] != 1 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut i = 5usize;
    let num_sps = (blob[i] & 0x1f) as usize;
    i += 1;
    for _ in 0..num_sps {
        if i + 2 > blob.len() {
            return out;
        }
        let n = u16::from_be_bytes([blob[i], blob[i + 1]]) as usize;
        i += 2;
        if n == 0 || i + n > blob.len() {
            return out;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&blob[i..i + n]);
        i += n;
    }
    if i < blob.len() {
        let num_pps = blob[i] as usize;
        i += 1;
        for _ in 0..num_pps {
            if i + 2 > blob.len() {
                return out;
            }
            let n = u16::from_be_bytes([blob[i], blob[i + 1]]) as usize;
            i += 2;
            if n == 0 || i + n > blob.len() {
                return out;
            }
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&blob[i..i + n]);
            i += n;
        }
    }
    out
}

/// AVCC（4 字节长度前缀）转 Annex-B；关键帧前面补参数集。
/// 判定顺序很重要：先按 AVCC 结构严格解析（每段长度落在缓冲区内且正好走到末尾），解析得通就是长度前缀格式；
/// 不能反过来"看到 00 00 01 就当 Annex-B"——长度前缀 `0x00000100` 的前三字节正好是 00 00 01，会把整帧切成垃圾。
pub fn avcc_to_annexb(sample: &[u8], seq: &[u8], key: bool) -> Vec<u8> {
    if let Some(ranges) = parse_avcc(sample) {
        let mut out = Vec::with_capacity(sample.len() + seq.len() + 16);
        if key && !seq.is_empty() {
            out.extend_from_slice(seq);
        }
        for (start, len) in ranges {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&sample[start..start + len]);
        }
        return out;
    }
    // 已经是 Annex-B（有些解复用器直接给这种），补参数集后原样返回。
    let mut out = Vec::with_capacity(sample.len() + seq.len());
    if key && !seq.is_empty() {
        out.extend_from_slice(seq);
    }
    out.extend_from_slice(sample);
    out
}

/// 严格解析 4 字节长度前缀：返回每段 (起始偏移, 长度)。不合法就返回 None。
fn parse_avcc(sample: &[u8]) -> Option<Vec<(usize, usize)>> {
    let mut ranges = Vec::new();
    let mut i = 0usize;
    while i + 4 <= sample.len() {
        let n =
            u32::from_be_bytes([sample[i], sample[i + 1], sample[i + 2], sample[i + 3]]) as usize;
        i += 4;
        if n == 0 || i + n > sample.len() {
            return None;
        }
        // NAL 头：forbidden_zero_bit 必须为 0，类型 1..=12（H.264 里真正出现在样本中的类型）。
        let header = sample[i];
        let nal_type = header & 0x1f;
        if header & 0x80 != 0 || !(1..=12).contains(&nal_type) {
            return None;
        }
        ranges.push((i, n));
        i += n;
    }
    if i != sample.len() || ranges.is_empty() {
        return None;
    }
    Some(ranges)
}

/// 样本里有没有 IDR（type 5）：关键帧的兜底判断。
fn has_idr(sample: &[u8]) -> bool {
    match sample.first() {
        Some(_) => {
            sample
                .windows(5)
                .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 0 && w[3] == 1 && (w[4] & 0x1f) == 5)
                || sample
                    .windows(4)
                    .any(|w| w[0] == 0 && w[1] == 0 && w[2] == 1 && (w[3] & 0x1f) == 5)
        }
        None => false,
    }
}

/// 从 SPS 里读宽高（不用解复用器给的尺寸也能起播）。
fn sps_dimensions(blob: &[u8]) -> Option<(u32, u32)> {
    let start = blob.windows(3).position(|w| w == [0, 0, 1])?;
    let nal = &blob[start + 3..];
    if nal.len() < 4 || (nal[0] & 0x1f) != 7 {
        return None;
    }
    let mut r = BitReader::new(&nal[1..]);
    let profile = r.bits(8)?;
    r.bits(8)?;
    r.bits(8)?;
    r.ue()?;
    let mut chroma_format_idc = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.ue()? as u32;
        if chroma_format_idc == 3 {
            r.bits(1)?;
        }
        r.ue()?;
        r.ue()?;
        r.bits(1)?;
        if r.bits(1)? == 1 {
            let n = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..n {
                if r.bits(1)? == 1 {
                    let mut last = 8i32;
                    let mut next = 8i32;
                    let size = if i < 6 { 16 } else { 64 };
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? as i32 + 256) % 256;
                        }
                        last = if next == 0 { last } else { next };
                    }
                }
            }
        }
    }
    r.ue()?;
    let poc_type = r.ue()?;
    if poc_type == 0 {
        r.ue()?;
    } else if poc_type == 1 {
        r.bits(1)?;
        r.se()?;
        r.se()?;
        let n = r.ue()?;
        for _ in 0..n {
            r.se()?;
        }
    }
    r.ue()?;
    r.bits(1)?;
    let w_mbs = r.ue()? + 1;
    let h_map = r.ue()? + 1;
    let frame_mbs_only = r.bits(1)?;
    if frame_mbs_only == 0 {
        r.bits(1)?;
    }
    r.bits(1)?;
    let crop = r.bits(1)?;
    let (mut cl, mut cr, mut ct, mut cb) = (0u64, 0u64, 0u64, 0u64);
    if crop == 1 {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let sub_w = if chroma_format_idc == 3 { 1 } else { 2 };
    let sub_h = if chroma_format_idc == 1 { 2 } else { 1 };
    let crop_x = sub_w;
    let crop_y = sub_h * if frame_mbs_only == 1 { 1 } else { 2 };
    let width = (w_mbs as u32 * 16).checked_sub((cl + cr) as u32 * crop_x as u32)?;
    let height = (h_map as u32 * 16 * (2 - frame_mbs_only as u32))
        .checked_sub((ct + cb) as u32 * crop_y as u32)?;
    Some((width, height))
}

/// 按位读（指数哥伦布码），只够解析 SPS 用。
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn bits(&mut self, n: u32) -> Option<u64> {
        let mut v = 0u64;
        for _ in 0..n {
            let byte = *self.data.get(self.pos / 8)?;
            v = (v << 1) | u64::from((byte >> (7 - (self.pos % 8))) & 1);
            self.pos += 1;
        }
        Some(v)
    }
    fn ue(&mut self) -> Option<u64> {
        let mut zeros = 0u32;
        while self.bits(1)? == 0 {
            zeros += 1;
            if zeros > 32 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.bits(zeros)?;
        Some((1u64 << zeros) - 1 + rest)
    }
    fn se(&mut self) -> Option<i64> {
        let v = self.ue()? as i64;
        Some(if v % 2 == 0 { -(v / 2) } else { (v + 1) / 2 })
    }
}

/// 从样例的连续缓冲区取出全部字节。
fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, RecordError> {
    // SAFETY: 只读取样例持有的缓冲区；Lock/Unlock 成对。
    unsafe {
        let buffer = sample
            .ConvertToContiguousBuffer()
            .map_err(|e| RecordError::InvalidIndex(format!("取样本缓冲区失败: {e}")))?;
        let mut data_ptr: *mut u8 = std::ptr::null_mut();
        let mut max_len: u32 = 0;
        buffer
            .Lock(&mut data_ptr, Some(&mut max_len), None)
            .map_err(|e| RecordError::InvalidIndex(format!("锁定缓冲区失败: {e}")))?;
        if data_ptr.is_null() {
            let _ = buffer.Unlock();
            return Ok(Vec::new());
        }
        let current = buffer.GetCurrentLength().unwrap_or(max_len);
        let len = current.min(max_len) as usize;
        let data = std::slice::from_raw_parts(data_ptr, len).to_vec();
        let _ = buffer.Unlock();
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avcc_conversion_prepends_parameter_sets_on_keyframes() {
        let seq = [0u8, 0, 0, 1, 0x67, 0xaa, 0, 0, 0, 1, 0x68, 0xbb];
        // 一个 3 字节 NAL + 一个 2 字节 NAL
        let mut sample = Vec::new();
        sample.extend_from_slice(&3u32.to_be_bytes());
        sample.extend_from_slice(&[0x65, 1, 2]);
        sample.extend_from_slice(&2u32.to_be_bytes());
        sample.extend_from_slice(&[0x41, 9]);
        let key = avcc_to_annexb(&sample, &seq, true);
        assert!(key.starts_with(&seq));
        assert!(key.windows(5).any(|w| w == [0, 0, 0, 1, 0x65]));
        assert!(key.windows(4).any(|w| w == [0, 0, 0, 1]) && key.ends_with(&[0x41, 9]));
        let p = avcc_to_annexb(&sample, &seq, false);
        assert!(!p.starts_with(&seq), "非关键帧不该重复参数集");
        // 非关键帧只是不补参数集，样本本身的第一个 NAL 仍是 IDR（测试数据如此）。
        assert!(p.starts_with(&[0, 0, 0, 1, 0x65]));
    }

    #[test]
    fn avcc_length_prefix_is_not_mistaken_for_start_code() {
        // 0x00000100 这种长度前缀不该被当成 Annex-B 起始码
        let mut sample = Vec::new();
        sample.extend_from_slice(&0x0000_0100u32.to_be_bytes());
        sample.extend_from_slice(&[0x41; 0x100]);
        let out = avcc_to_annexb(&sample, &[], false);
        assert_eq!(out.len(), 4 + 0x100);
        assert_eq!(&out[..4], &[0, 0, 0, 1]);
    }

    #[test]
    fn avcc_config_is_normalized_to_annexb() {
        let mut avcc = vec![1u8, 0x64, 0x00, 0x1f, 0xff, 0xe1];
        avcc.extend_from_slice(&2u16.to_be_bytes());
        avcc.extend_from_slice(&[0x67, 0x11]);
        avcc.push(1);
        avcc.extend_from_slice(&1u16.to_be_bytes());
        avcc.extend_from_slice(&[0x68]);
        let out = normalize_annexb(&avcc);
        assert_eq!(out, vec![0, 0, 0, 1, 0x67, 0x11, 0, 0, 0, 1, 0x68]);
    }

    #[test]
    fn annexb_input_is_passed_through() {
        let blob = [0u8, 0, 0, 1, 0x67, 0x22, 0, 0, 1, 0x68, 0x33];
        let out = normalize_annexb(&blob);
        assert_eq!(out, vec![0, 0, 0, 1, 0x67, 0x22, 0, 0, 0, 1, 0x68, 0x33]);
    }
}
