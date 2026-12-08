//! Windows 输入注入（SendInput，必要时退回 legacy API）。
//!
//! 只把已校验的事件翻译成系统调用并提交，坐标换算与合法性判断在平台无关层完成。
//!
//! SendInput 在某些环境下会被静默丢弃（调用返回成功、事件却不到输入队列），此时 legacy 的 `mouse_event` / `keybd_event` 仍可用；
//! 所以注入器构造时做一次 1 像素探针：挪一点、读回来、立刻还原，读回没变化就切到 legacy，并让 `name()` 如实报告。

use std::time::Duration;

use hrafnspan_proto::InputEvent;
use windows::Win32::Foundation::{LPARAM, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, mouse_event, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT,
    KEYBD_EVENT_FLAGS, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE,
    KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics,
    GetWindowThreadProcessId, PostMessageW, SetCursorPos, GUITHREADINFO, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WM_CHAR,
};

use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};

use crate::{validate, Injector, InputError, VirtualScreen};

/// 只读当前虚拟桌面范围。
/// 触摸/笔注入器只需要这个矩形（坐标钳制用），不该为此构造一个 SendInput 注入器——那会顺带做一次「挪动光标 1 像素」的探针。
pub(crate) fn screen_metrics() -> Result<VirtualScreen, InputError> {
    // SAFETY: GetSystemMetrics 是只读查询，无指针参数，任何线程可调用。
    let (x, y, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    let mut screen = VirtualScreen::new(x, y, w, h)?;
    // 会话切换瞬间可能读到 0，退化到主屏下限保护
    if screen.width <= 1 || screen.height <= 1 {
        screen = VirtualScreen::new(0, 0, 1024, 768)?;
    }
    Ok(screen)
}

/// 把进程设成「每显示器 DPI 感知」。
///
/// 不设的后果是坐标全错：DPI 不感知的进程里 GetSystemMetrics / GetCursorPos / SetCursorPos / SendInput 都工作在
/// 被系统缩放的逻辑像素空间，而 DXGI 帧宽高与控制端发回的坐标都是物理像素，混用就会「点在 1/4 处、光标落在 1/4×缩放比」的位置。
/// 返回是否设置成功（老系统或已被其他组件设过会返回 false，此时行为保持原样）。
pub fn ensure_dpi_aware() -> bool {
    // SAFETY: 只设置进程级的 DPI 感知上下文，无指针参数；失败只是返回 0。
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT(
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2.0,
        ))
        .is_ok()
    }
}

/// 注入路径。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InjectMode {
    /// 直接 SendInput（正常环境）。
    SendInput,
    /// SendInput 被系统丢弃，退回 mouse_event / keybd_event。
    Legacy,
}

/// 真实注入器。
pub struct WindowsInjector {
    screen: VirtualScreen,
    mode: InjectMode,
    /// 会话是否处在「相对鼠标」状态。
    /// 相对模式下按钮/滚轮不能再带绝对坐标（带了就会先把光标拽回控制端算出的位置，游戏里表现为「一开火视角就跳」）；
    /// 收到一条绝对移动（MouseMove）就退出相对模式，不需要额外握手。
    relative: bool,
}
impl WindowsInjector {
    /// 读取当前虚拟桌面范围，并选出一条真的能用的注入路径。
    /// 多显示器时虚拟桌面是各屏的并集：SendInput 的绝对坐标必须按并集归一化，否则第二块屏的坐标会落到主屏上。
    pub fn new() -> Result<Self, InputError> {
        let screen = screen_metrics()?;
        let mode = probe_send_input(&screen);
        Ok(Self {
            screen,
            mode,
            relative: false,
        })
    }

    pub fn screen(&self) -> VirtualScreen {
        self.screen
    }

