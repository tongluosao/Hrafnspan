//! 呈现窗口（GDI 双缓冲）：解码输出已在 CPU 上是 BGRA，StretchDIBits 足够，接口留待将来换 D3D11 swapchain。
//!
//! 每帧先画到后备 DIB 再 BitBlt 到窗口：不闪烁，且后备 DIB 就是「窗口当前画面」，自动化验证可直接写成 BMP。
//! 窗口以 WS_EX_NOACTIVATE + SW_SHOWNOACTIVATE 创建，不抢焦点、不进前台；--present-frames 限帧后自动关闭。

#![cfg(windows)]

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Mutex, OnceLock};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleDC, CreateDIBSection, CreateSolidBrush, DeleteDC,
    DeleteObject, EndPaint, GetDC, GetDeviceCaps, ReleaseDC, SelectObject, SetBrushOrgEx,
    SetStretchBltMode, StretchDIBits, UpdateWindow, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
    COLORONCOLOR, DIB_RGB_COLORS, HALFTONE, HDC, HGDIOBJ, HORZRES, PAINTSTRUCT, SRCCOPY, VERTRES,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    IsWindowVisible, LoadCursorW, PeekMessageW, PostQuitMessage, RegisterClassW, ShowWindow,
    TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, IDC_ARROW, MSG, PM_REMOVE, SW_SHOW,
    SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_PAINT, WM_QUIT,
    WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_EX_NOACTIVATE,
    WS_OVERLAPPEDWINDOW, WS_VISIBLE,
};

use hrafnspan_client::write_bmp;

const CLASS_NAME: &str = "HrafnspanViewerWindow";

/// 交互模式下窗口里捕获到的原始输入。
///
/// 坐标是**窗口客户区**像素，映射到被控端桌面是 viewer 的业务知识，呈现层不该猜。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowInput {
    Move {
        x: i32,
        y: i32,
    },
    Button {
        down: bool,
        button: u8,
        x: i32,
        y: i32,
    },
    Wheel {
        delta: i16,
        x: i32,
        y: i32,
    },
    Key {
        down: bool,
        vk: u16,
        scan: u16,
        extended: bool,
    },
}

/// 队列上限：输入事件是"可丢的实时信号"，积压只会让画面操作对不上手，不如丢老的。
const MAX_QUEUED_INPUT: usize = 512;

/// 是否处于交互模式。窗口过程是自由函数，拿不到 Presenter，只能走进程级状态。
static INTERACTIVE: AtomicBool = AtomicBool::new(false);

/// 最近一次鼠标客户区位置，打包成 (x << 32) | y。
///
/// 滚轮消息只带**屏幕**坐标，换成客户区要 ScreenToClient；这里复用最近一次移动事件的客户区坐标（滚轮必然发生在指针位置）。
static LAST_POS: AtomicI64 = AtomicI64::new(0);

fn store_pos(x: i32, y: i32) {
    LAST_POS.store(((x as i64) << 32) | (y as u32 as i64), Ordering::Relaxed);
}

fn load_pos() -> (i32, i32) {
    let v = LAST_POS.load(Ordering::Relaxed);
    ((v >> 32) as i32, v as u32 as i32)
}

fn input_queue() -> &'static Mutex<VecDeque<WindowInput>> {
    static QUEUE: OnceLock<Mutex<VecDeque<WindowInput>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(VecDeque::new()))
}

fn push_input(ev: WindowInput) {
    if !INTERACTIVE.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(mut q) = input_queue().lock() {
        if q.len() >= MAX_QUEUED_INPUT {
            q.pop_front();
        }
        q.push_back(ev);
    }
}

/// 客户区坐标 → 被控端桌面坐标：按同一个显示比例反算，远端尺寸未知（0）时原样返回，越界不报错。
pub fn map_to_remote(
    x: i32,
    y: i32,
    client_w: i32,
    client_h: i32,
    remote_w: u32,
    remote_h: u32,
) -> (i32, i32) {
    if client_w <= 0 || client_h <= 0 || remote_w == 0 || remote_h == 0 {
        return (x, y);
    }
    let rx = (x as i64 * remote_w as i64 / client_w as i64) as i32;
    let ry = (y as i64 * remote_h as i64 / client_h as i64) as i32;
    (
        rx.clamp(0, remote_w as i32 - 1),
        ry.clamp(0, remote_h as i32 - 1),
    )
}

