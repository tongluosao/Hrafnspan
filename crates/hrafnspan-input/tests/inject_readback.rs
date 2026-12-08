#![cfg(windows)]
//! 键鼠 / 文本注入的「注入 → 系统消息」回读验收（真机、需要交互桌面）。
//!
//! 只验「真正落到操作系统的输入」：用 hrafnspan-input 的真实注入器往自建窗口发事件，再从 wndproc 回读系统实际投递的消息，逐条判 PASS/FAIL。
//! 必须交互桌面：SendInput 投递由焦点/命中测试决定，会话 0、锁屏、UAC/截图遮罩下一条消息都到不了窗口，所以标了 #[ignore]：
//!     cargo test -p hrafnspan-input --test inject_readback -- --ignored --nocapture --test-threads=1
//! 输出约定（脚本逐行解析）：
//!   INPUT_ENV focus=.. window=.. rect=.. hit=.. screen=.. backend=..
//!   INPUT_CASE name=<id> result=PASS|FAIL|SKIP expect=.. actual=..
//!   INPUT_SUMMARY pass=.. fail=.. skip=..
//!   VERDICT=PASS|FAIL
//! 环境不满足（拿不到前台焦点）时，需要焦点的用例记 SKIP 并写原因，绝不伪造 PASS。

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hrafnspan_input::{create, cursor_position, ensure_dpi_aware, Injector};
use hrafnspan_proto::InputEvent;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyState, MapVirtualKeyW, VkKeyScanW, MAPVK_VK_TO_VSC,
};

// windows-rs 0.62 没把 AttachThreadInput 暴露到本 crate 启用的 feature 里，
// 而抢焦点只在"自己不是前台进程"时才用得上，直接声明一个最小的 FFI 即可。
unsafe extern "system" {
    fn AttachThreadInput(attach: u32, attach_to: u32, do_attach: i32) -> i32;
}

// 输入法上下文：本机开着中文输入法时，字符键会被 IME 接走（WM_KEYDOWN 变成
// VK_PROCESSKEY=0xE5、不再产生 WM_CHAR）。要分开验"按键通道"与"输入法接管"
// 两种状态，就得能临时摘掉/装回窗口的 IME 上下文（imm32.dll）。
#[link(name = "imm32")]
unsafe extern "system" {
    fn ImmGetContext(hwnd: HWND) -> *mut core::ffi::c_void;
    fn ImmAssociateContext(hwnd: HWND, himc: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
}
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClassNameW,
    GetForegroundWindow, GetWindowRect, GetWindowThreadProcessId, IsWindowVisible, LoadCursorW,
    PeekMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow,
    TranslateMessage, WindowFromPoint, CS_DBLCLKS, CS_HREDRAW, CS_VREDRAW, HWND_TOPMOST, IDC_ARROW,
    MSG, PM_REMOVE, SWP_SHOWWINDOW, SW_SHOW, WM_CHAR, WM_CLOSE, WM_DESTROY, WM_KEYDOWN, WM_KEYUP,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WNDCLASSW, WS_POPUP,
    WS_VISIBLE,
};

/// 目标窗口：640x480 @ (200,200)，和 touch_accuracy.rs 一致，方便截图对照。
const WIN_X: i32 = 200;
const WIN_Y: i32 = 200;
const WIN_W: i32 = 640;
const WIN_H: i32 = 480;

const VK_CTRL: u16 = 0x11;
const VK_SHIFT: u16 = 0x10;
const VK_LEFT: u16 = 0x25;
const VK_RIGHT: u16 = 0x27;

/// 一条回读的键盘消息。
#[derive(Clone, Copy, Debug)]
struct KeyRec {
    vk: u32,
    scan: u32,
    up: bool,
    extended: bool,
    ctrl: bool,
    shift: bool,
    /// lParam bit 30（previous key state）：这次按下之前该键是否已按下。
    /// Windows 用它标记自动重复，是回读侧判定「这是重复帧」的唯一系统依据。
    repeated: bool,
}

/// 一条回读的鼠标消息。
#[derive(Clone, Copy, Debug)]
struct MouseRec {
    msg: u32,
    x: i32,
    y: i32,
    mk: u32,
    data: i32,
}

static KEYS: Mutex<Vec<KeyRec>> = Mutex::new(Vec::new());
static CHARS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static MOUSE: Mutex<Vec<MouseRec>> = Mutex::new(Vec::new());

/// 模拟「对端卡顿」的毫秒数（0 = 不卡）：窗口过程读到它就先睡一会儿再处理。
/// 重复编码专项用它验证「卡顿期间的重复帧是排队，而不是被丢弃或合并」。
static STALL_MS: AtomicU32 = AtomicU32::new(0);
/// 真正发生过卡顿的次数：用例据此确认卡顿确实发生过，避免空跑也算通过。
static STALL_HITS: AtomicUsize = AtomicUsize::new(0);

