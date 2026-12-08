//! 安全桌面常驻助手（SYSTEM 侧）：在一个 episode 里持续存在，而不是采一帧就退出。
//!
//! 四件事：常驻 GDI 对象（屏幕 DC + 内存 DC + DIB）每帧 BitBlt（避免每帧建删 DC）；行哈希帧差，画面没变只发心跳；
//! 把帧写进共享内存（crate::shm）并在段头写状态机；起控制管道（crate::ctl）注入输入、处理 SAS 与 Stop。
//! 全零要单独判：安全桌面上「BitBlt 成功但全黑」是最常见的假成功，连续 3 帧全零就把段状态置 error 并退出，让上层重开 episode。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Result};
use serde_json::json;
use windows::core::BOOL;
use windows::Win32::Foundation::{GetLastError, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetDeviceCaps,
    GetWindowDC, ReleaseDC, SelectObject, SetStretchBltMode, StretchBlt, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, HALFTONE, HBITMAP, HDC, HGDIOBJ, HORZRES,
    ROP_CODE, SRCCOPY, VERTRES,
};
// windows crate 把 PrintWindow 放在 Storage::Xps 且未启用；直接声明 user32 导出。
#[link(name = "user32")]
extern "system" {
    fn PrintWindow(hwnd: HWND, hdc: HDC, flags: u32) -> i32;
}
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, EnumWindows, GetClassNameW, GetCursorInfo, GetDesktopWindow, GetForegroundWindow,
    GetIconInfo, GetPhysicalCursorPos, GetShellWindow, GetWindowRect, IsWindowVisible, CURSORINFO,
    CURSOR_SHOWING, DI_NORMAL,
};

use hrafnspan_capture::dxgi::DxgiCapture;
use hrafnspan_capture::Capture;

use crate::ctl::{CtlConn, CtlServer, Msg, Reply};
use crate::shm::{FrameWriter, STATE_ERROR, STATE_LIVE, STATE_STOPPING};
use crate::{desk, inject, log_line, sas, shot, token};

/// 画面尺寸上限（超过按比例缩，不裁切：裁切会丢对话框边缘的按钮）。
pub const MAX_WIDTH: u32 = 1920;
pub const MAX_HEIGHT: u32 = 1200;
/// 默认帧率。
pub const DEFAULT_FPS: u32 = 30;
/// 帧率下限/上限（帧/秒）。
pub const MIN_FPS: u32 = 15;
pub const MAX_FPS: u32 = 30;
/// 连续多少帧全零就判定采集失败。
pub const BLANK_LIMIT: u32 = 3;
/// 安全桌面刚切换时可能先黑几秒（锁屏输入桌面已切到 Winlogon，但画面还没绘制）。
const STARTUP_GRACE: Duration = Duration::from_secs(15);

/// 助手启动参数。
#[derive(Clone, Debug)]
pub struct HelperOptions {
    pub session: u32,
    pub nonce: u64,
    pub out_dir: PathBuf,
    /// 会被钳到 15..=30。
    pub max_fps: u32,
    /// 是否允许发 Ctrl+Alt+Del。
    pub sas_enabled: bool,
}

impl HelperOptions {
    pub fn new(session: u32, nonce: u64, out_dir: PathBuf) -> Self {
        Self {
            session,
            nonce,
            out_dir,
            max_fps: DEFAULT_FPS,
            sas_enabled: true,
        }
    }

    /// 归一化帧率：需求写的 15-30，命令行传 5 或 120 都夹到边界，而不是拒绝——
    /// 助手已经在安全桌面上跑起来了，为一个参数报错退出只会让用户更困惑。
    pub fn fps(&self) -> u32 {
        self.max_fps.clamp(MIN_FPS, MAX_FPS)
    }
}

// ===== 纯逻辑：缩放、行哈希、全零 =====

/// 按比例缩到上限内；本来就够小就原样返回（绝不放大）。
/// 诊断用：在安全桌面上试一次 DXGI 复制，返回一行可读结果。
fn probe_dxgi() -> String {
    match DxgiCapture::new(0) {
        Ok(mut cap) => match cap.next_frame(300) {
            Ok(Some(frame)) => {
                let mut nonzero = 0usize;
                for px in frame.bgra.as_chunks::<4>().0.iter().take(500_000) {
                    if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                        nonzero += 1;
                    }
                }
                format!(
                    "ok {}x{} nonzero_sample={nonzero}",
                    frame.width, frame.height
                )
            }
            Ok(None) => "ok_no_frame".to_string(),
            Err(e) => format!("frame_err={e}"),
        },
        Err(e) => format!("init_err={e}"),
    }
}