    /// 实际生效的注入路径（日志与验证脚本据此判断环境）。
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            InjectMode::SendInput => "sendinput",
            InjectMode::Legacy => "legacy",
        }
    }

    /// 把光标移到某个坐标。
    /// 移动必须带 MOUSEEVENTF_MOVE：只给 MOUSEEVENTF_ABSOLUTE 时系统会把 dx/dy 当无意义偏移直接忽略（症状是「日志说注入成功，光标一动不动」）。
    /// legacy 模式下直接用 SetCursorPos：它不受输入队列过滤影响；按钮与滚轮仍走事件注入，交给焦点窗口处理。
    fn move_to(&mut self, x: i32, y: i32) -> Result<(), InputError> {
        // 绝对移动本身就是「退出相对模式」的信号：控制端切回桌面光标时发的一定是它。
        self.relative = false;
        match self.mode {
            InjectMode::SendInput => send_mouse(
                MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                x,
                y,
                0,
                &self.screen,
            ),
            InjectMode::Legacy => {
                let (cx, cy) = self.screen.clamp(x, y);
                set_cursor_position(cx, cy)
            }
        }
    }

    /// 相对移动：只给 MOUSEEVENTF_MOVE，dx/dy 就是增量。
    /// 绝对坐标会被屏幕边界钳住（光标推到边就转不动），这里不做归一化也不钳制；系统会应用指针加速，Raw Input 的程序拿到的是原始位移。
    fn move_relative(&mut self, dx: i32, dy: i32) -> Result<(), InputError> {
        self.relative = true;
        // 零增量没有意义（控制端的鼠标停在正中时每帧都会算出 0），直接吞掉：
        // 往输入队列里塞空事件只会白占带宽、还会让系统多跑一轮命中测试。
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        match self.mode {
            InjectMode::SendInput => {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: 0,
                            dwFlags: MOUSEEVENTF_MOVE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                send(&[input])
            }
            InjectMode::Legacy => {
                // 不带 ABSOLUTE 时 mouse_event 的 dx/dy 就是相对偏移。
                // SAFETY: mouse_event 只接收整数参数，不保留指针。
                unsafe { mouse_event(MOUSEEVENTF_MOVE, dx, dy, 0, 0) };
                Ok(())
            }
        }
    }

    fn mouse(
        &mut self,
        flags: MOUSE_EVENT_FLAGS,
        x: i32,
        y: i32,
        data: u32,
    ) -> Result<(), InputError> {
        // 相对模式下按钮/滚轮都不移动光标：坐标一律忽略，只发按键本身。
        // 否则每按一次都会先把光标拽回控制端算出来的位置（游戏里就是一开火视角跳一下）。
        if self.relative {
            return self.mouse_at_cursor(flags, data);
        }
        // 绝对坐标必须自己先落地：SendInput 只在事件同时带 MOUSEEVENTF_MOVE 时才应用 dx/dy，
        // 「ABSOLUTE + 只要按钮」的坐标会被系统静默忽略，远端点击就落在「本机光标碰巧在哪」。
        // 先把光标挪到位，再单独发按钮/滚轮，语义才与协议里的 (x,y) 一致。
        if needs_reposition(cursor_position(), x, y) {
            self.move_to(x, y)?;
        }
        self.mouse_at_cursor(flags, data)
    }

    /// 在当前光标位置按一下/滚一格：不带坐标，也不带 ABSOLUTE。
    fn mouse_at_cursor(&self, flags: MOUSE_EVENT_FLAGS, data: u32) -> Result<(), InputError> {
        let flags = relative_flags(flags);
        match self.mode {
            InjectMode::SendInput => {
                let input = INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx: 0,
                            dy: 0,
                            mouseData: data,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                send(&[input])
            }
            InjectMode::Legacy => {
                // SAFETY: mouse_event 只接收整数参数，不保留指针。
                unsafe { mouse_event(flags, 0, 0, data as i32, 0) };
                Ok(())
            }
        }
    }

    fn key(&self, vk: u16, scan: u16, extended: bool, up: bool) -> Result<(), InputError> {
        let (vk, scan, extended) = normalize_key(vk, scan, extended);
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        if extended {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        // 有扫描码时优先用扫描码注入：对 DirectInput 类游戏更友好
        let mut vk_field = VIRTUAL_KEY(vk);
        if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
            vk_field = VIRTUAL_KEY(0);
        }
        match self.mode {
            InjectMode::SendInput => {
                let input = INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: vk_field,
                            wScan: scan,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                };
                send(&[input])
            }
            InjectMode::Legacy => {
                // keybd_event requires bVk even when bScan is provided.
                let flags = flags & !KEYEVENTF_SCANCODE;
                let vkey = (vk & 0xFF) as u8;
                let scan_byte = (scan & 0xFF) as u8;
                // SAFETY: keybd_event 只把参数交给系统注入队列，不保留指针。
                unsafe { keybd_event(vkey, scan_byte, flags, 0) };
                // keybd_event 没有返回值，失败无法在这里发现；靠上面的探针判定整体可用性。
                Ok(())
            }
        }
    }

    /// 按 UTF-16 码点注入一段文本。
    ///
    /// 不用 VkKeyScan 把字符翻成按键：那只能覆盖当前键盘布局里的字符，中文、日文、emoji 都没有对应按键；
    /// KEYEVENTF_UNICODE 直接把码点交给焦点窗口，输入法与键盘布局都不参与。
    /// 代理对（U+10000 以上，例如 emoji）必须按 UTF-16 拆成两个码点依次发：合成一个 u32 会被截断成半个代理项。
    fn text(&self, text: &str) -> Result<(), InputError> {
        match self.mode {
            InjectMode::SendInput => {
                let mut buf: Vec<INPUT> = Vec::with_capacity(text.len() * 2);
                for unit in text.encode_utf16() {
                    for up in [false, true] {
                        let mut flags = KEYEVENTF_UNICODE;
                        if up {
                            flags |= KEYEVENTF_KEYUP;
                        }
                        buf.push(INPUT {
                            r#type: INPUT_KEYBOARD,
                            Anonymous: INPUT_0 {
                                ki: KEYBDINPUT {
                                    wVk: VIRTUAL_KEY(0),
                                    wScan: unit,
                                    dwFlags: flags,
                                    time: 0,
                                    dwExtraInfo: 0,
                                },
                            },
                        });
                    }
                }
                // 整段一次提交：拆成多次 SendInput 时，别的程序可能插进按键，
                // 焦点窗口换了就会把后半段打到别处。
                send(&buf)
            }
            InjectMode::Legacy => legacy_text(text),
        }
    }
}

