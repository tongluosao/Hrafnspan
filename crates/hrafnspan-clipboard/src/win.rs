//! Windows 剪贴板实现（Win32 剪贴板 API）。
//!
//! 用法很窄（只读写 CF_UNICODETEXT），自己写能省掉一个依赖，也便于把「被占用就重试」写清楚。

use std::ptr;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

use crate::{Clipboard, ClipboardError, ImageData, OPEN_RETRIES, OPEN_RETRY_DELAY};

/// 剪贴板文本格式编号（CF_UNICODETEXT = 13），统一在这里做一次 u16 → u32 的转换。
const CF_UNICODETEXT_U32: u32 = CF_UNICODETEXT.0 as u32;
/// CF_DIB = 8：自带 BITMAPINFOHEADER 的裸位图，绝大多数 Windows 程序都认这个格式。
const CF_DIB_FORMAT: u32 = 8;
/// CF_DIBV5 = 17：带 BITMAPV5HEADER，部分程序（含一些截图工具）只写这个。
const CF_DIBV5_FORMAT: u32 = 17;
/// CF_HDROP = 15：文件列表（真正的负载是一条 DROPFILES 结构 + 一串 UTF-16 路径）。
const CF_HDROP_FORMAT: u32 = 15;
/// DROPFILES 结构（shellapi.h 定义，windows crate 不导出，按 ABI 手写）。
/// 布局：pFiles(u32 偏移) + pt(两个 i32) + fNC(i32) + fWide(i32) = 20 字节；fWide = 1 表示路径是 UTF-16。
#[repr(C)]
#[derive(Clone, Copy)]
struct DropFiles {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

const DROPFILES_LEN: usize = std::mem::size_of::<DropFiles>();

/// 真实系统剪贴板。
#[derive(Debug, Default)]
pub struct WindowsClipboard;

impl WindowsClipboard {
    pub fn new() -> Result<Self, ClipboardError> {
        let cb = Self;
        // 先探一次：既验证 API 可用，也把"被占用"尽早暴露出来。
        cb.get_text().map(|_| cb)
    }

    /// 打开剪贴板，失败时短暂重试。返回的守卫在 Drop 时关闭。
    fn open(&self) -> Result<ClipboardGuard, ClipboardError> {
        for _ in 0..OPEN_RETRIES {
            // SAFETY: OpenClipboard 只接受可选窗口句柄，传 None 表示由当前任务打开。
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(ClipboardGuard);
            }
            std::thread::sleep(OPEN_RETRY_DELAY);
        }
        Err(ClipboardError::Busy)
    }
}

/// 打开剪贴板的作用域守卫：确保任何错误路径都会 CloseClipboard。
struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: 只有成功 OpenClipboard 后才会构造本守卫，因此这里关闭是配对的。
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

impl WindowsClipboard {
    /// 按指定格式把剪贴板里的全局内存整块读出来。
    fn read_format(&self, format: u32) -> Result<Option<Vec<u8>>, ClipboardError> {
        // SAFETY: 已持有剪贴板锁，句柄在使用期间有效。
        let handle: HANDLE = match unsafe { GetClipboardData(format) } {
            Ok(h) if !h.is_invalid() => h,
            _ => return Ok(None),
        };
        let hglobal = HGLOBAL(handle.0);
        // SAFETY: hglobal 由 GetClipboardData 返回，剪贴板锁在手时有效。
        let locked = unsafe { GlobalLock(hglobal) };
        let bytes = unsafe { GlobalSize(hglobal) };
        if locked.is_null() || bytes == 0 {
            // SAFETY: 与上面的 GlobalLock 配对。
            unsafe {
                let _ = GlobalUnlock(hglobal);
            }
            return Ok(None);
        }
        // SAFETY: locked 指向 bytes 字节的分配块，复制到自有 Vec 后立刻解锁。
        let data = unsafe { std::slice::from_raw_parts(locked as *const u8, bytes) }.to_vec();
        // SAFETY: 与上面的 GlobalLock 配对。
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        Ok(Some(data))
    }
}

impl Clipboard for WindowsClipboard {
    fn sequence(&self) -> u32 {
        // SAFETY: 无参数只读查询，任何线程可调用。
        unsafe { GetClipboardSequenceNumber() }
    }