pub fn fit_scale(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    if width <= MAX_WIDTH && height <= MAX_HEIGHT {
        return (width, height);
    }
    // 两个方向各算一个比例，取小的那个：保证两个方向都不超上限，且长宽比不变。
    let by_w = f64::from(MAX_WIDTH) / f64::from(width);
    let by_h = f64::from(MAX_HEIGHT) / f64::from(height);
    let scale = by_w.min(by_h);
    let w = (f64::from(width) * scale)
        .round()
        .clamp(1.0, f64::from(MAX_WIDTH)) as u32;
    let h = (f64::from(height) * scale)
        .round()
        .clamp(1.0, f64::from(MAX_HEIGHT)) as u32;
    (w, h)
}

/// FNV-1a 64 位。按 8 字节一组混合，9 MB 一帧也只要 ~1ms；
/// 逐字节版本在 20fps 下会吃掉 20% 的核，不值得。
pub fn fnv1a(mut hash: u64, data: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let (words, tail) = data.as_chunks::<8>();
    for word in words {
        hash ^= u64::from_le_bytes(*word);
        hash = hash.wrapping_mul(PRIME);
    }
    for byte in tail {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// 每行一个哈希：行级才能在只有一小块变化（光标、进度条）的帧里识别「变了」，并知道变了多少行。
pub fn row_hashes(pixels: &[u8], stride: usize, height: u32) -> Vec<u64> {
    let mut out = Vec::with_capacity(height as usize);
    for row in 0..height as usize {
        let start = row * stride;
        if start >= pixels.len() {
            break;
        }
        let end = (start + stride).min(pixels.len());
        out.push(fnv1a(0xcbf2_9ce4_8422_2325, &pixels[start..end]));
    }
    out
}

/// 变了多少行；行数不同直接算"全变"（尺寸变了，没有可比的基准）。
pub fn changed_rows(prev: &[u64], now: &[u64]) -> usize {
    if prev.len() != now.len() {
        return now.len().max(prev.len());
    }
    prev.iter().zip(now.iter()).filter(|(a, b)| a != b).count()
}

/// 一个字节都非零？用 8 字节一组比较：全黑帧 9 MB，逐字节在 20fps 下太贵。
pub fn all_zero(pixels: &[u8]) -> bool {
    let (words, tail) = pixels.as_chunks::<8>();
    for word in words {
        if u64::from_le_bytes(*word) != 0 {
            return false;
        }
    }
    tail.iter().all(|b| *b == 0)
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}

// ===== 常驻 GDI 采集 =====

/// 屏幕 + 内存 DC + DIB，构造一次、每帧只 BitBlt/StretchBlt：crate::shot::grab 每帧建删 DC，20fps 下会明显掉帧。
struct GdiCapturer {
    screen: HDC,
    mem: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut core::ffi::c_void,
    src_w: u32,
    src_h: u32,
    out_w: u32,
    out_h: u32,
    stride: usize,
    scaled: bool,
}

impl GdiCapturer {
    fn new() -> Result<Self> {
        // SAFETY: 每个 GDI 对象都在成功路径上被 GdiCapturer 持有、在 Drop 里成对释放；
        // 失败路径逐个回滚。bits 只在 DIB 存活期间使用。
        unsafe {
            let screen = GetDC(Some(HWND::default()));
            if screen.is_invalid() {
                return Err(anyhow!(
                    "GetDC(NULL) 返回空句柄（当前线程不在有屏幕的桌面上？）"
                ));
            }
            let src_w = GetDeviceCaps(Some(screen), HORZRES);
            let src_h = GetDeviceCaps(Some(screen), VERTRES);
            if src_w <= 0 || src_h <= 0 {
                let _ = ReleaseDC(Some(HWND::default()), screen);
                return Err(anyhow!("GetDeviceCaps 给出非法尺寸：{src_w}x{src_h}"));
            }
            let (out_w, out_h) = fit_scale(src_w as u32, src_h as u32);

            let mem = CreateCompatibleDC(Some(screen));
            if mem.is_invalid() {
                let _ = ReleaseDC(Some(HWND::default()), screen);
                return Err(anyhow!("CreateCompatibleDC 返回空句柄"));
            }

            // 负高度 = 自上而下，与共享内存/PNG 的行序一致，省一次翻转。
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: out_w as i32,
                    biHeight: -(out_h as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(mem), &info, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(bitmap) => bitmap,
                    Err(e) => {
                        let _ = DeleteDC(mem);
                        let _ = ReleaseDC(Some(HWND::default()), screen);
                        return Err(anyhow!("CreateDIBSection 失败：{e}"));
                    }
                };
            let old = SelectObject(mem, HGDIOBJ(bitmap.0));
            let scaled = out_w != src_w as u32 || out_h != src_h as u32;
            if scaled {
                // HALFTONE：缩小时按块平均而不是抽点，文字边缘不会糊成锯齿。
                SetStretchBltMode(mem, HALFTONE);
            }
            Ok(Self {
                screen,
                mem,
                bitmap,
                old,
                bits,
                src_w: src_w as u32,
                src_h: src_h as u32,
                out_w,
                out_h,
                stride: out_w as usize * 4,
                scaled,
            })
        }
    }

    fn dimensions(&self) -> (u32, u32, usize) {
        (self.out_w, self.out_h, self.stride)
    }

    /// 采一帧到 buf（长度 stride*height）。
    fn capture_into(&self, buf: &mut Vec<u8>) -> Result<(u32, u32, usize)> {
        let len = self
            .stride
            .checked_mul(self.out_h as usize)
            .ok_or_else(|| anyhow!("帧尺寸溢出：{}x{}", self.out_w, self.out_h))?;
        // CAPTUREBLT：把分层窗口（UAC 对话框是分层窗口）也画进来，
        // 只用 SRCCOPY 时真机上会得到"桌面背景但没有对话框"的帧。
        let rop = ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0);
        // SAFETY: mem/screen 在 GdiCapturer 存活期间有效；尺寸取自 GetDeviceCaps。
        let drawn = unsafe {
            if self.scaled {
                StretchBlt(
                    self.mem,
                    0,
                    0,
                    self.out_w as i32,
                    self.out_h as i32,
                    Some(self.screen),
                    0,
                    0,
                    self.src_w as i32,
                    self.src_h as i32,
                    rop,
                )
                .as_bool()
            } else {
                BitBlt(
                    self.mem,
                    0,
                    0,
                    self.out_w as i32,
                    self.out_h as i32,
                    Some(self.screen),
                    0,
                    0,
                    rop,
                )
                .is_ok()
            }
        };
        if !drawn {
            // 安全桌面上屏幕 DC 的 BitBlt 会直接 ERROR_ACCESS_DENIED，但窗口自身仍可被 PrintWindow 渲染：
            // 先兜底抓前台窗口（UAC/LogonUI 都是全屏或居中的顶层窗口），失败细节留在日志里。
            let win32 = unsafe { GetLastError() };
            let src_only = unsafe {
                BitBlt(
                    self.mem,
                    0,
                    0,
                    self.out_w as i32,
                    self.out_h as i32,
                    Some(self.screen),
                    0,
                    0,
                    SRCCOPY,
                )
                .is_ok()
            };
            let fg = unsafe { GetForegroundWindow() };
            let shell = unsafe { GetShellWindow() };
            let hwnd = if !fg.0.is_null() {
                fg
            } else if !shell.0.is_null() {
                shell
            } else {
                unsafe { GetDesktopWindow() }
            };
            // 锁屏的 LogonUI 是 DirectComposition 窗口，屏幕 DC 的 BitBlt 会被拒绝；
            // PrintWindow(PW_RENDERFULLCONTENT) 仍能把窗口内容渲染到内存 DC。
            let printed = match find_logon_window() {
                Some(h) => unsafe { PrintWindow(h, self.mem, 2) != 0 },
                None => false,
            };
            let wdc = unsafe { GetWindowDC(Some(hwnd)) };
            let window_dc_ok = if printed {
                false
            } else if !wdc.is_invalid() {
                let ok = unsafe {
                    BitBlt(
                        self.mem,
                        0,
                        0,
                        self.out_w as i32,
                        self.out_h as i32,
                        Some(wdc),
                        0,
                        0,
                        SRCCOPY,
                    )
                    .is_ok()
                };
                let _ = unsafe { ReleaseDC(Some(hwnd), wdc) };
                ok
            } else {
                false
            };
            if !window_dc_ok && !printed {
                let dxgi = probe_dxgi();
                return Err(anyhow!(
                    "屏幕复制失败（scaled={} {}x{} rop=0x{:x} win32={} src_only={} window_dc={} hwnd={} dxgi={}）",
                    self.scaled,
                    self.out_w,
                    self.out_h,
                    rop.0,
                    win32.0,
                    src_only,
                    window_dc_ok,
                    hwnd.0 as usize,
                    dxgi
                ));
            }
            // GetWindowDC 成功：DIB 里是前台窗口内容。像素仍要过全零检测，
            // 避免"成功但全黑"的假通过。
        }
        if self.bits.is_null() {
            return Err(anyhow!("DIB 像素指针为空"));
        }
        // 安全桌面帧里没有光标（Windows 把光标画在合成器层），控制端若只依赖本机 Default 桌面的
        // CursorUpdate 就看不到鼠标；这里把 Winlogon 当前光标直接烤进帧。
        composite_cursor(self.mem, self.src_w, self.src_h, self.out_w, self.out_h);
        buf.resize(len, 0);
        // SAFETY: DIB 的可见区域正好是 stride*height 字节（负高度 = top-down）；
        // 目标 buf 已 resize 到同一长度，不会越界。
        unsafe {
            std::ptr::copy_nonoverlapping(self.bits as *const u8, buf.as_mut_ptr(), len);
        }
        Ok((self.out_w, self.out_h, self.stride))
    }
}

/// 找锁屏/登录界面的顶层窗口（LogonUI 的 CoreWindow）。EnumWindows 只枚举
/// 当前线程所在桌面，所以助手在 Winlogon 上时看到的就是安全桌面的窗口。
fn find_logon_window() -> Option<HWND> {
    struct Ctx {
        best: HWND,
        area: i64,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut Ctx);
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut buf = [0u16; 128];
        let n = unsafe { GetClassNameW(hwnd, &mut buf) };
        let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
        if !(class.contains("CoreWindow") || class.contains("LogonUI")) {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return BOOL(1);
        }
        let area = (r.right - r.left) as i64 * (r.bottom - r.top) as i64;
        if area > ctx.area {
            ctx.best = hwnd;
            ctx.area = area;
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        best: HWND::default(),
        area: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    if ctx.best.0.is_null() {
        None
    } else {
        Some(ctx.best)
    }
}

/// 把当前桌面的光标画到 DIB 上：只在助手所在桌面（Winlogon）调用，普通桌面由 agent 的 cursor_thread 走 CursorUpdate（烤进去会重影）。
fn composite_cursor(hdc: HDC, src_w: u32, src_h: u32, out_w: u32, out_h: u32) {
    let mut ci = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: ci 是栈上结构体，cbSize 已填；GetCursorInfo 失败就跳过。
    if unsafe { GetCursorInfo(&mut ci) }.is_err() {
        return;
    }
    if ci.flags.0 & CURSOR_SHOWING.0 == 0 || ci.hCursor.is_invalid() {
        return;
    }
    let mut icon = windows::Win32::UI::WindowsAndMessaging::ICONINFO::default();
    // SAFETY: hCursor 来自 GetCursorInfo；GetIconInfo 分配的两个位图由我们释放。
    if unsafe { GetIconInfo(ci.hCursor.into(), &mut icon) }.is_err() {
        return;
    }
    // GetCursorInfo 的坐标会按调用线程的 DPI 感知做虚拟化；GetPhysicalCursorPos
    // 永远给物理像素。两者在 125% 缩放下能差出几十像素，画错位置比不画更糟。
    let mut physical = POINT::default();
    let (screen_x, screen_y) = if unsafe { GetPhysicalCursorPos(&mut physical) }.is_ok() {
        (physical.x, physical.y)
    } else {
        (ci.ptScreenPos.x, ci.ptScreenPos.y)
    };
    let x = screen_x * out_w as i32 / src_w.max(1) as i32;
    let y = screen_y * out_h as i32 / src_h.max(1) as i32;
    let hx = icon.xHotspot as i32 * out_w as i32 / src_w.max(1) as i32;
    let hy = icon.yHotspot as i32 * out_h as i32 / src_h.max(1) as i32;
    // SAFETY: hdc 在 GdiCapturer 存活期间有效；DrawIconEx 只读光标句柄。
    unsafe {
        let _ = DrawIconEx(
            hdc,
            x - hx,
            y - hy,
            ci.hCursor.into(),
            0,
            0,
            0,
            None,
            DI_NORMAL,
        );
        if !icon.hbmColor.is_invalid() {
            let _ = DeleteObject(icon.hbmColor.into());
        }
        if !icon.hbmMask.is_invalid() {
            let _ = DeleteObject(icon.hbmMask.into());
        }
    }
}

impl Drop for GdiCapturer {
    fn drop(&mut self) {
        // SAFETY: 每个对象都是 new() 里成功拿到的，且只在此处释放一次。
        unsafe {
            let _ = SelectObject(self.mem, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.mem);
            let _ = ReleaseDC(Some(HWND::default()), self.screen);
        }
    }
}

// SAFETY: GdiCapturer 独占一组 GDI 句柄，只在助手主线程使用；句柄本身没有线程
// 亲和性（DC 可以跨线程用，只是不能并发），放进主循环结构体里需要 Send。
unsafe impl Send for GdiCapturer {}

// ===== 心跳统计 =====

struct Stats {
    window_start: Instant,
    frames: u32,
    written: u32,
    dropped: u32,
    capture_us_sum: u64,
    total_written: u64,
}

impl Stats {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            frames: 0,
            written: 0,
            dropped: 0,
            capture_us_sum: 0,
            total_written: 0,
        }
    }

    fn record(&mut self, capture_us: u64, written: bool) {
        self.frames += 1;
        self.capture_us_sum += capture_us;
        if written {
            self.written += 1;
            self.total_written += 1;
        } else {
            self.dropped += 1;
        }
    }

    /// 取一个窗口的统计并开新窗口。
    fn take(&mut self) -> Reply {
        let elapsed = self.window_start.elapsed().as_secs_f64().max(0.001);
        let fps = (f64::from(self.frames) / elapsed).round() as u16;
        let avg = if self.frames == 0 {
            0
        } else {
            (self.capture_us_sum / u64::from(self.frames)) as u32
        };
        let reply = Reply::Stats {
            fps,
            avg_capture_us: avg,
            dropped: self.dropped,
        };
        self.window_start = Instant::now();
        self.frames = 0;
        self.written = 0;
        self.dropped = 0;
        self.capture_us_sum = 0;
        reply
    }
}

