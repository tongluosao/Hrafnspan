//! 虚拟 HID 接入层：协议事件先试 HID，失败逐条回退到原注入器。
//! 配置缺失或 disabled 时不启动任何进程；触摸/笔/绝对定位这类表达不了的事件由内层注入器处理。

use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::Context;
use hrafnspan_hid::fallback::DEGRADE_AFTER;
use hrafnspan_hid::{proto_to_hid_event, HidConfig, HidInputEvent, HidStatus, HidSupervisor};
use hrafnspan_input::{Injector, InputCaps, InputError};
use hrafnspan_proto::InputEvent;
use tracing::{info, warn};

/// `--hid-input` 的取值。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidMode {
    /// 完全不启用：不读配置、不拉进程（`--hid-input off`）。
    Off,
    /// 跟随 `config.json`（默认）。文件不存在时尝试启动 HID。
    Auto,
    /// 强制启用：忽略配置里的 `enabled`，但**仍然要求**地址是回环、exe 找得到。
    On,
}

impl HidMode {
    pub fn parse(s: &str) -> anyhow::Result<Self> {
        match s {
            "off" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "on" => Ok(Self::On),
            other => anyhow::bail!("未知 --hid-input 取值: {other}（可选 auto / on / off）"),
        }
    }
}

/// 全局唯一的运行时。
struct Runtime {
    supervisor: Arc<HidSupervisor>,
}

static START_LOCK: Mutex<()> = Mutex::new(());
static GENERATION: AtomicU64 = AtomicU64::new(0);
static RUNTIME: OnceLock<Mutex<Option<Runtime>>> = OnceLock::new();

fn slot() -> &'static Mutex<Option<Runtime>> {
    RUNTIME.get_or_init(|| Mutex::new(None))
}

fn take_runtime() -> Option<Runtime> {
    slot().lock().ok().and_then(|mut g| {
        GENERATION.fetch_add(1, Ordering::Relaxed);
        g.take()
    })
}

/// 会话建立时初始化一次。返回一句中文状态（直接进日志/状态栏）。
/// 幂等：重复调用先收掉上一个监督器。失败不影响会话，没装驱动时安静退回原注入器。
#[cfg(test)]
fn init(mode: HidMode) -> String {
    // 先收掉上一次会话留下的监督器（单会话模式下不会走到，但重连路径会）。
    shutdown();
    init_for_generation(mode, GENERATION.load(Ordering::Relaxed))
}

pub fn start_background(mode: HidMode) {
    shutdown();
    if matches!(mode, HidMode::Off) {
        return;
    }
    let generation = GENERATION.load(Ordering::Relaxed);
    if let Err(error) = std::thread::Builder::new()
        .name("virtual-hid-start".into())
        .spawn(move || {
            let status = init_for_generation(mode, generation);
            info!(hid = %status, "虚拟 HID 状态");
        })
    {
        warn!(%error, "无法启动虚拟 HID 初始化线程");
    }
}

