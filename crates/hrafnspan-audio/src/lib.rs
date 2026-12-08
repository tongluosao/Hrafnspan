//! 音频采集、Opus 编解码与播放。
//!
//! 音频与视频走同一条控制连接，但**独立成 26 号消息**：Opus 每包自带边界（20 ms），丢一包只损失 20 ms；
//! 控制端缓冲满了直接丢最旧的包。

pub mod aec;
pub mod jitter;
pub mod tone;
#[cfg(windows)]
pub mod wasapi;

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use opus::{Application, Bitrate, Channels, Decoder, Encoder, Signal};

pub use aec::{AecConfig, EchoCanceller};
pub use jitter::{JitterBuffer, Popped, PushOutcome};

/// 统一采样率：Opus 只支持 8/12/16/24/48 kHz，取 48 kHz 覆盖全带。
pub const SAMPLE_RATE: u32 = 48_000;
/// 统一声道数：立体声，单声道设备在上游混音。
pub const CHANNELS: u8 = 2;
/// 每包 20 ms：Opus 的常用档，延迟与开销的平衡点（2.5 ms 更小但包数翻八倍）。
pub const FRAME_MS: u32 = 20;
/// 每包每声道的采样数（48 kHz × 20 ms）。
pub const FRAME_SAMPLES: usize = (SAMPLE_RATE as usize * FRAME_MS as usize) / 1000;
/// 一包 PCM 的交错采样总数（左、右、左、右…）。
pub const FRAME_INTERLEAVED: usize = FRAME_SAMPLES * CHANNELS as usize;
/// 一包 PCM 的字节数（16 位）。
pub const PCM_CHUNK_BYTES: usize = FRAME_INTERLEAVED * 2;

/// 音频侧的错误。用字符串装平台错误是刻意的：WASAPI 的 HRESULT 与 Opus 的错误码
/// 语义不同，套一层枚举只会让调用方多写无用的 match。
#[derive(Debug, thiserror::Error)]
pub enum AudioError {
    #[error("音频后端不可用: {0}")]
    Unsupported(String),
    #[error("音频 IO 失败: {0}")]
    Io(String),
    #[error("音频编码失败: {0}")]
    Encode(String),
    #[error("音频解码失败: {0}")]
    Decode(String),
}

impl From<std::io::Error> for AudioError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }
}

/// 一段 PCM。`samples` 是交错排列的 16 位采样。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PcmChunk {
    pub sample_rate: u32,
    pub channels: u8,
    pub samples: Vec<i16>,
}

impl PcmChunk {
    pub fn new(samples: Vec<i16>) -> Self {
        Self {
            sample_rate: SAMPLE_RATE,
            channels: CHANNELS,
            samples,
        }
    }

    pub fn frames(&self) -> usize {
        self.samples.len() / self.channels.max(1) as usize
    }

    /// 按增益缩放一份副本（1.0 = 原样，0.0 = 静音）；必须在**播放线程**里乘（同一路声音可能多个听者，
    /// 本地静音不应影响对端），乘完夹到 i16 范围，否则满幅信号会绕回反相噪声。
    pub fn scaled(&self, gain: f32) -> PcmChunk {
        if (gain - 1.0).abs() <= f32::EPSILON {
            return self.clone();
        }
        let gain = gain.max(0.0);
        let samples = self
            .samples
            .iter()
            .map(|v| {
                let scaled = *v as f32 * gain;
                scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16
            })
            .collect();
        PcmChunk {
            sample_rate: self.sample_rate,
            channels: self.channels,
            samples,
        }
    }

    /// 均方根（0..=32767）。测试与统计用：不需要听声音也能判断"有没有真实内容"。
    pub fn rms(&self) -> f64 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = self
            .samples
            .iter()
            .map(|v| {
                let f = *v as f64;
                f * f
            })
            .sum();
        (sum / self.samples.len() as f64).sqrt()
    }
}

/// 采集源：一个 20 ms 一块地吐 PCM。
pub trait AudioSource: Send {
    fn backend(&self) -> &'static str;
    /// 最多等 `timeout_ms`；超时返回 `Ok(None)` 而不是错误（静音也要能跑下去）。
    fn next_chunk(&mut self, timeout_ms: u32) -> Result<Option<PcmChunk>, AudioError>;
}

