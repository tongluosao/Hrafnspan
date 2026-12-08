//! GDI 回退采集：桌面复制（DXGI）不可用时仍能出画面。
//!
//! DuplicateOutput 会因虚拟显示器驱动异常、显示器热插拔、DWM 重启、锁屏/UAC 安全桌面而失败或中途丢访问，
//! 没有回退就只剩「连上了但黑屏」。BitBlt 走同一份桌面合成结果，代价是整屏拷进内存（1080p 约 3-6 ms/帧），所以只当回退用。
//! 与 DXGI 的差异（有意为之）：没有脏矩形信息（dirty = None，上层只能逐字节比较）。

use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, HGDIOBJ, SRCCOPY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::{Capture, CaptureError, FrameData};
use std::time::{Duration, Instant};

/// 虚拟桌面的原点与尺寸（多显示器时是整个桌面的包围盒）。
pub fn virtual_screen() -> (i32, i32, u32, u32) {
    // SAFETY: GetSystemMetrics 只读系统状态，无指针参数。
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (x, y, w as u32, h as u32)
    }
}

/// 真正持有 GDI 句柄的部分。
/// 句柄延迟到第一次取帧才建：GetDC(NULL) 拿到的屏幕 DC 有线程亲和性，构造在 tokio 主线程、取帧在采集线程，跨线程用同一个 DC 是未定义行为。
struct Inner {
    screen: HDC,
    mem: HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    origin: (i32, i32),
    width: u32,
    height: u32,
}

// SAFETY: Inner 内部的 HDC/HBITMAP 只在采集线程上使用（见上），而容器的所有权
// 会被整体移交给那一个线程；裸指针 bits 指向 DIB section 内部、生命周期与 bitmap 一致，
// 采集线程是唯一读者，因此跨线程移动是安全的。
unsafe impl Send for Inner {}

impl Inner {
    fn new(origin: (i32, i32), width: u32, height: u32) -> Result<Self, CaptureError> {
        // SAFETY: 全部是标准的 GDI 建资源序列，失败都通过返回值/错误码检查。
        unsafe {
            let screen = GetDC(None);
            if screen.is_invalid() {
                return Err(CaptureError::Platform("GetDC(NULL) 失败".into()));
            }
            let mem = CreateCompatibleDC(Some(screen));
            if mem.is_invalid() {
                ReleaseDC(None, screen);
                return Err(CaptureError::Platform("CreateCompatibleDC 失败".into()));
            }
            // 32 位 BGRA、自上而下（负高度），与 FrameData 的约定一致，省掉一次翻转。
            let bi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(screen), &bi, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(b) if !b.is_invalid() && !bits.is_null() => b,
                    other => {
                        if let Ok(b) = other {
                            let _ = DeleteObject(b.into());
                        }
                        let _ = DeleteDC(mem);
                        ReleaseDC(None, screen);
                        return Err(CaptureError::Platform("CreateDIBSection 失败".into()));
                    }
                };
            let old = SelectObject(mem, bitmap.into());
            if old.is_invalid() {
                let _ = DeleteObject(bitmap.into());
                let _ = DeleteDC(mem);
                ReleaseDC(None, screen);
                return Err(CaptureError::Platform("SelectObject 失败".into()));
            }
            Ok(Self {
                screen,
                mem,
                bitmap,
                old,
                bits: bits.cast::<u8>(),
                origin,
                width,
                height,
            })
        }
    }

    fn blit(&mut self) -> Result<(), CaptureError> {
        // 不用 CAPTUREBLT：它让每次 BitBlt 都走一次完整合成回读，2400x1080 从 ~12 ms 涨到 ~30 ms，正好吃光 30 fps 预算；
        // 代价是分层窗口（带透明/阴影的自绘窗口）在回退路径上可能不出现。
        // SAFETY: 两个 DC 与位图都由 self 持有且尺寸匹配。
        unsafe {
            BitBlt(
                self.mem,
                0,
                0,
                self.width as i32,
                self.height as i32,
                Some(self.screen),
                self.origin.0,
                self.origin.1,
                SRCCOPY,
            )
            .map_err(|e| CaptureError::Platform(format!("BitBlt 失败: {e}")))
        }
    }

    fn copy_rows(&self, dst: &mut [u8]) -> Result<(), CaptureError> {
        let row = self.width as usize * 4;
        let stride = row; // DIB section 的 stride 就是 width*4（32bpp）
        let need = row * self.height as usize;
        if dst.len() < need {
            return Err(CaptureError::InvalidFrame(format!(
                "像素缓冲不足: 期望 {need} 实际 {}",
                dst.len()
            )));
        }
        // SAFETY: bits 指向 CreateDIBSection 分配、尺寸为 width*height*4 的可读区域。
        unsafe {
            let src = std::slice::from_raw_parts(self.bits, stride * self.height as usize);
            for y in 0..self.height as usize {
                let s = y * stride;
                let d = y * row;
                dst[d..d + row].copy_from_slice(&src[s..s + row]);
            }
        }
        Ok(())
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        // SAFETY: 句柄都来自 new()，且只在这里释放一次；顺序是"先还旧位图、再删位图、再删 DC"。
        unsafe {
            SelectObject(self.mem, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.mem);
            ReleaseDC(None, self.screen);
        }
    }
}

