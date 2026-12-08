//! 光标采集（位置 + 形状）。
//!
//! DXGI Desktop Duplication 的帧里不含光标：Windows 把光标画在合成器层，桌面复制拿到的是干净桌面，
//! 不补这一步控制端画面里根本没有鼠标。
//! 位置和形状分开取：位置每几十毫秒更新一次（桌面静止时光标仍在动），必须便宜；形状几乎不变，只在切换箭头/文本/手形时取一次。
//! 取形状走 `GetIconInfo` + `GetDIBits` 而不是 `DrawIconEx` 画到 DIB 上：后者在高 DPI 与单色光标上的透明度表现不稳定。

#![cfg(windows)]

use std::mem::size_of;

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorInfo, GetCursorPos, GetIconInfo, CURSORINFO, CURSOR_SHOWING, HCURSOR, ICONINFO,
};

/// 一份光标位图。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CursorShapeData {
    pub width: u32,
    pub height: u32,
    /// 热点（箭头尖）相对位图左上角的像素偏移。
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    /// BGRA8888，未预乘，长度 = width * height * 4。
    pub bgra: Vec<u8>,
}

/// 光标在屏幕坐标系里的位置（物理像素）。
pub fn cursor_position() -> Option<(i32, i32)> {
    let mut point = POINT::default();
    // SAFETY: GetCursorPos 只往我们提供的结构体里写坐标，失败返回错误码。
    unsafe { GetCursorPos(&mut point).ok()? };
    Some((point.x, point.y))
}

/// Read position, visibility and handle from the same Windows snapshot.
pub fn cursor_sample() -> Option<(i32, i32, bool, Option<u64>)> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    let showing = info.flags.0 & CURSOR_SHOWING.0 != 0;
    let token = (showing && !info.hCursor.is_invalid()).then_some(info.hCursor.0 as usize as u64);
    Some((info.ptScreenPos.x, info.ptScreenPos.y, showing, token))
}

/// 光标当前是否可见（拖动窗口、离开捕获画面、锁屏时可能不可见）。
pub fn cursor_visible() -> bool {
    cursor_sample().is_some_and(|(_, _, visible, _)| visible)
}

/// 取当前光标位图；取不到（隐藏、系统光标、权限不足）时返回 None。
pub fn current_cursor_shape() -> Option<CursorShapeData> {
    let mut info = CURSORINFO {
        cbSize: size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: 同 cursor_visible。
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
        return None;
    }
    shape_from_cursor(info.hCursor)
}

fn shape_from_cursor(cursor: HCURSOR) -> Option<CursorShapeData> {
    let mut icon = ICONINFO::default();
    // SAFETY: cursor 来自 GetCursorInfo，是有效句柄；GetIconInfo 会分配两个位图，
    // 所有权转给我们，必须在返回前 DeleteObject（见 free_icon_bitmaps）。
    unsafe { GetIconInfo(cursor.into(), &mut icon) }.ok()?;

    let has_color = !icon.hbmColor.is_invalid();
    let color_size = if has_color {
        bitmap_size(icon.hbmColor)
    } else {
        None
    };
    let mask_size = if icon.hbmMask.is_invalid() {
        None
    } else {
        bitmap_size(icon.hbmMask)
    };

    // 位图尺寸：彩色以彩色位图为准；单色光标只有掩码，而掩码高是光标高的两倍
    // （AND 掩码在上、XOR 掩码在下）。
    let (width, height, mask_is_double) = match (color_size, mask_size) {
        (Some((w, h)), _) if w > 0 && h > 0 => (w, h, false),
        (None, Some((w, h))) if w > 0 && h >= 2 => (w, h / 2, true),
        _ => {
            free_icon_bitmaps(&icon);
            return None;
        }
    };

    let color = if has_color {
        read_bitmap(icon.hbmColor, width, height)
    } else {
        None
    };
    let mask = if icon.hbmMask.is_invalid() {
        None
    } else {
        read_bitmap(icon.hbmMask, width, height * 2)
    };
    free_icon_bitmaps(&icon);

    let mut bgra = color.unwrap_or_else(|| vec![0u8; (width * height * 4) as usize]);
    apply_alpha(
        &mut bgra,
        mask.as_deref(),
        width,
        height,
        has_color,
        mask_is_double,
    );
    Some(CursorShapeData {
        width: width as u32,
        height: height as u32,
        hotspot_x: icon.xHotspot as i32,
        hotspot_y: icon.yHotspot as i32,
        bgra,
    })
}