/// 播放端：把 PCM 交给声卡（或写文件）。
pub trait AudioSink: Send {
    fn backend(&self) -> &'static str;
    fn write(&mut self, chunk: &PcmChunk) -> Result<(), AudioError>;
}

/// 采集源类型。`Tone` 用于自动化验证：锁屏的机器上没有声音可采，
/// 但音调是确定性的，可以断言"收到的信号对不对"。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Tone,
    /// 全静音：用来验证 DTX 与静音抑制（不需要声卡，也不需要麦克风）。
    Silence,
    Loopback,
    /// 本机麦克风（双向语音用）。
    Mic,
}

impl SourceKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "tone" | "synth" => Some(Self::Tone),
            "silence" | "quiet" => Some(Self::Silence),
            "loopback" | "system" | "wasapi" => Some(Self::Loopback),
            "mic" | "microphone" => Some(Self::Mic),
            _ => None,
        }
    }
}

pub fn create_source(kind: SourceKind) -> Result<Box<dyn AudioSource>, AudioError> {
    match kind {
        SourceKind::Tone => Ok(Box::new(tone::Tone::new())),
        // 幅度 0 的音调就是静音，但节奏、帧长与真实采集完全一致——
        // 这样 DTX 测的是编码器行为，而不是另一个假采集器。
        SourceKind::Silence => Ok(Box::new(tone::Tone::new().with_amplitude(0.0))),
        SourceKind::Loopback => {
            #[cfg(windows)]
            {
                Ok(Box::new(wasapi::WasapiSource::loopback()?))
            }
            #[cfg(not(windows))]
            {
                Err(AudioError::Unsupported("当前平台没有回环采集".into()))
            }
        }
        SourceKind::Mic => {
            #[cfg(windows)]
            {
                Ok(Box::new(wasapi::WasapiSource::microphone()?))
            }
            #[cfg(not(windows))]
            {
                Err(AudioError::Unsupported("当前平台没有麦克风采集".into()))
            }
        }
    }
}

/// Opus 编码器。固定 48 kHz 立体声 20 ms，与线上参数一致。
pub struct OpusAudioEncoder {
    enc: Encoder,
}

impl OpusAudioEncoder {
    /// 默认开启不连续传输（DTX）：静音时 Opus 只发 1～2 字节的帧，带宽几乎为零。
    pub fn new(bitrate_kbps: u32) -> Result<Self, AudioError> {
        Self::new_with_dtx(bitrate_kbps, true)
    }

    /// 显式控制语音活动检测（DTX）。
    ///
    /// 关掉后每个 20 ms 帧都照常编码（静音也占满码率），用于需要对端拿到连续波形的场景（频谱/音量表、录音分析）。
    /// 打开时由 Opus 自己判定静音（这就是语音活动检测），不要自己丢包——丢包会让对端抖动缓冲看到序号缺口、触发 PLC 外推。
    pub fn new_with_dtx(bitrate_kbps: u32, dtx: bool) -> Result<Self, AudioError> {
        let mut enc = Encoder::new(SAMPLE_RATE, Channels::Stereo, Application::Audio)
            .map_err(|e| AudioError::Encode(e.to_string()))?;
        // opus 的码率字段是有符号的（-1 表示交给编码器自选），这里按位宽安全转换。
        let bits = bitrate_kbps.saturating_mul(1000).min(i32::MAX as u32) as i32;
        enc.set_bitrate(Bitrate::Bits(bits))
            .map_err(|e| AudioError::Encode(e.to_string()))?;
        // 可变码率 + 不连续传输：说话时给足码率，静音时几乎不发数据；让 Opus 自己发 DTX 帧
        // （1～2 字节）而不是丢包，序号始终连续。
        enc.set_vbr(true)
            .map_err(|e| AudioError::Encode(e.to_string()))?;
        enc.set_dtx(dtx)
            .map_err(|e| AudioError::Encode(e.to_string()))?;
        // 带内 FEC（LBRR）：丢一包时对端可以从前一包里恢复，比纯 PLC 准。
        // 代价是编码器把一部分码率挪去做冗余，所以只按常见丢包率标定 10%。
        enc.set_inband_fec(true)
            .map_err(|e| AudioError::Encode(e.to_string()))?;
        enc.set_packet_loss_perc(10)
            .map_err(|e| AudioError::Encode(e.to_string()))?;
        Ok(Self { enc })
    }

