//! 采一帧安全桌面：先试 DXGI 桌面复制，失败退 GDI BitBlt。
//! 退化时把 DXGI 的原始错误写进日志，验收报告要能读到「因 X 走 GDI 路径」。

use anyhow::{anyhow, Result};
use hrafnspan_capture::Capture;

/// 一帧画面（BGRA，stride 可能大于 width*4）。
pub struct Shot {
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub bgra: Vec<u8>,
    /// "dxgi" / "gdi"。
    pub backend: &'static str,
    /// 退化路径上记录 DXGI 的原始错误，正常路径为 None。
    pub fallback_reason: Option<String>,
}

impl Shot {
    /// 像素是否为全黑/全零。安全桌面采集"成功但全黑"是最常见的假成功，
    /// 验收时用它把"接口返回了"与"真的看见了内容"分开。
    pub fn is_blank(&self) -> bool {
        self.bgra.iter().all(|b| *b == 0)
    }
}

pub fn grab(timeout_ms: u32) -> Result<Shot> {
    match grab_dxgi(timeout_ms) {
        Ok(shot) => Ok(shot),
        Err(dxgi_err) => match grab_gdi() {
            Ok(mut shot) => {
                shot.fallback_reason = Some(format!("{dxgi_err}"));
                Ok(shot)
            }
            Err(gdi_err) => Err(anyhow!(
                "DXGI 失败：{dxgi_err}；GDI BitBlt 也失败：{gdi_err}"
            )),
        },
    }
}

fn grab_dxgi(timeout_ms: u32) -> Result<Shot> {
    let mut capture = hrafnspan_capture::dxgi::DxgiCapture::new(0)
        .map_err(|e| anyhow!("DxgiCapture::new(0) 失败：{e}"))?;
    // 桌面刚切过去时第一帧常常是空帧（驱动还没建好复制表面），多等几轮。
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(u64::from(timeout_ms.max(500)));
    loop {
        match capture.next_frame(500) {
            Ok(Some(frame)) => {
                return Ok(Shot {
                    width: frame.width,
                    height: frame.height,
                    stride: frame.stride,
                    bgra: frame.bgra,
                    backend: "dxgi",
                    fallback_reason: None,
                });
            }
            Ok(None) => {
                // DXGI 桌面复制只在画面变化时给帧：静止桌面（含 consent.exe 还没画完的）会一直
                // WAIT_TIMEOUT，单帧证据等更久也拿不到，超时后必须老实退 GDI。
                if std::time::Instant::now() >= deadline {
                    return Err(anyhow!(
                        "DXGI 在 {timeout_ms} ms 内没有给出帧（桌面无变化时复制接口不产帧）"
                    ));
                }
            }
            Err(e) => return Err(anyhow!("DXGI 取帧失败：{e}")),
        }
    }
}

fn grab_gdi() -> Result<Shot> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDeviceCaps,
        ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
        HORZRES, SRCCOPY, VERTRES,
    };

    // SAFETY: 每个 GDI 对象都在同一作用域内成对释放；位图指针只在选入 DC 之后读取，
    // 且长度由 GetDeviceCaps 给出的宽高决定，不会越界。
    unsafe {
        let screen = GetDC(Some(HWND::default()));
        if screen.is_invalid() {
            return Err(anyhow!("GetDC(NULL) 返回空句柄"));
        }
        let width = GetDeviceCaps(Some(screen), HORZRES);
        let height = GetDeviceCaps(Some(screen), VERTRES);
        if width <= 0 || height <= 0 {
            let _ = ReleaseDC(Some(HWND::default()), screen);
            return Err(anyhow!("GetDeviceCaps 给出非法尺寸：{width}x{height}"));
        }

        let mem = CreateCompatibleDC(Some(screen));
        if mem.is_invalid() {
            let _ = ReleaseDC(Some(HWND::default()), screen);
            return Err(anyhow!("CreateCompatibleDC 返回空句柄"));
        }

        // 负高度 = 自上而下：PNG 的行序就是自上而下，不用再翻转一次。
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let bitmap = match CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) => bitmap,
            Err(e) => {
                let _ = DeleteDC(mem);
                let _ = ReleaseDC(Some(HWND::default()), screen);
                return Err(anyhow!("CreateDIBSection 失败：{e}"));
            }
        };
        let old = SelectObject(mem, HGDIOBJ(bitmap.0));
        let blitted = BitBlt(mem, 0, 0, width, height, Some(screen), 0, 0, SRCCOPY);
        let pixels = if blitted.is_ok() && !bits.is_null() {
            Some(
                std::slice::from_raw_parts(bits as *const u8, width as usize * height as usize * 4)
                    .to_vec(),
            )
        } else {
            None
        };
        let _ = SelectObject(mem, old);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(Some(HWND::default()), screen);

        let bgra = pixels.ok_or_else(|| anyhow!("BitBlt 失败：{blitted:?}"))?;
        Ok(Shot {
            width: width as u32,
            height: height as u32,
            stride: width as usize * 4,
            bgra,
            backend: "gdi",
            fallback_reason: None,
        })
    }
}