/// Windows 上必须带 `KEYEVENTF_EXTENDEDKEY` 才成立的虚拟键。
/// 判据是「这个键在硬件上只有一个 E0 前缀的扫描码」：导航簇、Win/Menu、右 Ctrl/Alt、除号与小键盘 NumLock。
/// 少一位时系统不会报错，只会把事件当成另一个键（或直接丢弃）——现象就是「按了没反应」。
fn system_key_extended(vk: u16) -> bool {
    matches!(
        vk,
        0x21..=0x2E | 0x5B | 0x5C | 0x5D | 0x6F | 0x90 | 0xA3 | 0xA5
    )
}

/// 把控制端送来的 (vk, scan, extended) 归一成 Windows 能认的组合。
/// 兜底的两类来源：移动端（Android）发给 Win 键的是 vk=0x5B + Linux 扫描码 META=0x7D + extended=false；桌面外壳的 QML 也可能漏传扩展位。
/// 两者都不会收到错误（SendInput 返回成功），只能由被控端修正：Win/Menu 的扫描码就等于虚拟键码、必须强制扩展位；其余扩展键只补扩展位、保留控制端给的扫描码。
/// 扩展键的规范扫描码（Windows 自己的那一套）。
///
/// 不能沿用控制端给的扫描码：key() 在 scan != 0 时走 KEYEVENTF_SCANCODE，此时 Windows 完全忽略 wVk、只用扫描码重建按键，
/// 而移动端发来的是 Linux evdev 扫描码（PageUp=0x68、Home=0x66、Delete=0x6F…），透传过去就成了别的键。
fn canonical_scan(vk: u16) -> Option<u16> {
    Some(match vk {
        0x21 => 0x49, // PageUp
        0x22 => 0x51, // PageDown
        0x23 => 0x4F, // End
        0x24 => 0x47, // Home
        0x25 => 0x4B, // 左方向
        0x26 => 0x48, // 上方向
        0x27 => 0x4D, // 右方向
        0x28 => 0x50, // 下方向
        0x2C => 0x37, // PrintScreen
        0x2D => 0x52, // Insert
        0x2E => 0x53, // Delete
        0x5B => 0x5B, // 左 Win
        0x5C => 0x5C, // 右 Win
        0x5D => 0x5D, // Menu
        0x6F => 0x35, // 小键盘除号
        0x90 => 0x45, // NumLock
        0x91 => 0x46, // ScrollLock
        0xA3 => 0x1D, // 右 Ctrl
        0xA5 => 0x38, // 右 Alt
        _ => return None,
    })
}