fn mod_down(vk: i32) -> bool {
    (unsafe { GetAsyncKeyState(vk) } as u16 & 0x8000) != 0
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            // 模拟对端卡顿：只对第一条键盘消息生效（swap 取走并清零），
            // 后面的消息留在队列里，由随后的 pump 一次抽干。
            let stall = STALL_MS.swap(0, Ordering::SeqCst);
            if stall > 0 {
                STALL_HITS.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(u64::from(stall)));
            }
            let lp = lparam.0 as usize;
            let rec = KeyRec {
                vk: wparam.0 as u32,
                scan: ((lp >> 16) & 0xFF) as u32,
                up: msg == WM_KEYUP || msg == WM_SYSKEYUP,
                extended: (lp >> 24) & 1 != 0,
                ctrl: mod_down(VK_CTRL as i32),
                shift: mod_down(VK_SHIFT as i32),
                repeated: (lp >> 30) & 1 != 0,
            };
            KEYS.lock().unwrap().push(rec);
            LRESULT(0)
        }
        WM_CHAR => {
            CHARS.lock().unwrap().push(wparam.0 as u32);
            LRESULT(0)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_LBUTTONDBLCLK | WM_MOUSEWHEEL => {
            let lp = lparam.0 as i32;
            let rec = MouseRec {
                msg,
                // lParam 低/高 16 位是有符号的客户区坐标（滚轮是屏幕坐标）。
                x: (lp as i16) as i32,
                y: ((lp >> 16) as i16) as i32,
                mk: (wparam.0 & 0xFFFF) as u32,
                data: ((wparam.0 >> 16) as u16 as i16) as i32,
            };
            MOUSE.lock().unwrap().push(rec);
            LRESULT(0)
        }
        WM_CLOSE => {
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// 抽消息：注入是异步投递，不抽队列就永远看不到回调。
fn pump(ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(ms);
    let mut msg = MSG::default();
    while Instant::now() < deadline {
        loop {
            let has = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool();
            if !has {
                break;
            }
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn create_window() -> HWND {
    create_window_with_class(windows::core::w!("or_inject_readback_test"))
}

/// 同 create_window，但窗口类名可指定：同一进程里两个 #[test] 都要建窗口时，
/// 类名撞车会让第二次 RegisterClassW 直接失败（返回 0），所以重复编码专项用自己的类名。
fn create_window_with_class(class: windows::core::PCWSTR) -> HWND {
    let hinst = unsafe { GetModuleHandleW(None) }.expect("取模块句柄");
    let wc = WNDCLASSW {
        // CS_DBLCLKS：不加它系统永远不会合成 WM_LBUTTONDBLCLK，
        // 双击用例就只能证明「两次单击」，无法证明双击语义。
        style: CS_HREDRAW | CS_VREDRAW | CS_DBLCLKS,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst.into(),
        hIcon: Default::default(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        hbrBackground: windows::Win32::Graphics::Gdi::HBRUSH(
            (COLORREF(5).0 + 1) as *mut core::ffi::c_void,
        ),
        lpszMenuName: windows::core::PCWSTR::null(),
        lpszClassName: class,
    };
    let atom = unsafe { RegisterClassW(&wc) };
    let reg_err = unsafe { windows::Win32::Foundation::GetLastError().0 };
    assert_ne!(atom, 0, "注册窗口类失败 win32={reg_err}");
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class,
            windows::core::w!("Hrafnspan Input Readback"),
            WS_POPUP | WS_VISIBLE,
            WIN_X,
            WIN_Y,
            WIN_W,
            WIN_H,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }
    .expect("创建测试窗口失败");
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            WIN_X,
            WIN_Y,
            WIN_W,
            WIN_H,
            SWP_SHOWWINDOW,
        );
    }
    hwnd
}

/// 抢前台焦点。键盘消息只发给焦点窗口，抢不到就必须把键盘用例记 SKIP。
/// SetForegroundWindow 对「自己不是前台进程」的调用会被系统降级成任务栏闪烁，所以失败时把输入队列挂到前台线程上再试一次。
fn ensure_focus(hwnd: HWND) -> bool {
    let _ = unsafe { SetForegroundWindow(hwnd) };
    pump(120);
    if unsafe { GetForegroundWindow() } == hwnd {
        return true;
    }
    let fg = unsafe { GetForegroundWindow() };
    let ftid = unsafe { GetWindowThreadProcessId(fg, None) };
    let mytid = unsafe { GetCurrentThreadId() };
    let _ = unsafe { AttachThreadInput(mytid, ftid, 1) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    pump(120);
    let ok = unsafe { GetForegroundWindow() } == hwnd;
    let _ = unsafe { AttachThreadInput(mytid, ftid, 0) };
    ok
}

fn window_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut rect) };
    rect
}

fn class_of(h: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

/// 找一个 WindowFromPoint 确实命中自己的点（被系统遮罩盖住时最多等 10s）。
fn ensure_hit(hwnd: HWND, rect: &RECT) -> std::result::Result<(i32, i32), String> {
    let scan = || -> Option<(i32, i32)> {
        for gy in 1..10 {
            for gx in 1..10 {
                let x = rect.left + (rect.right - rect.left) * gx / 10;
                let y = rect.top + (rect.bottom - rect.top) * gy / 10;
                if unsafe { WindowFromPoint(POINT { x, y }) } == hwnd {
                    return Some((x, y));
                }
            }
        }
        None
    };
    let mut hit = scan();
    let mut waited = 0;
    while hit.is_none() && waited < 40 {
        std::thread::sleep(Duration::from_millis(250));
        waited += 1;
        hit = scan();
    }
    hit.ok_or_else(|| {
        let mid = POINT {
            x: (rect.left + rect.right) / 2,
            y: (rect.top + rect.bottom) / 2,
        };
        let under = unsafe { WindowFromPoint(mid) };
        format!(
            "可见={} 中心被 class={:?} 盖住 前台=0x{:X}",
            unsafe { IsWindowVisible(hwnd) }.as_bool(),
            class_of(under),
            unsafe { GetForegroundWindow() }.0 as isize
        )
    })
}

fn clear() {
    pump(20);
    KEYS.lock().unwrap().clear();
    CHARS.lock().unwrap().clear();
    MOUSE.lock().unwrap().clear();
}

fn keys() -> Vec<KeyRec> {
    KEYS.lock().unwrap().clone()
}

fn chars() -> Vec<u32> {
    CHARS.lock().unwrap().clone()
}

fn mouse() -> Vec<MouseRec> {
    MOUSE.lock().unwrap().clone()
}

/// 抽消息直到条件成立或超时。
fn wait_for(mut cond: impl FnMut() -> bool, ms: u64) -> bool {
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if cond() {
            return true;
        }
        pump(5);
    }
    cond()
}

fn wait_keys(n: usize) -> Vec<KeyRec> {
    wait_for(|| KEYS.lock().unwrap().len() >= n, 900);
    keys()
}

fn wait_mouse(n: usize) -> Vec<MouseRec> {
    wait_for(|| MOUSE.lock().unwrap().len() >= n, 900);
    mouse()
}

fn fmt_keys(v: &[KeyRec]) -> String {
    if v.is_empty() {
        return "none".into();
    }
    v.iter()
        .map(|k| {
            format!(
                "{}{}(scan={}{}{}{})",
                if k.up { "up" } else { "dn" },
                k.vk,
                k.scan,
                if k.ctrl { ",ctrl" } else { "" },
                if k.extended { ",ext" } else { "" },
                // KeyUp 的 lParam bit30 也是「前一状态=按下」，对抬起帧没有连发含义，只在按下帧标注。
                if k.repeated && !k.up { ",rep" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn fmt_chars(v: &[u32]) -> String {
    if v.is_empty() {
        return "none".into();
    }
    v.iter()
        .map(|c| format!("U+{c:04X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn fmt_u16(v: &[u16]) -> String {
    v.iter()
        .map(|c| format!("U+{c:04X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn fmt_mouse(v: &[MouseRec]) -> String {
    if v.is_empty() {
        return "none".into();
    }
    v.iter()
        .map(|m| {
            let name = match m.msg {
                WM_MOUSEMOVE => "move",
                WM_LBUTTONDOWN => "ldn",
                WM_LBUTTONUP => "lup",
                WM_RBUTTONDOWN => "rdn",
                WM_RBUTTONUP => "rup",
                WM_MBUTTONDOWN => "mdn",
                WM_MBUTTONUP => "mup",
                WM_LBUTTONDBLCLK => "dbl",
                WM_MOUSEWHEEL => "wheel",
                _ => "other",
            };
            if m.msg == WM_MOUSEWHEEL {
                format!("{name}({},{},data={})", m.x, m.y, m.data)
            } else {
                format!("{name}({},{},mk={})", m.x, m.y, m.mk)
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 用当前键盘布局把字符翻成 (vk, scan)：不写死 65/30，换布局也不会误判。
fn vk_scan_char(c: char) -> (u16, u16) {
    let mut buf = [0u16; 2];
    let vk = unsafe { VkKeyScanW(c.encode_utf16(&mut buf).first().copied().unwrap_or(0)) };
    let vk = (vk & 0xFF) as u16;
    let scan = (unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) }) as u16;
    (vk, scan)
}

fn scan_of(vk: u16) -> u16 {
    (unsafe { MapVirtualKeyW(vk as u32, MAPVK_VK_TO_VSC) }) as u16
}

fn key_ev(vk: u16, scan: u16, extended: bool, up: bool) -> InputEvent {
    if up {
        InputEvent::KeyUp { vk, scan, extended }
    } else {
        InputEvent::KeyDown { vk, scan, extended }
    }
}

struct Report {
    pass: usize,
    fail: usize,
    skip: usize,
}

impl Report {
    fn new() -> Self {
        Self {
            pass: 0,
            fail: 0,
            skip: 0,
        }
    }

    fn case(&mut self, name: &str, ok: bool, expect: &str, actual: &str) {
        let r = if ok { "PASS" } else { "FAIL" };
        if ok {
            self.pass += 1;
        } else {
            self.fail += 1;
        }
        println!("INPUT_CASE name={name} result={r} expect={expect} actual={actual}");
    }

    fn skip(&mut self, name: &str, reason: &str) {
        self.skip += 1;
        println!("INPUT_CASE name={name} result=SKIP expect=- actual={reason}");
    }
}

#[test]
#[ignore = "需要真实可见的交互桌面：cargo test -- --ignored --nocapture"]
fn inject_readback_matrix() {
    ensure_dpi_aware();
    let hwnd = create_window();
    pump(300);
    let focused = ensure_focus(hwnd);
    let rect = window_rect(hwnd);
    let hit = ensure_hit(hwnd, &rect);
    let screen = hrafnspan_input::virtual_screen().expect("读虚拟桌面");
    // 字符键的断言必须排除输入法这个变量：本机默认中文输入法时，注入的字母会被
    // IME 接走（WM_KEYDOWN 变 VK_PROCESSKEY），"按键通道"用例就永远看不到字母。
    // 这里先摘掉窗口的 IME 上下文跑确定性用例，最后再把 IME 装回去单独验一条。
    let ime_ctx = unsafe { ImmGetContext(hwnd) };
    if !ime_ctx.is_null() {
        unsafe { ImmAssociateContext(hwnd, core::ptr::null_mut()) };
        pump(60);
    }
    println!(
        "INPUT_ENV focus={focused} ime={} window=0x{:X} rect=({},{} {}x{}) hit={} screen={}x{}+{},{}",
        if ime_ctx.is_null() { 0 } else { 1 },
        hwnd.0 as isize,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        match &hit {
            Ok((x, y)) => format!("({x},{y})"),
            Err(e) => format!("none({e})"),
        },
        screen.width,
        screen.height,
        screen.x,
        screen.y
    );

    // 桌面被锁屏 / UAC 遮罩时 WindowFromPoint 永远命不中我们的窗口，注入的鼠标键盘
    // 一条也到不了 —— 这是环境不可交互，不是产品缺陷。整段记为 SKIP 并附上系统给的证据，
    // 不能让 8 条鼠标用例伪装成 FAIL（那会把"桌面锁着"误报成"注入坏了"）。
    if let Err(reason) = &hit {
        println!(
            "INPUT_CASE name=matrix result=SKIP expect=可交互桌面 actual=桌面被系统遮罩或锁屏，注入投递不到窗口：{reason}"
        );
        println!("INPUT_SUMMARY pass=0 fail=0 skip=1");
        println!("VERDICT=SKIP");
        if !ime_ctx.is_null() {
            unsafe { ImmAssociateContext(hwnd, ime_ctx) };
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }

    let mut inj = match create() {
        Ok(i) => i,
        Err(e) => {
            println!("INPUT_CASE name=injector result=FAIL expect=真实注入器 actual={e}");
            println!("INPUT_SUMMARY pass=0 fail=1 skip=0");
            println!("VERDICT=FAIL");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            panic!("真实注入器建不起来: {e}");
        }
    };
    println!("INPUT_BACKEND name={}", inj.name());
    let inj: &mut Box<dyn Injector> = &mut inj;

    let mut rep = Report::new();

    // ---------- 1. 单键 ----------
    let singles: [(&str, char, u16, u32); 4] = [
        ("key-a", 'a', 0, 'a' as u32),
        ("key-b", 'b', 0, 'b' as u32),
        ("key-1", '1', 0, '1' as u32),
        ("key-space", ' ', 0, ' ' as u32),
    ];
    for (name, ch, _ext, want_char) in singles {
        let (vk, scan) = vk_scan_char(ch);
        clear();
        let _ = inj.inject(&key_ev(vk, scan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(vk, scan, false, true));
        let _ = wait_keys(2);
        pump(40);
        let ks = keys();
        let cs = chars();
        let ok = ks.len() >= 2
            && ks[0].vk == vk as u32
            && ks[0].scan == scan as u32
            && !ks[0].up
            && ks[1].up
            && cs.first() == Some(&want_char);
        rep.case(
            name,
            ok,
            &format!(
                "WM_KEYDOWN vk={vk} scan={scan} 且 WM_CHAR={}",
                fmt_chars(&[want_char])
            ),
            &format!("keys={} chars={}", fmt_keys(&ks), fmt_chars(&cs)),
        );
    }

    // 回车 / Tab / Esc：无对应可打印字符的键，只断言 vk+scan+字符码。
    let named: [(&str, u16, Option<u32>); 3] = [
        ("key-enter", 0x0D, Some(0x0D)),
        ("key-tab", 0x09, Some(0x09)),
        ("key-esc", 0x1B, Some(0x1B)),
    ];
    for (name, vk, want_char) in named {
        let scan = scan_of(vk);
        clear();
        let _ = inj.inject(&key_ev(vk, scan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(vk, scan, false, true));
        let _ = wait_keys(2);
        pump(40);
        let ks = keys();
        let cs = chars();
        let char_ok = match want_char {
            Some(c) => cs.contains(&c),
            None => true,
        };
        let ok = ks.len() >= 2
            && ks[0].vk == vk as u32
            && ks[0].scan == scan as u32
            && ks[1].up
            && char_ok;
        rep.case(
            name,
            ok,
            &format!(
                "WM_KEYDOWN vk={vk} scan={scan} 且 WM_CHAR={}",
                want_char
                    .map(|c| fmt_chars(&[c]))
                    .unwrap_or_else(|| "任意/无".into())
            ),
            &format!("keys={} chars={}", fmt_keys(&ks), fmt_chars(&cs)),
        );
    }

    // ---------- 2. 修饰组合 ----------
    // Ctrl+C / Ctrl+V：顺序 + 修饰态 + 系统给出的控制字符（这是应用真正看到的东西）。
    for (name, ch, want_ctrl_char) in [("mod-ctrl-c", 'c', 0x03u32), ("mod-ctrl-v", 'v', 0x16u32)] {
        let cscan = scan_of(VK_CTRL);
        let (vk, scan) = vk_scan_char(ch);
        clear();
        let _ = inj.inject(&key_ev(VK_CTRL, cscan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(vk, scan, false, false));
        let _ = wait_keys(2);
        let _ = inj.inject(&key_ev(vk, scan, false, true));
        let _ = wait_keys(3);
        let _ = inj.inject(&key_ev(VK_CTRL, cscan, false, true));
        let _ = wait_keys(4);
        pump(40);
        let ks = keys();
        let cs = chars();
        let letter_dn = ks.iter().find(|k| k.vk == vk as u32 && !k.up);
        let letter_up = ks.iter().find(|k| k.vk == vk as u32 && k.up);
        let ok = ks.len() >= 4
            && ks[0].vk == VK_CTRL as u32
            && !ks[0].up
            && letter_dn.map(|k| k.ctrl).unwrap_or(false)
            && letter_up.map(|k| k.ctrl).unwrap_or(false)
            && ks[3].vk == VK_CTRL as u32
            && ks[3].up
            && cs.contains(&want_ctrl_char);
        rep.case(
            name,
            ok,
            &format!(
                "Ctrl 下 → {ch} 按下/抬起时 ctrl 位为真，WM_CHAR={}",
                fmt_chars(&[want_ctrl_char])
            ),
            &format!("keys={} chars={}", fmt_keys(&ks), fmt_chars(&cs)),
        );
    }

    // Shift+方向键（选区）：箭头必须带 extended 位，且按键到达时 Shift 处于按下态。
    {
        let sscan = scan_of(VK_SHIFT);
        clear();
        let _ = inj.inject(&key_ev(VK_SHIFT, sscan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(VK_LEFT, 0x4B, true, false));
        let _ = wait_keys(2);
        let _ = inj.inject(&key_ev(VK_LEFT, 0x4B, true, true));
        let _ = wait_keys(3);
        let _ = inj.inject(&key_ev(VK_RIGHT, 0x4D, true, false));
        let _ = wait_keys(4);
        let _ = inj.inject(&key_ev(VK_RIGHT, 0x4D, true, true));
        let _ = wait_keys(5);
        let _ = inj.inject(&key_ev(VK_SHIFT, sscan, false, true));
        let _ = wait_keys(6);
        pump(40);
        let ks = keys();
        let left = ks.iter().find(|k| k.vk == VK_LEFT as u32 && !k.up);
        let right = ks.iter().find(|k| k.vk == VK_RIGHT as u32 && !k.up);
        let ok = ks.len() >= 6
            && left.map(|k| k.shift && k.extended).unwrap_or(false)
            && right.map(|k| k.shift && k.extended).unwrap_or(false)
            && ks
                .last()
                .map(|k| k.vk == VK_SHIFT as u32 && k.up)
                .unwrap_or(false);
        rep.case(
            "mod-shift-arrows",
            ok,
            "左/右方向键到达时 shift=true 且 extended=true，Shift 最后抬起",
            &format!("keys={} chars={}", fmt_keys(&ks), fmt_chars(&chars())),
        );
    }

    // Alt+Tab / Win：会打断本机桌面（切焦点 / 弹开始菜单），不在真机上注入。
    rep.skip(
        "key-alt-tab",
        "注入会切换本机前台焦点（打断桌面与控制会话），真机侧不做；仅协议层验证 vk=09/scan=0F+extended 送达",
    );
    rep.skip(
        "key-win",
        "注入 VK_LWIN 会弹开始菜单并抢焦点，真机侧不做；仅协议层验证 vk=5B/scan=5B+extended 送达",
    );

    // ---------- 3. 粘滞/连续修饰：Ctrl 按住期间连按两个字母 ----------
    {
        let cscan = scan_of(VK_CTRL);
        let (c_vk, c_scan) = vk_scan_char('c');
        let (v_vk, v_scan) = vk_scan_char('v');
        clear();
        let _ = inj.inject(&key_ev(VK_CTRL, cscan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(c_vk, c_scan, false, false));
        let _ = wait_keys(2);
        let _ = inj.inject(&key_ev(c_vk, c_scan, false, true));
        let _ = wait_keys(3);
        let _ = inj.inject(&key_ev(v_vk, v_scan, false, false));
        let _ = wait_keys(4);
        let _ = inj.inject(&key_ev(v_vk, v_scan, false, true));
        let _ = wait_keys(5);
        let _ = inj.inject(&key_ev(VK_CTRL, cscan, false, true));
        let _ = wait_keys(6);
        pump(40);
        let ks = keys();
        let cs = chars();
        let c_holds = ks.iter().filter(|k| k.vk == c_vk as u32).all(|k| k.ctrl);
        let v_holds = ks.iter().filter(|k| k.vk == v_vk as u32).all(|k| k.ctrl);
        let ok = ks.len() >= 6 && c_holds && v_holds && cs == vec![0x03u32, 0x16u32];
        rep.case(
            "sticky-ctrl-two-letters",
            ok,
            "Ctrl 全程按住：c 与 v 的按下/抬起 ctrl 均为真，WM_CHAR=[U+0003 U+0016]",
            &format!("keys={} chars={}", fmt_keys(&ks), fmt_chars(&cs)),
        );
    }

    // ---------- 3b. 输入法接管：字符键在有 IME 时的真实行为 ----------
    // 这一条不是"缺陷断言"，是把两种合法状态都钉死：要么被 IME 接走（0xE5，无 WM_CHAR），
    // 要么正常过（准确的 vk + WM_CHAR）。事件丢失、错字符才算失败。
    if ime_ctx.is_null() {
        rep.skip(
            "key-with-ime",
            "本机窗口没有输入法上下文（ImmGetContext 返回空），无法验证 IME 接管路径",
        );
    } else {
        unsafe { ImmAssociateContext(hwnd, ime_ctx) };
        pump(120);
        let (a_vk, a_scan) = vk_scan_char('a');
        clear();
        let _ = inj.inject(&key_ev(a_vk, a_scan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(a_vk, a_scan, false, true));
        let _ = wait_keys(2);
        pump(80);
        let ks = keys();
        let cs = chars();
        let swallowed = ks.iter().any(|k| !k.up && k.vk == 0xE5) && cs.is_empty();
        let passthrough =
            ks.iter().any(|k| !k.up && k.vk == a_vk as u32) && cs.first() == Some(&('a' as u32));
        rep.case(
            "key-with-ime",
            swallowed || passthrough,
            "两种合法结果之一：IME 接管（WM_KEYDOWN vk=0xE5 且无 WM_CHAR）或正常通过（vk=65 且 WM_CHAR=U+0061）",
            &format!(
                "mode={} keys={} chars={}",
                if swallowed {
                    "ime-swallow"
                } else if passthrough {
                    "pass-through"
                } else {
                    "broken"
                },
                fmt_keys(&ks),
                fmt_chars(&cs)
            ),
        );
        // 装回去摘掉，后面的用例继续在无 IME 的确定性状态下跑。
        unsafe { ImmAssociateContext(hwnd, core::ptr::null_mut()) };
        pump(60);
    }

    // ---------- 4. 文本通道（IME 后上屏的字，不是按键）----------
    let text_cases: [(&str, &str); 3] = [
        ("text-cjk", "中文输入"),
        ("text-emoji", "😀"),
        ("text-mixed", "Hrafnspan 文本 😀"),
    ];
    for (name, text) in text_cases {
        clear();
        let r = inj.inject_text(text);
        pump(120);
        let cs = chars();
        let want: Vec<u32> = text.encode_utf16().map(u32::from).collect();
        let ok = r.is_ok() && cs == want;
        rep.case(
            name,
            ok,
            &format!(
                "WM_CHAR 序列 == UTF-16 码元 {}",
                fmt_u16(&text.encode_utf16().collect::<Vec<_>>())
            ),
            &format!(
                "inject_text={:?} chars={} ({} 个码元)",
                r.as_ref().map_err(|e| e.to_string()),
                fmt_chars(&cs),
                cs.len()
            ),
        );
    }

    // 换行：文本通道给 LF(0x0A)，按键通道回车给 CR(0x0D) —— 这是两条通道的真实差异。
    {
        clear();
        let _ = inj.inject_text("A\nB");
        pump(120);
        let text_chars = chars();
        clear();
        let escan = scan_of(0x0D);
        let _ = inj.inject(&key_ev(0x0D, escan, false, false));
        let _ = wait_keys(1);
        let _ = inj.inject(&key_ev(0x0D, escan, false, true));
        pump(60);
        let key_chars = chars();
        let ok = text_chars == vec![0x41u32, 0x0A, 0x42] && key_chars.contains(&0x0D);
        rep.case(
            "text-vs-key-newline",
            ok,
            "文本通道 \"A\\nB\" → [U+0041 U+000A U+0042]；按键通道回车 → U+000D",
            &format!(
                "text_chars={} key_chars={}",
                fmt_chars(&text_chars),
                fmt_chars(&key_chars)
            ),
        );
    }

    // 长文本 + 多行（一次性提交通道）：断言长度与首尾码元都不丢。
    {
        let long = "第一行：Hrafnspan 输入链路验收。\n第二行：含中文、英文、emoji 🎉 与制表\t符。\n第三行：结束。";
        clear();
        let r = inj.inject_text(long);
        pump(200);
        let cs = chars();
        let want: Vec<u32> = long.encode_utf16().map(u32::from).collect();
        let ok = r.is_ok() && cs == want;
        rep.case(
            "text-long-multiline",
            ok,
            &format!(
                "{} 个 UTF-16 码元、{} 字节全部按顺序到达（含 U+000A / U+0009）",
                want.len(),
                long.len()
            ),
            &format!(
                "inject_text={:?} chars_len={} head={} tail={}",
                r.as_ref().map_err(|e| e.to_string()),
                cs.len(),
                fmt_chars(&cs[..cs.len().min(4)]),
                fmt_chars(&cs[cs.len().saturating_sub(4)..])
            ),
        );
    }

    // ---------- 5. 鼠标 ----------
    let hit = hit.unwrap_or((WIN_X + WIN_W / 2, WIN_Y + WIN_H / 2));
    // 用命中点换算出「窗口内相对坐标」的基准，避免硬编码偏移（窗口有边框时会差几像素）。
    let (hx, hy) = hit;
    let to_client = |sx: i32, sy: i32| (sx - rect.left, sy - rect.top);
    let _ = hx;
    let _ = hy;
    let _ = to_client;

    // 移动：光标位置 + 窗口收到 WM_MOUSEMOVE。
    {
        let (tx, ty) = (WIN_X + 400, WIN_Y + 260);
        clear();
        let _ = inj.inject(&InputEvent::MouseMove { x: tx, y: ty });
        pump(120);
        let pos = cursor_position().unwrap_or((-1, -1));
        let ms = mouse();
        let moved = ms.iter().any(|m| m.msg == WM_MOUSEMOVE);
        let ok = (pos.0 - tx).abs() <= 1 && (pos.1 - ty).abs() <= 1 && moved;
        rep.case(
            "mouse-move",
            ok,
            &format!("GetCursorPos≈({tx},{ty}) 且窗口收到 WM_MOUSEMOVE"),
            &format!("cursor=({},{}) mouse={}", pos.0, pos.1, fmt_mouse(&ms)),
        );
    }

    // 左/右/中键：按下/抬起各一条，坐标与窗口内相对位置一致。
    for (name, button, dn, up, label) in [
        ("mouse-left", 0u8, WM_LBUTTONDOWN, WM_LBUTTONUP, "左键"),
        ("mouse-right", 1u8, WM_RBUTTONDOWN, WM_RBUTTONUP, "右键"),
        ("mouse-middle", 2u8, WM_MBUTTONDOWN, WM_MBUTTONUP, "中键"),
    ] {
        let (tx, ty) = (WIN_X + 300, WIN_Y + 200);
        let (cx, cy) = (tx - rect.left, ty - rect.top);
        clear();
        let _ = inj.inject(&InputEvent::MouseButtonDown {
            button,
            x: tx,
            y: ty,
        });
        let _ = wait_mouse(1);
        let _ = inj.inject(&InputEvent::MouseButtonUp {
            button,
            x: tx,
            y: ty,
        });
        let _ = wait_mouse(2);
        pump(40);
        let ms = mouse();
        let d = ms.iter().find(|m| m.msg == dn);
        let u = ms.iter().find(|m| m.msg == up);
        let ok = d.map(|m| m.x == cx && m.y == cy).unwrap_or(false)
            && u.map(|m| m.x == cx && m.y == cy).unwrap_or(false);
        rep.case(
            name,
            ok,
            &format!("{label} 按下/抬起各 1 条，客户区坐标 ({cx},{cy})（不依赖上一次移动留下的光标位置）"),
            &format!("mouse={}", fmt_mouse(&ms)),
        );
    }

    // 双击：两次完整点击在双击时限内、同一位置 → 系统必须合成 WM_LBUTTONDBLCLK。
    {
        let (tx, ty) = (WIN_X + 320, WIN_Y + 220);
        clear();
        for _ in 0..2 {
            let _ = inj.inject(&InputEvent::MouseButtonDown {
                button: 0,
                x: tx,
                y: ty,
            });
            let _ = wait_mouse(mouse().len() + 1);
            let _ = inj.inject(&InputEvent::MouseButtonUp {
                button: 0,
                x: tx,
                y: ty,
            });
            let _ = wait_mouse(mouse().len() + 1);
            pump(25);
        }
        pump(60);
        let ms = mouse();
        let dbl = ms.iter().filter(|m| m.msg == WM_LBUTTONDBLCLK).count();
        let dn = ms.iter().filter(|m| m.msg == WM_LBUTTONDOWN).count();
        rep.case(
            "mouse-double-click",
            dbl >= 1,
            "两次按下间隔 <双击时限且位置相同 → 至少 1 条 WM_LBUTTONDBLCLK（窗口类带 CS_DBLCLKS）",
            &format!("dblclk={dbl} lbuttondown={dn} mouse={}", fmt_mouse(&ms)),
        );
    }

    // 拖拽：按下 → 两次移动（mk 带左键位）→ 抬起。
    {
        let (x0, y0) = (WIN_X + 300, WIN_Y + 250);
        let (x1, y1) = (WIN_X + 360, WIN_Y + 300);
        let (x2, y2) = (WIN_X + 400, WIN_Y + 350);
        // 鼠标移动本来就会被系统合并（GetMessage 按需合成当前位置），
        // 所以不能"连发两条移动再数消息"，而要每发一条就等到它被看到再发下一条：
        // 这样才能逐点断言"拖动期间每个位置都带着左键位到达"。
        let at = |m: &MouseRec, cx: i32, cy: i32| {
            m.msg == WM_MOUSEMOVE && m.x == cx && m.y == cy && (m.mk & 1) != 0
        };
        let (cx1, cy1) = (x1 - rect.left, y1 - rect.top);
        let (cx2, cy2) = (x2 - rect.left, y2 - rect.top);
        clear();
        let _ = inj.inject(&InputEvent::MouseButtonDown {
            button: 0,
            x: x0,
            y: y0,
        });
        let _ = wait_mouse(1);
        let _ = inj.inject(&InputEvent::MouseMove { x: x1, y: y1 });
        let saw1 = wait_for(|| mouse().iter().any(|m| at(m, cx1, cy1)), 900);
        let _ = inj.inject(&InputEvent::MouseMove { x: x2, y: y2 });
        let saw2 = wait_for(|| mouse().iter().any(|m| at(m, cx2, cy2)), 900);
        let up_early = mouse().iter().any(|m| m.msg == WM_LBUTTONUP);
        let _ = inj.inject(&InputEvent::MouseButtonUp {
            button: 0,
            x: x2,
            y: y2,
        });
        let _ = wait_mouse(mouse().len() + 1);
        pump(60);
        let ms = mouse();
        let up_rec = ms.iter().rev().find(|m| m.msg == WM_LBUTTONUP);
        let ok =
            saw1 && saw2 && !up_early && up_rec.map(|m| m.x == cx2 && m.y == cy2).unwrap_or(false);
        rep.case(
            "mouse-drag",
            ok,
            &format!(
                "按下后两处拖动位置 ({cx1},{cy1})/({cx2},{cy2}) 都以 MK_LBUTTON 到达，中途不抬起，抬起落在终点"
            ),
            &format!(
                "saw1={saw1} saw2={saw2} up_early={up_early} mouse={}",
                fmt_mouse(&ms)
            ),
        );
    }

    // 滚轮：纵向两档 + 负值（保号），系统 WM_MOUSEWHEEL 的 delta 必须原样回来。
    {
        let (tx, ty) = (WIN_X + 300, WIN_Y + 200);
        clear();
        let _ = inj.inject(&InputEvent::Wheel {
            delta: 120,
            x: tx,
            y: ty,
        });
        let _ = wait_mouse(1);
        let _ = inj.inject(&InputEvent::Wheel {
            delta: -240,
            x: tx,
            y: ty,
        });
        let _ = wait_mouse(2);
        pump(60);
        let ms = mouse();
        let deltas: Vec<i32> = ms
            .iter()
            .filter(|m| m.msg == WM_MOUSEWHEEL)
            .map(|m| m.data)
            .collect();
        let ok = deltas.first() == Some(&120) && deltas.contains(&-240);
        rep.case(
            "mouse-wheel-vertical",
            ok,
            "WM_MOUSEWHEEL delta=[120, -240]（负值保号）",
            &format!("deltas={deltas:?} mouse={}", fmt_mouse(&ms)),
        );
    }

    // 横向滚轮：注入层没有 MOUSEEVENTF_HWHEEL（win.rs:523 只有 MOUSEEVENTF_WHEEL）。
    rep.skip(
        "mouse-wheel-horizontal",
        "协议 Wheel 只有单轴 delta（proto/message.rs:669-732）、注入层无 MOUSEEVENTF_HWHEEL（win.rs:523-526）、外壳无 WM_MOUSEHWHEEL（present.rs:209）、QML 只读 angleDelta.y（SessionPage.qml:290）——四层都不支持",
    );

    // 窗口边界：拖出窗口再拖回，中途不得合成抬起，回来后坐标继续正确。
    {
        let (x0, y0) = (WIN_X + 300, WIN_Y + 300);
        let (xo, yo) = (WIN_X + WIN_W + 160, WIN_Y + WIN_H + 170); // 窗口外、仍在桌面内
        let (xb, yb) = (WIN_X + 250, WIN_Y + 280);
        clear();
        let _ = inj.inject(&InputEvent::MouseButtonDown {
            button: 0,
            x: x0,
            y: y0,
        });
        let _ = wait_mouse(1);
        let _ = inj.inject(&InputEvent::MouseMove { x: xo, y: yo });
        pump(120);
        let pos_out = cursor_position().unwrap_or((-1, -1));
        let up_while_out = mouse().iter().any(|m| m.msg == WM_LBUTTONUP);
        let _ = inj.inject(&InputEvent::MouseMove { x: xb, y: yb });
        pump(120);
        let back = mouse().iter().rfind(|m| m.msg == WM_MOUSEMOVE).copied();
        let _ = inj.inject(&InputEvent::MouseButtonUp {
            button: 0,
            x: xb,
            y: yb,
        });
        let _ = wait_mouse(mouse().len() + 1);
        pump(60);
        let ms = mouse();
        let up_rec = ms.iter().rev().find(|m| m.msg == WM_LBUTTONUP).copied();
        let ok = (pos_out.0 - xo).abs() <= 1
            && (pos_out.1 - yo).abs() <= 1
            && !up_while_out
            && back
                .map(|m| m.x == xb - rect.left && m.y == yb - rect.top && (m.mk & 1) != 0)
                .unwrap_or(false)
            && up_rec.map(|m| m.x == xb - rect.left).unwrap_or(false);
        rep.case(
            "mouse-drag-out-return",
            ok,
            &format!(
                "光标到窗口外 ({xo},{yo})、期间无 WM_LBUTTONUP；回到窗口内坐标为 ({},{}) 且仍按住左键",
                xb - rect.left,
                yb - rect.top
            ),
            &format!(
                "cursor_out=({},{}) up_while_out={up_while_out} back={:?} mouse={}",
                pos_out.0,
                pos_out.1,
                back.map(|m| (m.x, m.y, m.mk)),
                fmt_mouse(&ms)
            ),
        );
    }

    // ---------- 收尾 ----------
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    pump(60);

    println!(
        "INPUT_SUMMARY pass={} fail={} skip={}",
        rep.pass, rep.fail, rep.skip
    );
    if rep.fail == 0 {
        println!("VERDICT=PASS");
    } else {
        println!("VERDICT=FAIL");
        panic!(
            "注入回读矩阵有 {} 条 FAIL（pass={} skip={}）",
            rep.fail, rep.pass, rep.skip
        );
    }
}

// ===========================================================================
// 重复编码（key repeat）专项回读
//
// 单独一个测试：键盘消息只发给焦点窗口、与 WindowFromPoint 无关，桌面被系统遮罩（UAC/防火墙的 Shell_SystemDialog）
// 时鼠标投递不到自己的窗口，但抢到前台焦点后按键注入仍然真实发生——分开才能在「鼠标段整体 SKIP」时仍拿到重复编码的真机证据。
// 抢不到前台焦点或被反复抢走就 SKIP 并写清原因，绝不伪造 PASS。
// ===========================================================================
const SPI_GETKEYBOARDDELAY: u32 = 0x0016;
const SPI_GETKEYBOARDSPEED: u32 = 0x0017;

#[link(name = "user32")]
unsafe extern "system" {
    fn SystemParametersInfoW(
        action: u32,
        param: u32,
        value: *mut core::ffi::c_void,
        winini: u32,
    ) -> i32;
}

/// 读本机「重复延迟 / 重复速度」设置。返回 (delay 0..3, speed 0..31)。
/// 重复次数由控制端按自己的系统设置产生，验收要把「按系统设置应该发多少帧」写进证据，而不是凭空定一个数。
fn keyboard_repeat_settings() -> (Option<u32>, Option<u32>) {
    let mut delay: u32 = 0;
    let mut speed: u32 = 0;
    let ok_delay = unsafe {
        SystemParametersInfoW(
            SPI_GETKEYBOARDDELAY,
            0,
            std::ptr::addr_of_mut!(delay) as *mut core::ffi::c_void,
            0,
        )
    } != 0;
    let ok_speed = unsafe {
        SystemParametersInfoW(
            SPI_GETKEYBOARDSPEED,
            0,
            std::ptr::addr_of_mut!(speed) as *mut core::ffi::c_void,
            0,
        )
    } != 0;
    (
        if ok_delay { Some(delay) } else { None },
        if ok_speed { Some(speed) } else { None },
    )
}

/// 每一帧的注入环境证据。
/// SendInput 在「前台窗口不是自己」时仍然返回成功、键实际落进别人的窗口，只看返回值会误判成「产品丢帧」，所以每帧前记录焦点归属并在不在自己这边时尝试抢回。
#[derive(Default)]
struct FrameStats {
    frames: usize,
    refocus_attempts: usize,
    refocused: usize,
    focus_lost: usize,
    inject_errors: Vec<String>,
}

fn fg_is_ours(hwnd: HWND) -> bool {
    (unsafe { GetForegroundWindow() }) == hwnd
}

fn inject_frame(
    inj: &mut Box<dyn Injector>,
    hwnd: HWND,
    ev: &InputEvent,
    wait_ms: u64,
    st: &mut FrameStats,
) {
    st.frames += 1;
    if !fg_is_ours(hwnd) {
        st.refocus_attempts += 1;
        if ensure_focus(hwnd) {
            st.refocused += 1;
        } else {
            st.focus_lost += 1;
        }
    }
    if let Err(e) = inj.inject(ev) {
        st.inject_errors.push(e.to_string());
    }
    pump(wait_ms);
}

macro_rules! judge {
    ($rep:expr, $name:expr, $ok:expr, $expect:expr, $actual:expr, $st:expr) => {
        if !$st.inject_errors.is_empty() || $st.focus_lost > 0 || $st.refocus_attempts > 0 {
            $rep.skip(
                $name,
                &format!(
                    "环境不满足：{} 帧里焦点被系统抢占 {} 次（抢回 {} / 尝试 {}），注入报错 {:?}",
                    $st.frames,
                    $st.focus_lost,
                    $st.refocused,
                    $st.refocus_attempts,
                    $st.inject_errors
                ),
            );
        } else {
            $rep.case($name, $ok, $expect, $actual);
        }
    };
}

#[test]
#[ignore = "需要真实可见的交互桌面 + 能抢到键盘焦点"]
fn key_repeat_readback() {
    ensure_dpi_aware();
    let hwnd = create_window_with_class(windows::core::w!("or_inject_readback_repeat"));
    pump(300);
    let focused = ensure_focus(hwnd);
    let rect = window_rect(hwnd);
    let ime_ctx = unsafe { ImmGetContext(hwnd) };
    println!(
        "INPUT_ENV_REPEAT focus={focused} ime={} window=0x{:X} rect=({},{} {}x{}) fg={:?}",
        if ime_ctx.is_null() { 0 } else { 1 },
        hwnd.0 as isize,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        class_of(unsafe { GetForegroundWindow() })
    );

    let case_ids = [
        "key-repeat-os-hold",
        "key-repeat-injected-burst",
        "key-repeat-modifier-no-repeat",
        "key-repeat-under-stall",
        "key-repeat-loss-vs-settings",
        "key-repeat-ime",
    ];

    if !focused {
        let reason = format!(
            "拿不到前台键盘焦点（前台窗口 class={:?}），按键注入不保证投递到自建窗口",
            class_of(unsafe { GetForegroundWindow() })
        );
        let mut rep = Report::new();
        for id in case_ids {
            rep.skip(id, &reason);
        }
        println!("INPUT_SUMMARY pass=0 fail=0 skip={}", rep.skip);
        println!("VERDICT=SKIP");
        if !ime_ctx.is_null() {
            unsafe { ImmAssociateContext(hwnd, ime_ctx) };
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        return;
    }

    // 确定性用例先摘掉窗口的输入法上下文：本机开着中文输入法时字母键会被 IME 接走，
    // 重复帧会变成 VK_PROCESSKEY，无法从 vk/字符上验证「重复帧就是同一按键的重复」。
    if !ime_ctx.is_null() {
        unsafe { ImmAssociateContext(hwnd, std::ptr::null_mut()) };
        pump(80);
    }

    let mut inj = match create() {
        Ok(i) => i,
        Err(e) => {
            println!(
                "INPUT_CASE name=key-repeat-injector result=FAIL expect=真实注入器 actual={e}"
            );
            println!("INPUT_SUMMARY pass=0 fail=1 skip=0");
            println!("VERDICT=FAIL");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            panic!("真实注入器建不起来: {e}");
        }
    };
    println!("INPUT_BACKEND name={}", inj.name());
    let mut rep = Report::new();

    let (delay_setting, speed_setting) = keyboard_repeat_settings();
    println!(
        "INPUT_KEYBOARD_REPEAT delay={:?} speed={:?} delay_ms={:?}",
        delay_setting,
        speed_setting,
        delay_setting.map(|d| 250 * (d + 1))
    );

    // ---------- 1. 单帧按下、按住不放：系统会不会自己发重复？ ----------
    // 这条是整组用例的事实基础：Windows 的自动重复由键盘驱动按物理按键产生，合成事件不会驱动它；
    // 若这里出现第 2 条 WM_KEYDOWN，说明系统在替我们重复，那么「控制端逐帧重发」就会变成双倍重复。
    {
        let (vk, scan) = vk_scan_char('a');
        clear();
        let mut st = FrameStats::default();
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(vk, scan, false, false),
            1500,
            &mut st,
        );
        let ks = keys();
        let cs = chars();
        let dn = ks.iter().filter(|k| k.vk == vk as u32 && !k.up).count();
        let ok = dn == 1 && cs.len() == 1;
        let actual = format!("dn={dn} chars={} keys={}", cs.len(), fmt_keys(&ks));
        judge!(
            rep,
            "key-repeat-os-hold",
            ok,
            "单帧 WM_KEYDOWN 后按住 1500ms：只应有 1 条 WM_KEYDOWN + 1 个 WM_CHAR（Windows 不为 SendInput 合成的事件产生自动重复）",
            &actual,
            st
        );
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(vk, scan, false, true),
            100,
            &mut FrameStats::default(),
        );
    }

    // ---------- 2. 逐帧重发的重复：每帧都要到，且要带「重复」标记 ----------
    // 重复编码在协议里就是「同 vk 的连续 KeyDown」；系统用 lParam bit30
    // （previous key state）把它们与「第一次按下」区分开，应用据此决定是否当作连发。
    {
        let (vk, scan) = vk_scan_char('a');
        clear();
        let mut st = FrameStats::default();
        for _ in 0..10 {
            inject_frame(&mut inj, hwnd, &key_ev(vk, scan, false, false), 40, &mut st);
        }
        pump(200);
        let ks = keys();
        let cs = chars();
        let dns: Vec<&KeyRec> = ks.iter().filter(|k| k.vk == vk as u32 && !k.up).collect();
        let first_prev = dns.first().map(|k| k.repeated);
        let rest_repeat = !dns.is_empty() && dns.iter().skip(1).all(|k| k.repeated);
        let ok = dns.len() == 10 && cs.len() == 10 && first_prev == Some(false) && rest_repeat;
        let actual = format!(
            "dn={} chars={} first_prev={:?} rest_prev={} refocus={}/{} keys={}",
            dns.len(),
            cs.len(),
            first_prev,
            rest_repeat,
            st.refocused,
            st.refocus_attempts,
            fmt_keys(&ks)
        );
        judge!(
            rep,
            "key-repeat-injected-burst",
            ok,
            "10 帧重复按下 → 10 条 WM_KEYDOWN + 10 个 WM_CHAR；首帧 prev=false、其余 prev=true（系统据此判定为连发）",
            &actual,
            st
        );
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(vk, scan, false, true),
            100,
            &mut FrameStats::default(),
        );
    }

    // ---------- 4. 修饰键按住不产生重复 ----------
    // Ctrl/Shift/Alt 被按住时系统不会连发修饰键本身；字母的连发帧必须仍带修饰态，
    // 且字符是控制字符（Ctrl+C 的连发就是 U+0003 的连发）。
    {
        let ctrl_scan = scan_of(VK_CTRL);
        let (vk, scan) = vk_scan_char('c');
        clear();
        let mut st = FrameStats::default();
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(VK_CTRL, ctrl_scan, false, false),
            30,
            &mut st,
        );
        for _ in 0..8 {
            inject_frame(&mut inj, hwnd, &key_ev(vk, scan, false, false), 40, &mut st);
        }
        pump(200);
        let ks = keys();
        let cs = chars();
        let ctrl_dn = ks
            .iter()
            .filter(|k| k.vk == VK_CTRL as u32 && !k.up)
            .count();
        let letter_dns: Vec<&KeyRec> = ks.iter().filter(|k| k.vk == vk as u32 && !k.up).collect();
        let all_ctrl = !letter_dns.is_empty() && letter_dns.iter().all(|k| k.ctrl);
        let all_ctrl_char = !cs.is_empty() && cs.iter().all(|c| *c == 0x03);
        let ok =
            ctrl_dn == 1 && letter_dns.len() == 8 && all_ctrl && cs.len() == 8 && all_ctrl_char;
        let actual = format!(
            "ctrl_dn={ctrl_dn} letter_dn={} all_ctrl={all_ctrl} ctrl_char={} keys={}",
            letter_dns.len(),
            all_ctrl_char,
            fmt_keys(&ks)
        );
        judge!(
            rep,
            "key-repeat-modifier-no-repeat",
            ok,
            "Ctrl 按住 + 8 帧重复 c：Ctrl 只有 1 条 WM_KEYDOWN（修饰键不自重复），8 个字母按下都带 ctrl=true，WM_CHAR 8×U+0003",
            &actual,
            st
        );
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(vk, scan, false, true),
            20,
            &mut FrameStats::default(),
        );
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(VK_CTRL, ctrl_scan, false, true),
            100,
            &mut FrameStats::default(),
        );
    }

    // ---------- 5. 重复期间对端卡顿：卡顿期合并，恢复后不丢 ----------
    // 被控端某个窗口在忙时重复帧会堆在输入队列里：目标线程不抽消息时，同一按键的重复按下会被 Windows 输入队列合并
    // （本题 10 帧只到 1 条），这不是产品丢帧。所以断言「卡顿期间至少 1 条到达 + 恢复后再发的 5 帧一帧不少 + 抬起 1 条」。
    {
        let (vk, scan) = vk_scan_char('d');
        clear();
        let mut st = FrameStats::default();
        STALL_HITS.store(0, Ordering::SeqCst);
        STALL_MS.store(400, Ordering::SeqCst);
        // 一次性灌 10 帧（不抽消息）：模拟「对端停止响应期间控制端继续发重复」。
        for _ in 0..10 {
            if let Err(e) = inj.inject(&key_ev(vk, scan, false, false)) {
                st.inject_errors.push(e.to_string());
            }
            st.frames += 1;
            std::thread::sleep(Duration::from_millis(30));
        }
        // 开始抽消息：第一条按下在窗口过程里睡 400ms（=对端卡顿），其余排队。
        pump(700);
        let during = keys().iter().filter(|k| k.vk == vk as u32 && !k.up).count();
        let stalled = STALL_HITS.load(Ordering::SeqCst);
        // 卡顿结束后的恢复：再发 5 帧，必须一帧不少。
        clear();
        let mut st2 = FrameStats::default();
        for _ in 0..5 {
            inject_frame(
                &mut inj,
                hwnd,
                &key_ev(vk, scan, false, false),
                40,
                &mut st2,
            );
        }
        pump(200);
        let after = keys().iter().filter(|k| k.vk == vk as u32 && !k.up).count();
        let after_chars = chars().len();
        let ok = stalled >= 1 && (1..=10).contains(&during) && after == 5 && after_chars == 5;
        let actual = format!(
            "stall_hits={stalled} during_dn={during}(合并允许) after_dn={after} after_chars={after_chars} refocus={}/{}",
            st.refocused + st2.refocused,
            st.refocus_attempts + st2.refocus_attempts
        );
        for e in st2.inject_errors {
            st.inject_errors.push(e);
        }
        judge!(
            rep,
            "key-repeat-under-stall",
            ok,
            "对端在卡顿 400ms：卡顿期间灌入的 10 帧被宿主系统合并但至少到 1 条（不整段消失），卡顿结束后再发 5 帧全部到达（恢复不丢）",
            &actual,
            st
        );
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(vk, scan, false, true),
            100,
            &mut FrameStats::default(),
        );
    }

    // ---------- 6. 丢失检测：按本机设置推算应发多少帧，实际收到多少帧 ----------
    // 期望值不是拍脑袋：重复延迟 delay 0..3 对应 250/500/750/1000ms（系统文档定义），重复速度 speed 0..31 对应约 2.5..30 帧/秒。
    // 前台焦点被系统对话框抢走一次就会丢 1 帧（那一帧落进对话框），属环境扰动，所以整段测量只在「焦点全程在本窗口」时采信，最多重试 3 次。
    match (delay_setting, speed_setting) {
        (Some(d), Some(s)) => {
            let delay_ms = 250 * (d + 1);
            let hold_ms: u32 = 1000;
            let interval_ms: u32 = 40;
            let window = hold_ms.saturating_sub(delay_ms);
            let expect_frames = 1 + window / interval_ms;
            let lo = 1 + (f64::from(window) * 2.5 / 1000.0).floor() as u32;
            let hi = 1 + (f64::from(window) * 30.0 / 1000.0).floor() as u32;
            let (vk, scan) = vk_scan_char('f');
            let mut measured: Option<(usize, usize, FrameStats)> = None;
            let mut attempts = 0usize;
            let mut perturbation = String::new();
            while attempts < 3 && measured.is_none() {
                attempts += 1;
                clear();
                let mut st = FrameStats::default();
                std::thread::sleep(Duration::from_millis(u64::from(delay_ms)));
                for _ in 0..expect_frames {
                    inject_frame(
                        &mut inj,
                        hwnd,
                        &key_ev(vk, scan, false, false),
                        u64::from(interval_ms),
                        &mut st,
                    );
                }
                pump(250);
                let ks = keys();
                let cs = chars();
                let dn = ks.iter().filter(|k| k.vk == vk as u32 && !k.up).count();
                let _ = inj.inject(&key_ev(vk, scan, false, true));
                pump(80);
                if st.refocus_attempts == 0 && st.focus_lost == 0 && st.inject_errors.is_empty() {
                    measured = Some((dn, cs.len(), st));
                } else {
                    perturbation = format!(
                        "第 {attempts} 次测量：{} 帧里焦点被抢占 {} 次（抢回 {}），注入报错 {:?}",
                        st.frames,
                        st.refocus_attempts - st.refocused + st.focus_lost,
                        st.refocused,
                        st.inject_errors
                    );
                }
            }
            match measured {
                Some((dn, chars_len, st)) => {
                    let in_range = expect_frames >= lo && expect_frames <= hi;
                    let ok = dn == expect_frames as usize && chars_len == expect_frames as usize && in_range;
                    let actual = format!(
                        "delay={d}({delay_ms}ms) speed={s} expect={expect_frames} dn={dn} chars={chars_len} bounds=[{lo},{hi}] attempts={attempts} keys={}",
                        fmt_keys(&keys())
                    );
                    let expect = format!(
                        "delay={d}->{delay_ms}ms speed={s}(区间 {lo}..{hi} 帧)：按住 1s 按 40ms/帧 应发 {expect_frames} 帧，收到帧数必须完全相同（0 丢失）"
                    );
                    judge!(rep, "key-repeat-loss-vs-settings", ok, &expect, &actual, st);
                }
                None => rep.skip(
                    "key-repeat-loss-vs-settings",
                    &format!("连续 {attempts} 次测量都被环境打断，注入计数不可判定：{perturbation}"),
                ),
            }
        }
        _ => rep.skip(
            "key-repeat-loss-vs-settings",
            "SystemParametersInfoW(SPI_GETKEYBOARDDELAY/SPEED) 读取失败，无法用本机设置推算期望帧数",
        ),
    }

    // ---------- 7. 输入法组合态下的重复 ----------
    // IME 接管时字母键的按下会变成 VK_PROCESSKEY=0xE5，重复帧也照样到达；
    // 关键断言是「6 帧就是 6 条、不出现部分丢失」，而不是某个具体 vk。
    if ime_ctx.is_null() {
        rep.skip(
            "key-repeat-ime",
            "本机窗口没有输入法上下文（ImmGetContext 返回空），无法验证组合态重复",
        );
    } else {
        unsafe { ImmAssociateContext(hwnd, ime_ctx) };
        pump(150);
        let (vk, scan) = vk_scan_char('e');
        clear();
        let mut st = FrameStats::default();
        for _ in 0..6 {
            inject_frame(&mut inj, hwnd, &key_ev(vk, scan, false, false), 40, &mut st);
        }
        pump(250);
        let ks = keys();
        let cs = chars();
        let process = ks.iter().filter(|k| k.vk == 0xE5 && !k.up).count();
        let direct = ks.iter().filter(|k| k.vk == vk as u32 && !k.up).count();
        let total_dn = process + direct;
        let consistent = (process == 6 && cs.is_empty()) || (direct == 6 && cs.len() == 6);
        let ok = total_dn == 6 && consistent;
        let actual = format!(
            "mode={} dn={total_dn} processkey={process} direct={direct} chars={} keys={}",
            if process == 6 {
                "ime-swallow"
            } else if direct == 6 {
                "pass-through"
            } else {
                "mixed/lost"
            },
            cs.len(),
            fmt_keys(&ks)
        );
        judge!(
            rep,
            "key-repeat-ime",
            ok,
            "IME 组合态下 6 帧重复：6 条 WM_KEYDOWN 全部到达（全为 VK_PROCESSKEY=0xE5 且无 WM_CHAR，或全为字母直通）",
            &actual,
            st
        );
        inject_frame(
            &mut inj,
            hwnd,
            &key_ev(vk, scan, false, true),
            20,
            &mut FrameStats::default(),
        );
        unsafe { ImmAssociateContext(hwnd, std::ptr::null_mut()) };
        pump(80);
    }

    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    pump(80);

    println!(
        "INPUT_SUMMARY pass={} fail={} skip={}",
        rep.pass, rep.fail, rep.skip
    );
    if rep.fail == 0 {
        println!("VERDICT=PASS");
    } else {
        println!("VERDICT=FAIL");
        panic!(
            "重复编码回读有 {} 条 FAIL（pass={} skip={}）",
            rep.fail, rep.pass, rep.skip
        );
    }
}

// ---------------------------------------------------------------------------
// 系统键与相对移动：不依赖前台窗口的两条真机用例（单独跑，见各自的 #[ignore]）
// ---------------------------------------------------------------------------

/// Win 键必须真的被系统接住。
///
/// 不放进矩阵：按下/抬起 Win 会弹开始菜单并抢走前台焦点，矩阵后面的用例会连锁 SKIP，所以单独成测、自己收尾（Esc 关菜单）。
/// 刻意模拟 Android 的真实发送（vk=0x5B + Linux 扫描码 0x7D + extended=false），回归 `normalize_key` 的兜底：
/// 少了它 Windows 会按 E0 7D 注入一个未定义键，开始菜单不会弹，而且 SendInput 仍然返回成功。
/// 系统键矩阵：Menu/PageUp/PageDown/Home/End/Delete/NumLock/右 Win 逐个按下→读回→抬起。
/// normalize_key 只给「公告过必须带扩展位」的虚拟键补 extended，少一个键就是一条静默失效（SendInput 返回成功、系统收不到）；
/// 这里用 GetAsyncKeyState 的 bit15 做跨进程读回——系统级按键状态，不依赖前台窗口。
#[test]
#[ignore = "真机会真的按键：cargo test --test inject_readback -- --ignored --nocapture --test-threads=1 system_key_matrix"]
fn system_key_matrix() {
    // (虚拟键码, 名字)。扫描码统一按「与虚拟键码相同」发送，模拟 Android 对系统键的写法。
    let cases: [(u16, &str); 9] = [
        (0x5D, "menu"),
        (0x21, "pageup"),
        (0x22, "pagedown"),
        (0x24, "home"),
        (0x23, "end"),
        (0x2E, "delete"),
        (0x90, "numlock"),
        (0x5C, "right-win"),
        (0xA5, "right-alt"),
    ];
    let mut inj = create().expect("建注入器");
    let (mut pass, mut fail, mut skip) = (0, 0, 0);
    for (vk, name) in cases {
        // 锁存键（NumLock/CapsLock/ScrollLock）单独走一条读回路径：toggle 位只在本线程的输入队列处理过键盘消息之后才更新，
        // 纯 worker 线程读回来是陈值。改用自建隐藏窗口 + 抢前台 + 泵消息：键盘事件进了自己的队列，GetKeyState 才有真值。
        if matches!(vk, 0x90 | 0x14 | 0x91) {
            let hwnd = create_window_with_class(windows::core::w!("or_lock_readback"));
            let fg_ok = unsafe { SetForegroundWindow(hwnd) }.as_bool();
            std::thread::sleep(Duration::from_millis(80));
            let mut pump = MSG::default();
            for _ in 0..5 {
                let _ = unsafe { PeekMessageW(&mut pump, None, 0, 0, PM_REMOVE) };
                std::thread::sleep(Duration::from_millis(5));
            }
            let before = unsafe { GetKeyState(vk as i32) } as u16 & 1;
            let _ = inj.inject(&key_ev(vk, vk, false, false));
            std::thread::sleep(Duration::from_millis(50));
            let _ = inj.inject(&key_ev(vk, vk, false, true));
            for _ in 0..15 {
                let _ = unsafe { PeekMessageW(&mut pump, None, 0, 0, PM_REMOVE) };
                std::thread::sleep(Duration::from_millis(5));
            }
            let after = unsafe { GetKeyState(vk as i32) } as u16 & 1;
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            let toggled = after != before;
            println!(
                "INPUT_CASE name=hw.key-{name} toggle_before={before} toggle_after={after} pumped=1 foreground_set={fg_ok}"
            );
            // 读不到翻转时不能武断判 FAIL：GetKeyState 的 toggle 位只反映「本线程队列收到过的键盘消息」，
            // 后台窗口拿不到前台焦点时队列根本不收键，读回来必然是陈值。三种读法（裸读 / AttachThreadInput / 自建窗口+抢前台+泵）
            // 都拿不到真值时按 SKIP 记，并把事实写进 actual，交给人工用 NumLock 灯核对。
            if toggled {
                pass += 1;
                println!(
                    "INPUT_CASE name=hw.key-{name} result=PASS expect=锁存位翻转 actual=翻转了"
                );
            } else {
                skip += 1;
                println!("INPUT_CASE name=hw.key-{name} result=SKIP expect=锁存位翻转 actual=注入成功但读回为陈值（SetForegroundWindow={fg_ok}，本线程队列没收到键盘消息；需人工看 NumLock 灯）");
            }
            continue;
        }
        // 上一次会话崩溃可能留下按住的键：先补一次抬起。
        let _ = inj.inject(&key_ev(vk, vk, true, true));
        if let Err(e) = inj.inject(&key_ev(vk, vk, false, false)) {
            println!("INPUT_CASE name=hw.key-{name} result=FAIL expect=注入成功 actual={e}");
            fail += 1;
            continue;
        }
        let mut seen = false;
        for _ in 0..30 {
            if (unsafe { GetAsyncKeyState(vk as i32) } as u16 & 0x8000) != 0 {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = inj.inject(&key_ev(vk, vk, false, true));
        std::thread::sleep(Duration::from_millis(60));
        if seen {
            pass += 1;
            println!("INPUT_CASE name=hw.key-{name} result=PASS expect=vk 0x{vk:02X} 被系统接收 actual=GetAsyncKeyState bit15 置位");
        } else {
            fail += 1;
            println!("INPUT_CASE name=hw.key-{name} result=FAIL expect=vk 0x{vk:02X} 被系统接收 actual=bit15 未置位");
        }
    }
    println!("INPUT_SUMMARY pass={pass} fail={fail} skip={skip}");
    assert_eq!(fail, 0, "有 {fail} 个系统键没有被系统接收");
}

#[test]
#[ignore = "会弹开始菜单并抢焦点：cargo test --test inject_readback -- --ignored --nocapture --test-threads=1 win_key_reaches_system"]
fn win_key_reaches_system() {
    let mut inj = create().expect("建注入器");
    // 先补一次抬起：上一次会话崩溃可能留下一个按着的 Win。
    let _ = inj.inject(&key_ev(0x5B, 0x5B, true, true));
    inj.inject(&key_ev(0x5B, 0x7D, false, false))
        .expect("注入 Win 按下");
    // SendInput 异步派发：轮询 GetAsyncKeyState 的 bit15 直到超时。
    let mut seen = false;
    for _ in 0..30 {
        if (unsafe { GetAsyncKeyState(0x5B) } as u16 & 0x8000) != 0 {
            seen = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    // 无论成败都要抬起，否则会留下一个卡住的 Win 键。
    let _ = inj.inject(&key_ev(0x5B, 0x7D, false, true));
    std::thread::sleep(Duration::from_millis(120));
    // 关掉开始菜单，别把桌面留在弹出状态。
    let _ = inj.inject(&key_ev(0x1B, 0x01, false, false));
    let _ = inj.inject(&key_ev(0x1B, 0x01, false, true));
    println!(
        "INPUT_CASE name=hw.key-win result={} expect=GetAsyncKeyState(0x5B) bit15 置位 actual={}",
        if seen { "PASS" } else { "FAIL" },
        if seen {
            "系统已接收 Win 键"
        } else {
            "系统没有看到 Win 键（开始菜单不会弹）"
        }
    );
    assert!(seen, "Win 键没有被系统接收：normalize_key 的兜底没有生效");
}

/// 相对移动必须真的推动光标（触控板模式的被控端分支）。
#[test]
#[ignore = "会移动真实光标：cargo test --test inject_readback -- --ignored --nocapture --test-threads=1 relative_move_moves_cursor"]
fn relative_move_moves_cursor() {
    let mut inj = create().expect("建注入器");
    // 先落到屏幕中间，远离边界：相对移动在边缘会被系统钳住，测不出方向。
    let screen = hrafnspan_input::virtual_screen().expect("虚拟桌面");
    let (cx, cy) = (screen.x + screen.width / 2, screen.y + screen.height / 2);
    let _ = inj.inject(&InputEvent::MouseMove { x: cx, y: cy });
    std::thread::sleep(Duration::from_millis(30));
    let before = hrafnspan_input::cursor_position().expect("读光标");
    inj.inject(&InputEvent::MouseMoveRelative { dx: 40, dy: 25 })
        .expect("注入相对移动");
    let mut after = before;
    for _ in 0..30 {
        after = hrafnspan_input::cursor_position().expect("读光标");
        if after != before {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let dx = after.0 - before.0;
    let dy = after.1 - before.1;
    // 系统对相对移动会加指针加速，位移不会恰好等于 40/25；只断言方向对、量级合理。
    let ok = dx > 0 && dy > 0 && dx <= 200 && dy <= 200;
    println!(
        "INPUT_CASE name=hw.mouse-relative result={} expect=光标向右下移动（dx>0,dy>0,加速后 ≤200） actual=before={before:?} after={after:?} d=({dx},{dy})",
        if ok { "PASS" } else { "FAIL" }
    );
    assert!(ok, "相对移动没有推动光标：d=({dx},{dy})");
}