    fn get_text(&self) -> Result<Option<String>, ClipboardError> {
        let _guard = self.open()?;
        // SAFETY: 已持有剪贴板锁，句柄在使用期间有效。
        let handle: HANDLE = match unsafe { GetClipboardData(CF_UNICODETEXT_U32) } {
            Ok(h) if !h.is_invalid() => h,
            // 剪贴板里没有文本（或格式不支持）不是错误，返回 None 即可。
            _ => return Ok(None),
        };
        let hglobal = HGLOBAL(handle.0);

        // SAFETY: hglobal 由 GetClipboardData 返回，剪贴板锁在手时有效。
        let locked = unsafe { GlobalLock(hglobal) };
        let bytes = unsafe { GlobalSize(hglobal) };
        if locked.is_null() || bytes < 2 {
            // SAFETY: 与上面的 GlobalLock 配对。
            unsafe {
                let _ = GlobalUnlock(hglobal);
            }
            return Ok(None);
        }

        let units = bytes / 2;
        // SAFETY: 剪贴板文本按 UTF-16 存储，长度为 GlobalSize 字节数 / 2；
        // 找到 NUL 就停，避免把分配块里的垃圾读进来。
        let text = unsafe {
            let slice = std::slice::from_raw_parts(locked as *const u16, units);
            let end = slice.iter().position(|&u| u == 0).unwrap_or(units);
            String::from_utf16_lossy(&slice[..end])
        };
        // SAFETY: 与上面的 GlobalLock 配对。
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        Ok(Some(text))
    }