fn init_for_generation(mode: HidMode, generation: u64) -> String {
    let Ok(_starting) = START_LOCK.lock() else {
        return "无法初始化虚拟 HID".to_string();
    };
    if GENERATION.load(Ordering::Relaxed) != generation {
        return "会话已结束".to_string();
    }
    if matches!(mode, HidMode::Off) {
        info!("虚拟 HID：关闭（--hid-input off），输入走 SendInput");
        return "关闭（--hid-input off）".to_string();
    }

    let cfg = match HidConfig::load() {
        Ok(cfg) => cfg,
        Err(e) => {
            // 配置文件坏了不能当作"启用"：宁可关掉，也不要拿默认值猜用户意图。
            warn!(error = %e, "虚拟 HID：读取 config.json 失败，本次不启用");
            return format!("配置读取失败（{e}）");
        }
    };

    // auto 跟随配置文件，缺省时尝试 HID。
    if matches!(mode, HidMode::Auto) && !cfg.enabled {
        info!("虚拟 HID：未启用（config.json 里 enabled=false），输入走 SendInput");
        return "关闭（配置未启用）".to_string();
    }

    let mut cfg = cfg;
    cfg.enabled = true;
    // 回环校验必须在这里再过一次：--hid-input on 也不能绕过它。
    if let Err(e) = cfg.validate() {
        warn!(error = %e, "虚拟 HID：配置不合法，本次不启用");
        return format!("配置不合法（{e}）");
    }

    let supervisor = HidSupervisor::start(cfg);
    let status = supervisor.status();
    let desc = status.describe();
    let mut runtime = Some(Runtime { supervisor });
    if let Ok(mut guard) = slot().lock() {
        if GENERATION.load(Ordering::Relaxed) == generation {
            *guard = runtime.take();
        }
    }
    if let Some(cancelled) = runtime {
        cancelled.supervisor.shutdown();
        return "会话已结束".to_string();
    }
    match status.state.as_str() {
        "ready" => info!(
            api_port = status.api_port.unwrap_or(0),
            usb_port = status.usb_port.unwrap_or(0),
            keyboard = status.keyboard_dev.as_deref().unwrap_or("?"),
            mouse = status.mouse_dev.as_deref().unwrap_or("?"),
            pid = status.pid.unwrap_or(0),
            "虚拟 HID 已就绪（输入优先走 HID，失败自动回退 SendInput）"
        ),
        "failed" => warn!(
            reason = status.reason.as_deref().unwrap_or("原因未知"),
            "虚拟 HID 不可用，输入已回退 SendInput"
        ),
        _ => info!(state = %status.state, "虚拟 HID 未进入就绪状态"),
    }
    desc
}

/// 当前状态（未初始化时 `None`）。
pub fn status() -> Option<HidStatus> {
    let guard = slot().lock().ok()?;
    guard.as_ref().map(|rt| rt.supervisor.status())
}

/// 状态栏一句话（未初始化时说"关闭"）。
#[allow(dead_code)] // 面板/自测入口：`main` 现有路径只用得到 init/wrap/shutdown。
pub fn describe() -> String {
    status()
        .map(|s| s.describe())
        .unwrap_or_else(|| "虚拟 HID：关闭（SendInput）".to_string())
}

/// HID 是否真的可用（不是"配置想用"）。
pub fn is_ready() -> bool {
    status().map(|s| s.ready).unwrap_or(false)
}

/// 直接把一条 HID 事件送出去（`HidFirst` 与卸载自测共用）。
///
/// 没有监督器时返回 [`HidError::Disabled`]：调用方据此回退，而不是静默丢弃。
pub fn send(event: &HidInputEvent) -> Result<(), hrafnspan_hid::HidError> {
    let guard = slot()
        .lock()
        .map_err(|_| hrafnspan_hid::HidError::Unavailable("虚拟 HID 状态锁失效".into()))?;
    match guard.as_ref() {
        Some(rt) => rt.supervisor.send_input(event),
        None => Err(hrafnspan_hid::HidError::Disabled),
    }
}

/// 会话结束/进程退出时收尾：拆设备（bus/remove）→ 结束 VIIPER → 释放 Job 对象。
///
/// 返回是否真的收掉了一个监督器。
pub fn shutdown() -> bool {
    match take_runtime() {
        Some(rt) => {
            let status = rt.supervisor.status();
            rt.supervisor.shutdown();
            info!(
                api_port = status.api_port.unwrap_or(0),
                pid = status.pid.unwrap_or(0),
                "虚拟 HID 已关闭（虚拟设备已拆除，VIIPER 已退出）"
            );
            true
        }
        None => false,
    }
}

/// 把一条协议事件交给 HID 试一次。成功返回 true。
/// 不可表达的事件返回 false 交由调用方注入；不区分「HID 不支持」与「HID 坏了」，处理相同。
#[allow(dead_code)] // 面板/自测入口：`main` 现有路径只用得到 init/wrap/shutdown。
pub fn inject(event: &InputEvent) -> bool {
    let Some(hid_event) = proto_to_hid_event(event) else {
        return false;
    };
    match send(&hid_event) {
        Ok(()) => true,
        Err(e) => {
            warn!(error = %e.brief(), "虚拟 HID 发送失败，本条回退 SendInput");
            false
        }
    }
}

