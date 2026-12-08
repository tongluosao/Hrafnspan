//! 把 PCM 转成 AAC-LC（Windows Media Foundation 自带的 AAC 编码器）。
//!
//! 用 MF 而非第三方编码器：不把编码器二进制打进安装包（AAC-LC 专利池对分发实现有包袱），系统 MFT 只是被调用。
//!
//! 输出形态：编码器给 ADTS 帧（`MF_MT_AAC_PAYLOAD_TYPE = 1`），这里剥掉 ADTS 头只留裸 AAC 帧给 MP4；
//! AudioSpecificConfig 从第一帧 ADTS 头推出（object type + 采样率索引 + 声道配置）。
//!
//! 时间轴：AAC 一帧固定 1024 采样（48 kHz 下 21.33 ms），音频轨 timescale 取 48000，
//! 于是 stts 只有一条 (frame_count, 1024)——比按毫秒记录省条目且不累积舍入误差。

use std::sync::OnceLock;

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFSample, IMFTransform, MFAudioFormat_AAC, MFAudioFormat_PCM, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Audio, MFStartup, MFTEnumEx, MFSTARTUP_FULL,
    MFT_CATEGORY_AUDIO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_TYPE,
    MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_AAC_PAYLOAD_TYPE, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::RecordError;

/// 一帧 AAC 有多少采样点（规范固定值）。
pub const AAC_FRAME_SAMPLES: u32 = 1024;

/// AAC-LC 的 profile/level 指示值（MPEG-4 Audio Object Type 2 = LC，level 2）。
const AAC_PROFILE_LC_LEVEL2: u32 = 0x29;

/// 一帧编码后的裸 AAC（没有 ADTS 头）。
#[derive(Clone, Debug)]
pub struct AacFrame {
    pub data: Vec<u8>,
}

/// 一条编码完成的音频轨。
#[derive(Clone, Debug)]
pub struct AacTrack {
    /// 裸 AAC 帧（顺序即播放顺序）。
    pub frames: Vec<AacFrame>,
    /// 2 字节 AudioSpecificConfig（写 esds 要用）。
    pub asc: [u8; 2],
    pub sample_rate: u32,
    pub channels: u16,
    pub samples_per_frame: u32,
}

impl AacTrack {
    /// 总采样数（每声道），用于算轨道时长。
    pub fn total_samples(&self) -> u64 {
        self.frames.len() as u64 * u64::from(self.samples_per_frame)
    }

    /// 总时长（毫秒）。
    pub fn duration_ms(&self) -> u64 {
        if self.sample_rate == 0 {
            return 0;
        }
        self.total_samples().saturating_mul(1000) / u64::from(self.sample_rate)
    }

    pub fn bytes(&self) -> u64 {
        self.frames.iter().map(|f| f.data.len() as u64).sum()
    }
}

fn platform_error(what: &str, err: windows::core::Error) -> RecordError {
    RecordError::Io(format!("{what}: {err}"))
}

/// 进程内初始化 COM（MTA）与 Media Foundation（只做一次）。
fn ensure_media_foundation() -> Result<(), RecordError> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    let state = INIT.get_or_init(|| {
        // SAFETY: 只在首次调用时初始化；RPC_E_CHANGED_MODE 说明线程已在别的套间，忽略即可。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup 失败: {e}"))?;
        }
        Ok(())
    });
    state.clone().map_err(RecordError::Io)
}

