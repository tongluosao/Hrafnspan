//! 生命周期管理：进程 → ping → bus → 设备 → 两条设备流 → Ready。
//!
//! ```text
//! Disabled ──(enabled=false)──► 一直不动（不启动任何进程）
//!    │
//!    └─(enabled=true)─► Starting ─► Ready{api_port,keyboard,mouse}
//!                           │            │
//!                           └─► Failed   └─(任一步 I/O 失败)─► Failed{reason}
//! ```
//!
//! 进 Failed 之后**不自动重启**（反复重连会让"输入到底走哪条路"不可预测），恢复由上层显式 [`RoutedInput::rearm`] 决定。

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use crate::api::ViiperApi;
use crate::config::HidConfig;
use crate::device::{KeyboardDevice, MouseDevice};
use crate::proc::ViiperProcess;
use crate::{HidError, HidInputEvent};

/// 监督器当前状态。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HidState {
    /// 关闭（配置未启用）：不启动进程、不碰输入栈。
    Disabled,
    /// 正在拉起（进程/总线/设备）。
    Starting,
    /// 就绪，可以走 HID 发输入。
    Ready {
        /// 恒为 0：控制面走命名管道，没有 TCP API 端口。字段保留只是为了不牵动 `hrafnspan-agent` 的状态代码。
        api_port: u16,
        keyboard: String,
        mouse: String,
    },
    /// 失败，reason 会被写进日志与状态栏；调用方应回退 SendInput。
    Failed { reason: String },
}

impl HidState {
    pub fn is_ready(&self) -> bool {
        matches!(self, HidState::Ready { .. })
    }

    /// 日志/状态栏用的短标签。
    pub fn label(&self) -> &'static str {
        match self {
            HidState::Disabled => "disabled",
            HidState::Starting => "starting",
            HidState::Ready { .. } => "ready",
            HidState::Failed { .. } => "failed",
        }
    }
}

/// 对外只读快照（给状态栏/日志/UI）。
#[derive(Clone, Debug, Default)]
pub struct HidStatus {
    pub state: String,
    pub ready: bool,
    pub api_port: Option<u16>,
    pub usb_port: Option<u16>,
    pub bus_id: Option<u32>,
    pub keyboard_dev: Option<String>,
    pub mouse_dev: Option<String>,
    pub reason: Option<String>,
    pub pid: Option<u32>,
}

impl HidStatus {
    /// 一句话中文描述（状态栏直接用）。
    pub fn describe(&self) -> String {
        match self.state.as_str() {
            "ready" => {
                // api_port == Some(0) 就是"控制面在命名管道上"：别在状态栏里写
                // "API 端口 0"，那看着像 bug，也不告诉用户真实链路。
                let api = match self.api_port {
                    Some(0) | None => "控制面 命名管道（IPC）".to_string(),
                    Some(port) => format!("API 端口 {port}"),
                };
                format!(
                    "虚拟 HID：已就绪（{}，键盘 {}，鼠标 {}）",
                    api,
                    self.keyboard_dev.as_deref().unwrap_or("?"),
                    self.mouse_dev.as_deref().unwrap_or("?")
                )
            }
            "failed" => format!(
                "虚拟 HID：不可用（{}），输入已回退 SendInput",
                self.reason.as_deref().unwrap_or("原因未知")
            ),
            "starting" => "虚拟 HID：正在启动".to_string(),
            _ => "虚拟 HID：关闭（SendInput）".to_string(),
        }
    }
}

struct Session {
    api: ViiperApi,
    bus_id: u32,
    keyboard_dev: String,
    mouse_dev: String,
    // 这里必须写全参数：KeyboardDevice 的默认参数是 TcpStream（单测用），
    // 生产路径的设备流是 ApiStream（TCP 或命名管道）。
    keyboard: KeyboardDevice<crate::api::ApiStream>,
    mouse: MouseDevice<crate::api::ApiStream>,
    proc: ViiperProcess,
}

struct Inner {
    cfg: HidConfig,
    state: HidState,
    note: Option<String>,
    session: Option<Session>,
    last_activity: Instant,
}

/// 监督器。`Arc` 共享给 [`crate::fallback::HidSink`] 与 agent。
pub struct HidSupervisor {
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for HidSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock().state.clone();
        f.debug_struct("HidSupervisor")
            .field("state", &state)
            .finish()
    }
}