// ===== 主流程 =====

/// 助手入口。阻塞到 Stop/Bye、连续全零、或采集连续失败。
pub fn run(opts: HelperOptions) -> Result<()> {
    let log_path = opts.out_dir.join("helper.log");
    let _ = std::fs::create_dir_all(&opts.out_dir);
    let fps = opts.fps();
    let interval = Duration::from_millis(u64::from(1000 / fps.max(1)));

    // DPI：声明 Per-Monitor V2，否则 150% 缩放下 GetDeviceCaps 给逻辑像素、BitBlt 出的图再被缩一次，坐标与画面对不上。
    // SAFETY: 进程级设置，失败（已被清单固定等情况）不影响采集。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    log_line(
        &log_path,
        json!({
            "event": "helper_start",
            "session": opts.session,
            "nonce": format!("{:x}", opts.nonce),
            "fps": fps,
            "pid": std::process::id(),
            "winsta": desk::window_station_name(),
            "thread_desktop": desk::thread_desktop_name(),
            "input_desktop": desk::input_desktop_name(),
        }),
    );

    ensure_secure_desktop(&log_path)?;
    // 锁屏/UAC 刚触发时服务看到的是 LogonUI/consent 进程，输入桌面往往还没切到 Winlogon，此时 BitBlt 会 0x5 拒绝访问，
    // 连续 3 帧就误判「桌面没了」；先等输入桌面切到 Winlogon，再建采集器。
    wait_for_input_desktop(&log_path, Duration::from_secs(20))?;
    let user_sid = token::session_user_sid(opts.session).ok_or_else(|| {
        anyhow!(
            "拿不到会话 {} 的登录用户 SID（没人登录？），共享内存与管道就没法只授予该用户",
            opts.session
        )
    })?;

    let mut capturer = match GdiCapturer::new() {
        Ok(capturer) => {
            let (w, h, _) = capturer.dimensions();
            log_line(
                &log_path,
                json!({"event": "capturer_ready", "backend": "gdi", "width": w, "height": h}),
            );
            Some(capturer)
        }
        Err(e) => {
            // 常驻 DC 建不起来（极少见）时退到"每帧临时建"的 shot::grab，慢但能看见。
            log_line(
                &log_path,
                json!({"event": "capturer_fallback", "backend": "shot", "error": format!("{e:#}")}),
            );
            None
        }
    };

    let mut writer: Option<FrameWriter> = None;
    let mut server: Option<CtlServer> = None;
    let mut conn: Option<CtlConn> = None;
    let mut buf: Vec<u8> = Vec::new();
    let mut prev_rows: Vec<u64> = Vec::new();
    let mut last_write = Instant::now();
    let mut blank_run = 0u32;
    let mut fail_run = 0u32;
    let mut desk_run = 0u32;
    let capture_started = Instant::now();
    let mut stats = Stats::new();
    let mut last_stats = Instant::now();
    let mut last_log = Instant::now();

    let exit = loop {
        let tick = Instant::now();

        // 1) 采帧。锁屏刚切过来时 DWM 还在过渡动画，屏幕 DC 会短暂 ERROR_ACCESS_DENIED；头 10 秒内不按「连续 3 次」收摊，只重试。
        // OpenInputDesktop 在锁屏切换期间可能持续报 Default，不能拿它当致命判据；采集失败/黑屏另有退出条件。
        if !desk::input_desktop_name()
            .as_deref()
            .map(desk::is_secure)
            .unwrap_or(false)
        {
            desk_run += 1;
            if desk_run == 1 || desk_run.is_multiple_of(50) {
                log_line(
                    &log_path,
                    json!({"event": "input_desktop_not_secure", "attempt": desk_run,
                           "elapsed_ms": capture_started.elapsed().as_millis()}),
                );
            }
        } else {
            desk_run = 0;
        }
        let capt_start = Instant::now();
        let captured = match capturer.as_mut() {
            Some(gdi) => gdi.capture_into(&mut buf),
            None => match shot::grab(1500) {
                Ok(shot) => {
                    buf.clear();
                    buf.extend_from_slice(&shot.bgra);
                    Ok((shot.width, shot.height, shot.stride))
                }
                Err(e) => Err(e),
            },
        };
        let (width, height, stride) = match captured {
            Ok(v) => {
                fail_run = 0;
                v
            }
            Err(e) => {
                fail_run += 1;
                if capture_started.elapsed() < STARTUP_GRACE {
                    if fail_run == 1 || fail_run.is_multiple_of(10) {
                        log_line(
                            &log_path,
                            json!({"event": "capture_retry", "attempt": fail_run,
                                   "elapsed_ms": capture_started.elapsed().as_millis(),
                                   "error": format!("{e:#}")}),
                        );
                    }
                    std::thread::sleep(interval);
                    continue;
                }
                log_line(
                    &log_path,
                    json!({"event": "capture_error", "attempt": fail_run, "error": format!("{e:#}")}),
                );
                if fail_run >= BLANK_LIMIT {
                    if let Some(w) = writer.as_mut() {
                        w.set_state(STATE_ERROR, 1);
                    }
                    return Err(anyhow!(
                        "连续 {fail_run} 帧采集失败，判定安全桌面消失：{e:#}"
                    ));
                }
                std::thread::sleep(interval);
                continue;
            }
        };
        let capture_us = capt_start.elapsed().as_micros() as u64;
        let pixels = &buf[..(stride * height as usize).min(buf.len())];

        // 2) 全零判定：连续 3 帧全黑 = 接口在骗人（桌面已切走/复制失败）。
        // 但启动 15 秒内锁屏可能先给黑屏：先重试，等 Winlogon 把画面画出来。
        if all_zero(pixels) {
            blank_run += 1;
            if capture_started.elapsed() < STARTUP_GRACE {
                if blank_run == 1 || blank_run.is_multiple_of(10) {
                    log_line(
                        &log_path,
                        json!({"event": "blank_retry", "count": blank_run,
                               "elapsed_ms": capture_started.elapsed().as_millis()}),
                    );
                }
                std::thread::sleep(interval);
                continue;
            }
            if blank_run >= BLANK_LIMIT {
                if let Some(w) = writer.as_mut() {
                    w.set_state(STATE_ERROR, 1);
                }
                log_line(
                    &log_path,
                    json!({"event": "blank_frames", "count": blank_run, "width": width, "height": height}),
                );
                return Err(anyhow!(
                    "连续 {blank_run} 帧全零，判采集失败（安全桌面已切走？）"
                ));
            }
        } else {
            blank_run = 0;
        }

        // 3) 帧差：没变就只跳写帧，继续心跳。
        let rows = row_hashes(pixels, stride, height);
        let changed = changed_rows(&prev_rows, &rows);
        // 安全桌面经常是静止的（UAC 对话框弹出后不动），只靠「像素变了」才写帧会让消费端 1.5 秒没有新帧就误判助手已死。
        // 因此静止时每 500 ms 也写一帧心跳：像素原样、frame_id 前进。
        let heartbeat = writer.is_some() && last_write.elapsed() >= Duration::from_millis(500);
        let write_frame = changed > 0 || heartbeat;
        if !write_frame && writer.is_some() {
            stats.record(capture_us, false);
        }

        if write_frame {
            if writer.is_none() {
                // 第一帧才建段：尺寸要等真的采到才知道（可能是缩放后的）。
                let created =
                    FrameWriter::create(opts.session, opts.nonce, width, height, &user_sid)?;
                created.set_state(STATE_LIVE, 0);
                writer = Some(created);
                let sampled = pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .step_by(16)
                    .filter(|p| (p[0] | p[1] | p[2]) != 0)
                    .count();
                log_line(
                    &log_path,
                    json!({
                        "event": "shm_ready",
                        "name": crate::shm::shm_name(opts.session, opts.nonce),
                        "width": width,
                        "height": height,
                        "stride": stride,
                        "capture_us": capture_us,
                        "sampled_nonzero": sampled,
                    }),
                );
                // 段建好之后再起管道：HelloAck 里要能给出正确尺寸。
                let expected_sid = user_sid.clone();
                let expected_session = opts.session;
                let srv = CtlServer::create(opts.session, opts.nonce, move |pid, _exe| {
                    token::session_of(pid) == Some(expected_session)
                        && token::process_user_sid(pid)
                            .is_some_and(|sid| sid.eq_ignore_ascii_case(&expected_sid))
                })?;
                log_line(&log_path, json!({"event": "ctl_ready", "name": srv.name()}));
                // 跨会话就绪信号：服务在 Session 0，打不开会话 1 的 Local\ 段，
                // 只能靠磁盘上的标记判断"段 + 控制管道都建好了"。
                let ready = opts.out_dir.join(format!("ready.{:x}", opts.nonce));
                if let Err(e) = std::fs::write(&ready, format!("{}\n", std::process::id())) {
                    log_line(
                        &log_path,
                        json!({"event": "ready_marker_error", "error": format!("{e:#}")}),
                    );
                }
                server = Some(srv);
            }
            if let Some(w) = writer.as_mut() {
                w.write(pixels, now_us())?;
                stats.record(capture_us, true);
                prev_rows = rows;
                last_write = Instant::now();
            }
        }

        // 4) 收控制消息（非阻塞）。
        if conn.is_none() {
            if let Some(srv) = server.as_ref() {
                if let Some(c) = srv.accept_with_timeout(Duration::from_millis(0)) {
                    log_line(
                        &log_path,
                        json!({"event": "ctl_connected", "pid": c.peer_pid(), "exe": c.peer_exe()}),
                    );
                    let _ = c.send(&Reply::HelloAck {
                        session: opts.session,
                        nonce: opts.nonce,
                        width,
                        height,
                        secure: true,
                    });
                    conn = Some(c);
                }
            }
        }

        let mut stop = false;
        // Pointer reports can arrive faster than capture. Process a bounded batch per frame.
        for _ in 0..32 {
            let Some(c) = conn.as_ref() else { break };
            match c.recv(Duration::from_millis(0)) {
                Ok(Some(msg)) => match msg {
                    Msg::Input { seq, items } => {
                        if let Err(e) = inject::play(&items, width, height) {
                            log_line(
                                &log_path,
                                json!({"event": "inject_error", "seq": seq, "error": format!("{e:#}")}),
                            );
                        }
                        // 无论是否注入成功都回 Ack：agent 那边按 Ack 推进序号，
                        // 反复重试同一批只会把后续输入的顺序搞乱。
                        let _ = c.send(&Reply::Ack { seq });
                    }
                    Msg::Sas {} => {
                        let reply = if opts.sas_enabled {
                            match sas::send() {
                                Ok(()) => Reply::Sas {
                                    ok: true,
                                    error: None,
                                },
                                Err(e) => Reply::Sas {
                                    ok: false,
                                    error: Some(format!("{e:#}")),
                                },
                            }
                        } else {
                            Reply::Sas {
                                ok: false,
                                error: Some("SAS 已禁用（helper --sas off）".to_string()),
                            }
                        };
                        log_line(
                            &log_path,
                            json!({"event": "sas", "ok": matches!(reply, Reply::Sas { ok: true, .. })}),
                        );
                        let _ = c.send(&reply);
                    }
                    Msg::Stop {} => {
                        let _ = c.send(&Reply::Bye {});
                        stop = true;
                        break;
                    }
                    Msg::Bye {} => {
                        let _ = c.send(&Reply::Bye {});
                        stop = true;
                        break;
                    }
                    // Hello 已经在 CtlServer 内部消费掉了；走到这里说明对端
                    // 在已建立的连接上重复握手，忽略即可。
                    Msg::Hello { .. } => {}
                },
                Ok(None) => break,
                Err(e) => {
                    log_line(
                        &log_path,
                        json!({"event": "ctl_disconnected", "error": format!("{e:#}")}),
                    );
                    conn = None;
                    break;
                }
            }
        }

        // 5) 每秒一次 Stats。
        if last_stats.elapsed() >= Duration::from_secs(1) {
            let reply = stats.take();
            if let Some(c) = conn.as_ref() {
                let _ = c.send(&reply);
            }
            if last_log.elapsed() >= Duration::from_secs(10) {
                log_line(
                    &log_path,
                    json!({"event": "stats", "reply": format!("{reply:?}"), "total_written": stats.total_written, "last_stats": last_stats.elapsed().as_secs()}),
                );
                last_log = Instant::now();
            }
            last_stats = Instant::now();
        }

        if stop {
            break "stop";
        }

        // 6) 控速。
        let spent = tick.elapsed();
        if spent < interval {
            std::thread::sleep(interval - spent);
        }
    };

    if let Some(w) = writer.as_mut() {
        w.set_state(STATE_STOPPING, 0);
    }
    log_line(
        &log_path,
        json!({"event": "helper_exit", "reason": exit, "total_frames": stats.total_written}),
    );
    Ok(())
}