fn normalize_key(vk: u16, scan: u16, extended: bool) -> (u16, u16, bool) {
    // 扩展键一律用规范扫描码 + 强制扩展位：控制端的扫描码可能来自 Linux evdev，
    // 在 Windows 扫描码表里对应的是另一个键。
    if let Some(canon) = canonical_scan(vk) {
        return (vk, canon, true);
    }
    (vk, scan, extended || system_key_extended(vk))
}

/// 读一次光标位置，用来验证注入真的生效。
fn cursor_position() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    // SAFETY: p 是栈上有效可写结构，GetCursorPos 只写入它，不保留指针。
    unsafe { GetCursorPos(&mut p) }.ok()?;
    Some((p.x, p.y))
}

/// 公开版本：供探针与验证脚本读取真实光标位置。
pub fn read_cursor_position() -> Result<(i32, i32), InputError> {
    cursor_position().ok_or_else(|| InputError::Platform("GetCursorPos 失败".into()))
}

/// 直接把光标放到某个坐标（legacy 路径与探针还原用）。
pub fn set_cursor_position(x: i32, y: i32) -> Result<(), InputError> {
    // SAFETY: SetCursorPos 只接收两个整数坐标，不涉及指针生命周期。
    match unsafe { SetCursorPos(x, y) } {
        Ok(()) => Ok(()),
        Err(e) => {
            // SetCursorPos 可能返回 FALSE 而 GetLastError 是 0（「操作成功完成」），光标一动不动：
            // 这是指针被别的会话/程序接管，不是调用写错。先读回一次排除「其实已经到位」，再把这种情况归类为环境问题。
            if let Some((cx, cy)) = cursor_position() {
                if (cx - x).abs() <= 2 && (cy - y).abs() <= 2 {
                    return Ok(());
                }
            }
            if e.code().0 == 0 {
                return Err(InputError::EnvironmentBlocked(
                    "SetCursorPos 返回 FALSE 且 GetLastError=0（指针由别的会话或程序接管）".into(),
                ));
            }
            Err(InputError::Platform(format!("SetCursorPos 失败: {e}")))
        }
    }
}

/// 判断 SendInput 到底能不能用。
/// 挪 1 像素再读回来：用户几乎察觉不到，但足以区分「事件被丢弃」和「事件生效」；读不到光标位置时按可用处理。
fn probe_send_input(screen: &VirtualScreen) -> InjectMode {
    let Some((ox, oy)) = cursor_position() else {
        return InjectMode::SendInput;
    };
    let right_edge = screen.x + screen.width - 1;
    let target = if ox < right_edge {
        (ox + 1, oy)
    } else {
        (ox - 1, oy)
    };
    // 必须带 ABSOLUTE|VIRTUALDESK：只给 MOVE 的话 dx/dy 是"相对偏移"，
    // 探针会把光标甩出去几百像素再还原——用户看得见，而且判断也不准。
    let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
    if send_mouse(flags, target.0, target.1, 0, screen).is_err() {
        return InjectMode::Legacy;
    }
    // 注入要过一遍输入队列，同一线程立刻读会读不到；12 ms 足够一次注入落地。
    std::thread::sleep(Duration::from_millis(12));
    let arrived = cursor_position() == Some(target);
    // 无论成功与否都还原：探针不该留下任何可见痕迹。
    let _ = set_cursor_position(ox, oy);
    if arrived {
        InjectMode::SendInput
    } else {
        InjectMode::Legacy
    }
}

fn send_mouse(
    flags: MOUSE_EVENT_FLAGS,
    x: i32,
    y: i32,
    data: u32,
    screen: &VirtualScreen,
) -> Result<(), InputError> {
    let (ax, ay) = screen.to_absolute(x, y);
    let input = INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: ax,
                dy: ay,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    send(&[input])
}

/// 相对模式下必须剥掉的标志位：带上 ABSOLUTE 就从「按一下」变成「移动到这里再按」。
/// 单独抽出来是为了能被单测覆盖：这几个位写错时「绝对模式正常、一进相对模式光标就乱跳」，真机上很难复现。
fn relative_flags(flags: MOUSE_EVENT_FLAGS) -> MOUSE_EVENT_FLAGS {
    flags & !(MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK | MOUSEEVENTF_MOVE)
}

