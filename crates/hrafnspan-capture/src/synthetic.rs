//! 合成源：不依赖任何平台 API 的捕获实现，用于测试与 CI。
//! 每帧在左上角画一个随帧号变化的色块，便于肉眼确认延迟与是否卡住；可选在指定帧号之后切换分辨率。

use crate::{Capture, CaptureError, FrameData};

pub struct Synthetic {
    width: u32,
    height: u32,
    frame_id: u32,
    /// 第 N 帧起切换成 (w, h)。用于验证编码器/解码器的重建路径。
    resize: Option<(u32, u32, u32)>,
    /// 内容是否保持不变。用于验证「静态画面跳过编码」这条路径：
    /// 真实桌面静止时也是同样的输入——每帧字节完全相同。
    static_image: bool,
    /// 调用方开了静止跳过：静态模式下第一帧之后返回空像素占位帧。
    /// 与 DXGI 在 dirty==0 时的行为一致（不拷像素），用来覆盖「空帧 → 用上一帧补刷新」这条路。
    static_skip: bool,
}

impl Synthetic {
    pub fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            frame_id: 0,
            resize: None,
            static_image: false,
            static_skip: false,
        }
    }

    /// 让每一帧内容完全相同（尺寸不变），模拟静止桌面。
    pub fn with_static(mut self) -> Self {
        self.static_image = true;
        self
    }

    /// 从第 after_frames 帧开始改用 width x height。
    /// 模拟真实桌面的分辨率切换/显示器插拔：同一采集源连续给出不同尺寸的帧，上层必须能跟着重建编码器。
    pub fn with_resize(mut self, after_frames: u32, width: u32, height: u32) -> Self {
        self.resize = Some((after_frames, width, height));
        self
    }
}

impl Capture for Synthetic {
    fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn next_frame(&mut self, _timeout_ms: u32) -> Result<Option<FrameData>, CaptureError> {
        if let Some((after, w, h)) = self.resize {
            if self.frame_id == after {
                self.width = w;
                self.height = h;
            }
        }
        // 静态画面 + 开了静止跳过：第一帧给出完整像素（上层要留作补刷新素材），
        // 之后一律返回占位帧，模拟「桌面没变、DXGI 连拷都不拷」。
        if self.static_image && self.static_skip && self.frame_id > 0 && self.resize.is_none() {
            self.frame_id = self.frame_id.wrapping_add(1);
            return Ok(Some(FrameData::unchanged(self.width, self.height)));
        }
        let (w, h) = (self.width as usize, self.height as usize);
        // 用 try_reserve：整机提交内存紧张时宁可这一帧失败，也不要让被控端整进程 abort。
        let Some(mut bgra) = crate::try_frame_buffer(w * h * 4) else {
            return Err(CaptureError::Platform(
                "内存不足：无法分配一帧画面缓冲".into(),
            ));
        };
        // 背景渐变，保证每帧不同
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                // 静态模式下不掺帧号：只有这样上层才能通过整帧比较看出"画面没变"。
                let jitter = if self.static_image { 0 } else { self.frame_id };
                bgra[i] = (x as u32 ^ jitter) as u8;
                bgra[i + 1] = (y as u32 ^ jitter) as u8;
                bgra[i + 2] = jitter as u8;
                bgra[i + 3] = 255;
            }
        }
        self.frame_id = self.frame_id.wrapping_add(1);
        // 同样的偶数约束：合成源也允许被传奇数尺寸（诊断用），这里统一裁掉。
        Ok(Some(
            FrameData::new(self.width, self.height, bgra).crop_to_even(),
        ))
    }

    fn backend(&self) -> &'static str {
        "synthetic"
    }

    fn supports_static_skip(&self) -> bool {
        true
    }

    fn set_static_skip(&mut self, on: bool) {
        self.static_skip = on;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn produces_valid_frames_with_changing_content() {
        let mut s = Synthetic::new(64, 32);
        assert_eq!(s.size(), (64, 32));
        let a = s.next_frame(0).unwrap().unwrap();
        let b = s.next_frame(0).unwrap().unwrap();
        a.validate().unwrap();
        assert_eq!(a.bgra.len(), 64 * 32 * 4);
        assert_ne!(a.bgra, b.bgra, "每帧内容必须不同");
    }

    #[test]
    fn static_mode_produces_identical_frames() {
        let mut s = Synthetic::new(64, 32).with_static();
        let a = s.next_frame(0).unwrap().unwrap();
        let b = s.next_frame(0).unwrap().unwrap();
        // 帧号还在往前走，但像素完全一样——上层据此判断可以跳过编码。
        assert_eq!(a.bgra, b.bgra);
    }

    #[test]
    fn static_skip_returns_placeholder_after_first_frame() {
        // 第一帧必须是完整像素：上层要靠它做补刷新的素材。
        let mut s = Synthetic::new(64, 32).with_static();
        s.set_static_skip(true);
        let first = s.next_frame(0).unwrap().unwrap();
        assert!(!first.is_unchanged());
        assert_eq!(first.bgra.len(), 64 * 32 * 4);
        for _ in 0..3 {
            let f = s.next_frame(0).unwrap().unwrap();
            assert!(f.is_unchanged(), "静态 + 静止跳过时必须给空占位帧");
            assert!(f.bgra.is_empty());
            assert_eq!((f.width, f.height), (64, 32), "占位帧的尺寸仍然有效");
        }
    }

    #[test]
    fn static_skip_off_still_gives_pixels() {
        let mut s = Synthetic::new(64, 32).with_static();
        let _ = s.next_frame(0).unwrap().unwrap();
        let f = s.next_frame(0).unwrap().unwrap();
        assert!(!f.is_unchanged());
        assert_eq!(f.bgra.len(), 64 * 32 * 4);
    }

    #[test]
    fn static_skip_does_not_affect_moving_content() {
        // 画面在动时绝不能返回占位帧：那会让控制端永久停在旧画面。
        let mut s = Synthetic::new(64, 32);
        s.set_static_skip(true);
        for _ in 0..3 {
            let f = s.next_frame(0).unwrap().unwrap();
            assert!(!f.is_unchanged());
        }
    }

    #[test]
    fn resize_switches_size_after_configured_frame() {
        let mut s = Synthetic::new(32, 16).with_resize(2, 64, 48);
        let f0 = s.next_frame(0).unwrap().unwrap();
        assert_eq!((f0.width, f0.height), (32, 16));
        let f1 = s.next_frame(0).unwrap().unwrap();
        assert_eq!((f1.width, f1.height), (32, 16));
        let f2 = s.next_frame(0).unwrap().unwrap();
        assert_eq!((f2.width, f2.height), (64, 48));
        f2.validate().unwrap();
        assert_eq!(f2.bgra.len(), 64 * 48 * 4);
        assert_eq!(s.size(), (64, 48));
    }
}