/// 确认线程真的在安全桌面上；不在就自己切一次。
/// 正常路径上 lpDesktop 已把我们放对，这里是第二道保险：lpDesktop 拼错不报错、只会静默落在 Default，
/// 那会采到用户普通桌面（既没用又泄露隐私），所以宁可在这里显式失败/纠正。
fn wait_for_input_desktop(log_path: &Path, timeout: Duration) -> Result<()> {
    let start = Instant::now();
    let mut last: Option<String> = None;
    while start.elapsed() < timeout {
        let name = desk::input_desktop_name();
        if name.as_deref().map(desk::is_secure).unwrap_or(false) {
            log_line(
                log_path,
                json!({"event": "input_desktop_ok", "desktop": name, "waited_ms": start.elapsed().as_millis()}),
            );
            return Ok(());
        }
        if name != last {
            log_line(
                log_path,
                json!({"event": "waiting_input_desktop", "desktop": name, "elapsed_ms": start.elapsed().as_millis()}),
            );
            last = name;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(anyhow!(
        "等待安全桌面成为输入桌面超时（20 秒，当前 {:?}）",
        last
    ))
}

fn ensure_secure_desktop(log_path: &Path) -> Result<()> {
    let name = desk::thread_desktop_name();
    if name.as_deref().map(desk::is_secure).unwrap_or(false) {
        log_line(log_path, json!({"event": "desktop_ok", "desktop": name}));
        return Ok(());
    }
    log_line(
        log_path,
        json!({"event": "desktop_switch", "from": name, "to": token::WINLOGON_DESKTOP}),
    );
    let handle = desk::open(token::WINLOGON_DESKTOP)?;
    desk::set_thread(handle)?;
    let after = desk::thread_desktop_name();
    if !after.as_deref().map(desk::is_secure).unwrap_or(false) {
        return Err(anyhow!(
            "切换安全桌面后仍不在安全桌面上（当前桌面 {after:?}）"
        ));
    }
    log_line(log_path, json!({"event": "desktop_ok", "desktop": after}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_scale_keeps_aspect_and_caps() {
        // 已经够小：原样返回，绝不放大。
        assert_eq!(fit_scale(1024, 768), (1024, 768));
        assert_eq!(fit_scale(1920, 1200), (1920, 1200));
        // 4K：按短边比例缩到 1920x1080 一带。
        let (w, h) = fit_scale(3840, 2160);
        assert_eq!(w, 1920);
        assert!(
            (1070..=1080).contains(&h),
            "16:9 缩到 1920 宽应约 1080 高，实际 {h}"
        );
        // 竖屏超限：按高度顶到 1200。
        let (w2, h2) = fit_scale(2160, 3840);
        assert_eq!(h2, 1200);
        assert!(
            (670..=680).contains(&w2),
            "9:16 缩到 1200 高应约 675 宽，实际 {w2}"
        );
        // 退化输入不 panic。
        assert_eq!(fit_scale(0, 1080), (0, 0));
        assert_eq!(fit_scale(1080, 0), (0, 0));
    }

    #[test]
    fn row_hashes_detect_changes_per_row() {
        let stride = 8usize;
        let height = 3u32;
        let mut frame = vec![0u8; stride * height as usize];
        let base = row_hashes(&frame, stride, height);
        assert_eq!(base.len(), 3);
        // 同一份数据算两次必须一致（否则帧差永远判"变了"）。
        assert_eq!(row_hashes(&frame, stride, height), base);
        // 只改第 2 行：只有那一行的哈希变。
        frame[stride + 3] = 0x7F;
        let changed = row_hashes(&frame, stride, height);
        assert_eq!(base[0], changed[0]);
        assert_ne!(base[1], changed[1]);
        assert_eq!(base[2], changed[2]);
        assert_eq!(changed_rows(&base, &changed), 1);
        assert_eq!(changed_rows(&base, &base), 0);
        // 尺寸变了：无法逐行比较，算"全变"。
        assert_eq!(changed_rows(&base, &changed[..2]), 3);
    }

    #[test]
    fn all_zero_handles_edges_and_tail() {
        assert!(all_zero(&[]));
        assert!(all_zero(&[0u8; 17]));
        assert!(!all_zero(
            &[0u8; 16]
                .iter()
                .copied()
                .chain([0u8, 1])
                .collect::<Vec<_>>()
        ));
        // 只有最后一个字节非零（走到 chunks_exact 的 remainder）。
        let mut tail = vec![0u8; 9];
        tail[8] = 1;
        assert!(!all_zero(&tail));
        // 只有第一个 u64 非零。
        let mut head = vec![0u8; 16];
        head[0] = 0xFF;
        assert!(!all_zero(&head));
    }

    #[test]
    fn fnv1a_is_stable_and_order_sensitive() {
        assert_eq!(fnv1a(0, b""), 0);
        assert_eq!(
            fnv1a(0xcbf2_9ce4_8422_2325, b"hello"),
            fnv1a(0xcbf2_9ce4_8422_2325, b"hello")
        );
        assert_ne!(fnv1a(0, b"ab"), fnv1a(0, b"ba"));
        // 覆盖非 8 字节对齐的尾巴。
        assert_ne!(fnv1a(7, b"123456789"), fnv1a(7, b"12345678"));
    }

    #[test]
    fn fps_is_clamped_to_documented_range() {
        let mut opts = HelperOptions::new(1, 1, PathBuf::from("."));
        opts.max_fps = 5;
        assert_eq!(opts.fps(), MIN_FPS);
        opts.max_fps = 120;
        assert_eq!(opts.fps(), MAX_FPS);
        opts.max_fps = 20;
        assert_eq!(opts.fps(), 20);
    }

    #[test]
    fn stats_window_reports_fps_and_average() {
        let mut stats = Stats::new();
        stats.record(1000, true);
        stats.record(3000, false);
        // 直接把窗口开始时间往前拨 1 秒，让 fps 可预测（不真的 sleep）。
        stats.window_start = Instant::now() - Duration::from_millis(1000);
        match stats.take() {
            Reply::Stats {
                fps,
                avg_capture_us,
                dropped,
            } => {
                assert!(
                    (1..=3).contains(&fps),
                    "1 秒 2 帧，fps 应在 1..=3，实际 {fps}"
                );
                assert_eq!(avg_capture_us, 2000);
                assert_eq!(dropped, 1);
            }
            other => panic!("期望 Stats，收到 {other:?}"),
        }
        // 取完必须清零，否则下一窗口会把上一窗口的帧算进来。
        match stats.take() {
            Reply::Stats { fps, dropped, .. } => {
                assert_eq!(fps, 0);
                assert_eq!(dropped, 0);
            }
            other => panic!("期望 Stats，收到 {other:?}"),
        }
    }
}
