//! 屏幕捕获：对外只暴露「给我下一帧 BGRA」，后端可替换（[dxgi] 为主路径）。
//!
//! 像素格式统一 BGRA8888，行优先、自上而下、无行尾填充（stride = width * 4）；
//! 不做缩放或颜色转换（转换在编码层）；失败只返回错误不 panic，热插拔需上层重建。

// 下列模块都直接调 Win32/DXGI，非 Windows 目标上不编译。
// 移动端只需要 synthetic（合成画面），控制端本来也不采集。
#[cfg(windows)]
pub mod ani;
#[cfg(windows)]
pub mod animated;
#[cfg(windows)]
pub mod cursor;
#[cfg(windows)]
pub mod desktop;
#[cfg(windows)]
pub mod display;
pub mod downscale;
#[cfg(windows)]
pub mod dpi;
#[cfg(windows)]
pub mod dxgi;
/// GDI 回退后端：DXGI 开不起来或中途丢访问时仍能出画面（见模块文档）。
#[cfg(windows)]
pub mod gdi;
#[cfg(windows)]
pub mod power;
pub mod synthetic;

/// 把当前线程的调度优先级提到 HIGHEST（best-effort，失败返回 false）。
/// 采集线程每周期只有 1000/fps 毫秒预算，错过一次 AcquireNextFrame 超时就丢帧；只提优先级不改调度类（不改到 REALTIME），避免抢占系统关键线程导致输入卡死。
#[cfg(windows)]
pub fn boost_current_thread() -> bool {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
    };

    // SAFETY: GetCurrentThread 返回的是伪句柄（-2），指向调用线程自身，不需要 CloseHandle；
    // SetThreadPriority 接受任意线程句柄，成功返回 Ok，失败只是没提上去，不影响正确性。
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST).is_ok() }
}

/// 非 Windows 平台没有这个概念，返回 false 让调用方按「没提上去」处理。
#[cfg(not(windows))]
pub fn boost_current_thread() -> bool {
    false
}

/// 分配一帧像素缓冲；内存不足时返回 None，而不是让进程 abort。
/// 不用 vec![0u8; len]：一帧 8.3 MB、60 fps 下每秒申请释放 500 MB，提交内存紧张时默认分配器会 abort 整个被控端，宁可这一帧失败让上层退避重试。
pub fn try_frame_buffer(len: usize) -> Option<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    buf.try_reserve_exact(len).ok()?;
    buf.resize(len, 0);
    Some(buf)
}

/// 一帧画面（CPU 可见）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameData {
    pub width: u32,
    pub height: u32,
    /// 每行字节数，正常等于 width * 4。
    pub stride: usize,
    /// BGRA8888 像素，长度应为 stride * height。
    pub bgra: Vec<u8>,
    #[cfg(windows)]
    pub texture: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    /// 驱动报告的「这一帧有多少像素变了」：Some(0) 表示画面无变化，None 表示后端不提供（合成源、某些驱动），此时只能逐字节比较。
    /// 它只能说明「变了多少」，不能当「变了哪里」用于区域编码。
    pub dirty: Option<u64>,
}

impl FrameData {
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Self {
        Self {
            width,
            height,
            stride: width as usize * 4,
            bgra,
            #[cfg(windows)]
            texture: None,
            dirty: None,
        }
    }

    /// 附上驱动报告的脏像素数（见字段文档）。
    pub fn with_dirty(mut self, area: u64) -> Self {
        self.dirty = Some(area);
        self
    }

    /// 把宽高向下裁到偶数，必要时逐行重排缓冲区。
    /// H.264 的 NV12 输入要求宽高都是偶数（4:2:0 按 2x2 采样），奇数尺寸会被编码器直接拒绝初始化；裁后的尺寸随帧头同步，坐标映射也用它。
    pub fn crop_to_even(mut self) -> Self {
        let (w, h) = (self.width as usize, self.height as usize);
        if w % 2 == 0 && h % 2 == 0 {
            return self;
        }
        let (nw, nh) = (w & !1, h & !1);
        if nw == 0 || nh == 0 {
            // 1 像素宽的屏幕不存在，真出现了也不是这里该救的，原样交出去让上层报错。
            return self;
        }
        let row = nw * 4;
        let mut out = vec![0u8; row * nh];
        for y in 0..nh {
            let src = y * self.stride;
            let dst = y * row;
            if src + row > self.bgra.len() || dst + row > out.len() {
                break;
            }
            out[dst..dst + row].copy_from_slice(&self.bgra[src..src + row]);
        }
        self.width = nw as u32;
        self.height = nh as u32;
        self.stride = row;
        self.bgra = out;
        self.dirty = None;
        self
    }