/// 包在现有注入器外面的一层：HID 优先，连续失败自动降级。
/// 降级后不自动回升（两条路径来回切换会让光标跳、按键重）；下一次会话重建监督器。
pub struct HidFirst {
    inner: Box<dyn Injector>,
    failures: u8,
    degraded: bool,
    relative_pointer: bool,
    awaiting_hid: bool,
    fallback_keys: HashSet<u16>,
    fallback_buttons: HashSet<u8>,
}

impl HidFirst {
    /// 用现场状态决定初始开关：HID 没就绪就直接标记降级，省掉每条事件的尝试。
    pub fn new(inner: Box<dyn Injector>) -> Self {
        let ready = is_ready();
        if !ready {
            info!(backend = inner.name(), "虚拟 HID 尚未就绪，先使用原注入器");
        }
        Self {
            inner,
            failures: 0,
            degraded: !ready,
            relative_pointer: false,
            awaiting_hid: false,
            fallback_keys: HashSet::new(),
            fallback_buttons: HashSet::new(),
        }
    }

    /// 是否已经降级到内层注入器。
    #[allow(dead_code)] // 面板/自测入口：`main` 现有路径只用得到 init/wrap/shutdown。
    pub fn degraded(&self) -> bool {
        self.degraded
    }
}

impl Injector for HidFirst {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        match event {
            InputEvent::MouseMove { .. } => self.relative_pointer = false,
            InputEvent::MouseMoveRelative { .. } => self.relative_pointer = true,
            InputEvent::MouseButtonDown { .. }
            | InputEvent::MouseButtonUp { .. }
            | InputEvent::Wheel { .. }
                if !self.relative_pointer =>
            {
                // The relative HID device cannot honor the button's absolute position.
                return self.inner.inject(event);
            }
            _ => {}
        }
        if self.awaiting_hid {
            if self.fallback_keys.is_empty() && self.fallback_buttons.is_empty() && is_ready() {
                self.awaiting_hid = false;
                self.degraded = false;
            } else {
                self.inner.inject(event)?;
                match event {
                    InputEvent::KeyDown { vk, .. } => {
                        self.fallback_keys.insert(*vk);
                    }
                    InputEvent::KeyUp { vk, .. } => {
                        self.fallback_keys.remove(vk);
                    }
                    InputEvent::MouseButtonDown { button, .. } => {
                        self.fallback_buttons.insert(*button);
                    }
                    InputEvent::MouseButtonUp { button, .. } => {
                        self.fallback_buttons.remove(button);
                    }
                    _ => {}
                }
                return Ok(());
            }
        }
        if !self.degraded {
            if let Some(hid_event) = proto_to_hid_event(event) {
                match send(&hid_event) {
                    Ok(()) => {
                        self.failures = 0;
                        return Ok(());
                    }
                    Err(e) => {
                        self.failures = self.failures.saturating_add(1);
                        warn!(
                            error = %e.brief(),
                            failures = self.failures,
                            threshold = DEGRADE_AFTER,
                            "虚拟 HID 发送失败，本条回退内层注入器"
                        );
                        if self.failures >= DEGRADE_AFTER {
                            warn!(
                                "虚拟 HID 连续 {} 次失败，本会话降级到内层注入器（不再自动切回）",
                                DEGRADE_AFTER
                            );
                            self.degraded = true;
                        }
                    }
                }
            }
        }
        self.inner.inject(event)
    }

    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        // 文本走内层：HID 键盘要按布局逐个映射字符，做不对比不做更糟。
        self.inner.inject_text(text)
    }

    fn name(&self) -> &'static str {
        // 名字里带 hid 前缀，会话日志一眼能看出"这一层存在但可能已降级"。
        if self.degraded {
            "hid-fallback"
        } else {
            "hid-first"
        }
    }

    fn caps(&self) -> InputCaps {
        // 能力位如实透传：触摸/笔/绝对定位都还是内层在注入，
        // 在这里抹掉会让控制端以为这些手势不支持。
        self.inner.caps()
    }
}

