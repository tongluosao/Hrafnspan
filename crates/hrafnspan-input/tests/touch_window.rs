//! 真机触摸/手写笔注入验证：自建可见窗口 + 消息泵，统计 WM_POINTER。
//!
//! 为什么是 ignored：注入要求当前会话有一个真实可见的桌面窗口（CI 上没有）：
//!     cargo test -p hrafnspan-input --test touch_window -- --ignored --nocapture
//! 它同时是「投递边界」的证据：自己 Report 命中窗口、每类消息计数、失败时的 GetLastError。
#![cfg(windows)]

use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use hrafnspan_input::{Injector, PenInjector, TouchInjector};
use hrafnspan_proto::{InputEvent, PenPhase, TouchPhase, TouchPoint};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreatePen, DeleteObject, EndPaint, InvalidateRect, LineTo, MoveToEx,
    ScreenToClient, SelectObject, HBRUSH, PAINTSTRUCT, PS_SOLID,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::Pointer::{
    GetPointerPenInfo, GetPointerTouchInfo, POINTER_PEN_INFO, POINTER_TOUCH_INFO,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, LoadCursorW, PeekMessageW,
    PostQuitMessage, RegisterClassW, SetWindowPos, ShowWindow, TranslateMessage, HWND_TOPMOST,
    IDC_ARROW, MSG, PM_REMOVE, SWP_SHOWWINDOW, SW_SHOW, WM_CLOSE, WM_DESTROY, WM_PAINT,
    WM_POINTERDOWN, WM_POINTERENTER, WM_POINTERLEAVE, WM_POINTERUP, WM_POINTERUPDATE, WNDCLASSW,
    WS_POPUP, WS_VISIBLE,
};

/// 窗口收到的消息计数。
#[derive(Default)]
struct Counts {
    touch_down: u32,
    touch_update: u32,
    touch_up: u32,
    pen_down: u32,
    pen_update: u32,
    pen_up: u32,
    other: u32,
}

