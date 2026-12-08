//! 会话期间保持显示器与系统唤醒。
//!
//! 桌面复制的前提是这块屏是活的：显示器一休眠，`AcquireNextFrame` 立刻返回 `DXGI_ERROR_ACCESS_LOST`，
//! 且在显示器醒来之前怎么重建都不会成功，远程画面会永久停在一帧。
//! `SetThreadExecutionState` 按线程生效：采集线程进入循环前打开、退出时恢复；`ES_CONTINUOUS` 表示一直有效直到再改。

#![cfg(windows)]

use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    EXECUTION_STATE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

/// 打开或关闭"别让显示器和系统睡着"的请求。
///
/// 关闭时必须只传 `ES_CONTINUOUS`：传 0 也会清除状态，但语义上容易被误读为"立即生效一次"。
pub fn keep_awake(on: bool) {
    let flags = if on {
        ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED
    } else {
        ES_CONTINUOUS
    };
    // SAFETY: 只传一个位标志，无指针参数；失败也只是没拦住休眠，不影响采集本身。
    let previous: EXECUTION_STATE = unsafe { SetThreadExecutionState(flags) };
    if previous == EXECUTION_STATE(0) && on {
        tracing::debug!("请求保持唤醒失败（不影响采集，但显示器可能照常休眠）");
    }
}

/// 长期保持唤醒：在被控端运行期间别让显示器睡着。
///
/// 用守护线程而不是在采集线程里调一次：`ES_CONTINUOUS` 是按线程的状态，线程退出请求就失效，
/// 而屏幕是在没人连的时候睡着的，等控制端连上来再请求已经晚了（熄屏后连 `ES_DISPLAY_REQUIRED` 都点不亮）。
/// 代价是 agent 运行期间这台机器不会自动熄屏，不想要就 `--keep-awake off`。
pub struct AwakeGuard {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AwakeGuard {
    /// 起一个守护线程并立刻生效。
    pub fn start() -> Self {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("keep-awake".into())
            .spawn(move || {
                keep_awake(true);
                // 刷新间隔远小于系统的最短休眠超时（通常 1 分钟），
                // 同时用 500 ms 的细粒度睡眠保证 stop 能及时生效。
                let mut idle = std::time::Duration::ZERO;
                while !flag.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    idle += std::time::Duration::from_millis(500);
                    if idle >= std::time::Duration::from_secs(30) {
                        idle = std::time::Duration::ZERO;
                        keep_awake(true);
                    }
                }
                keep_awake(false);
            })
            .ok();
        Self { stop, handle }
    }

    /// 主动停止（等价于 drop，但能明确表达意图）。
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        use std::sync::atomic::Ordering;
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for AwakeGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 强制点亮显示器（显示器已经关掉时）。
///
/// `ES_CONTINUOUS` 只声明「我一直在用」，不会点亮已熄灭的屏；熄灭后即使一直请求 `ES_DISPLAY_REQUIRED`，DXGI 也持续 `ACCESS_LOST`。
/// 逐项实测：广播 `SC_MONITORPOWER -1` 与一次性 `ES_DISPLAY_REQUIRED` 点不亮，零位移 `MOUSEEVENTF_MOVE` 无效，
/// 只有注入真实的 1 像素鼠标移动稳定有效且无感。所以按三层依次尝试：广播（代价极低）→ 一次性请求 → 真实输入。
/// 返回值：本次真的尝试过唤醒就是 true（被节流掉则 false）。
pub fn wake_display() -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    /// 两次唤醒之间至少间隔这么久：显示器关着时采集线程每几秒就会重试一次，
    /// 每条失败都折腾一遍既没必要也会刷满日志。
    const THROTTLE: Duration = Duration::from_secs(5);

    static LAST_WAKE: Mutex<Option<Instant>> = Mutex::new(None);

    let now = Instant::now();
    {
        // SAFETY: 只包一层 Option<Instant>，没有裸指针。
        let Ok(mut last) = LAST_WAKE.lock() else {
            return false;
        };
        if let Some(prev) = *last {
            if now.duration_since(prev) < THROTTLE {
                return false;
            }
        }
        *last = Some(now);
    }

    perform_wake();
    true
}

/// 不节流的唤醒：用在「打开采集器之前」和「采集持续失败要整体重建」这两处。
/// 这两处都不是周期性动作，不该被 5 秒节流挡掉（被挡掉就是屏幕黑着、日志里连一次唤醒尝试都看不到）。
pub fn wake_display_force() -> bool {
    perform_wake();
    true
}