impl std::fmt::Debug for HidFirst {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HidFirst")
            .field("backend", &self.inner.name())
            .field("degraded", &self.degraded)
            .field("failures", &self.failures)
            .finish()
    }
}

/// Use the existing injector until HID is ready and no fallback key or button is held.
pub fn wrap_while_starting(mode: HidMode, inner: Box<dyn Injector>) -> Box<dyn Injector> {
    if matches!(mode, HidMode::Off) {
        return inner;
    }
    let mut injector = HidFirst::new(inner);
    injector.awaiting_hid = injector.degraded;
    Box::new(injector)
}

/// 从配置生成默认配置并落盘（面板"启用虚拟 HID"按钮用）。
///
/// 走这里而不是让面板自己拼 JSON：默认值（随机端口、3 秒超时）只该有一份定义。
#[allow(dead_code)] // 面板/自测入口：`main` 现有路径只用得到 init/wrap/shutdown。
pub fn enable_in_config() -> anyhow::Result<std::path::PathBuf> {
    let mut cfg = HidConfig::load().unwrap_or_default();
    cfg.enabled = true;
    cfg.validate()?;
    cfg.save().context("写入 hid config.json 失败")?;
    Ok(hrafnspan_hid::config::config_path())
}

/// 停用（保留文件，只翻开关）。
#[allow(dead_code)] // 面板/自测入口：`main` 现有路径只用得到 init/wrap/shutdown。
pub fn disable_in_config() -> anyhow::Result<()> {
    let mut cfg = HidConfig::load().unwrap_or_default();
    cfg.enabled = false;
    cfg.save().context("写入 hid config.json 失败")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrafnspan_hid::HidState;
    use hrafnspan_input::RecordingInjector;

    #[test]
    fn mode_parse_accepts_three_values() {
        assert_eq!(HidMode::parse("off").unwrap(), HidMode::Off);
        assert_eq!(HidMode::parse("auto").unwrap(), HidMode::Auto);
        assert_eq!(HidMode::parse("on").unwrap(), HidMode::On);
        assert!(HidMode::parse("yes").is_err());
    }

    #[test]
    fn off_never_starts_anything() {
        // 关键契约：默认关闭时不启动进程、不碰输入栈。
        let desc = init(HidMode::Off);
        assert!(desc.contains("关闭"), "{desc}");
        assert!(!is_ready());
        assert!(status().is_none());
    }

    #[test]
    fn hid_first_falls_back_to_inner_when_hid_is_off() {
        // 没初始化监督器时，一切都必须落到内层注入器上。
        shutdown();
        let mut inj = HidFirst::new(Box::new(RecordingInjector::new()));
        assert!(inj.degraded(), "HID 未就绪时应直接标记降级");
        inj.inject(&InputEvent::KeyDown {
            vk: 0x41,
            scan: 0,
            extended: false,
        })
        .unwrap();
        // 能走到这里就说明没有 panic、没有把事件吞掉。
        assert_eq!(inj.name(), "hid-fallback");
        // caps 必须透传内层：RecordingInjector 不声明触摸/笔，这里就不能凭空多出来。
        let caps = inj.caps();
        assert!(!caps.touch && !caps.pen);
    }

    #[test]
    fn text_always_goes_to_inner() {
        shutdown();
        let mut inj = HidFirst::new(Box::new(RecordingInjector::new()));
        inj.inject_text("hello").unwrap();
    }

    #[test]
    fn describe_without_runtime_is_explicit() {
        shutdown();
        let text = describe();
        assert!(text.contains("关闭"), "{text}");
        // 状态栏必须能显示"没开"，而不是空字符串。
        assert!(!text.is_empty());
    }

    #[test]
    fn hid_state_label_is_stable() {
        // HidFirst 的降级判断依赖 HidState：这里顺手钉住对比语义。
        assert!(!HidState::Disabled.is_ready());
        assert!(HidState::Ready {
            api_port: 1,
            keyboard: "k".into(),
            mouse: "m".into()
        }
        .is_ready());
        assert!(!HidState::Failed { reason: "x".into() }.is_ready());
    }
}