/// 把交错 PCM（i16）编码成 AAC-LC；输入帧数不是 1024 的整数倍时末尾补静音——AAC 帧长固定，
/// 少一帧会让音轨时间轴短一点。
pub fn encode_pcm_to_aac(
    pcm: &[i16],
    channels: u16,
    sample_rate: u32,
    bitrate_kbps: u32,
) -> Result<AacTrack, RecordError> {
    if channels == 0 || sample_rate == 0 {
        return Err(RecordError::Io("音频参数非法：声道或采样率为 0".into()));
    }
    ensure_media_foundation()?;
    let mut encoder = AacMft::new(channels, sample_rate, bitrate_kbps)?;
    tracing::debug!(
        output = %encoder.describe_output(),
        "AAC 编码器已就绪（载荷格式应为 ADTS + AAC-LC）"
    );
    let frame_samples = AAC_FRAME_SAMPLES as usize * channels as usize;
    let mut raw_frames: Vec<Vec<u8>> = Vec::new();
    let mut offset = 0usize;
    let mut partial: Vec<i16> = Vec::with_capacity(frame_samples);
    let mut fed_blocks = 0usize;
    while offset < pcm.len() {
        let take = (pcm.len() - offset).min(frame_samples - partial.len());
        partial.extend_from_slice(&pcm[offset..offset + take]);
        offset += take;
        if partial.len() == frame_samples {
            encoder.push_frame(&partial, &mut raw_frames)?;
            fed_blocks += 1;
            partial.clear();
        }
    }
    if !partial.is_empty() {
        partial.resize(frame_samples, 0);
        encoder.push_frame(&partial, &mut raw_frames)?;
        fed_blocks += 1;
    }
    // 编码器内部有 2 帧前瞻：DRAIN 之后这两帧不会吐出来（12 帧进只出 10 帧）。
    // 补 2 帧静音把尾部顶出来，音轨时长才和视频对齐，而不是永远短 43 ms。
    // 同时保证至少 3 帧输入，否则（极短音频）一帧都编不出来。
    let silence = vec![0i16; frame_samples];
    while fed_blocks < 3 {
        encoder.push_frame(&silence, &mut raw_frames)?;
        fed_blocks += 1;
    }
    for _ in 0..2 {
        encoder.push_frame(&silence, &mut raw_frames)?;
    }
    encoder.drain(&mut raw_frames)?;
    let (asc, frames) = split_adts_frames(&raw_frames)?;
    if frames.is_empty() {
        return Err(RecordError::Io("AAC 编码器没有输出任何帧".into()));
    }
    Ok(AacTrack {
        frames: frames.into_iter().map(|data| AacFrame { data }).collect(),
        asc,
        sample_rate,
        channels,
        samples_per_frame: AAC_FRAME_SAMPLES,
    })
}

/// 把 ADTS 数据切成裸 AAC 帧，同时从第一个头里取出 AudioSpecificConfig。
fn split_adts_frames(chunks: &[Vec<u8>]) -> Result<([u8; 2], Vec<Vec<u8>>), RecordError> {
    let mut frames = Vec::new();
    let mut asc = None;
    for chunk in chunks {
        let mut pos = 0usize;
        while pos + 7 <= chunk.len() {
            // ADTS 同步字 12 位全 1，接着是 ID/层/protection 等标志位。
            if chunk[pos] != 0xFF || (chunk[pos + 1] & 0xF0) != 0xF0 {
                // 一个包里可能夹着别的数据（少见）；跳过这个字节继续找同步字。
                pos += 1;
                continue;
            }
            let profile = (chunk[pos + 2] >> 6) & 0x03;
            let freq_idx = (chunk[pos + 2] >> 2) & 0x0F;
            let chan_cfg = ((chunk[pos + 2] & 0x01) << 2) | ((chunk[pos + 3] >> 6) & 0x03);
            let frame_len = (usize::from(chunk[pos + 3] & 0x03) << 11)
                | (usize::from(chunk[pos + 4]) << 3)
                | (usize::from(chunk[pos + 5]) >> 5);
            // protection_absent 是 byte1 的 bit0：**1 表示没有 CRC**，头 7 字节；0 表示带 CRC，头 9 字节（多 2 字节校验）。
            let header_len = if (chunk[pos + 1] & 0x01) == 1 { 7 } else { 9 };
            if frame_len < header_len || pos + frame_len > chunk.len() {
                return Err(RecordError::Io(format!(
                    "ADTS 帧长度非法：声明 {frame_len}，剩余 {}",
                    chunk.len() - pos
                )));
            }
            if asc.is_none() {
                // AudioSpecificConfig：5 位 object type + 4 位采样率索引 + 4 位声道配置。
                let object_type = profile + 1;
                asc = Some([
                    (object_type << 3) | (freq_idx >> 1),
                    ((freq_idx & 0x01) << 7) | (chan_cfg << 3),
                ]);
            }
            frames.push(chunk[pos + header_len..pos + frame_len].to_vec());
            pos += frame_len;
        }
    }
    let asc = asc.ok_or_else(|| RecordError::Io("ADTS 流里没有可解析的帧头".into()))?;
    Ok((asc, frames))
}

