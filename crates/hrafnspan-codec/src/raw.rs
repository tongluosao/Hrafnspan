//! 裸 BGRA 编解码：不做压缩，只做帧 → 字节 → 帧的搬运。
//! 用途：无硬件编码器时验证整条管线正确性，并作为压缩后延迟的对照组。

use hrafnspan_capture::FrameData;
use hrafnspan_proto::CodecId;

use crate::{CodecError, DecodedFrame, EncodedFrame, EncoderConfig, VideoDecoder, VideoEncoder};

/// 裸帧头：宽、高（小端 u32）。解码端据此还原尺寸。
pub const RAW_PREFIX_LEN: usize = 8;

pub struct RawEncoder {
    _cfg: EncoderConfig,
    frame_index: u64,
}

impl RawEncoder {
    pub fn new(cfg: EncoderConfig) -> Self {
        Self {
            _cfg: cfg,
            frame_index: 0,
        }
    }
}

impl VideoEncoder for RawEncoder {
    fn codec(&self) -> CodecId {
        CodecId::RawBgra
    }

    fn name(&self) -> &'static str {
        "raw-bgra"
    }

    fn encode(
        &mut self,
        frame: &FrameData,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CodecError> {
        frame
            .validate()
            .map_err(|e| CodecError::InvalidConfig(e.to_string()))?;
        let mut data = Vec::with_capacity(RAW_PREFIX_LEN + frame.stride * frame.height as usize);
        data.extend_from_slice(&frame.width.to_le_bytes());
        data.extend_from_slice(&frame.height.to_le_bytes());
        for row in 0..frame.height as usize {
            let start = row * frame.stride;
            data.extend_from_slice(&frame.bgra[start..start + frame.width as usize * 4]);
        }
        self.frame_index += 1;
        Ok(EncodedFrame {
            data,
            // 裸帧天然可独立解码
            keyframe: true || force_keyframe,
        })
    }

    fn request_keyframe(&mut self) {}
}

pub struct RawDecoder {
    expect: Option<(u32, u32)>,
}

impl RawDecoder {
    pub fn new() -> Self {
        Self { expect: None }
    }
}

impl Default for RawDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoDecoder for RawDecoder {
    fn codec(&self) -> CodecId {
        CodecId::RawBgra
    }

    fn name(&self) -> &'static str {
        "raw-bgra"
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>, CodecError> {
        if data.len() < RAW_PREFIX_LEN {
            return Err(CodecError::InvalidStream("裸帧数据过短".into()));
        }
        let w = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let h = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return Err(CodecError::InvalidStream(format!("尺寸非法: {w}x{h}")));
        }
        let need = w as usize * h as usize * 4;
        if data.len() - RAW_PREFIX_LEN < need {
            return Err(CodecError::InvalidStream(format!(
                "像素数据不足: 期望 {need} 实际 {}",
                data.len() - RAW_PREFIX_LEN
            )));
        }
        self.expect = Some((w, h));
        Ok(vec![DecodedFrame::cpu(
            w,
            h,
            data[RAW_PREFIX_LEN..RAW_PREFIX_LEN + need].to_vec(),
        )])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EncoderConfig;

    fn cfg() -> EncoderConfig {
        EncoderConfig {
            width: 32,
            height: 16,
            fps: 30,
            bitrate_kbps: 0,
        }
    }

    #[test]
    fn raw_roundtrip_is_lossless() {
        let frame = FrameData::new(32, 16, (0..32 * 16 * 4).map(|i| (i % 255) as u8).collect());
        let mut enc = RawEncoder::new(cfg());
        let out = enc.encode(&frame, false).expect("编码失败");
        assert!(out.keyframe);
        let mut dec = RawDecoder::new();
        let frames = dec.decode(&out.data).expect("解码失败");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].width, 32);
        assert_eq!(frames[0].bgra, frame.bgra);
    }

    #[test]
    fn rejects_truncated_and_absurd_input() {
        let mut dec = RawDecoder::new();
        assert!(dec.decode(&[1, 2, 3]).is_err());
        let mut bad = vec![0u8; RAW_PREFIX_LEN];
        bad[0..4].copy_from_slice(&100_000u32.to_le_bytes());
        bad[4..8].copy_from_slice(&100_000u32.to_le_bytes());
        assert!(dec.decode(&bad).is_err());
    }
}