impl HidSupervisor {
    /// 启动监督器：**同步**拉起 VIIPER 并等到就绪（通常几十毫秒），失败只返回 Failed 状态、不 panic。
    pub fn start(cfg: HidConfig) -> Arc<Self> {
        let enabled = cfg.enabled;
        let supervisor = Arc::new(Self {
            inner: Mutex::new(Inner {
                cfg: cfg.clone(),
                state: if enabled {
                    HidState::Starting
                } else {
                    HidState::Disabled
                },
                note: None,
                session: None,
                last_activity: Instant::now(),
            }),
        });

        if enabled {
            match supervisor.bring_up(&cfg) {
                Ok(()) => {}
                Err(e) => {
                    let reason = e.brief();
                    tracing::warn!(error = %reason, "虚拟 HID 启动失败，回退 SendInput");
                    supervisor.fail(reason);
                }
            }
        }

        register(&supervisor);
        supervisor.spawn_monitor();
        supervisor
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // 被 panic 打断也继续用：这里的数据结构没有不变量可被破坏，
        // 而"因为一次无关的 panic 让所有输入失效"是不可接受的。
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 真正把链路搭起来：进程 → ping → bus → keyboard → mouse → 两条流。
    fn bring_up(&self, cfg: &HidConfig) -> Result<(), HidError> {
        let mut proc = ViiperProcess::spawn(cfg)?;
        // 控制面：命名管道。没有任何 TCP 监听器，连接就是 CreateFileW 打开
        // \.pipe<name>，访问控制由管道 ACL（SYSTEM + 文件属主）负责。
        let api = ViiperApi::new_pipe(&proc.pipe, cfg.connect_timeout);

        if let Err(e) = proc.wait_ready(&api, cfg.connect_timeout) {
            proc.terminate();
            return Err(e);
        }

        // bus 与设备的任何一步失败都要把已经建好的东西拆掉：留下一个空总线
        // 或只有键盘没有鼠标的"半个设备"比直接失败更难排查。
        let bus_id = match api.bus_create() {
            Ok(id) => id,
            Err(e) => {
                proc.terminate();
                return Err(e);
            }
        };

        let add = |kind: &str| -> Result<crate::api::AddedDevice, HidError> {
            api.bus_add(bus_id, kind).map_err(|e| match e {
                // 409 Conflict 只有一种原因：auto-attach 失败（usbip.exe 不在 PATH 或驱动没装）。把它翻译成用户能行动的话。
                HidError::Api { status: 409, ref detail, .. } => HidError::Unavailable(format!(
                    "设备无法挂到本机 USB 栈：usbip-win2 未安装或 usbip.exe 不在 PATH（detail: {detail}）"
                )),
                other => other,
            })
        };

        let keyboard = match add("keyboard") {
            Ok(d) => d,
            Err(e) => {
                let _ = api.bus_remove(bus_id);
                proc.terminate();
                return Err(e);
            }
        };
        let mouse = match add("mouse") {
            Ok(d) => d,
            Err(e) => {
                let _ = api.bus_remove_device(bus_id, &keyboard.dev_id);
                let _ = api.bus_remove(bus_id);
                proc.terminate();
                return Err(e);
            }
        };

        // 5 秒内必须连上设备流，否则 VIIPER 会把设备删掉。
        let keyboard_stream = match api.open_device_stream(bus_id, &keyboard.dev_id) {
            Ok(s) => s,
            Err(e) => {
                let _ = api.bus_remove(bus_id);
                proc.terminate();
                return Err(e);
            }
        };
        let mouse_stream = match api.open_device_stream(bus_id, &mouse.dev_id) {
            Ok(s) => s,
            Err(e) => {
                let _ = api.bus_remove(bus_id);
                proc.terminate();
                return Err(e);
            }
        };

        let api_port = proc.api_port;
        let usb_port = proc.usb_port;
        tracing::info!(
            event = "hid_ready",
            pipe = %proc.pipe,
            usb_port,
            bus_id,
            keyboard = %keyboard.dev_id,
            mouse = %mouse.dev_id,
            vid = %keyboard.vid,
            pid = %keyboard.pid,
            "虚拟 HID 就绪"
        );

        let mut guard = self.lock();
        guard.state = HidState::Ready {
            api_port,
            keyboard: keyboard.dev_id.clone(),
            mouse: mouse.dev_id.clone(),
        };
        guard.note = None;
        guard.last_activity = Instant::now();
        guard.session = Some(Session {
            api,
            bus_id,
            keyboard_dev: keyboard.dev_id,
            mouse_dev: mouse.dev_id,
            keyboard: KeyboardDevice::new(keyboard_stream),
            mouse: MouseDevice::new(mouse_stream),
            proc,
        });
        Ok(())
    }

    /// 标记失败并清理现场。
    fn fail(&self, reason: String) {
        let mut guard = self.lock();
        guard.state = HidState::Failed {
            reason: reason.clone(),
        };
        guard.note = Some(reason);
        if let Some(mut session) = guard.session.take() {
            teardown(&mut session);
        }
    }

    pub fn status(&self) -> HidStatus {
        let guard = self.lock();
        let mut status = HidStatus {
            state: guard.state.label().to_string(),
            ready: guard.state.is_ready(),
            reason: guard.note.clone(),
            ..Default::default()
        };
        if let HidState::Ready {
            api_port,
            keyboard,
            mouse,
        } = &guard.state
        {
            status.api_port = Some(*api_port);
            status.keyboard_dev = Some(keyboard.clone());
            status.mouse_dev = Some(mouse.clone());
        }
        if let Some(session) = &guard.session {
            status.bus_id = Some(session.bus_id);
            status.usb_port = Some(session.proc.usb_port);
            status.pid = Some(session.proc.pid());
        }
        status
    }

    pub fn is_ready(&self) -> bool {
        self.lock().state.is_ready()
    }

    pub fn state(&self) -> HidState {
        self.lock().state.clone()
    }

    /// 发一条输入；失败时**立刻**把状态改成 Failed——设备流坏了再试只会让每个事件卡一次写超时。
    pub fn send_input(&self, event: &HidInputEvent) -> Result<(), HidError> {
        let mut guard = self.lock();
        match &guard.state {
            HidState::Ready { .. } => {}
            HidState::Disabled => return Err(HidError::Disabled),
            HidState::Starting => return Err(HidError::Unavailable("虚拟 HID 正在启动".into())),
            HidState::Failed { reason } => return Err(HidError::Unavailable(reason.clone())),
        }
        guard.last_activity = Instant::now();

        let overflow = {
            let Some(session) = guard.session.as_mut() else {
                return Err(HidError::Unavailable("虚拟 HID 会话不存在".into()));
            };
            dispatch(session, event)
        };

        if let Err(e) = overflow {
            let reason = e.brief();
            tracing::warn!(error = %reason, "虚拟 HID 发送失败，标记为不可用并回退");
            guard.state = HidState::Failed {
                reason: reason.clone(),
            };
            guard.note = Some(reason);
            if let Some(mut session) = guard.session.take() {
                teardown(&mut session);
            }
            return Err(e);
        }
        Ok(())
    }

    /// 主动关闭：先拆设备再杀进程，避免留下幽灵 HID 设备。
    pub fn shutdown(&self) {
        let mut guard = self.lock();
        if let Some(mut session) = guard.session.take() {
            teardown(&mut session);
        }
        guard.state = HidState::Disabled;
        guard.note = Some("已关闭".to_string());
    }

    /// 后台看护：进程挂了或闲置超时就把状态改掉。
    fn spawn_monitor(self: &Arc<Self>) {
        if !self.lock().cfg.enabled {
            return;
        }
        let weak = Arc::downgrade(self);
        let handle = std::thread::Builder::new()
            .name("hid-monitor".into())
            .spawn(move || monitor_loop(weak));
        if let Err(e) = handle {
            tracing::warn!(error = %e, "启动虚拟 HID 看护线程失败（不影响输入，只是少一层自愈）");
        }
    }
}

fn dispatch(session: &mut Session, event: &HidInputEvent) -> Result<(), HidError> {
    match *event {
        HidInputEvent::Key { key, down } => {
            session.keyboard.key(key, down)?;
        }
        HidInputEvent::MouseButton { button, down } => {
            session.mouse.set_button(button, down)?;
        }
        HidInputEvent::MouseMoveRelative { dx, dy } => {
            session.mouse.move_relative(dx, dy)?;
        }
        HidInputEvent::Wheel { delta } => {
            session.mouse.scroll(delta, 0)?;
        }
        HidInputEvent::Pan { delta } => {
            session.mouse.scroll(0, delta)?;
        }
    }
    Ok(())
}

/// 拆设备 + 杀进程。顺序不能反：先 remove 设备，VIIPER 才会通知 usbip 断开，
/// 直接杀进程会给 Windows 留下一个"设备已移除但驱动还挂着"的残影。
fn teardown(session: &mut Session) {
    let _ = session
        .api
        .bus_remove_device(session.bus_id, &session.keyboard_dev);
    let _ = session
        .api
        .bus_remove_device(session.bus_id, &session.mouse_dev);
    let _ = session.api.bus_remove(session.bus_id);
    session.proc.terminate();
}

fn monitor_loop(weak: Weak<HidSupervisor>) {
    loop {
        std::thread::sleep(Duration::from_secs(1));
        let Some(supervisor) = weak.upgrade() else {
            return;
        };
        let mut guard = supervisor.lock();
        if matches!(guard.state, HidState::Disabled) {
            return;
        }
        let idle_shutdown = guard.cfg.idle_shutdown;
        if let Some(exit) = guard
            .session
            .as_mut()
            .and_then(|s| s.proc.try_wait().ok().flatten())
        {
            let reason = format!("VIIPER 进程已退出（code={exit}）");
            tracing::warn!(%reason, "虚拟 HID 子进程消失，回退 SendInput");
            if let Some(mut session) = guard.session.take() {
                teardown(&mut session);
            }
            guard.state = HidState::Failed {
                reason: reason.clone(),
            };
            guard.note = Some(reason);
            return;
        }
        if !idle_shutdown.is_zero() && guard.last_activity.elapsed() >= idle_shutdown {
            let idle_s = idle_shutdown.as_secs();
            tracing::info!(idle_s, "虚拟 HID 闲置超时，自动关闭设备");
            if let Some(mut session) = guard.session.take() {
                teardown(&mut session);
            }
            guard.state = HidState::Disabled;
            guard.note = Some(format!("闲置 {idle_s} 秒后自动关闭"));
            return;
        }
    }
}

/// 全局登记的监督器：卸载时不需要 agent 把 Arc 传进来。
static ACTIVE: OnceLock<Mutex<Option<Weak<HidSupervisor>>>> = OnceLock::new();

fn active_slot() -> &'static Mutex<Option<Weak<HidSupervisor>>> {
    ACTIVE.get_or_init(|| Mutex::new(None))
}