/// 光标是不是已经停在目标点。
/// 单独抽出来是为了能被单测覆盖：判断写反会导致每次点击前多挪一次（可见抖动）或点击落在旧位置。
fn needs_reposition(current: Option<(i32, i32)>, x: i32, y: i32) -> bool {
    match current {
        Some((cx, cy)) => cx != x || cy != y,
        None => true,
    }
}

/// 焦点窗口：legacy 文本注入的目标。
/// 先取前台窗口所在线程的 GUI 线程信息，再取它真正的焦点控件——直接把 WM_CHAR 投给顶层窗口，很多程序（资源管理器、Chromium 这类）会忽略。
fn focused_window() -> Option<windows::Win32::Foundation::HWND> {
    // SAFETY: 三个查询都不保留指针，返回值当场判空。
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return None;
        }
        let tid = GetWindowThreadProcessId(fg, None);
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(tid, &mut info).is_ok() && !info.hwndFocus.0.is_null() {
            return Some(info.hwndFocus);
        }
        Some(fg)
    }
}

/// legacy 文本注入：把每个 UTF-16 码点作为 WM_CHAR 投给焦点窗口。
/// 不用 keybd_event(KEYEVENTF_UNICODE)：它的 bScan 参数只有一个字节，汉字码点（0x4E00 起）传不进去，而 WM_CHAR 的 wParam 是完整 16 位。
fn legacy_text(text: &str) -> Result<(), InputError> {
    let target = focused_window().ok_or_else(|| {
        InputError::Platform("legacy 文本注入找不到焦点窗口（请先点击目标窗口）".into())
    })?;
    for unit in text.encode_utf16() {
        // SAFETY: PostMessageW 只把消息放进目标线程队列，不涉及指针生命周期。
        let posted =
            unsafe { PostMessageW(Some(target), WM_CHAR, WPARAM(unit as usize), LPARAM(1)) };
        if posted.is_err() {
            return Err(InputError::Platform(
                "legacy 文本注入失败：PostMessage(WM_CHAR) 被拒绝".into(),
            ));
        }
    }
    Ok(())
}

fn send(inputs: &[INPUT]) -> Result<(), InputError> {
    // SAFETY: inputs 是栈上有效切片，长度由 len 正确给出；
    // SendInput 只读取该缓冲，不保留指针。
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        return Err(InputError::Platform(
            "SendInput 未能提交全部事件（可能被 UIPI 拦截）".into(),
        ));
    }
    Ok(())
}

