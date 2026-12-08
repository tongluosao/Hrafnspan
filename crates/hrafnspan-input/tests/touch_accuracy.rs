#![cfg(windows)]
//! 触摸/笔 10 点精度验收（真机、需要交互桌面）。
//!
//! 自己开一个可见窗口、把注入点放进窗口里，再从 WM_POINTER 回调里用 GetPointerTouchInfo / GetPointerPenInfo
//! 读回系统实际投递的坐标、压力、接触面，逐点算误差与 MSE。
//! 必须交互桌面：合成指针的投递由 WindowFromPoint 决定，会话 0 / 锁屏 / 全屏系统遮罩下一条消息都到不了窗口，所以标了 #[ignore]：
//!     cargo test -p hrafnspan-input --test touch_accuracy -- --ignored --nocapture --test-threads=1
//! 输出约定（脚本按行解析）：
//!   TOUCH_ACCURACY_SAMPLE i=.. tx=.. ty=.. rx=.. ry=.. dx=.. dy=.. pressure=.. conf_rx=.. conf_ry=..
//!   TOUCH_ACCURACY_SUMMARY n=.. mse=.. rmse=.. max_abs=.. pressure_min=.. pressure_max=.. backend=..
//!   PEN_ACCURACY_SAMPLE   ...
//!   PEN_ACCURACY_SUMMARY  ...
//!   VERDICT=PASS
//! 失败时 panic（cargo 退出码非 0），panic 文本里带窗口/遮罩/计数，便于定位。

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hrafnspan_input::{Injector, PenInjector, TouchInjector};
use hrafnspan_proto::{InputEvent, PenPhase, TouchPhase, TouchPoint};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Pointer::{
    GetPointerPenInfo, GetPointerTouchInfo, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClassNameW,
    GetForegroundWindow, GetWindowRect, IsWindowVisible, LoadCursorW, PeekMessageW,
    PostQuitMessage, RegisterClassW, SetForegroundWindow, SetWindowPos, ShowWindow,
    TranslateMessage, WindowFromPoint, HWND_TOPMOST, IDC_ARROW, MSG, PM_REMOVE, SWP_SHOWWINDOW,
    SW_SHOW, WM_CLOSE, WM_DESTROY, WM_POINTERDOWN, WM_POINTERENTER, WM_POINTERLEAVE, WM_POINTERUP,
    WM_POINTERUPDATE, WNDCLASSW, WS_POPUP, WS_VISIBLE,
};

/// 目标窗口：固定 640x480，位置固定 (200,200)，与 touch_window.rs 一致，方便截图对照。
const WIN_X: i32 = 200;
const WIN_Y: i32 = 200;
const WIN_W: i32 = 640;
const WIN_H: i32 = 480;

/// 触摸压感固定值，见 crates/hrafnspan-input/src/touch.rs 的 TOUCH_PRESSURE。
const TOUCH_PRESSURE: u32 = 320;
/// touch.rs 里 contact 半径最小 2、注入时按协议半径 6，rcContact 半宽应约等于它。
const INJECT_RADIUS: i32 = 6;

/// 10 个目标点（窗口内千分比坐标）：四角 + 中心 + 四边中点附近，避开边缘 10%。
const TARGETS: [(i32, i32); 10] = [
    (150, 200),
    (850, 200),
    (150, 800),
    (850, 800),
    (500, 500),
    (300, 350),
    (700, 350),
    (300, 650),
    (700, 650),
    (500, 150),
];

/// 从 WM_POINTER 读回的一帧样本（屏幕坐标 + 压力 + 接触面/笔属性）。
#[derive(Clone, Copy, Debug, Default)]
struct Sample {
    x: i32,
    y: i32,
    pressure: u32,
    rx: i32,
    ry: i32,
    tilt_x: i32,
    tilt_y: i32,
    rotation: u32,
}