    /// 告诉编码器这是人声而不是音乐：Opus 会换一套心理声学模型（语音模式对
    /// 低频细节不敏感，但更抗丢包）。系统声音采集不要调它。
    pub fn set_voice(&mut self) -> Result<(), AudioError> {
        self.enc
            .set_signal(Signal::Voice)
            .map_err(|e| AudioError::Encode(e.to_string()))
    }

    pub fn encode(&mut self, chunk: &PcmChunk) -> Result<Vec<u8>, AudioError> {
        // Opus 只接受固定帧长；上游必须按 20 ms 切好，长度不对就是编程错误。
        if chunk.samples.len() != FRAME_INTERLEAVED {
            return Err(AudioError::Encode(format!(
                "PCM 长度不是一帧: {} != {}",
                chunk.samples.len(),
                FRAME_INTERLEAVED
            )));
        }
        self.enc
            .encode_vec(&chunk.samples, 4000)
            .map_err(|e| AudioError::Encode(e.to_string()))
    }
}

/// Opus 解码器。
pub struct OpusAudioDecoder {
    dec: Decoder,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, AudioError> {
        let dec = Decoder::new(SAMPLE_RATE, Channels::Stereo)
            .map_err(|e| AudioError::Decode(e.to_string()))?;
        Ok(Self { dec })
    }

    pub fn decode(&mut self, packet: &[u8]) -> Result<PcmChunk, AudioError> {
        let mut out = vec![0i16; FRAME_INTERLEAVED];
        let got = self
            .dec
            .decode(packet, &mut out, false)
            .map_err(|e| AudioError::Decode(e.to_string()))?;
        // opus 返回的是"每声道采样数"，交错缓冲已经是它的 channels 倍。
        out.truncate(got * CHANNELS as usize);
        Ok(PcmChunk::new(out))
    }

    /// 丢包隐藏（PLC）：产出一帧猜测的音频替代丢失的包——直接跳过会让后面的音频整体提前 20 ms，
    /// 时间轴越走越偏并伴随咔哒声。
    ///
    /// Opus 的 PLC 用空输入触发（opus_decode 传 NULL/0），按上一帧做 LPC 外推，连续外推越来越差，调用方须限制补帧数。
    ///
    /// 用「下一包」里的带内 FEC 恢复刚丢的那一帧：必须在解码下一包**之前**调用（Opus 用解码器上一包状态重建），
    /// 且 fec=true 只对紧随其后的丢包有效，隔两包以上只能退回 PLC。
    pub fn decode_fec(&mut self, next_packet: &[u8]) -> Result<PcmChunk, AudioError> {
        let mut out = vec![0i16; FRAME_INTERLEAVED];
        let got = self
            .dec
            .decode(next_packet, &mut out, true)
            .map_err(|e| AudioError::Decode(e.to_string()))?;
        out.truncate(got * CHANNELS as usize);
        Ok(PcmChunk::new(out))
    }

    pub fn decode_plc(&mut self) -> Result<PcmChunk, AudioError> {
        let mut out = vec![0i16; FRAME_INTERLEAVED];
        let got = self
            .dec
            .decode(&[], &mut out, false)
            .map_err(|e| AudioError::Decode(e.to_string()))?;
        out.truncate(got * CHANNELS as usize);
        Ok(PcmChunk::new(out))
    }
}

/// 把收到的 PCM 写成 WAV，用于不需要声卡的验证（以及"留存一段声音"）。
///
/// 头部的两个长度字段在 Drop 时回填：写入过程中长度未知，先写 0 占位。
pub struct WavSink {
    file: File,
    path: PathBuf,
    data_bytes: u32,
}