/// 用掩码补上透明度（彩色光标带 alpha 时以 alpha 为准）。
/// 掩码语义（Win32）：AND=1 表示该像素透明；单色光标还要看下半张 XOR 掩码决定黑/白，AND=1/XOR=1 是反色，这里简化成白色。
fn apply_alpha(
    bgra: &mut [u8],
    mask: Option<&[u8]>,
    width: i32,
    height: i32,
    has_color: bool,
    mask_is_double: bool,
) {
    let has_alpha = has_color && bgra.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
    if has_alpha {
        return;
    }
    let Some(mask) = mask else {
        // 没有掩码又没 alpha：整块不透明，至少能看见光标在哪。
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        return;
    };
    let stride = (width * 4) as usize;
    for y in 0..height {
        for x in 0..width {
            let idx = y as usize * stride + x as usize * 4;
            let mask_idx = idx;
            let and_bit = mask.get(mask_idx).copied().unwrap_or(0) > 127;
            if and_bit {
                // AND=1：透明（单色光标里 AND=1、XOR=1 是反色，这里按可见处理）。
                let xor_set = if mask_is_double {
                    let xor_idx = ((y + height) as usize) * stride + x as usize * 4;
                    mask.get(xor_idx).copied().unwrap_or(0) > 127
                } else {
                    false
                };
                if !xor_set {
                    if idx + 3 < bgra.len() {
                        bgra[idx + 3] = 0;
                    }
                    continue;
                }
            }
            if idx + 3 < bgra.len() {
                if !has_color {
                    // 单色光标：XOR=1 画白，否则画黑。
                    let xor_set = if mask_is_double {
                        let xor_idx = ((y + height) as usize) * stride + x as usize * 4;
                        mask.get(xor_idx).copied().unwrap_or(0) > 127
                    } else {
                        true
                    };
                    let value = if xor_set { 255u8 } else { 0u8 };
                    bgra[idx] = value;
                    bgra[idx + 1] = value;
                    bgra[idx + 2] = value;
                }
                bgra[idx + 3] = 255;
            }
        }
    }
}

fn bitmap_size(hbm: HBITMAP) -> Option<(i32, i32)> {
    let mut bitmap = BITMAP::default();
    // SAFETY: bitmap 是我们栈上的结构体，GetObjectW 只按 sizeof(BITMAP) 写入。
    let got = unsafe {
        GetObjectW(
            hbm.into(),
            size_of::<BITMAP>() as i32,
            Some((&mut bitmap as *mut BITMAP).cast()),
        )
    };
    if got == 0 {
        return None;
    }
    Some((bitmap.bmWidth, bitmap.bmHeight.abs()))
}

fn read_bitmap(hbm: HBITMAP, width: i32, height: i32) -> Option<Vec<u8>> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let mut info = BITMAPINFO::default();
    info.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    info.bmiHeader.biWidth = width;
    // 负高度 = 自上而下，和我们对外约定的行序一致（省掉一次翻转）。
    info.bmiHeader.biHeight = -height;
    info.bmiHeader.biPlanes = 1;
    info.bmiHeader.biBitCount = 32;
    info.bmiHeader.biCompression = BI_RGB.0;

    let mut buffer = vec![0u8; (width * height * 4) as usize];
    // SAFETY: info 描述的尺寸与 buffer 长度一致，buffer 在整个调用期间有效。
    let dc = unsafe { GetDC(Some(HWND::default())) };
    let lines = unsafe {
        GetDIBits(
            dc,
            hbm,
            0,
            height as u32,
            Some(buffer.as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        )
    };
    // SAFETY: dc 来自 GetDC，必须成对释放。
    unsafe { ReleaseDC(Some(HWND::default()), dc) };
    if lines == 0 {
        return None;
    }
    Some(buffer)
}

fn free_icon_bitmaps(icon: &ICONINFO) {
    // SAFETY: ICONINFO 里的两个位图由 GetIconInfo 分配，我们负责释放一次。
    unsafe {
        if !icon.hbmColor.is_invalid() {
            let _ = DeleteObject(icon.hbmColor.into());
        }
        if !icon.hbmMask.is_invalid() {
            let _ = DeleteObject(icon.hbmMask.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机诊断：打印光标位置、可见性与位图概况。
    /// 标成 ignore 不进默认测试集：它依赖当前桌面状态（锁屏、无鼠标环境结果都不同），需要时手动跑（--ignored --nocapture）。
    #[test]
    #[ignore]
    fn probe_cursor() {
        println!("position: {:?}", cursor_position());
        println!("visible: {}", cursor_visible());
        match current_cursor_shape() {
            Some(shape) => {
                let opaque = shape
                    .bgra
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[3] != 0)
                    .count();
                println!(
                    "shape: {}x{} hotspot=({}, {}) bytes={} opaque_px={}",
                    shape.width,
                    shape.height,
                    shape.hotspot_x,
                    shape.hotspot_y,
                    shape.bgra.len(),
                    opaque
                );
            }
            None => println!("shape: none"),
        }
    }
}