/// 真正干活的部分：重置空闲计时器 + 广播 + 真实输入往返。
fn perform_wake() {
    use windows::Win32::System::Power::EXECUTION_STATE;

    // 第一层：一次性重置显示器空闲计时器（不带 ES_CONTINUOUS）。
    // SAFETY: 只传位标志，无指针参数；失败也只是屏不亮，不影响采集本身。
    let previous = unsafe { SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED) };
    if previous == EXECUTION_STATE(0) {
        tracing::debug!("重置显示器空闲计时器失败");
    }

    // 第二层：SC_MONITORPOWER = 0xF170，-1 = 打开显示器（0 = 关，1 = 省电）。
    const WM_SYSCOMMAND: u32 = 0x0112;
    const MONITOR_ON: isize = -1;

    // SAFETY: HWND_BROADCAST 是系统保留的广播句柄；只发一条无指针负载的消息。
    // 必须用 SendMessageTimeoutW 而不是 SendMessageW：广播会同步调用每个顶层窗口的窗口过程，只要有一个不处理就永远不返回；
    // SMTO_ABORTIFHUNG 让卡住的窗口被跳过，500 毫秒预算足够发完广播。
    let mut result: usize = 0;
    // SAFETY: result 指向本栈帧上的 usize，调用期间始终有效。
    let sent = unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SYSCOMMAND,
            WPARAM(0xF170),
            LPARAM(MONITOR_ON),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            500,
            Some(&mut result),
        )
    };

    if sent.0 == 0 {
        tracing::debug!("点亮显示器的广播没有窗口响应");
    } else {
        tracing::debug!("已请求点亮显示器");
    }

    // 第三层才是决定性的：真实输入活动。
    // 独占全屏游戏里这一层要主动放弃——一次 1 像素移动会把输入焦点从游戏抢走；此时宁可黑屏，
    // 控制端会收到「显示器已关闭」通告，由本机用户自己按键唤醒。
    if wake_input_allowed() {
        nudge_input();
    } else {
        tracing::debug!("跳过 1 像素输入唤醒（检测到独占全屏；--wake-input on 可强制打开）");
    }
}

/// 每轮之间的间隔：屏幕从"关"到"面板重新同步"不是瞬时的，
/// 连续发太快会被输入队列合并成一次活动，白等。
const NUDGE_ROUNDS: usize = 3;
const NUDGE_ROUND_GAP: std::time::Duration = std::time::Duration::from_millis(400);