impl WavSink {
    pub fn create(path: &Path) -> Result<Self, AudioError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = File::create(path)?;
        let header = wav_header(SAMPLE_RATE, CHANNELS, 0);
        file.write_all(&header)?;
        Ok(Self {
            file,
            path: path.to_path_buf(),
            data_bytes: 0,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn data_bytes(&self) -> u32 {
        self.data_bytes
    }

    pub fn flush(&mut self) -> Result<(), AudioError> {
        self.file.flush()?;
        Ok(())
    }
}

impl AudioSink for WavSink {
    fn backend(&self) -> &'static str {
        "wav"
    }

    fn write(&mut self, chunk: &PcmChunk) -> Result<(), AudioError> {
        let mut bytes = Vec::with_capacity(chunk.samples.len() * 2);
        for s in &chunk.samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        self.file.write_all(&bytes)?;
        self.data_bytes = self.data_bytes.saturating_add(bytes.len() as u32);
        Ok(())
    }
}

impl Drop for WavSink {
    fn drop(&mut self) {
        // 回填长度：调用方不必显式 close，进程被 Ctrl+C 掉也能留下可播放的文件。
        let total = self.data_bytes;
        let header = wav_header(SAMPLE_RATE, CHANNELS, total);
        if self.file.seek(SeekFrom::Start(0)).is_ok() && self.file.write_all(&header).is_ok() {
            let _ = self.file.flush();
        }
    }
}

fn wav_header(sample_rate: u32, channels: u8, data_bytes: u32) -> Vec<u8> {
    let bits = 16u16;
    let block_align = channels as u16 * bits / 8;
    let byte_rate = sample_rate * block_align as u32;
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes()); // PCM
    h.extend_from_slice(&(channels as u16).to_le_bytes());
    h.extend_from_slice(&sample_rate.to_le_bytes());
    h.extend_from_slice(&byte_rate.to_le_bytes());
    h.extend_from_slice(&block_align.to_le_bytes());
    h.extend_from_slice(&bits.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&data_bytes.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaling_a_chunk_changes_amplitude_without_distortion() {
        let pcm = PcmChunk::new(vec![1000, -1000, 0, 32767, -32768]);
        let half = pcm.scaled(0.5);
        assert_eq!(half.samples, vec![500, -500, 0, 16383, -16384]);
        assert_eq!(half.sample_rate, pcm.sample_rate);
        assert_eq!(half.channels, pcm.channels);
        // 1.0 是原样直通（不该有取整误差）。
        assert_eq!(pcm.scaled(1.0).samples, pcm.samples);
        // 0.0 是全静音。
        assert!(pcm.scaled(0.0).samples.iter().all(|s| *s == 0));
    }

    #[test]
    fn scaling_clamps_instead_of_wrapping() {
        // 增益 > 1 必须削顶，不能回绕：32767 * 2 若按 i16 回绕会变成 -2，听感是刺耳爆音。
        let pcm = PcmChunk::new(vec![20000, -20000]);
        let loud = pcm.scaled(2.0);
        assert_eq!(loud.samples, vec![i16::MAX, i16::MIN]);
    }

    #[test]
    fn opus_roundtrip_preserves_signal_energy() {
        let mut src = tone::Tone::new();
        let mut enc = OpusAudioEncoder::new(96).expect("编码器");
        let mut dec = OpusAudioDecoder::new().expect("解码器");
        let chunk = src.next_chunk(100).expect("采集").expect("有数据");
        assert_eq!(chunk.samples.len(), FRAME_INTERLEAVED);
        let packet = enc.encode(&chunk).expect("编码");
        assert!(!packet.is_empty());
        // 96 kbps × 20 ms ≈ 240 字节，给宽松上限：编码器可能超发一点。
        assert!(packet.len() < 800, "包太大: {}", packet.len());
        let back = dec.decode(&packet).expect("解码");
        assert_eq!(back.frames(), FRAME_SAMPLES);
        let before = chunk.rms();
        let after = back.rms();
        assert!(
            (before - after).abs() / before < 0.3,
            "能量偏差过大: {} -> {}",
            before,
            after
        );
    }

    #[test]
    fn plc_fills_a_full_frame_after_a_loss() {
        let mut src = tone::Tone::new();
        let mut enc = OpusAudioEncoder::new(96).expect("编码器");
        let mut dec = OpusAudioDecoder::new().expect("解码器");
        let packet = enc
            .encode(&src.next_chunk(100).expect("采集").expect("数据"))
            .expect("编码");
        let first = dec.decode(&packet).expect("解码");
        assert_eq!(first.frames(), FRAME_SAMPLES);
        // 丢包后补出来的帧必须和正常帧等长：长度不等就会让播放时间轴漂移。
        let concealed = dec.decode_plc().expect("丢包隐藏");
        assert_eq!(concealed.frames(), FRAME_SAMPLES);
        assert_eq!(concealed.samples.len(), FRAME_INTERLEAVED);
        // 外推是线性预测，纯音上可能略有超调；只要求不炸（不超过原信号两倍），
        // 真正的不变量是帧长相等——时间轴靠它对齐。
        assert!(
            concealed.rms() <= first.rms() * 2.0 + 1.0,
            "PLC 输出能量异常: {} vs {}",
            concealed.rms(),
            first.rms()
        );
    }

    /// 丢一个包时，用下一包的带内 FEC 恢复出来的帧必须是**完整音量**的真波形：
    /// 纯 PLC 在连续缺口下会把后续真实帧一起压低（50% 丢包时整段平均只剩 2016），FEC 则是真实样本（满幅约 6940）。
    #[test]
    fn fec_recovery_keeps_lost_frames_at_full_level() {
        let mut src = tone::Tone::new();
        let mut enc = OpusAudioEncoder::new(96).expect("编码器");
        let mut dec = OpusAudioDecoder::new().expect("解码器");
        let mut recovered = Vec::new();
        for i in 0..24 {
            let chunk = src.next_chunk(100).expect("采集").expect("数据");
            let packet = enc.encode(&chunk).expect("编码");
            if i % 2 == 1 {
                continue; // 奇数包丢了
            }
            if i > 0 {
                // 上一包丢了：这一包里的冗余副本能把它恢复出来。
                let pcm = dec.decode_fec(&packet).expect("带内 FEC 恢复");
                recovered.push(pcm.rms());
            }
            let _ = dec.decode(&packet).expect("解码");
        }
        assert!(recovered.len() >= 10, "恢复样本太少: {}", recovered.len());
        let avg: f64 = recovered.iter().sum::<f64>() / recovered.len() as f64;
        assert!(
            avg > 5000.0,
            "FEC 恢复出来的帧能量不对（应接近满幅 6940）: {avg:.1}"
        );
    }
    #[test]
    fn encoder_rejects_wrong_frame_size() {
        let mut enc = OpusAudioEncoder::new(96).expect("编码器");
        let bad = PcmChunk::new(vec![0i16; 100]);
        assert!(enc.encode(&bad).is_err());
    }

    /// 静音用 DTX 编码后应该只剩 1～2 字节：这是"静音几乎不占带宽"的唯一证据。
    #[test]
    fn dtx_makes_silence_almost_free() {
        let mut enc = OpusAudioEncoder::new(24).expect("编码器");
        let silence = PcmChunk::new(vec![0i16; FRAME_INTERLEAVED]);
        let mut sizes = Vec::new();
        for _ in 0..12 {
            sizes.push(enc.encode(&silence).expect("编码").len());
        }
        // DTX 要几帧才判定"没人说话"，前面几帧仍带少量信息，所以看稳态而不是首帧。
        let steady = &sizes[4..];
        let max = steady.iter().copied().max().unwrap_or(0);
        assert!(max <= 20, "静音稳态仍占 {max} 字节: {sizes:?}");
    }

    /// 有声音时码率要照常（DTX 不能把正常语音也压掉）。
    #[test]
    fn dtx_does_not_silence_real_audio() {
        let mut enc = OpusAudioEncoder::new(24).expect("编码器");
        let mut sizes = Vec::new();
        for frame in 0..8u64 {
            let mut samples = Vec::with_capacity(FRAME_INTERLEAVED);
            for i in 0..FRAME_SAMPLES {
                let n = frame * FRAME_SAMPLES as u64 + i as u64;
                let t = n as f32 / SAMPLE_RATE as f32;
                let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5 * 32767.0;
                samples.push(v as i16);
                samples.push(v as i16);
            }
            sizes.push(enc.encode(&PcmChunk::new(samples)).expect("编码").len());
        }
        let avg: usize = sizes.iter().sum::<usize>() / sizes.len();
        assert!(avg > 60, "正常音调平均只有 {avg} 字节: {sizes:?}");
    }

    /// 显式关掉 DTX 之后，静音也要占满码率（每帧几十字节而不是 1～2 字节）。
    #[test]
    fn dtx_off_keeps_silence_at_full_bitrate() {
        let silence = || PcmChunk::new(vec![0i16; FRAME_INTERLEAVED]);
        let mut on = OpusAudioEncoder::new(24).expect("编码器");
        let mut off = OpusAudioEncoder::new_with_dtx(24, false).expect("编码器");
        // 前几帧编码器还在判定，取稳态的最后一帧比较。
        let mut on_size = 0usize;
        let mut off_size = 0usize;
        for _ in 0..12 {
            on_size = on.encode(&silence()).expect("编码").len();
            off_size = off.encode(&silence()).expect("编码").len();
        }
        assert!(on_size <= 8, "开着 DTX 的静音帧还有 {on_size} 字节");
        assert!(
            off_size > on_size * 4,
            "关掉 DTX 后静音帧只有 {off_size} 字节（开着是 {on_size}）"
        );
    }

    /// 默认构造函数等于"DTX 开着"，避免两个入口行为悄悄分叉。
    #[test]
    fn default_encoder_has_dtx_on() {
        let silence = PcmChunk::new(vec![0i16; FRAME_INTERLEAVED]);
        let mut enc = OpusAudioEncoder::new(24).expect("编码器");
        let mut size = 0usize;
        for _ in 0..12 {
            size = enc.encode(&silence).expect("编码").len();
        }
        assert!(size <= 8, "默认构造的静音帧有 {size} 字节，DTX 似乎没开");
    }

    /// 带内 FEC：丢掉中间一包后，用下一包把它恢复回来，能量要接近原帧。
    /// 纯 PLC 也能出声，但那是本地外推；FEC 用的是对端编码器给的冗余。
    #[test]
    fn fec_recovers_a_lost_frame() {
        let mut enc = OpusAudioEncoder::new(24).expect("编码器");
        let mut packets = Vec::new();
        for frame in 0..12u64 {
            let mut samples = Vec::with_capacity(FRAME_INTERLEAVED);
            for i in 0..FRAME_SAMPLES {
                let n = frame * FRAME_SAMPLES as u64 + i as u64;
                let t = n as f32 / SAMPLE_RATE as f32;
                let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.5 * 32767.0;
                samples.push(v as i16);
                samples.push(v as i16);
            }
            packets.push(enc.encode(&PcmChunk::new(samples)).expect("编码"));
        }
        let lost = 6usize;
        let mut dec = OpusAudioDecoder::new().expect("解码器");
        for packet in &packets[..lost] {
            dec.decode(packet).expect("解码");
        }
        // 丢的是 packets[lost]：用 packets[lost+1] 的带内 FEC 恢复，再正常解这一包。
        let recovered = dec.decode_fec(&packets[lost + 1]).expect("FEC 恢复");
        assert_eq!(recovered.samples.len(), FRAME_INTERLEAVED);
        let original = PcmChunk::new(vec![0i16; FRAME_INTERLEAVED]);
        let _ = original;
        // 440 Hz 满幅 0.5 的帧 RMS 约 11585；FEC 是粗量化，允许明显误差但不该是静音。
        let rms = recovered.rms();
        assert!(rms > 2000.0, "FEC 恢复出来的帧几乎是静音: rms={rms}");
        dec.decode(&packets[lost + 1]).expect("解码下一包");
    }
    #[test]
    fn wav_sink_writes_header_and_data() {
        let mut path = std::env::temp_dir();
        path.push(format!("hrafnspan-audio-{}.wav", std::process::id()));
        {
            let mut sink = WavSink::create(&path).expect("建文件");
            let chunk = tone::Tone::new()
                .next_chunk(50)
                .expect("采集")
                .expect("数据");
            sink.write(&chunk).expect("写")
        }
        let bytes = std::fs::read(&path).expect("读回");
        let _ = std::fs::remove_file(&path);
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        assert_eq!(bytes.len(), 44 + PCM_CHUNK_BYTES);
        let declared = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]);
        assert_eq!(declared as usize, PCM_CHUNK_BYTES);
    }
}