impl Injector for WindowsInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        validate(event)?;
        if matches!(
            event,
            InputEvent::MouseMove { .. }
                | InputEvent::MouseButtonDown { .. }
                | InputEvent::MouseButtonUp { .. }
                | InputEvent::Wheel { .. }
        ) {
            // The original virtual-desktop rectangle is stale after a mode or
            // topology switch. Absolute SendInput normalization uses the live one.
            self.screen = screen_metrics()?;
        }
        match event {
            InputEvent::MouseMove { x, y } => self.move_to(*x, *y),
            InputEvent::MouseButtonDown { button, x, y } => {
                let f = match button {
                    0 => MOUSEEVENTF_LEFTDOWN,
                    1 => MOUSEEVENTF_RIGHTDOWN,
                    2 => MOUSEEVENTF_MIDDLEDOWN,
                    other => return Err(InputError::Invalid(format!("未知鼠标按键: {other}"))),
                };
                self.mouse(f, *x, *y, 0)
            }
            InputEvent::MouseButtonUp { button, x, y } => {
                let f = match button {
                    0 => MOUSEEVENTF_LEFTUP,
                    1 => MOUSEEVENTF_RIGHTUP,
                    2 => MOUSEEVENTF_MIDDLEUP,
                    other => return Err(InputError::Invalid(format!("未知鼠标按键: {other}"))),
                };
                self.mouse(f, *x, *y, 0)
            }
            InputEvent::Wheel { delta, x, y } => {
                // mouseData 是 u32，负值需要用二进制补码表示
                self.mouse(MOUSEEVENTF_WHEEL, *x, *y, *delta as i32 as u32)
            }
            InputEvent::KeyDown { vk, scan, extended } => self.key(*vk, *scan, *extended, false),
            InputEvent::KeyUp { vk, scan, extended } => self.key(*vk, *scan, *extended, true),
            InputEvent::MouseMoveRelative { dx, dy } => self.move_relative(*dx, *dy),
            // 触摸与手写笔走各自的注入器，不混进 SendInput：它只能产生鼠标事件，Windows 不会当 PT_TOUCH/PT_PEN，应用侧也就拿不到压感与手势。
            // 单独使用本注入器时这里安静忽略：能力位没声明时控制端本来就不该发，逐条 warn 会把日志淹了。
            InputEvent::Touch { .. } | InputEvent::Pen { .. } => Ok(()),
        }
    }

    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        if text.is_empty() {
            return Err(InputError::Invalid("文本不能为空".into()));
        }
        self.text(text)
    }

    fn name(&self) -> &'static str {
        match self.mode {
            InjectMode::SendInput => "sendinput",
            InjectMode::Legacy => "sendinput-legacy",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 相对模式下按下左键：只剩 LEFTDOWN，不能再带 ABSOLUTE/VIRTUALDESK/MOVE。
    /// 带上了就会先把光标挪到坐标处——游戏里表现为一开火视角跳一下。
    #[test]
    fn relative_flags_strip_absolute_bits() {
        let flags = MOUSEEVENTF_LEFTDOWN | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK;
        assert_eq!(relative_flags(flags), MOUSEEVENTF_LEFTDOWN);
    }

    /// 滚轮也要保号：mouseData 是独立参数，不是标志位，剥标志不能顺手清掉它。
    #[test]
    fn relative_flags_keep_wheel_flag() {
        let flags = MOUSEEVENTF_WHEEL | MOUSEEVENTF_ABSOLUTE;
        assert_eq!(relative_flags(flags), MOUSEEVENTF_WHEEL);
    }

    /// 没有绝对位的普通按钮事件原样返回（相对模式是纯减法，不该改别的）。
    #[test]
    fn relative_flags_pass_through_plain_button() {
        assert_eq!(relative_flags(MOUSEEVENTF_RIGHTUP), MOUSEEVENTF_RIGHTUP);
    }

    /// 光标已经到位就不许再挪：多余的 SendInput 会让指针抖一下。
    #[test]
    fn reposition_skipped_when_already_there() {
        assert!(!needs_reposition(Some((500, 400)), 500, 400));
    }

    /// 光标不在目标点（或读不到）就必须先挪，否则按钮会落在旧位置。
    #[test]
    fn reposition_needed_when_cursor_elsewhere_or_unknown() {
        assert!(needs_reposition(Some((600, 460)), 500, 400));
        assert!(needs_reposition(Some((500, 401)), 500, 400));
        assert!(needs_reposition(None, 500, 400));
    }

    /// Win/Menu：扫描码必须被改成虚拟键码本身，并强制扩展位。
    /// 控制端把 Android 的 Linux 扫描码（META=0x7D）原样发来就是这条用例的现场。
    #[test]
    fn win_and_menu_keys_are_normalized() {
        assert_eq!(normalize_key(0x5B, 0x7D, false), (0x5B, 0x5B, true));
        assert_eq!(normalize_key(0x5C, 0, false), (0x5C, 0x5C, true));
        assert_eq!(normalize_key(0x5D, 0x2D, false), (0x5D, 0x5D, true));
    }

    /// 导航簇与右修饰键：只补扩展位，保留控制端给的扫描码（布局相关，不能覆盖）。
    #[test]
    fn extended_keys_keep_their_scan() {
        assert_eq!(normalize_key(0x25, 0x4B, false), (0x25, 0x4B, true));
        assert_eq!(normalize_key(0x2E, 0x53, false), (0x2E, 0x53, true));
        assert_eq!(normalize_key(0xA3, 0x1D, false), (0xA3, 0x1D, true));
    }

    /// 普通键一个字节都不许动：修正逻辑写宽了会把字母注入成别的键。
    #[test]
    fn ordinary_keys_pass_through() {
        assert_eq!(normalize_key(0x41, 0x1E, false), (0x41, 0x1E, false));
        assert_eq!(normalize_key(0x0D, 0x1C, false), (0x0D, 0x1C, false));
        // 通用 Ctrl：左右由扫描码区分，不能强行标成扩展键（那会变成右 Ctrl）。
        assert_eq!(normalize_key(0x11, 0x1D, false), (0x11, 0x1D, false));
    }
}