/// 用一次真实的鼠标移动把显示器叫醒。
///
/// 系统的空闲计时器只认真实输入活动，零位移的 `MOUSEEVENTF_MOVE` 或一次性 `SetThreadExecutionState` 往往点不亮。
/// 所以做一次 1 像素往返移动：屏幕点亮、指针回到原位；两步之间等 20 ms，太快会被输入队列合并成一次。
fn nudge_input() {
    fn relative(dx: i32, dy: i32) {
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
        // SAFETY: 传一个初始化完整的 INPUT 数组，长度按结构体大小算。
        unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
    }
    for round in 0..NUDGE_ROUNDS {
        if round > 0 {
            std::thread::sleep(NUDGE_ROUND_GAP);
        }
        relative(1, 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        relative(-1, 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

// ---------- 游戏会话：关闭 1 像素输入唤醒 ----------
// 独占全屏 / D3D 全屏里注入 1 像素移动会把输入焦点从游戏抢走，还可能被反作弊当成可疑的注入输入。
// 所以由被控端每 2 秒查一次 SHQueryUserNotificationState，把结论写进原子开关，采集线程每轮直接读，不引锁、不阻塞采集。

use std::sync::atomic::{AtomicBool, Ordering};

/// 熄屏自救时是否允许注入 1 像素移动。
/// 默认 `true`：没人在管这个开关时行为不变。
static WAKE_INPUT_ALLOWED: AtomicBool = AtomicBool::new(true);

/// 读开关。放在热路径上，所以用 `Relaxed`：这里要的是"迟早会看到新值"，
/// 不需要和别的内存操作建立顺序关系。
pub fn wake_input_allowed() -> bool {
    WAKE_INPUT_ALLOWED.load(Ordering::Relaxed)
}

/// 改开关。由 [`WakeInputGuard`] 的监视线程周期性调用，也可以由面板/测试直接调。
pub fn set_wake_input_allowed(allowed: bool) {
    WAKE_INPUT_ALLOWED.store(allowed, Ordering::Relaxed);
}

/// `--wake-input` 的取值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeMode {
    /// 自动：系统说"正在跑 D3D 全屏"就跳过输入唤醒（默认）。
    Auto,
    /// 永远注入（相当于旧行为）。
    On,
    /// 永远不注入，只保留前两层（广播 + 一次性 ExecutionState）。
    Off,
}

/// SHQueryUserNotificationState 的 `QUNS_RUNNING_D3D_FULL_SCREEN`。
/// 用常量而不是 windows crate 的枚举：这个判定要被单测覆盖，而单测不该为了一个 i32 去初始化 COM/SHELL 环境。
pub const QUNS_RUNNING_D3D_FULL_SCREEN: u32 = 3;

impl WakeMode {
    /// 解析 `--wake-input`。错误信息带上可选值，避免用户猜。
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "auto" => Ok(Self::Auto),
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            other => Err(format!(
                "未知 --wake-input 取值: {other}（可选 auto / on / off）"
            )),
        }
    }
}

/// 纯函数：这一次到底要不要跳过「1 像素输入唤醒」。
/// 抽出来是因为它是这条策略的全部判断逻辑（3 种 state × 3 种 mode），放进真机流程就只能靠玩游戏看有没有被踢来验证。
pub fn should_skip_wake(notification_state: u32, mode: WakeMode) -> bool {
    match mode {
        // off：用户明确不要这个副作用。
        WakeMode::Off => true,
        // on：用户明确要旧行为，哪怕在游戏里。
        WakeMode::On => false,
        // auto：只在独占全屏里让路。别的状态（忙碌、正在演示、接受通知）都不是
        // "全屏游戏"，此时点亮屏幕对用户是净收益。
        WakeMode::Auto => notification_state == QUNS_RUNNING_D3D_FULL_SCREEN,
    }
}

/// 全屏检测的轮询间隔。
/// 2 秒：从游戏切回桌面后最多 2 秒自救恢复可用；再快没意义（熄屏是分钟级的事），再慢会漏判「刚进游戏就黑屏」。
const WAKE_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// 常驻的全屏监视线程（`--wake-input auto` 时由 agent 启动）。
/// Drop 时停止线程并把开关恢复成允许，否则会把「不要在游戏里动鼠标」的策略留给下一个进程。
pub struct WakeInputGuard {
    stop: std::sync::Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl WakeInputGuard {
    /// 按模式启动。
    /// `on` / `off` 是静态决定，直接写一次开关就返回 None；只有 `auto` 需要周期性查询系统状态。
    pub fn start(mode: WakeMode) -> Option<Self> {
        match mode {
            WakeMode::On => {
                set_wake_input_allowed(true);
                tracing::info!("熄屏唤醒：始终注入 1 像素移动（--wake-input on）");
                None
            }
            WakeMode::Off => {
                set_wake_input_allowed(false);
                tracing::info!(
                    "熄屏唤醒：只做广播与 ExecutionState，不注入输入（--wake-input off）"
                );
                None
            }
            WakeMode::Auto => Some(Self::spawn()),
        }
    }

    fn spawn() -> Self {
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let stop_thread = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("wake-input".into())
            .spawn(move || {
                // 上一次的结论只用来"只在变化时打一行日志"：这个线程每 2 秒跑一次，
                // 每轮都 info 会把日志刷满，而排查时想看的恰恰是"什么时候变的"。
                let mut last_skip: Option<bool> = None;
                let mut warned_failure = false;
                while !stop_thread.load(Ordering::Relaxed) {
                    match query_user_notification_state() {
                        Some(state) => {
                            let skip = should_skip_wake(state, WakeMode::Auto);
                            set_wake_input_allowed(!skip);
                            if last_skip != Some(skip) {
                                if skip {
                                    tracing::info!(
                                        state,
                                        "检测到独占全屏/D3D 会话：暂停 1 像素输入唤醒（避免抢焦点）"
                                    );
                                } else {
                                    tracing::info!(state, "已离开全屏会话：恢复 1 像素输入唤醒");
                                }
                                last_skip = Some(skip);
                            }
                        }
                        None => {
                            // 查询失败不该让唤醒能力消失：保守地认为"可以注入"，
                            // 顶多在游戏里被踢一次，而不是黑屏后再也点不亮。
                            set_wake_input_allowed(true);
                            if !warned_failure {
                                tracing::debug!(
                                    "SHQueryUserNotificationState 失败，按「非全屏」处理"
                                );
                                warned_failure = true;
                            }
                        }
                    }
                    std::thread::sleep(WAKE_POLL);
                }
                // 线程退出（agent 收尾）时把策略还回去，别留给下一个进程。
                set_wake_input_allowed(true);
            })
            .ok();

        if handle.is_none() {
            tracing::warn!("启动熄屏唤醒监视线程失败：按「始终允许注入」处理");
            set_wake_input_allowed(true);
        }
        Self { stop, handle }
    }

    /// 主动停止（等价于 drop，留给调用方显式收尾）。
    pub fn stop(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WakeInputGuard {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 问系统"现在用户处于什么通知状态"。失败返回 `None`（由调用方决定保守策略）。
fn query_user_notification_state() -> Option<u32> {
    use windows::Win32::UI::Shell::SHQueryUserNotificationState;

    // SAFETY: 无参数、无指针出参；返回值是系统给的枚举包装。
    // 在服务/无桌面环境下可能失败，那时返回 None 而不是编一个状态。
    match unsafe { SHQueryUserNotificationState() } {
        Ok(state) => Some(state.0 as u32),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 只验证调用不崩溃：真实效果要看电源策略，无法在单测里断言。
    #[test]
    fn call_is_safe() {
        keep_awake(true);
        keep_awake(false);
    }

    /// 强制唤醒不能被节流：采集重建路径每轮都要真的试一次。
    #[test]
    fn forced_wake_is_never_throttled() {
        let _ = wake_display();
        assert!(wake_display_force());
        assert!(wake_display_force());
    }

    /// 守护线程能起来也能干净退出（状态是按线程的，退出后必须撤销）。
    #[test]
    fn awake_guard_starts_and_stops() {
        let guard = AwakeGuard::start();
        std::thread::sleep(std::time::Duration::from_millis(50));
        guard.stop();
        // 允许重复创建：会话重连时会有新 guard，旧的在 drop 里收尾。
        let again = AwakeGuard::start();
        drop(again);
    }
    /// 熄屏自救的核心表：3 种系统状态 × 3 种模式。
    #[test]
    fn should_skip_wake_matrix() {
        // 0 = 查询没结果/别的状态；3 = QUNS_RUNNING_D3D_FULL_SCREEN；5 = QUNS_ACCEPTS_NOTIFICATIONS
        for state in [0u32, QUNS_RUNNING_D3D_FULL_SCREEN, 5] {
            // off：一律不注入输入
            assert!(
                should_skip_wake(state, WakeMode::Off),
                "off 必须跳过，state={state}"
            );
            // on：一律注入（旧行为）
            assert!(
                !should_skip_wake(state, WakeMode::On),
                "on 必须注入，state={state}"
            );
            // auto：只有全屏那个状态跳过
            assert_eq!(
                should_skip_wake(state, WakeMode::Auto),
                state == QUNS_RUNNING_D3D_FULL_SCREEN,
                "auto 的判定只认全屏，state={state}"
            );
        }
    }

    #[test]
    fn wake_mode_parses_three_values() {
        assert_eq!(WakeMode::parse("auto"), Ok(WakeMode::Auto));
        assert_eq!(WakeMode::parse("on"), Ok(WakeMode::On));
        assert_eq!(WakeMode::parse("off"), Ok(WakeMode::Off));
        assert!(WakeMode::parse("yes").is_err());
    }

    #[test]
    fn wake_input_switch_round_trips() {
        set_wake_input_allowed(false);
        assert!(!wake_input_allowed());
        set_wake_input_allowed(true);
        assert!(wake_input_allowed());
    }

    /// on/off 是静态决定，不该留下线程；auto 起来之后 drop 要能干净退出。
    #[test]
    fn wake_input_guard_modes() {
        if let Some(guard) = WakeInputGuard::start(WakeMode::On) {
            guard.stop();
            panic!("--wake-input on 不该启动监视线程");
        }
        assert!(wake_input_allowed());
        if let Some(guard) = WakeInputGuard::start(WakeMode::Off) {
            guard.stop();
            panic!("--wake-input off 不该启动监视线程");
        }
        assert!(!wake_input_allowed());

        let guard = WakeInputGuard::start(WakeMode::Auto);
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(guard);
        // 线程退出时必须把策略还回去（否则下一个进程会被上一个的结论影响）。
        assert!(wake_input_allowed());
    }

    /// 节流必须生效：连调两次只有第一次真的发广播。
    #[test]
    fn wake_is_throttled() {
        let first = wake_display();
        let second = wake_display();
        assert!(first || !second, "节流逻辑把第一次也吃掉了");
        assert!(!second, "5 秒内第二次广播应该被节流掉");
    }
}