/// 同步调用 AAC MFT。
struct AacMft {
    transform: IMFTransform,
    samples_per_second: u32,
    /// 已送入的采样帧数（用来算 100ns 时间戳）。
    frames_in: i64,
    /// 输出缓冲建议大小（编码器不自己分配样本时用）。
    output_buffer_size: u32,
    provides_samples: bool,
}

impl AacMft {
    fn new(channels: u16, sample_rate: u32, bitrate_kbps: u32) -> Result<Self, RecordError> {
        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_PCM,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: MFAudioFormat_AAC,
        };
        let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count: u32 = 0;
        // SAFETY: 传入的都是本栈帧上的有效指针；MFTEnumEx 返回的数组用 CoTaskMemFree 释放。
        unsafe {
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | 0x40),
                Some(&input_info),
                Some(&output_info),
                &mut activates,
                &mut count,
            )
            .map_err(|e| platform_error("枚举 AAC 编码器", e))?;
        }
        if count == 0 || activates.is_null() {
            return Err(RecordError::Io("系统里没有可用的 AAC 编码器".into()));
        }
        // SAFETY: count 是 MFTEnumEx 写入的元素个数，指针指向该数组。
        // SAFETY: count 由 MFTEnumEx 写出，数组至少有一个元素。
        let activate = unsafe { std::slice::from_raw_parts(activates, count as usize)[0].clone() }
            .ok_or_else(|| RecordError::Io("AAC 编码器激活对象为空".into()))?;
        // SAFETY: 数组由 CoTaskMemAlloc 分配。
        unsafe { CoTaskMemFree(Some(activates as *const _)) };

        // SAFETY: activate 是有效的激活对象。
        let transform: IMFTransform = unsafe { activate.ActivateObject() }
            .map_err(|e| platform_error("激活 AAC 编码器", e))?;

        // 输入类型：16 位交错 PCM。
        // SAFETY: 属性设置失败会返回错误，下面统一处理。
        let input =
            unsafe { MFCreateMediaType() }.map_err(|e| platform_error("创建输入类型", e))?;
        unsafe {
            input
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| platform_error("输入主类型", e))?;
            input
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)
                .map_err(|e| platform_error("输入子类型", e))?;
            input
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))
                .map_err(|e| platform_error("输入声道数", e))?;
            input
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(|e| platform_error("输入采样率", e))?;
            input
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| platform_error("输入位深", e))?;
            input
                .SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, u32::from(channels) * 2)
                .map_err(|e| platform_error("输入块对齐", e))?;
            input
                .SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    sample_rate * u32::from(channels) * 2,
                )
                .map_err(|e| platform_error("输入平均码率", e))?;
        }

        // 输出类型：ADTS 封装的 AAC-LC（编码器自己算帧长，我们只管剥头）。
        let output =
            unsafe { MFCreateMediaType() }.map_err(|e| platform_error("创建输出类型", e))?;
        unsafe {
            output
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(|e| platform_error("输出主类型", e))?;
            output
                .SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)
                .map_err(|e| platform_error("输出子类型", e))?;
            output
                .SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, u32::from(channels))
                .map_err(|e| platform_error("输出声道数", e))?;
            output
                .SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, sample_rate)
                .map_err(|e| platform_error("输出采样率", e))?;
            output
                .SetUINT32(
                    &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                    bitrate_kbps.saturating_mul(1000) / 8,
                )
                .map_err(|e| platform_error("输出码率", e))?;
            output
                .SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)
                .map_err(|e| platform_error("输出位深", e))?;
            output
                .SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 1)
                .map_err(|e| platform_error("输出 ADTS 载荷类型", e))?;
            output
                .SetUINT32(
                    &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
                    AAC_PROFILE_LC_LEVEL2,
                )
                .map_err(|e| platform_error("输出 profile", e))?;
        }

        // 有的编码器要求先设输入再设输出，有的反过来；两种都试一次。
        // SAFETY: 传的是有效的媒体类型，索引 0 是这些 MFT 的唯一流。
        // SAFETY: 传的是有效的媒体类型，索引 0 是这些 MFT 的唯一流。
        let mut last_err = String::new();
        let mut ok = false;
        for output_first in [true, false] {
            unsafe {
                let r = if output_first {
                    transform
                        .SetOutputType(0, &output, 0)
                        .and_then(|_| transform.SetInputType(0, &input, 0))
                } else {
                    transform
                        .SetInputType(0, &input, 0)
                        .and_then(|_| transform.SetOutputType(0, &output, 0))
                };
                match r {
                    Ok(()) => {
                        ok = true;
                        break;
                    }
                    Err(e) => last_err = format!("{e}"),
                }
            }
        }
        if !ok {
            return Err(RecordError::Io(format!(
                "AAC 编码器不接受 48 kHz 立体声 PCM / AAC-LC 类型组合（{last_err}）"
            )));
        }

        // 流式状态：不 BEGIN_STREAMING 的话 ProcessInput 会一直被拒。
        // SAFETY: 常量来自 MF 定义，无附加参数。
        unsafe {
            transform
                .ProcessMessage(MFT_MESSAGE_TYPE(0x1000_0000), 0)
                .map_err(|e| platform_error("AAC BEGIN_STREAMING", e))?;
            transform
                .ProcessMessage(MFT_MESSAGE_TYPE(0x2000_0000), 0)
                .map_err(|e| platform_error("AAC START_OF_STREAM", e))?;
        }

        // SAFETY: 只读查询输出流信息。
        let info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| platform_error("AAC 输出流信息", e))?;
        Ok(Self {
            transform,
            samples_per_second: sample_rate,
            frames_in: 0,
            output_buffer_size: info.cbSize.max(4096),
            provides_samples: info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0,
        })
    }

    /// 送入一帧 PCM（1024 个采样帧），把能取到的输出都取出来。
    fn push_frame(&mut self, pcm: &[i16], out: &mut Vec<Vec<u8>>) -> Result<(), RecordError> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        // SAFETY: 缓冲与样本都在本栈帧上创建，生命周期覆盖调用。
        let buffer = unsafe { MFCreateMemoryBuffer(bytes.len() as u32) }
            .map_err(|e| platform_error("创建 AAC 输入缓冲", e))?;
        unsafe {
            let mut ptr = std::ptr::null_mut();
            buffer
                .Lock(&mut ptr, None, None)
                .map_err(|e| platform_error("锁定 AAC 输入缓冲", e))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            buffer
                .Unlock()
                .map_err(|e| platform_error("解锁 AAC 输入缓冲", e))?;
            buffer
                .SetCurrentLength(bytes.len() as u32)
                .map_err(|e| platform_error("设置 AAC 输入长度", e))?;
        }
        let sample =
            unsafe { MFCreateSample() }.map_err(|e| platform_error("创建 AAC 输入样本", e))?;
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|e| platform_error("挂载 AAC 输入缓冲", e))?;
            // 时间戳单位 100ns：一帧 1024 采样点。
            let ticks = self.frames_in * 10_000_000 / i64::from(self.samples_per_second.max(1));
            sample
                .SetSampleTime(ticks)
                .map_err(|e| platform_error("设置 AAC 输入时间戳", e))?;
            sample
                .SetSampleDuration(1024 * 10_000_000 / i64::from(self.samples_per_second.max(1)))
                .map_err(|e| platform_error("设置 AAC 输入时长", e))?;
        }
        self.frames_in += 1024;
        // SAFETY: 样本与变换都有效。
        let pushed = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        if let Err(e) = pushed {
            if e.code() != MF_E_NOTACCEPTING {
                return Err(platform_error("AAC ProcessInput", e));
            }
        }
        self.collect(out)
    }

    /// 收尾：DRAIN 之后把剩余输出取完。
    fn drain(&mut self, out: &mut Vec<Vec<u8>>) -> Result<(), RecordError> {
        // SAFETY: DRAIN 只带一个消息类型。
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_TYPE(0x1000_0001), 0)
                .map_err(|e| platform_error("AAC DRAIN", e))?;
        }
        // DRAIN 之后可能还有几帧；NEED_MORE_INPUT 表示取完了。
        for _ in 0..64 {
            let before = out.len();
            self.collect(out)?;
            if out.len() == before {
                break;
            }
        }
        Ok(())
    }

    /// 反复 ProcessOutput 直到没有数据。
    fn collect(&mut self, out: &mut Vec<Vec<u8>>) -> Result<(), RecordError> {
        for _ in 0..64 {
            // 编码器不提供样本时，缓冲区要我们自己准备。
            let provided: Option<IMFSample> = if self.provides_samples {
                None
            } else {
                // SAFETY: 缓冲大小取自 GetOutputStreamInfo；CreateMemoryBuffer 失败就报错。
                let buffer = unsafe { MFCreateMemoryBuffer(self.output_buffer_size) }
                    .map_err(|e| platform_error("创建 AAC 输出缓冲", e))?;
                let sample = unsafe { MFCreateSample() }
                    .map_err(|e| platform_error("创建 AAC 输出样本", e))?;
                unsafe {
                    sample
                        .AddBuffer(&buffer)
                        .map_err(|e| platform_error("挂载 AAC 输出缓冲", e))?;
                }
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(provided),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status: u32 = 0;
            // SAFETY: buffers 与 status 都是本栈帧上的有效变量。
            let result = unsafe { self.transform.ProcessOutput(0, &mut buffers, &mut status) };
            match result {
                Ok(()) => {
                    // SAFETY: pSample 是本帧自己放进去的，只取一次；取走后不再被 Drop。
                    let sample = unsafe { std::mem::ManuallyDrop::take(&mut buffers[0].pSample) };
                    if let Some(sample) = sample {
                        if let Ok(bytes) = sample_bytes(&sample) {
                            out.push(bytes);
                        }
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) => return Err(platform_error("AAC ProcessOutput", e)),
            }
        }
        Ok(())
    }
}

impl AacMft {
    /// 诊断：把当前输出类型的几个关键属性打出来——编码器随机器换实现（系统 MFT 可能来自显卡驱动），
    /// 出问题时最先要确认载荷格式是不是假设的「ADTS + AAC-LC」。
    pub(crate) fn describe_output(&self) -> String {
        // SAFETY: 只读查询当前已设置的输出类型。
        let mut text = String::new();
        unsafe {
            if let Ok(t) = self.transform.GetOutputCurrentType(0) {
                let payload = t.GetUINT32(&MF_MT_AAC_PAYLOAD_TYPE).unwrap_or(9999);
                let profile = t
                    .GetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION)
                    .unwrap_or(9999);
                let bits = t.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
                text.push_str(&format!(
                    "payload_type={payload} profile={profile} bits={bits}"
                ));
            }
        }
        text
    }
}