    fn set_text(&mut self, text: &str) -> Result<(), ClipboardError> {
        let _guard = self.open()?;
        // SAFETY: 已持有剪贴板锁；清空是写入前的必要步骤。
        unsafe { EmptyClipboard() }
            .map_err(|e| ClipboardError::Platform(format!("EmptyClipboard 失败: {e}")))?;

        let units: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = units.len() * std::mem::size_of::<u16>();
        // SAFETY: 申请可移动全局内存，大小按 UTF-16 单元计算；失败返回 Err。
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes) }
            .map_err(|e| ClipboardError::Platform(format!("GlobalAlloc 失败: {e}")))?;

        // SAFETY: 句柄刚分配、尺寸为 bytes，写入 units 正好填满。
        let dst = unsafe { GlobalLock(hglobal) };
        if dst.is_null() {
            // SAFETY: 分配成功但锁定失败，所有权仍在调用方，必须释放。
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(ClipboardError::Platform("GlobalLock 返回空指针".into()));
        }
        unsafe {
            ptr::copy_nonoverlapping(units.as_ptr(), dst as *mut u16, units.len());
            let _ = GlobalUnlock(hglobal);
        }

        // SAFETY: 成功后所有权转移给剪贴板，本函数不再释放该句柄。
        match unsafe { SetClipboardData(CF_UNICODETEXT_U32, Some(HANDLE(hglobal.0))) } {
            Ok(_) => Ok(()),
            Err(e) => {
                // 失败时所有权仍在调用方，必须自己释放，否则每次失败都泄漏一块内存。
                unsafe {
                    let _ = GlobalFree(Some(hglobal));
                }
                Err(ClipboardError::Platform(format!(
                    "SetClipboardData 失败: {e}"
                )))
            }
        }
    }

    fn get_image(&self) -> Result<Option<ImageData>, ClipboardError> {
        let _guard = self.open()?;
        // 优先 CF_DIB：它是 24/32 位 BI_RGB 的常见形式，解析最稳；
        // 拿不到再试 CF_DIBV5（部分截图工具只写这个）。
        if let Some(dib) = self.read_format(CF_DIB_FORMAT)? {
            match crate::dib::dib_to_bgra(&dib) {
                Ok(image) => return Ok(Some(image)),
                Err(err) => tracing::debug!(error = %err, "CF_DIB 解析失败，改试 CF_DIBV5"),
            }
        }
        if let Some(dib) = self.read_format(CF_DIBV5_FORMAT)? {
            match crate::dib::dib_to_bgra(&dib) {
                Ok(image) => return Ok(Some(image)),
                Err(err) => tracing::debug!(error = %err, "CF_DIBV5 解析失败"),
            }
        }
        Ok(None)
    }

    fn set_image(&mut self, image: &ImageData) -> Result<(), ClipboardError> {
        let dib = crate::dib::bgra_to_dib(image)?;
        let _guard = self.open()?;
        // SAFETY: 已持有剪贴板锁。
        unsafe { EmptyClipboard() }
            .map_err(|e| ClipboardError::Platform(format!("EmptyClipboard 失败: {e}")))?;
        // SAFETY: 申请可移动全局内存，大小等于 DIB 字节数。
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, dib.len()) }
            .map_err(|e| ClipboardError::Platform(format!("GlobalAlloc 失败: {e}")))?;
        // SAFETY: 句柄刚分配、尺寸为 dib.len()，写入正好填满。
        let dst = unsafe { GlobalLock(hglobal) };
        if dst.is_null() {
            // SAFETY: 所有权仍在调用方，必须释放。
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(ClipboardError::Platform("GlobalLock 返回空指针".into()));
        }
        // SAFETY: dst 指向 dib.len() 字节可写内存。
        unsafe {
            ptr::copy_nonoverlapping(dib.as_ptr(), dst as *mut u8, dib.len());
            let _ = GlobalUnlock(hglobal);
        }
        // SAFETY: 成功后所有权转移给剪贴板，不能再释放。
        match unsafe { SetClipboardData(CF_DIB_FORMAT, Some(HANDLE(hglobal.0))) } {
            Ok(_) => Ok(()),
            Err(e) => {
                // SAFETY: 失败时所有权仍在调用方。
                unsafe {
                    let _ = GlobalFree(Some(hglobal));
                }
                Err(ClipboardError::Platform(format!(
                    "SetClipboardData(CF_DIB) 失败: {e}"
                )))
            }
        }
    }

    fn get_files(&self) -> Result<Option<Vec<std::path::PathBuf>>, ClipboardError> {
        let _guard = self.open()?;
        // SAFETY: 已持有剪贴板锁，句柄在使用期间有效。
        let handle: HANDLE = match unsafe { GetClipboardData(CF_HDROP_FORMAT) } {
            Ok(h) if !h.is_invalid() => h,
            // 剪贴板里没有文件列表不是错误。
            _ => return Ok(None),
        };
        let hdrop = HDROP(handle.0);
        // ifile = 0xFFFF_FFFF 是特殊值：返回"有几个文件"，不取名字。
        // SAFETY: hdrop 来自 GetClipboardData，剪贴板锁在手时有效；查询数量不写缓冲区。
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
        if count == 0 {
            return Ok(None);
        }
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            // 先问长度（不含结尾 NUL），再按长度分配：固定 260 会在长路径上截断。
            // SAFETY: 同上，只查询长度。
            let need = unsafe { DragQueryFileW(hdrop, index, None) };
            if need == 0 {
                continue;
            }
            let mut buf = vec![0u16; need as usize + 1];
            // SAFETY: buf 长度大于 need，函数只写 need 个字符加结尾 NUL。
            let written = unsafe { DragQueryFileW(hdrop, index, Some(&mut buf)) };
            if written == 0 {
                continue;
            }
            buf.truncate(written as usize);
            paths.push(std::path::PathBuf::from(String::from_utf16_lossy(&buf)));
        }
        if paths.is_empty() {
            return Ok(None);
        }
        Ok(Some(paths))
    }

    fn set_files(&mut self, paths: &[std::path::PathBuf]) -> Result<(), ClipboardError> {
        if paths.is_empty() {
            return Err(ClipboardError::Unsupported("文件列表为空"));
        }
        // 先把负载拼好再打开剪贴板：拼接与编码是纯内存操作，
        // 在持有剪贴板锁时做这些只会让本来就在抢锁的程序多等一次。
        let header = DropFiles {
            p_files: DROPFILES_LEN as u32,
            pt_x: 0,
            pt_y: 0,
            f_nc: 0,
            f_wide: 1,
        };
        let mut buf: Vec<u8> = Vec::new();
        // SAFETY: DropFiles 是 #[repr(C)] 的纯 POD，按字节切片读它是安全的。
        buf.extend_from_slice(unsafe {
            std::slice::from_raw_parts(&header as *const DropFiles as *const u8, DROPFILES_LEN)
        });
        for path in paths {
            for unit in path.to_string_lossy().encode_utf16() {
                buf.extend_from_slice(&unit.to_le_bytes());
            }
            buf.extend_from_slice(&0u16.to_le_bytes());
        }
        // 整个列表以双 NUL 结束：Shell 文档要求，缺了它有些程序会把最后一个名字读飞。
        buf.extend_from_slice(&0u16.to_le_bytes());

        let _guard = self.open()?;
        // SAFETY: 已持有剪贴板锁；清空是写入前的必要步骤。
        unsafe { EmptyClipboard() }
            .map_err(|e| ClipboardError::Platform(format!("EmptyClipboard 失败: {e}")))?;
        // SAFETY: 申请可移动全局内存，大小按拼好的字节数。
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, buf.len()) }
            .map_err(|e| ClipboardError::Platform(format!("GlobalAlloc 失败: {e}")))?;
        // SAFETY: 句柄刚分配、尺寸为 buf.len()，一次写满。
        let dst = unsafe { GlobalLock(hglobal) };
        if dst.is_null() {
            // SAFETY: 锁定失败时所有权仍在调用方，必须释放。
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(ClipboardError::Platform("GlobalLock 返回空指针".into()));
        }
        // SAFETY: dst 指向 buf.len() 字节的可写内存。
        unsafe {
            ptr::copy_nonoverlapping(buf.as_ptr(), dst as *mut u8, buf.len());
            let _ = GlobalUnlock(hglobal);
        }
        // SAFETY: 成功后所有权转移给剪贴板，本函数不再释放。
        match unsafe { SetClipboardData(CF_HDROP_FORMAT, Some(HANDLE(hglobal.0))) } {
            Ok(_) => Ok(()),
            Err(e) => {
                // SAFETY: 失败时所有权仍在调用方，必须自己释放。
                unsafe {
                    let _ = GlobalFree(Some(hglobal));
                }
                Err(ClipboardError::Platform(format!(
                    "SetClipboardData(CF_HDROP) 失败: {e}"
                )))
            }
        }
    }

    fn name(&self) -> &'static str {
        "win32"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机往返：写一张图进系统剪贴板再读回来，逐像素比对。
    /// 默认 ignore：会覆盖用户当前剪贴板，需手动 --ignored 运行。
    #[test]
    #[ignore]
    fn probe_image_roundtrip() {
        let mut clipboard = WindowsClipboard::new().expect("打开剪贴板失败");
        let width = 4u32;
        let height = 3u32;
        let mut bgra = Vec::new();
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&[(x * 60) as u8, (y * 80) as u8, 200, 255]);
            }
        }
        let image = ImageData::new(width, height, bgra).expect("构造图片失败");
        clipboard.set_image(&image).expect("写剪贴板失败");
        let back = clipboard
            .get_image()
            .expect("读剪贴板失败")
            .expect("剪贴板里没有图片");
        assert_eq!(back, image, "剪贴板图片往返必须逐像素一致");
        println!(
            "剪贴板图片往返成功: {}x{} {} 字节",
            back.width,
            back.height,
            back.bytes()
        );
    }

    /// 真机往返：把两个真实文件路径写进剪贴板再读回来比对。
    /// 默认 ignore：覆盖用户剪贴板；路径必须真实存在，否则资源管理器粘贴时失败。
    #[test]
    #[ignore]
    fn probe_files_roundtrip() {
        let mut clipboard = WindowsClipboard::new().expect("打开剪贴板失败");
        let dir = std::env::temp_dir().join("hrafnspan-clipboard-files");
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        let first = dir.join("alpha.txt");
        let second = dir.join("beta 中文.dat");
        std::fs::write(&first, b"a").expect("写临时文件失败");
        std::fs::write(&second, b"b").expect("写临时文件失败");
        let paths = vec![first.clone(), second.clone()];
        clipboard.set_files(&paths).expect("写文件列表失败");
        let back = clipboard
            .get_files()
            .expect("读文件列表失败")
            .expect("剪贴板里没有文件列表");
        assert_eq!(back, paths, "文件列表往返必须逐条一致（含中文与空格）");
        println!("剪贴板文件列表往返成功: {} 条", back.len());
        // 收尾：把剪贴板还原成文本，别让用户复制东西时粘出一堆临时路径。
        let _ = clipboard.set_text("hrafnspan clipboard files test");
    }
}