static TOUCH_SAMPLE: Mutex<Option<Sample>> = Mutex::new(None);
static PEN_SAMPLE: Mutex<Option<Sample>> = Mutex::new(None);
static LAST_TARGET: AtomicIsize = AtomicIsize::new(0);

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERENTER | WM_POINTERLEAVE => {
            let pid = (wparam.0 & 0xFFFF) as u32;
            // DOWN 与 UPDATE 都采：一次连续手势里第一个点是 DOWN，后续是 UPDATE。
            // UP 帧的坐标按规范复用上一帧，不能当作新样本。
            if msg == WM_POINTERDOWN || msg == WM_POINTERUPDATE {
                let mut ti = POINTER_TOUCH_INFO::default();
                if unsafe { GetPointerTouchInfo(pid, &mut ti) }.is_ok() {
                    LAST_TARGET.store(ti.pointerInfo.hwndTarget.0 as isize, Ordering::Relaxed);
                    let s = Sample {
                        x: ti.pointerInfo.ptPixelLocation.x,
                        y: ti.pointerInfo.ptPixelLocation.y,
                        pressure: ti.pressure,
                        rx: (ti.rcContact.right - ti.rcContact.left).abs() / 2,
                        ry: (ti.rcContact.bottom - ti.rcContact.top).abs() / 2,
                        ..Default::default()
                    };
                    *TOUCH_SAMPLE.lock().unwrap() = Some(s);
                }
                let mut pi = POINTER_PEN_INFO::default();
                if unsafe { GetPointerPenInfo(pid, &mut pi) }.is_ok() {
                    LAST_TARGET.store(pi.pointerInfo.hwndTarget.0 as isize, Ordering::Relaxed);
                    let s = Sample {
                        x: pi.pointerInfo.ptPixelLocation.x,
                        y: pi.pointerInfo.ptPixelLocation.y,
                        pressure: pi.pressure,
                        tilt_x: pi.tiltX,
                        tilt_y: pi.tiltY,
                        rotation: pi.rotation,
                        ..Default::default()
                    };
                    *PEN_SAMPLE.lock().unwrap() = Some(s);
                }
            }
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

/// 抽消息：注入是异步投递，不抽就永远看不到回调。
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
    let hinst = unsafe { GetModuleHandleW(None) }.expect("取模块句柄");
    let class = windows::core::w!("or_touch_accuracy_test");
    let wc = WNDCLASSW {
        style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
            | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst.into(),
        hIcon: Default::default(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        // 系统色索引 5（COLOR_WINDOW 之类）才是合法 HBRUSH；随便造指针会被判 win32=87。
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
            windows::core::w!("Hrafnspan Touch Accuracy"),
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

/// 在窗口里找一个 WindowFromPoint 确实命中自己的点；被系统遮罩盖住时最多等 10s。
fn ensure_hit(hwnd: HWND, rect: &RECT) -> (i32, i32) {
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
        if waited == 0 {
            println!("[touch-accuracy] 注入点被系统遮罩占住，最多等 10s…");
        }
        std::thread::sleep(Duration::from_millis(250));
        waited += 1;
        hit = scan();
    }
    let Some(p) = hit else {
        let mid = POINT {
            x: (rect.left + rect.right) / 2,
            y: (rect.top + rect.bottom) / 2,
        };
        let under = unsafe { WindowFromPoint(mid) };
        panic!(
            "注入点没有命中自己的窗口：hwnd=0x{:X} 可见={} rect=({},{} {}x{})，窗口中心被 class={:?} \
             盖住（前台=0x{:X}）。通常是 UAC / Windows 安全中心 / 截图选择器的 Shell_SystemDim 遮罩；\
             关掉它再跑，否则注入只会送到遮罩上（API 成功、窗口 0 条消息）。",
            hwnd.0 as isize,
            unsafe { IsWindowVisible(hwnd) }.as_bool(),
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            class_of(under),
            unsafe { GetForegroundWindow() }.0 as isize,
        );
    };
    p
}

fn touch_event(phase: TouchPhase, x: i32, y: i32) -> InputEvent {
    InputEvent::Touch {
        phase,
        points: if phase == TouchPhase::End || phase == TouchPhase::Cancel {
            Vec::new()
        } else {
            vec![TouchPoint {
                id: 0,
                x,
                y,
                radius_x: INJECT_RADIUS as u32,
                radius_y: INJECT_RADIUS as u32,
            }]
        },
    }
}

fn pen_event(phase: PenPhase, x: i32, y: i32, pressure: u16) -> InputEvent {
    InputEvent::Pen {
        phase,
        x,
        y,
        pressure,
        tilt_x: 12,
        tilt_y: -7,
        rotation: 45,
        flags: 0,
    }
}

fn wait_sample(slot: &'static Mutex<Option<Sample>>, deadline: Duration) -> Option<Sample> {
    let end = Instant::now() + deadline;
    while Instant::now() < end {
        if let Some(s) = *slot.lock().unwrap() {
            return Some(s);
        }
        pump(5);
    }
    *slot.lock().unwrap()
}

#[test]
#[ignore = "需要真实可见的交互桌面：cargo test -- --ignored --nocapture"]
fn ten_point_touch_and_pen_accuracy() {
    hrafnspan_input::ensure_dpi_aware();
    let hwnd = create_window();
    pump(300);
    unsafe {
        let _ = SetForegroundWindow(hwnd);
    }
    pump(100);
    let rect = window_rect(hwnd);
    println!(
        "[touch-accuracy] window=0x{:X} rect=({},{} {}x{})",
        hwnd.0 as isize,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top
    );
    let _ = ensure_hit(hwnd, &rect);

    // ---- 触摸：10 个目标点，逐点 Start → 读回 DOWN → End ----
    let mut touch = TouchInjector::new().expect("本机应能用合成指针设备注入触摸");
    println!("[touch-accuracy] touch_backend={}", touch.backend());
    let mut sum_sq = 0f64;
    let mut max_abs = 0i32;
    let mut n = 0usize;
    let (mut p_min, mut p_max) = (u32::MAX, 0u32);
    let at = |i: usize| -> (i32, i32) {
        let (px, py) = TARGETS[i];
        (
            rect.left + (rect.right - rect.left) * px / 1000,
            rect.top + (rect.bottom - rect.top) * py / 1000,
        )
    };
    // 一次连续手势：第一个点 Start、后续每个点一次 Move、最后 End。
    // 不能逐点 Start/End——上一帧 UP 还没被系统处理完就发下一个 DOWN 会被指针帧节流丢掉（第 3 个点起收不到 WM_POINTERDOWN）；
    // 连续手势也更接近真实单指拖动。
    for i in 0..TARGETS.len() {
        let (x, y) = at(i);
        let under = unsafe { WindowFromPoint(POINT { x, y }) };
        assert_eq!(
            under,
            hwnd,
            "目标点 ({x},{y}) 被别的窗口盖住：class={:?}（注入会落到它上面）",
            class_of(under)
        );
        *TOUCH_SAMPLE.lock().unwrap() = None;
        let ev = if i == 0 {
            touch_event(TouchPhase::Start, x, y)
        } else {
            touch_event(TouchPhase::Move, x, y)
        };
        touch
            .inject(&ev)
            .unwrap_or_else(|e| panic!("第 {i} 点触摸注入失败: {e}"));
        let s = wait_sample(&TOUCH_SAMPLE, Duration::from_millis(800)).unwrap_or_else(|| {
            panic!("第 {i} 点 ({x},{y}) 没有收到 WM_POINTERDOWN/UPDATE：窗口被遮罩/不可见，或注入被节流")
        });
        let dx = s.x - x;
        let dy = s.y - y;
        sum_sq += f64::from(dx * dx + dy * dy);
        max_abs = max_abs.max(dx.abs()).max(dy.abs());
        p_min = p_min.min(s.pressure);
        p_max = p_max.max(s.pressure);
        println!(
            "TOUCH_ACCURACY_SAMPLE i={i} tx={x} ty={y} rx={} ry={} dx={dx} dy={dy} pressure={} conf_rx={} conf_ry={}",
            s.x, s.y, s.pressure, s.rx, s.ry
        );
        n += 1;
        pump(20);
    }
    touch
        .inject(&touch_event(TouchPhase::End, 0, 0))
        .expect("触摸抬起");
    pump(80);
    let mse = sum_sq / n as f64;
    let rmse = mse.sqrt();
    println!(
        "TOUCH_ACCURACY_SUMMARY n={n} mse={mse:.3} rmse={rmse:.3} max_abs={max_abs} pressure_min={p_min} pressure_max={p_max} backend={}",
        touch.backend()
    );
    assert_eq!(n, TARGETS.len(), "应当 10 个点全部读回");
    assert!(
        mse <= 1.0,
        "触摸坐标 MSE={mse:.3} px² 超过容差 1.0（max_abs={max_abs}）"
    );
    assert!(max_abs <= 1, "单轴最大误差 {max_abs}px 超过容差 1px");
    assert!(
        (i64::from(p_min) - i64::from(TOUCH_PRESSURE)).abs() <= 8
            && (i64::from(p_max) - i64::from(TOUCH_PRESSURE)).abs() <= 8,
        "触摸压力读数不在 {TOUCH_PRESSURE}±8 内：min={p_min} max={p_max}"
    );

    // ---- 笔：10 个目标点，压力递增，验证坐标/压力/倾斜/旋转 ----
    let mut pen = match PenInjector::new() {
        Ok(p) => p,
        Err(e) => {
            println!("PEN_ACCURACY_SKIP reason={e}");
            println!("VERDICT=PASS");
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            pump(50);
            return;
        }
    };
    println!("[touch-accuracy] pen_backend={}", pen.backend());
    let pressures: [u16; 10] = [100, 200, 300, 400, 500, 600, 700, 800, 900, 1000];
    let mut pen_sq = 0f64;
    let mut pen_max_abs = 0i32;
    let mut pmax_err = 0i64;
    let mut tilt_err = 0i32;
    let mut rot_err = 0i32;
    let mut pn = 0usize;
    // 笔同理：Down 在第一个点，后续 Move 递增压力，最后 Up。
    for (i, &pressure) in pressures.iter().enumerate() {
        let (x, y) = at(i);
        *PEN_SAMPLE.lock().unwrap() = None;
        let ev = if i == 0 {
            pen_event(PenPhase::Down, x, y, pressure)
        } else {
            pen_event(PenPhase::Move, x, y, pressure)
        };
        pen.inject(&ev)
            .unwrap_or_else(|e| panic!("第 {i} 点笔注入失败: {e}"));
        let s = wait_sample(&PEN_SAMPLE, Duration::from_millis(800))
            .unwrap_or_else(|| panic!("第 {i} 点 ({x},{y}) 没有收到笔的 WM_POINTERDOWN/UPDATE"));
        let dx = s.x - x;
        let dy = s.y - y;
        pen_sq += f64::from(dx * dx + dy * dy);
        pen_max_abs = pen_max_abs.max(dx.abs()).max(dy.abs());
        pmax_err = pmax_err.max((i64::from(s.pressure) - i64::from(pressure)).abs());
        tilt_err = tilt_err
            .max((s.tilt_x - 12).abs())
            .max((s.tilt_y + 7).abs());
        rot_err = rot_err.max((s.rotation as i32 - 45).abs());
        println!(
            "PEN_ACCURACY_SAMPLE i={i} tx={x} ty={y} rx={} ry={} dx={dx} dy={dy} pressure={} expect_pressure={pressure} tilt=({},{}) rotation={}",
            s.x, s.y, s.pressure, s.tilt_x, s.tilt_y, s.rotation
        );
        pn += 1;
        pump(20);
    }
    let (lx, ly) = at(pressures.len() - 1);
    pen.inject(&pen_event(PenPhase::Up, lx, ly, 0))
        .expect("笔抬起");
    pump(80);
    let pen_mse = pen_sq / pn as f64;
    println!(
        "PEN_ACCURACY_SUMMARY n={pn} mse={pen_mse:.3} rmse={:.3} max_abs={pen_max_abs} pressure_err_max={pmax_err} tilt_err_max={tilt_err} rotation_err_max={rot_err} backend={}",
        pen_mse.sqrt(),
        pen.backend()
    );
    assert_eq!(pn, TARGETS.len(), "应当 10 个笔点全部读回");
    assert!(pen_mse <= 1.0, "笔坐标 MSE={pen_mse:.3} px² 超过容差 1.0");
    assert!(
        pen_max_abs <= 1,
        "笔单轴最大误差 {pen_max_abs}px 超过容差 1px"
    );
    assert!(pmax_err <= 2, "笔压力误差 {pmax_err} 超过容差 2");
    assert!(tilt_err <= 1, "笔倾斜误差 {tilt_err} 超过容差 1°");
    assert!(rot_err <= 1, "笔旋转误差 {rot_err} 超过容差 1°");

    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    pump(50);
    println!("VERDICT=PASS");
}