fn register(supervisor: &Arc<HidSupervisor>) {
    let mut slot = active_slot().lock().unwrap_or_else(|e| e.into_inner());
    *slot = Some(Arc::downgrade(supervisor));
}

/// 关闭当前登记的监督器（卸载流程用）。返回是否真的关了一个。
pub fn shutdown_global() -> bool {
    let weak = {
        let mut slot = active_slot().lock().unwrap_or_else(|e| e.into_inner());
        slot.take()
    };
    match weak.and_then(|w| w.upgrade()) {
        Some(supervisor) => {
            supervisor.shutdown();
            true
        }
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_config_starts_nothing() {
        let sup = HidSupervisor::start(HidConfig {
            enabled: false,
            ..HidConfig::default()
        });
        assert_eq!(sup.state(), HidState::Disabled);
        let err = sup
            .send_input(&HidInputEvent::Key {
                key: crate::HidKey::A,
                down: true,
            })
            .unwrap_err();
        assert!(matches!(err, HidError::Disabled), "{err:?}");
        assert!(sup.status().describe().contains("关闭"));
    }

    #[test]
    fn missing_binary_ends_in_failed_with_actionable_reason() {
        let cfg = HidConfig {
            enabled: true,
            viiper_path: Some(std::path::PathBuf::from(
                r"C:\definitely\missing\viiper.exe",
            )),
            ..Default::default()
        };
        let sup = HidSupervisor::start(cfg);
        match sup.state() {
            HidState::Failed { reason } => {
                assert!(reason.contains("viiper"), "原因要能指导用户：{reason}");
            }
            other => panic!("期望 Failed，实际 {other:?}"),
        }
        assert!(sup.status().describe().contains("回退 SendInput"));
        // Failed 之后 send 必须报错（让上层回退），而不是静默成功。
        assert!(sup
            .send_input(&HidInputEvent::MouseMoveRelative { dx: 1, dy: 0 })
            .is_err());
    }

    /// 控制面换成管道后，唯一还需要回环校验的是 USB/IP —— 它没有认证，
    /// 而且驱动只认 TCP，挡不住就等于把键鼠交出去。
    #[test]
    fn non_loopback_usb_addr_is_refused_before_spawning() {
        let cfg = HidConfig {
            enabled: true,
            usb_addr: "0.0.0.0:0".parse().unwrap(),
            ..Default::default()
        };
        let sup = HidSupervisor::start(cfg);
        match sup.state() {
            HidState::Failed { reason } => assert!(reason.contains("USB/IP"), "{reason}"),
            other => panic!("期望 Failed，实际 {other:?}"),
        }
    }

    #[test]
    fn ready_status_reports_pipe_instead_of_port_zero() {
        let status = HidStatus {
            state: "ready".to_string(),
            ready: true,
            api_port: Some(0),
            keyboard_dev: Some("kb".to_string()),
            mouse_dev: Some("ms".to_string()),
            ..Default::default()
        };
        let text = status.describe();
        assert!(text.contains("命名管道"), "{text}");
        assert!(!text.contains("端口 0"), "{text}");
    }

    #[test]
    fn shutdown_marks_disabled() {
        let sup = HidSupervisor::start(HidConfig {
            enabled: false,
            ..HidConfig::default()
        });
        sup.shutdown();
        assert_eq!(sup.state(), HidState::Disabled);
    }

    #[test]
    fn status_snapshot_has_no_ports_when_disabled() {
        let sup = HidSupervisor::start(HidConfig {
            enabled: false,
            ..HidConfig::default()
        });
        let status = sup.status();
        assert!(!status.ready);
        assert!(status.api_port.is_none());
        assert_eq!(status.state, "disabled");
    }
}