/// 从 lparam 取出客户区坐标（低 16 位 x、高 16 位 y，均有符号）。
fn client_point(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// 窗口过程：只处理"要不要退出"与重绘，不做业务。
unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CLOSE | WM_DESTROY => {
            // SAFETY: hwnd 由系统传入，DestroyWindow 是标准处理；销毁会再触发 WM_DESTROY。
            unsafe {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_KEYDOWN if wparam.0 == 0x1B => {
            // ESC 退出
            unsafe {
                let _ = DestroyWindow(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_point(lparam);
            store_pos(x, y);
            push_input(WindowInput::Move { x, y });
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let (x, y) = client_point(lparam);
            let button = match msg {
                WM_LBUTTONDOWN => 0,
                WM_RBUTTONDOWN => 1,
                _ => 2,
            };
            push_input(WindowInput::Button {
                down: true,
                button,
                x,
                y,
            });
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP => {
            let (x, y) = client_point(lparam);
            let button = match msg {
                WM_LBUTTONUP => 0,
                WM_RBUTTONUP => 1,
                _ => 2,
            };
            push_input(WindowInput::Button {
                down: false,
                button,
                x,
                y,
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            // wparam 高 16 位是带符号的滚动量（120 的倍数）；坐标用最近一次鼠标位置。
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            let (x, y) = load_pos();
            push_input(WindowInput::Wheel { delta, x, y });
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let vk = (wparam.0 & 0xFFFF) as u16;
            let scan = ((lparam.0 >> 16) & 0xFF) as u16;
            let extended = (lparam.0 >> 24) & 1 != 0;
            push_input(WindowInput::Key {
                down,
                vk,
                scan,
                extended,
            });
            LRESULT(0)
        }
        WM_PAINT => {
            // 画面由 present 直接 Blt 到窗口，这里只需完成 BeginPaint/EndPaint 配对，
            // 否则 Windows 会认为窗口仍然无效，持续发 WM_PAINT。
            // SAFETY: 标准配对调用。
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                let _ = EndPaint(hwnd, &ps);
                let _ = hdc;
            }
            LRESULT(0)
        }
        _ => {
            // SAFETY: 默认处理
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// 呈现器：窗口 + 后备 DIB。
pub struct Presenter {
    hwnd: HWND,
    /// 兼容 DC，只用来承载 dib 并作为 StretchDIBits 的目标。
    mem_dc: HDC,
    /// 32bpp 自上而下 DIB，其像素即"窗口当前画面"。
    dib: HGDIOBJ,
    /// DIB 像素指针，由 CreateDIBSection 返回，生命周期与 dib 一致。
    bits: *mut c_void,
    /// 窗口客户区尺寸（像素）。
    width: i32,
    height: i32,
    frames: u64,
    /// 是否用 COLORONCOLOR（快速丢像素）替代 HALFTONE（高质量重采样）：4K → 1536x864 的 HALFTONE 单帧约 28 ms，吃掉整个帧预算。
    fast: bool,
}

// SAFETY: 结构体只保存窗口句柄与 GDI 句柄，且这些句柄只能在本线程使用；
// 这里不实现 Sync，若将来跨线程呈现必须重新设计（GDI 句柄不能跨线程共享）。
unsafe impl Send for Presenter {}

impl Presenter {
    /// 创建窗口：尺寸按屏幕可用区域的 80% 限制；默认**不激活**（不抢焦点，适合无人值守/自动化验证）。
    pub fn new(width: u32, height: u32, title: &str) -> Result<Self, String> {
        Self::new_with(width, height, title, false)
    }

    /// 创建可交互窗口：允许获得焦点，并开始把键鼠事件排进队列（只有交互模式才抢焦点）。
    pub fn new_interactive(width: u32, height: u32, title: &str) -> Result<Self, String> {
        let p = Self::new_with(width, height, title, true)?;
        INTERACTIVE.store(true, Ordering::Relaxed);
        Ok(p)
    }

    fn new_with(width: u32, height: u32, title: &str, interactive: bool) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("帧尺寸不能为零".into());
        }
        let (sw, sh) = screen_size();
        let max_w = (sw as f64 * 0.8).max(160.0);
        let max_h = (sh as f64 * 0.8).max(120.0);
        let scale = (max_w / width as f64).min(max_h / height as f64).min(1.0);
        let cw = ((width as f64 * scale) as i32).max(160);
        let ch = ((height as f64 * scale) as i32).max(120);

        let title_wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let class_name: Vec<u16> = CLASS_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: 注册窗口类；GetModuleHandleW(None) 取本进程模块句柄，失败返回错误。
        unsafe {
            let hmodule = GetModuleHandleW(None).map_err(|e| e.to_string())?;
            let hinstance: HINSTANCE = hmodule.into();

            let wc = WNDCLASSW {
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wnd_proc),
                hInstance: hinstance,
                hCursor: LoadCursorW(None, IDC_ARROW).map_err(|e| e.to_string())?,
                hbrBackground: CreateSolidBrush(COLORREF(0x0000_0000)),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                return Err("RegisterClassW 失败".into());
            }

            let style = WS_OVERLAPPEDWINDOW;
            // 交互模式允许激活（键盘事件只发给前台窗口）；非交互模式不抢焦点。
            let ex_style = if interactive {
                WINDOW_EX_STYLE(0)
            } else {
                WS_EX_NOACTIVATE
            };
            let mut rect = RECT {
                left: 0,
                top: 0,
                right: cw,
                bottom: ch,
            };
            let _ = AdjustWindowRectEx(&mut rect, style, false, ex_style);
            let (ww, wh) = (rect.right - rect.left, rect.bottom - rect.top);

            let hwnd = CreateWindowExW(
                ex_style,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                style | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                ww,
                wh,
                None,
                None,
                Some(hinstance),
                None,
            )
            .map_err(|e| format!("CreateWindowExW 失败: {e}"))?;

            // 交互模式正常显示（用户点一下才拿焦点）；非交互模式不抢焦点地显示
            let _ = if interactive {
                ShowWindow(hwnd, SW_SHOW)
            } else {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE)
            };
            let _ = UpdateWindow(hwnd);

            let screen_dc = GetDC(None);
            if screen_dc.is_invalid() {
                let _ = DestroyWindow(hwnd);
                return Err("GetDC(screen) 失败".into());
            }
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            ReleaseDC(None, screen_dc);
            if mem_dc.is_invalid() {
                let _ = DestroyWindow(hwnd);
                return Err("CreateCompatibleDC 失败".into());
            }

            let (dib, bits) = match create_backbuffer(mem_dc, cw, ch) {
                Ok(v) => v,
                Err(e) => {
                    let _ = DeleteDC(mem_dc);
                    let _ = DestroyWindow(hwnd);
                    return Err(e);
                }
            };

            Ok(Self {
                hwnd,
                mem_dc,
                dib,
                bits,
                width: cw,
                height: ch,
                frames: 0,
                fast: false,
            })
        }
    }

    /// 切换缩放方式：true = 用 COLORONCOLOR 换速度（丢像素），false = HALFTONE（默认，细腻）。
    pub fn set_fast(&mut self, fast: bool) {
        self.fast = fast;
    }

    /// 把一帧画到窗口。帧尺寸与窗口不一致时由 StretchDIBits 缩放。
    pub fn present(&mut self, width: u32, height: u32, bgra: &[u8]) -> Result<(), String> {
        let need = width as usize * height as usize * 4;
        if width == 0 || height == 0 || bgra.len() < need {
            return Err(format!(
                "像素数据不足: {} < {need} ({width}x{height})",
                bgra.len()
            ));
        }

        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width as i32,
                biHeight: -(height as i32), // 负高度 = 自上而下，与解码输出一致
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };

        // SAFETY: hwnd / mem_dc / dib 都在结构体生命周期内有效；bgra 与 bmi 在调用期间有效。
        unsafe {
            SetStretchBltMode(self.mem_dc, if self.fast { COLORONCOLOR } else { HALFTONE });
            let _ = SetBrushOrgEx(self.mem_dc, 0, 0, None);
            let lines = StretchDIBits(
                self.mem_dc,
                0,
                0,
                self.width,
                self.height,
                0,
                0,
                width as i32,
                height as i32,
                Some(bgra.as_ptr() as *const c_void),
                &bmi,
                DIB_RGB_COLORS,
                SRCCOPY,
            );
            if lines == 0 {
                return Err("StretchDIBits 失败".into());
            }

            let wnd_dc = GetDC(Some(self.hwnd));
            if wnd_dc.is_invalid() {
                return Err("GetDC(window) 失败".into());
            }
            let blt = BitBlt(
                wnd_dc,
                0,
                0,
                self.width,
                self.height,
                Some(self.mem_dc),
                0,
                0,
                SRCCOPY,
            );
            ReleaseDC(Some(self.hwnd), wnd_dc);
            blt.map_err(|e| format!("BitBlt 失败: {e}"))?;
        }

        self.frames += 1;
        Ok(())
    }

    /// 处理一轮窗口消息。返回 false 表示窗口已关闭（用户点了关闭或按 ESC）。
    pub fn pump(&mut self) -> bool {
        // SAFETY: 标准 PeekMessage 循环，只读窗口消息。
        unsafe {
            if !IsWindowVisible(self.hwnd).as_bool() {
                return false;
            }
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT || msg.message == WM_DESTROY {
                    return false;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        true
    }

    /// 取走自上次调用以来累积的输入事件（FIFO）；非交互模式下队列永远是空的。
    pub fn take_input(&mut self) -> Vec<WindowInput> {
        let Ok(mut q) = input_queue().lock() else {
            return Vec::new();
        };
        q.drain(..).collect()
    }

    /// 当前客户区尺寸（像素）。用于把客户区坐标换算回被控端桌面坐标。
    pub fn client_size(&self) -> (i32, i32) {
        (self.width, self.height)
    }

    /// 把窗口当前画面（后备 DIB）存成 BMP，用于自动化验证。
    pub fn capture_client(&self, path: &std::path::Path) -> Result<(), String> {
        let len = self.width as usize * self.height as usize * 4;
        // SAFETY: bits 指向 dib 的像素区，尺寸为 width*height*4，由 CreateDIBSection 保证。
        let buf = unsafe { std::slice::from_raw_parts(self.bits as *const u8, len) };
        write_bmp(path, self.width as u32, self.height as u32, buf).map_err(|e| e.to_string())
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // SAFETY: 句柄在本结构创建时取得，析构时各释放一次。
        unsafe {
            let _ = DeleteObject(self.dib);
            let _ = DeleteDC(self.mem_dc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// 创建 32bpp 自上而下后备 DIB，并把它选进 mem_dc。
///
/// 返回（位图句柄，像素指针）；像素指针用于导出截图，不需要 Unmap。
///
/// # Safety
///
/// 调用方必须保证 mem_dc 有效，且返回的位图在 mem_dc 上被替换/删除前一直有效。
unsafe fn create_backbuffer(
    mem_dc: HDC,
    width: i32,
    height: i32,
) -> Result<(HGDIOBJ, *mut c_void), String> {
    let bmi = BITMAPINFO {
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
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: bmi 描述合法的 32bpp 自上而下 DIB；bits 是有效栈上输出槽位。
    let dib = unsafe { CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) }
        .map_err(|e| format!("CreateDIBSection 失败: {e}"))?;
    if bits.is_null() {
        let _ = unsafe { DeleteObject(dib.into()) };
        return Err("CreateDIBSection 返回空像素指针".into());
    }
    let dib = HGDIOBJ::from(dib);
    // SAFETY: mem_dc 有效，dib 刚创建且未被其他 DC 选中。
    let old = unsafe { SelectObject(mem_dc, dib) };
    if old.is_invalid() {
        let _ = unsafe { DeleteObject(dib) };
        return Err("SelectObject 失败".into());
    }
    Ok((dib, bits))
}

fn screen_size() -> (i32, i32) {
    // SAFETY: GetDeviceCaps 只读查询，DC 成对释放。
    unsafe {
        let dc = GetDC(None);
        if dc.is_invalid() {
            return (1920, 1080);
        }
        let w = GetDeviceCaps(Some(dc), HORZRES);
        let h = GetDeviceCaps(Some(dc), VERTRES);
        ReleaseDC(None, dc);
        if w <= 0 || h <= 0 {
            (1920, 1080)
        } else {
            (w, h)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    static INPUT_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn maps_scaled_window_back_to_remote_coordinates() {
        // 640x360 的窗口显示 1920x1080 的桌面：比例 3x
        assert_eq!(map_to_remote(0, 0, 640, 360, 1920, 1080), (0, 0));
        assert_eq!(map_to_remote(320, 180, 640, 360, 1920, 1080), (960, 540));
        // 右下角钳制在远端有效范围内，不能越界
        assert_eq!(map_to_remote(639, 359, 640, 360, 1920, 1080), (1917, 1077));
    }

    #[test]
    fn unknown_client_size_passes_through() {
        // 客户区尺寸未知时不做缩放，原样返回（远端尺寸在这里不参与计算）
        assert_eq!(map_to_remote(10, 20, 0, 0, 1920, 1080), (10, 20));
        // 负坐标被钳制到 0
        assert_eq!(map_to_remote(-5, -5, 640, 360, 1920, 1080), (0, 0));
    }

    #[test]
    fn queue_is_bounded() {
        let _guard = INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        INTERACTIVE.store(true, Ordering::Relaxed);
        if let Ok(mut q) = input_queue().lock() {
            q.clear();
        }
        for i in 0..(MAX_QUEUED_INPUT + 32) {
            push_input(WindowInput::Move { x: i as i32, y: 0 });
        }
        let len = input_queue().lock().map(|q| q.len()).unwrap_or(0);
        assert_eq!(
            len, MAX_QUEUED_INPUT,
            "队列必须封顶并丢最老的，否则会无界增长"
        );
        if let Ok(mut q) = input_queue().lock() {
            q.clear();
        }
        INTERACTIVE.store(false, Ordering::Relaxed);
    }

    #[test]
    fn non_interactive_mode_does_not_queue() {
        let _guard = INPUT_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        INTERACTIVE.store(false, Ordering::Relaxed);
        if let Ok(mut q) = input_queue().lock() {
            q.clear();
        }
        push_input(WindowInput::Move { x: 1, y: 1 });
        let len = input_queue().lock().map(|q| q.len()).unwrap_or(0);
        assert_eq!(len, 0);
    }
}