/// GDI 采集器：采整块虚拟桌面。
pub struct GdiCapture {
    inner: Option<Inner>,
    region: (i32, i32, u32, u32),
    target: Option<String>,
    last_query: Instant,
}

impl GdiCapture {
    pub fn new() -> Result<Self, CaptureError> {
        Ok(Self::with_region(virtual_screen(), None))
    }

    /// Follow this device even if Windows reorders output indices.
    pub fn for_output(output: &crate::dxgi::OutputInfo) -> Self {
        Self::with_region(output_region(output), Some(output.device_name.clone()))
    }

    fn with_region(region: (i32, i32, u32, u32), target: Option<String>) -> Self {
        let (x, y, w, h) = region;
        Self {
            inner: None,
            region: (x, y, w & !1, h & !1),
            target,
            last_query: Instant::now(),
        }
    }

    fn ensure(&mut self) -> Result<&mut Inner, CaptureError> {
        let region = match &self.target {
            Some(device) if self.last_query.elapsed() >= Duration::from_millis(250) => {
                // An unplugged output is a capture error. Do not rebind to another screen or the desktop.
                let outputs = crate::dxgi::list_outputs()?;
                let output = outputs
                    .iter()
                    .find(|out| out.device_name.eq_ignore_ascii_case(device))
                    .ok_or(CaptureError::NoOutput)?;
                self.last_query = Instant::now();
                output_region(output)
            }
            Some(_) => self.region,
            None => virtual_screen(),
        };
        let (ox, oy, w, h) = region;
        let (w, h) = (w & !1, h & !1);
        if (w, h) != self.size() {
            self.inner = None;
        }
        self.region = (ox, oy, w, h);
        if self.inner.is_none() {
            self.inner = Some(Inner::new((ox, oy), w, h)?);
        } else if let Some(inner) = self.inner.as_mut() {
            inner.origin = (ox, oy);
        }
        Ok(self.inner.as_mut().expect("刚建过"))
    }
}

fn output_region(output: &crate::dxgi::OutputInfo) -> (i32, i32, u32, u32) {
    (output.left, output.top, output.width, output.height)
}

impl Capture for GdiCapture {
    fn size(&self) -> (u32, u32) {
        (self.region.2, self.region.3)
    }

    fn next_frame(&mut self, _timeout_ms: u32) -> Result<Option<FrameData>, CaptureError> {
        let inner = self.ensure()?;
        let (w, h) = (inner.width, inner.height);
        inner.blit()?;
        let Some(mut bgra) = crate::try_frame_buffer(w as usize * h as usize * 4) else {
            return Err(CaptureError::Platform(
                "内存不足：无法分配一帧画面缓冲".into(),
            ));
        };
        inner.copy_rows(&mut bgra)?;
        // 奇数尺寸裁到偶数（NV12 要求），与 DXGI 后端保持同一约定。
        Ok(Some(FrameData::new(w, h, bgra).crop_to_even()))
    }

    fn backend(&self) -> &'static str {
        "gdi"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_fallback_preserves_target_bounds_not_virtual_desktop_size() {
        let target = crate::dxgi::OutputInfo {
            index: 1,
            device_name: "DISPLAY2".into(),
            width: 1921,
            height: 1081,
            left: -1921,
            top: 32,
            primary: false,
        };
        let capture = GdiCapture::for_output(&target);
        assert_eq!(capture.region, (-1921, 32, 1920, 1080));
        assert_eq!(capture.target.as_deref(), Some("DISPLAY2"));
    }

    /// 真机/CI 上有桌面就能跑；无头会话里 GetDC 也会成功（只是内容全黑），
    /// 所以这里只断言"能取到尺寸合法的一帧"，不断言内容。
    #[test]
    fn captures_a_frame_with_matching_dimensions() {
        let mut cap = match GdiCapture::new() {
            Ok(c) => c,
            Err(_) => return, // 没有交互式桌面时跳过，不让 CI 因环境失败
        };
        let (w, h) = cap.size();
        assert!(w >= 2 && h >= 2, "虚拟桌面尺寸异常: {w}x{h}");
        let frame = cap.next_frame(0).expect("BitBlt 不应失败").expect("应有帧");
        // 尺寸可能在这一刻刚好被系统改了（测试机上有虚拟显示器在动），
        // 只要求帧自身合法、偶数、且面积对得上，不要求等于构造时的尺寸。
        assert!(frame.width >= 2 && frame.height >= 2);
        assert_eq!(frame.width % 2, 0);
        assert_eq!(frame.height % 2, 0);
        frame.validate().unwrap();
        assert_eq!(frame.bgra.len(), (frame.width * frame.height * 4) as usize);
        assert!(frame.dirty.is_none(), "GDI 没有脏矩形信息");
    }
}