    /// 校验尺寸与缓冲区一致，防止下游越界。
    pub fn validate(&self) -> Result<(), CaptureError> {
        let expect = self.stride.saturating_mul(self.height as usize);
        if self.stride < self.width as usize * 4 {
            return Err(CaptureError::InvalidFrame("stride 小于行宽".into()));
        }
        if self.bgra.len() < expect {
            return Err(CaptureError::InvalidFrame(format!(
                "像素缓冲不足: 期望 {expect} 实际 {}",
                self.bgra.len()
            )));
        }
        Ok(())
    }

    pub fn bytes(&self) -> usize {
        self.bgra.len()
    }

    /// 这一帧是不是「桌面没变、后端没拷像素」的占位帧。
    /// 为真时 bgra 为空，不要拿去编码，用调用方自己保留的上一帧补刷新。
    pub fn is_unchanged(&self) -> bool {
        !self.has_pixels() && self.dirty == Some(0)
    }

    pub fn has_pixels(&self) -> bool {
        !self.bgra.is_empty() || self.is_gpu()
    }

    pub fn is_gpu(&self) -> bool {
        #[cfg(windows)]
        {
            self.texture.is_some()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }

    /// 构造占位帧：尺寸有效、没有像素。
    /// 只在后端确认桌面没有任何变化时使用；bgra 为空有语义，不能拿来表达采集失败。
    pub fn unchanged(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            stride: width as usize * 4,
            bgra: Vec::new(),
            #[cfg(windows)]
            texture: None,
            dirty: Some(0),
        }
    }
}

/// 捕获后端抽象。
pub trait Capture: Send {
    /// 输出分辨率。
    fn size(&self) -> (u32, u32);

    /// 取下一帧。超时无新帧返回 Ok(None)。
    /// 开了 set_static_skip 之后，桌面无变化时可返回空像素帧（尺寸有效、bgra 为空），此时不要编码像素，改用保留的上一帧补刷新。
    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<FrameData>, CaptureError>;

    /// 后端名称，用于日志与诊断。
    fn backend(&self) -> &'static str;

    fn outputs_gpu_frames(&self) -> bool {
        false
    }

    /// 是否支持「桌面没变就不拷像素」。
    ///
    /// 默认 false：一般后端每帧都会给出完整像素，调用方不必考虑空帧。
    fn supports_static_skip(&self) -> bool {
        false
    }

    /// 告诉后端：调用方在用静止跳过，桌面没变时可以不拷像素。
    /// 开启后 next_frame 可能返回空像素帧，调用方必须自己保管上一帧，并把不再需要的帧 recycle 还回来。
    fn set_static_skip(&mut self, _on: bool) {}

    /// 归还一帧的像素缓冲，让后端在下一帧复用（省掉每帧 8 MB 的分配）。
    ///
    /// 默认丢弃。归还之后调用方不得再读这帧的像素。
    fn recycle(&mut self, _frame: FrameData) {}
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("平台 API 失败: {0}")]
    Platform(String),
    #[error("帧数据非法: {0}")]
    InvalidFrame(String),
    #[error("访问丢失，需要重建采集器")]
    AccessLost,
    #[error("无可用显示器")]
    NoOutput,
}

impl From<&str> for CaptureError {
    fn from(s: &str) -> Self {
        CaptureError::Platform(s.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crop_to_even_trims_odd_rows_and_columns() {
        // 1728x1079 是实测见过的降级模式：宽偶数、高奇数。
        let (w, h) = (6u32, 5u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                px[i] = (y * 10 + x) as u8;
                px[i + 3] = 255;
            }
        }
        let f = FrameData::new(w, h, px).crop_to_even();
        assert_eq!((f.width, f.height), (6, 4));
        assert_eq!(f.stride, 6 * 4);
        f.validate().unwrap();
        assert_eq!(f.bgra.len(), 6 * 4 * 4);
        // 前四行原样保留，最后一行被丢。
        assert_eq!(f.bgra[0], 0);
        assert_eq!(f.bgra[6 * 4 * 3], 30);
    }

    #[test]
    fn crop_to_even_is_a_noop_for_even_frames() {
        let f = FrameData::new(4, 4, vec![7u8; 64]).crop_to_even();
        assert_eq!((f.width, f.height, f.stride), (4, 4, 16));
        assert_eq!(f.bgra.len(), 64);
        assert!(f.bgra.iter().all(|b| *b == 7));
    }

    #[test]
    fn crop_to_even_trims_odd_width_too() {
        let f = FrameData::new(5, 2, vec![1u8; 5 * 2 * 4]).crop_to_even();
        assert_eq!((f.width, f.height), (4, 2));
        assert_eq!(f.bgra.len(), 4 * 2 * 4);
    }
}