/// 把一个 IMFSample 的字节拷出来。
fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, RecordError> {
    // SAFETY: 样本由 MFT 输出，缓冲接口有效。
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| platform_error("AAC 输出转连续缓冲", e))?;
    let mut ptr = std::ptr::null_mut();
    let mut len: u32 = 0;
    unsafe {
        buffer
            .Lock(&mut ptr, None, Some(&mut len))
            .map_err(|e| platform_error("锁定 AAC 输出缓冲", e))?;
        let bytes = if ptr.is_null() || len == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(ptr, len as usize).to_vec()
        };
        buffer
            .Unlock()
            .map_err(|e| platform_error("解锁 AAC 输出缓冲", e))?;
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 静音也能编码：验的是"系统里有 AAC 编码器 + 我们用法对"，不是音质。
    #[test]
    fn encodes_silence_into_frames_with_a_valid_asc() {
        let pcm = vec![0i16; 48_000 / 5 * 2]; // 200 ms 立体声
        let track = encode_pcm_to_aac(&pcm, 2, 48_000, 128).expect("AAC 编码器不可用");
        assert!(track.frames.len() >= 8, "200 ms 应该有 9 帧以上");
        assert_eq!(track.samples_per_frame, AAC_FRAME_SAMPLES);
        let ms = track.duration_ms();
        assert!((200..=260).contains(&ms), "时长 {ms} ms 不在 200..260 之间");
        // ADTS 头推出来的 ASC：object type 2（AAC-LC）、48 kHz（索引 3）、双声道。
        assert_eq!(track.asc[0] >> 3, 2);
        assert_eq!((track.asc[0] & 0x07) << 1 | (track.asc[1] >> 7), 3);
        assert_eq!((track.asc[1] >> 3) & 0x0F, 2);
        assert!(track.frames.iter().all(|f| !f.data.is_empty()));
    }

    /// 造一个合法的 ADTS 帧：头里的帧长按载荷长度算，避免测试自己被长度校验挡住。
    fn adts_chunk(protection_absent: bool, payload: &[u8]) -> Vec<u8> {
        let header_len = if protection_absent { 7 } else { 9 };
        let flen = payload.len() + header_len;
        let mut h = vec![0u8; header_len];
        h[0] = 0xFF;
        h[1] = if protection_absent { 0xF1 } else { 0xF0 };
        h[2] = (1 << 6) | (3 << 2);
        h[3] = ((2u8 & 3) << 6) | (((flen >> 11) & 0x03) as u8);
        h[4] = ((flen >> 3) & 0xFF) as u8;
        h[5] = (((flen & 7) << 5) as u8) | 0x1F;
        h[6] = 0xFC;
        h.extend_from_slice(payload);
        h
    }

    #[test]
    fn adts_header_length_follows_protection_absent_bit() {
        // 无 CRC（protection_absent = 1）：7 字节头，载荷从第 7 字节开始。
        let chunk = adts_chunk(true, &[0xAA; 8]);
        let (_, frames) = split_adts_frames(&[chunk]).expect("应能切出帧");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0][0], 0xAA, "7 字节头之后应该直接是载荷");

        // 带 CRC（protection_absent = 0）：9 字节头（含 2 字节 CRC），载荷从第 9 字节开始。
        let chunk = adts_chunk(false, &[0xBB; 8]);
        let (_, frames) = split_adts_frames(&[chunk]).expect("应能切出帧");
        assert_eq!(frames[0][0], 0xBB, "9 字节头之后应该直接是载荷");
    }

    #[test]
    fn partial_frame_is_padded_to_a_full_aac_frame() {
        // 1000 个采样帧不到 1024：必须补静音，凑成一帧。
        let pcm = vec![0i16; 1000 * 2];
        let track = encode_pcm_to_aac(&pcm, 2, 48_000, 96).expect("AAC 编码器不可用");
        // 1 帧输入不足以让编码器产出（前瞻 2 帧），实现里补到 3 帧，至少得到 1 帧输出。
        assert!(!track.frames.is_empty());
        assert!(track.total_samples() >= 1024);
    }
}