static COUNTS: Mutex<Counts> = Mutex::new(Counts {
    touch_down: 0,
    touch_update: 0,
    touch_up: 0,
    pen_down: 0,
    pen_update: 0,
    pen_up: 0,
    other: 0,
});
static LAST_TARGET: AtomicIsize = AtomicIsize::new(0);
/// 收到的触摸轨迹（客户区坐标）：重画到窗口上，截图里就能看见注入的圆。
static PATH: Mutex<Vec<(i32, i32)>> = Mutex::new(Vec::new());

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            // 画一块底色：让窗口在截图里是真的可见窗口，而不是透明空洞。
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let _ = windows::Win32::Graphics::Gdi::FillRect(
                hdc,
                &ps.rcPaint,
                HBRUSH((COLORREF(0x0020_3840).0 + 1) as *mut core::ffi::c_void),
            );
            // 把收到的触摸轨迹画成折线：窗口截图里能直接看到「注入的圆真的到了这个窗口」，
            // 比只看计数器更容易向别人证明。
            let points = PATH.lock().unwrap().clone();
            if points.len() > 1 {
                let pen = CreatePen(PS_SOLID, 4, COLORREF(0x0000_FF40));
                let old = SelectObject(hdc, pen.into());
                let _ = MoveToEx(hdc, points[0].0, points[0].1, None);
                for p in &points[1..] {
                    let _ = LineTo(hdc, p.0, p.1);
                }
                SelectObject(hdc, old);
                let _ = DeleteObject(pen.into());
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_POINTERDOWN | WM_POINTERUPDATE | WM_POINTERUP | WM_POINTERENTER | WM_POINTERLEAVE => {
            let pid = (wparam.0 & 0xFFFF) as u32;
            let mut ti = POINTER_TOUCH_INFO::default();
            let touch_ok = unsafe { GetPointerTouchInfo(pid, &mut ti) }.is_ok();
            let mut pi = POINTER_PEN_INFO::default();
            let pen_ok = unsafe { GetPointerPenInfo(pid, &mut pi) }.is_ok();
            if touch_ok {
                LAST_TARGET.store(ti.pointerInfo.hwndTarget.0 as isize, Ordering::Relaxed);
                // 转成客户区坐标再记：屏幕坐标在窗口挪动后会画歪。
                let mut at = ti.pointerInfo.ptPixelLocation;
                let _ = unsafe { ScreenToClient(hwnd, &mut at) };
                PATH.lock().unwrap().push((at.x, at.y));
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            }
            let mut c = COUNTS.lock().unwrap();
            match (msg, touch_ok, pen_ok) {
                (WM_POINTERDOWN, true, _) => c.touch_down += 1,
                (WM_POINTERUPDATE, true, _) => c.touch_update += 1,
                (WM_POINTERUP, true, _) => c.touch_up += 1,
                (WM_POINTERDOWN, _, true) => c.pen_down += 1,
                (WM_POINTERUPDATE, _, true) => c.pen_update += 1,
                (WM_POINTERUP, _, true) => c.pen_up += 1,
                _ => c.other += 1,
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

/// 抽一会儿消息。注入是异步投递，不抽消息就永远看不到计数。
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

fn counts() -> Counts {
    let c = COUNTS.lock().unwrap();
    Counts {
        touch_down: c.touch_down,
        touch_update: c.touch_update,
        touch_up: c.touch_up,
        pen_down: c.pen_down,
        pen_update: c.pen_update,
        pen_up: c.pen_up,
        other: c.other,
    }
}

fn point(id: u8, x: i32, y: i32) -> TouchPoint {
    TouchPoint {
        id,
        x,
        y,
        radius_x: 6,
        radius_y: 6,
    }
}

#[test]
#[ignore = "需要真实可见桌面窗口：cargo test -- --ignored"]
fn own_window_receives_multiple_wm_pointer_messages() {
    // 坐标是物理像素：不设 DPI 感知时 GetSystemMetrics 与注入坐标会差一个缩放比。
    hrafnspan_input::ensure_dpi_aware();
    let hinst = unsafe { GetModuleHandleW(None) }.expect("取模块句柄");
    let class = windows::core::w!("or_touch_window_test");
    let wc = WNDCLASSW {
        style: windows::Win32::UI::WindowsAndMessaging::CS_HREDRAW
            | windows::Win32::UI::WindowsAndMessaging::CS_VREDRAW,
        lpfnWndProc: Some(wndproc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinst.into(),
        hIcon: Default::default(),
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
        // 系统色索引必须落在合法范围（COLOR_WINDOW 等）；随便造一个整数当 HBRUSH
        // 会被 RegisterClass 判成非法参数（win32=87），这里用 5 号色的探针写法。
        hbrBackground: HBRUSH((COLORREF(5).0 + 1) as *mut core::ffi::c_void),
        lpszMenuName: windows::core::PCWSTR::null(),
        lpszClassName: class,
    };
    let atom = unsafe { RegisterClassW(&wc) };
    // SAFETY: GetLastError 无参数、无副作用；失败时把错误码一起打出来。',
    let reg_err = unsafe { windows::Win32::Foundation::GetLastError().0 };
    assert_ne!(atom, 0, "注册窗口类失败 win32={reg_err}");
    // WS_POPUP：没有标题栏，客户区矩形就是窗口矩形，坐标算起来不用减非客户区。
    let hwnd = unsafe {
        CreateWindowExW(
            Default::default(),
            class,
            windows::core::w!("Hrafnspan Touch Test"),
            WS_POPUP | WS_VISIBLE,
            200,
            200,
            640,
            480,
            None,
            None,
            Some(hinst.into()),
            None,
        )
    }
    .expect("创建测试窗口失败");
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        // 置顶：本机没有数字化仪时，普通窗口可能被别的窗口盖住而收不到命中。
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 200, 200, 640, 480, SWP_SHOWWINDOW);
    }
    pump(300);
    // 置前：合成指针命中不要求前台（探针已验证），但被别的窗口盖住就没人收。
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
    }
    pump(100);
    let mut rect = windows::Win32::Foundation::RECT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut rect) }.ok();
    // 命中点自检：注入只会送到「按下那一刻位于该点的窗口」。
    // 桌面上若有系统模态窗口（UAC / Windows 安全中心），它会盖一层 Shell_SystemDim，注入全部落到那层上——表现就是 API 全成功、窗口 0 条消息。
    let class_of = |h: HWND| {
        let mut buf = [0u16; 128];
        let n = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(h, &mut buf) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    };
    // 扫描自己的窗口里「确实属于自己」的点。抽成闭包是为了等待期间反复试。
    let scan = |r: &windows::Win32::Foundation::RECT| -> Option<(i32, i32)> {
        for gy in 1..10 {
            for gx in 1..10 {
                let x = r.left + (r.right - r.left) * gx / 10;
                let y = r.top + (r.bottom - r.top) * gy / 10;
                let under = unsafe {
                    windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(
                        windows::Win32::Foundation::POINT { x, y },
                    )
                };
                if under == hwnd {
                    return Some((x, y));
                }
            }
        }
        None
    };
    let mut hit = scan(&rect);
    let mut waited = 0u32;
    // 截图选择器（PickerHost 的 Shell_SystemDim）与 UAC 遮罩会铺满整屏，
    // 这时所有点都命中遮罩、注入也全落到遮罩上。它们通常几秒内就消失，
    // 等一会儿比直接判定失败更有用；等不到才报错。
    while hit.is_none() && waited < 40 {
        if waited == 0 {
            println!("[touch-window] 注入点被系统遮罩占住，最多等 10s…");
        }
        std::thread::sleep(Duration::from_millis(250));
        waited += 1;
        hit = scan(&rect);
    }
    let Some(center) = hit else {
        let mid = unsafe {
            windows::Win32::UI::WindowsAndMessaging::WindowFromPoint(
                windows::Win32::Foundation::POINT {
                    x: (rect.left + rect.right) / 2,
                    y: (rect.top + rect.bottom) / 2,
                },
            )
        };
        panic!(
            "注入点没有命中自己的窗口：hwnd=0x{:X} 可见={} rect=({},{} {}x{})，窗口中心被 class={:?} 盖住（前台=0x{:X}）。\
             这通常是桌面上有一个系统模态窗口（UAC / Windows 安全中心 / Shell_SystemDim 遮罩）；\
             关掉它再跑，否则注入只会送到那层遮罩上（API 成功、窗口 0 条消息）。",
            hwnd.0 as isize,
            unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd) }.as_bool(),
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            class_of(mid),
            unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize,
        );
    };
    println!(
        "[touch-window] hwnd=0x{:X} 命中点=({}, {}) rect=({},{} {}x{}) 覆盖窗口={:?} 后台={}",
        hwnd.0 as isize,
        center.0,
        center.1,
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        class_of(hwnd),
        unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() } != hwnd,
    );

    // ---- 触摸：画一个圆，Start -> 20 x Move -> End ----
    let mut touch = TouchInjector::new().expect("本机应能用合成指针设备注入触摸");
    println!("[touch-window] 触摸后端={}", touch.backend());
    touch
        .inject(&InputEvent::Touch {
            phase: TouchPhase::Start,
            points: vec![point(0, center.0, center.1)],
        })
        .expect("触摸按下");
    pump(60);
    for i in 0..20 {
        let angle = (i as f32) * std::f32::consts::TAU / 20.0;
        let x = center.0 + (angle.cos() * 80.0) as i32;
        let y = center.1 + (angle.sin() * 80.0) as i32;
        touch
            .inject(&InputEvent::Touch {
                phase: TouchPhase::Move,
                points: vec![point(0, x, y)],
            })
            .expect("触摸移动");
        pump(25);
    }
    touch
        .inject(&InputEvent::Touch {
            phase: TouchPhase::End,
            points: Vec::new(),
        })
        .expect("触摸抬起");
    pump(120);

    // ---- 手写笔：Down(200) -> 3 x Move(400/600/800) -> Up ----
    let mut pen = PenInjector::new().expect("本机应能用 PT_PEN 合成设备注入");
    println!("[touch-window] 笔后端={}", pen.backend());
    let pen_event = |phase: PenPhase, x: i32, y: i32, pressure: u16| InputEvent::Pen {
        phase,
        x,
        y,
        pressure,
        tilt_x: 12,
        tilt_y: -7,
        rotation: 45,
        flags: 0,
    };
    pen.inject(&pen_event(PenPhase::Down, center.0, center.1, 200))
        .expect("笔落下");
    pump(40);
    for (i, pressure) in [400u16, 600, 800].into_iter().enumerate() {
        pen.inject(&pen_event(
            PenPhase::Move,
            center.0 + (i as i32 + 1) * 20,
            center.1 + (i as i32 + 1) * 10,
            pressure,
        ))
        .expect("笔移动");
        pump(40);
    }
    pen.inject(&pen_event(PenPhase::Up, center.0 + 80, center.1 + 40, 0))
        .expect("笔抬起");
    pump(150);

    let c = counts();
    println!(
        "[touch-window] 计数 touch: down={} update={} up={} | pen: down={} update={} up={} | 其它指针消息={} | hwndTarget=0x{:X}",
        c.touch_down,
        c.touch_update,
        c.touch_up,
        c.pen_down,
        c.pen_update,
        c.pen_up,
        c.other,
        LAST_TARGET.load(Ordering::Relaxed)
    );

    // 可选：把窗口多留一会儿，方便外部截图（HRAFNSPAN_TOUCH_HOLD_MS=8000）。
    // 窗口位置固定 (200,200) 640x480，轨迹已经画在客户区里。
    if let Ok(raw) = std::env::var("HRAFNSPAN_TOUCH_HOLD_MS") {
        if let Ok(ms) = raw.parse::<u64>() {
            if ms > 0 {
                println!("[touch-window] 保持窗口 {ms}ms 供截图（位于 200,200 640x480）");
                pump(ms);
            }
        }
    }

    unsafe {
        let _ = DestroyWindow(hwnd);
    }
    pump(50);

    // 验收：至少一条 DOWN、多条 UPDATE、一条 UP —— 这正是「一点一画」的形状。
    assert!(
        c.touch_down >= 1,
        "没收到 WM_POINTERDOWN（触摸按下没到达窗口）"
    );
    assert!(c.touch_update >= 10, "UPDATE 太少：{} 条", c.touch_update);
    assert!(c.touch_up >= 1, "没收到 WM_POINTERUP");
    assert!(c.pen_down >= 1, "没收到笔的 WM_POINTERDOWN");
    assert!(c.pen_update >= 1, "没收到笔的 WM_POINTERUPDATE");
    assert!(c.pen_up >= 1, "没收到笔的 WM_POINTERUP");
}
