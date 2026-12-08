//! 合成音调采集源。
//!
//! 让没有声音可采的机器（CI、锁屏、无音频设备）也能端到端验证整条链路：音调确定性，接收端算 RMS 即可判断信号真的过去了。

use crate::{
    AudioError, AudioSource, PcmChunk, CHANNELS, FRAME_INTERLEAVED, FRAME_SAMPLES, SAMPLE_RATE,
};

/// 默认音高（A4）。
pub const DEFAULT_HZ: f32 = 440.0;
/// 默认幅度：0.3 满量程，既听得清也不会削顶。
pub const DEFAULT_AMPLITUDE: f32 = 0.3;

pub struct Tone {
    hz: f32,
    amplitude: f32,
    /// 已生成的采样帧数：相位必须跨包连续，否则每个包边界都会"咔"一声。
    frame: u64,
    /// 节奏基准。合成音必须按实时节奏吐数据：否则音频线程会以 CPU 速度刷包（每秒约五千包），把链路和播放设备一起冲垮。
    start: Option<std::time::Instant>,
}

impl Tone {
    pub fn new() -> Self {
        Self::with_hz(DEFAULT_HZ)
    }

    pub fn with_hz(hz: f32) -> Self {
        Self {
            hz,
            amplitude: DEFAULT_AMPLITUDE,
            frame: 0,
            start: None,
        }
    }

    pub fn with_amplitude(mut self, amplitude: f32) -> Self {
        self.amplitude = amplitude.clamp(0.0, 1.0);
        self
    }
}

impl Default for Tone {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioSource for Tone {
    fn backend(&self) -> &'static str {
        "tone"
    }

    fn next_chunk(&mut self, _timeout_ms: u32) -> Result<Option<PcmChunk>, AudioError> {
        // 等到这一块的"应该出现时刻"：与真实采集设备一样，每 20 ms 交一块。
        let start = *self.start.get_or_insert_with(std::time::Instant::now);
        let target =
            start + std::time::Duration::from_micros(self.frame * 1_000_000 / SAMPLE_RATE as u64);
        let now = std::time::Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        }
        let mut samples = Vec::with_capacity(FRAME_INTERLEAVED);
        for i in 0..FRAME_SAMPLES {
            let n = self.frame + i as u64;
            let t = n as f32 / SAMPLE_RATE as f32;
            let v = (t * self.hz * std::f32::consts::TAU).sin() * self.amplitude * 32767.0;
            let s = v as i16;
            // 立体声两路同相：单音在左右声道都该测到同样的能量。
            for _ in 0..CHANNELS {
                samples.push(s);
            }
        }
        self.frame += FRAME_SAMPLES as u64;
        Ok(Some(PcmChunk::new(samples)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME_SAMPLES;

    #[test]
    fn tone_is_paced_in_real_time() {
        let mut t = Tone::new();
        let began = std::time::Instant::now();
        for _ in 0..3 {
            t.next_chunk(100).expect("采集").expect("数据");
        }
        // 三块 20 ms：前两块要等 20 ms、40 ms，第三块几乎立刻返回。
        let elapsed = began.elapsed();
        assert!(
            elapsed >= std::time::Duration::from_millis(30),
            "合成音没有按实时节奏出现: {elapsed:?}"
        );
        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "合成音等了太久: {elapsed:?}"
        );
    }

    #[test]
    fn tone_has_expected_rms_and_continues_phase() {
        let mut t = Tone::new();
        let a = t.next_chunk(10).expect("采集").expect("数据");
        let b = t.next_chunk(10).expect("采集").expect("数据");
        assert_eq!(a.samples.len(), FRAME_INTERLEAVED);
        // 正弦 0.3 满量程的 RMS = 0.3/√2 × 32767 ≈ 6951
        let rms = a.rms();
        assert!((rms - 6951.0).abs() < 120.0, "RMS 不符合预期: {rms}");
        // 左右声道应当一致：音调是单音。
        for i in 0..FRAME_SAMPLES {
            assert_eq!(a.samples[i * 2], a.samples[i * 2 + 1]);
        }
        // 相位连续：第二块的开头不能跳回 0（那会在包边界爆音）。
        assert_ne!(b.samples[0], 0);
    }
}
