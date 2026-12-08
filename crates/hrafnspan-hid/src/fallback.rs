//! 回退：HID 优先，失败自动降级到 SendInput，且**不自动抢回**。
//!
//! 连续 3 次失败才降级：偶发一次写超时（对端 GC、机器换页）不代表链路坏了，一次就永久降级会让用户再没有
//! 恢复机会；连续 3 次既吸收抖动，也不让坏链路长期拖慢输入。
//!
//! 降级后不自动回升：两条注入路径来回切换会让光标跳、按键重；恢复必须显式调 [`RoutedInput::rearm`]
//! （重连会话时自然会新建一个 RoutedInput）。

use std::sync::Arc;

use hrafnspan_proto::InputEvent;

use crate::{HidError, HidInputEvent, HidSupervisor};

/// 连续失败多少次后降级。
pub const DEGRADE_AFTER: u8 = 3;

/// 一个能把 [`HidInputEvent`] 送出去的 sink。
pub trait InputSink: Send {
    fn send(&mut self, event: &HidInputEvent) -> Result<(), HidError>;
    fn name(&self) -> &'static str;
}

/// HID sink：转给监督器。
#[derive(Debug)]
pub struct HidSink {
    supervisor: Arc<HidSupervisor>,
}

impl HidSink {
    pub fn new(supervisor: Arc<HidSupervisor>) -> Self {
        Self { supervisor }
    }
}

impl InputSink for HidSink {
    fn send(&mut self, event: &HidInputEvent) -> Result<(), HidError> {
        self.supervisor.send_input(event)
    }

    fn name(&self) -> &'static str {
        "hid"
    }
}

/// SendInput sink：复用 hrafnspan-input 的注入器——回退路径的行为必须与"没开 HID"**逐字节一致**，
/// 否则降级会引入另一类 bug（坐标系不同、修饰键状态不同）。
pub struct SendInputSink {
    injector: Box<dyn hrafnspan_input::Injector>,
}

// `dyn Injector` 不实现 Debug，只能手写：日志里要能看出"现在是谁在注入"。
impl std::fmt::Debug for SendInputSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendInputSink")
            .field("backend", &self.injector.name())
            .field("caps", &self.injector.caps())
            .finish()
    }
}

impl SendInputSink {
    /// 建一个真实注入器（Windows 上走 SendInput）。
    pub fn new() -> Result<Self, HidError> {
        let injector = hrafnspan_input::create()
            .map_err(|e| HidError::Unavailable(format!("创建 SendInput 注入器失败：{e}")))?;
        Ok(Self { injector })
    }

    /// 用调用方已有的注入器（单测与"agent 自己的注入器"都走这里）。
    pub fn from_injector(injector: Box<dyn hrafnspan_input::Injector>) -> Self {
        Self { injector }
    }

    pub fn backend_name(&self) -> &'static str {
        self.injector.name()
    }
}

impl InputSink for SendInputSink {
    fn send(&mut self, event: &HidInputEvent) -> Result<(), HidError> {
        let events = hid_event_to_proto(event, cursor_position())?;
        for proto in events {
            self.injector
                .inject(&proto)
                .map_err(|e| HidError::Io(format!("SendInput 注入失败：{e}")))?;
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        "sendinput"
    }
}

#[cfg(windows)]
fn cursor_position() -> (i32, i32) {
    hrafnspan_input::cursor_position().unwrap_or((0, 0))
}

#[cfg(not(windows))]
fn cursor_position() -> (i32, i32) {
    (0, 0)
}

/// 把 HID 事件翻译成协议事件（回退用）；不可表达的事件（绝对定位、水平滚轮、触摸）必须明确报 Unsupported，
/// 悄悄丢掉会让"回退之后手势失灵"变成难查的悬案。
pub fn hid_event_to_proto(
    event: &HidInputEvent,
    cursor: (i32, i32),
) -> Result<Vec<InputEvent>, HidError> {
    let (x, y) = cursor;
    Ok(match *event {
        HidInputEvent::Key { key, down } => {
            // 修饰键的 HID Usage 0xE0.. 在 VK 表里能找到对应的 A0..A5/5B..5D。
            let vk = key.vk().ok_or_else(|| {
                HidError::Unsupported(format!("{key:?} 没有对应的 Windows 虚拟键码"))
            })?;
            vec![if down {
                // scan=0：让注入层的 normalize_key 自己补规范扫描码，
                // 这里给 Linux 风格的扫描码反而会把扩展键打错键。
                InputEvent::KeyDown {
                    vk,
                    scan: 0,
                    extended: false,
                }
            } else {
                InputEvent::KeyUp {
                    vk,
                    scan: 0,
                    extended: false,
                }
            }]
        }
        HidInputEvent::MouseButton { button, down } => {
            if button > 2 {
                return Err(HidError::Unsupported(format!(
                    "协议只有左/右/中三键，HID 键 {button} 无法回退表达"
                )));
            }
            vec![if down {
                InputEvent::MouseButtonDown { button, x, y }
            } else {
                InputEvent::MouseButtonUp { button, x, y }
            }]
        }
        HidInputEvent::MouseMoveRelative { dx, dy } => {
            vec![InputEvent::MouseMoveRelative { dx, dy }]
        }
        HidInputEvent::Wheel { delta } => vec![InputEvent::Wheel { delta, x, y }],
        HidInputEvent::Pan { .. } => {
            return Err(HidError::Unsupported(
                "协议没有水平滚轮事件，无法回退表达".into(),
            ))
        }
    })
}

/// 把协议事件翻译成 HID 事件（agent 侧入口）；`None` 表示 HID 表达不了（绝对定位、触摸、手写笔），
/// 调用方必须原样转给 SendInput，而不是当作失败。
pub fn proto_to_hid_event(event: &InputEvent) -> Option<HidInputEvent> {
    use crate::device::hid_key_from_vk;

    Some(match event {
        InputEvent::KeyDown { vk, extended, .. } => HidInputEvent::Key {
            key: hid_key_from_vk(*vk, *extended)?,
            down: true,
        },
        InputEvent::KeyUp { vk, extended, .. } => HidInputEvent::Key {
            key: hid_key_from_vk(*vk, *extended)?,
            down: false,
        },
        InputEvent::MouseButtonDown { button, .. } => HidInputEvent::MouseButton {
            button: *button,
            down: true,
        },
        InputEvent::MouseButtonUp { button, .. } => HidInputEvent::MouseButton {
            button: *button,
            down: false,
        },
        InputEvent::MouseMoveRelative { dx, dy } => {
            HidInputEvent::MouseMoveRelative { dx: *dx, dy: *dy }
        }
        InputEvent::Wheel { delta, .. } => HidInputEvent::Wheel { delta: *delta },
        // 绝对移动要的是"屏幕上的某个点"，HID 鼠标只有相对报文；
        // 触摸/笔没有对应的 HID 设备。都交给 SendInput。
        _ => return None,
    })
}

/// 路由状态快照（UI 上显示 "HID / 已降级" 用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteStatus {
    /// HID 是否配置为可用（不是"此刻通不通"）。
    pub hid_configured: bool,
    /// 是否已降级到 SendInput。
    pub degraded: bool,
    pub consecutive_failures: u8,
    pub last_error: Option<String>,
    pub hid_state: String,
    pub fallback_name: String,
}

impl RouteStatus {
    /// 状态栏一句话。
    pub fn describe(&self) -> String {
        if self.degraded {
            format!(
                "输入：SendInput（HID 已降级{}）",
                self.last_error
                    .as_deref()
                    .map(|e| format!("：{e}"))
                    .unwrap_or_default()
            )
        } else if self.hid_configured {
            "输入：虚拟 HID".to_string()
        } else {
            "输入：SendInput".to_string()
        }
    }
}

/// 双路路由：优先 HID，连续失败后切到 SendInput。
pub struct RoutedInput {
    hid: Option<Box<dyn InputSink>>,
    fallback: Box<dyn InputSink>,
    consecutive_failures: u8,
    degraded: bool,
    last_error: Option<String>,
    hid_state: String,
}

impl std::fmt::Debug for RoutedInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutedInput")
            .field("degraded", &self.degraded)
            .field("consecutive_failures", &self.consecutive_failures)
            .field("fallback", &self.fallback.name())
            .finish()
    }
}

impl RoutedInput {
    /// 用监督器 + 自带 SendInput 构建。
    pub fn new(supervisor: Arc<HidSupervisor>) -> Result<Self, HidError> {
        let hid_state = supervisor.state().label().to_string();
        let hid = if supervisor.is_ready() {
            Some(Box::new(HidSink::new(supervisor)) as Box<dyn InputSink>)
        } else {
            None
        };
        let degraded = hid.is_none();
        let fallback: Box<dyn InputSink> = Box::new(SendInputSink::new()?);
        Ok(Self {
            hid,
            fallback,
            consecutive_failures: 0,
            degraded,
            last_error: None,
            hid_state,
        })
    }

    /// 指定 sink（单测用）。
    pub fn with_sinks(hid: Option<Box<dyn InputSink>>, fallback: Box<dyn InputSink>) -> Self {
        Self {
            degraded: hid.is_none(),
            hid_state: if hid.is_some() { "ready" } else { "disabled" }.to_string(),
            hid,
            fallback,
            consecutive_failures: 0,
            last_error: None,
        }
    }

    /// 发一条事件。HID 可用且未降级时走 HID，否则走回退。
    pub fn send(&mut self, event: &HidInputEvent) -> Result<(), HidError> {
        if !self.degraded {
            if let Some(hid) = self.hid.as_mut() {
                match hid.send(event) {
                    Ok(()) => {
                        self.consecutive_failures = 0;
                        return Ok(());
                    }
                    Err(e) => {
                        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                        self.last_error = Some(e.brief());
                        tracing::warn!(
                            error = %e.brief(),
                            failures = self.consecutive_failures,
                            threshold = DEGRADE_AFTER,
                            "虚拟 HID 发送失败"
                        );
                        if self.consecutive_failures >= DEGRADE_AFTER {
                            tracing::warn!(
                                "连续 {} 次失败，降级到 SendInput（本次会话不再自动切回）",
                                DEGRADE_AFTER
                            );
                            self.degraded = true;
                        }
                    }
                }
            }
        }
        self.fallback.send(event)
    }

    pub fn degraded(&self) -> bool {
        self.degraded
    }

    /// 显式恢复 HID 路径（会话重建时调用；运行中不调，避免抖动）。
    pub fn rearm(&mut self) {
        if self.hid.is_some() {
            self.degraded = false;
            self.consecutive_failures = 0;
            self.last_error = None;
        }
    }

    pub fn status(&self) -> RouteStatus {
        RouteStatus {
            hid_configured: self.hid.is_some(),
            degraded: self.degraded,
            consecutive_failures: self.consecutive_failures,
            last_error: self.last_error.clone(),
            hid_state: self.hid_state.clone(),
            fallback_name: self.fallback.name().to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HidKey;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakeSink {
        label: &'static str,
        fail: bool,
        seen: Arc<Mutex<Vec<HidInputEvent>>>,
    }

    impl FakeSink {
        fn new(label: &'static str, fail: bool) -> (Self, Arc<Mutex<Vec<HidInputEvent>>>) {
            let seen = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    label,
                    fail,
                    seen: Arc::clone(&seen),
                },
                seen,
            )
        }
    }

    impl InputSink for FakeSink {
        fn send(&mut self, event: &HidInputEvent) -> Result<(), HidError> {
            if self.fail {
                return Err(HidError::Io("设备流断开".into()));
            }
            self.seen.lock().unwrap().push(*event);
            Ok(())
        }

        fn name(&self) -> &'static str {
            self.label
        }
    }

    fn key_a() -> HidInputEvent {
        HidInputEvent::Key {
            key: HidKey::A,
            down: true,
        }
    }

    #[test]
    fn healthy_hid_is_used_and_fallback_untouched() {
        let (hid, hid_seen) = FakeSink::new("hid", false);
        let (fb, fb_seen) = FakeSink::new("sendinput", false);
        let mut routed = RoutedInput::with_sinks(Some(Box::new(hid)), Box::new(fb));
        routed.send(&key_a()).unwrap();
        assert_eq!(hid_seen.lock().unwrap().len(), 1);
        assert!(fb_seen.lock().unwrap().is_empty());
        assert!(!routed.degraded());
        assert_eq!(routed.status().describe(), "输入：虚拟 HID");
    }

    #[test]
    fn three_consecutive_failures_degrade_to_sendinput() {
        let (hid, _hid_seen) = FakeSink::new("hid", true);
        let (fb, fb_seen) = FakeSink::new("sendinput", false);
        let mut routed = RoutedInput::with_sinks(Some(Box::new(hid)), Box::new(fb));

        // 前两次失败：仍然只在 HID 上试，同时已经回退了一次发送。
        routed.send(&key_a()).unwrap();
        assert!(!routed.degraded());
        routed.send(&key_a()).unwrap();
        assert!(!routed.degraded());
        // 第三次失败后降级
        routed.send(&key_a()).unwrap();
        assert!(routed.degraded());
        assert_eq!(fb_seen.lock().unwrap().len(), 3, "每次失败都要有回退兜底");

        // 降级后不再尝试 HID
        routed.send(&key_a()).unwrap();
        assert_eq!(fb_seen.lock().unwrap().len(), 4);
        assert!(routed.status().describe().contains("已降级"));
        assert_eq!(
            routed.status().last_error.as_deref(),
            Some("设备流 I/O 失败：设备流断开")
        );
    }

    #[test]
    fn success_resets_failure_counter() {
        // 交替成功/失败不该降级：只有"连续"失败才算坏。
        #[derive(Debug)]
        struct Flaky {
            fail: Arc<Mutex<bool>>,
        }
        impl InputSink for Flaky {
            fn send(&mut self, _event: &HidInputEvent) -> Result<(), HidError> {
                let mut fail = self.fail.lock().unwrap();
                if *fail {
                    *fail = false;
                    Err(HidError::Io("抖一下".into()))
                } else {
                    *fail = true;
                    Ok(())
                }
            }
            fn name(&self) -> &'static str {
                "flaky"
            }
        }
        let (fb, _seen) = FakeSink::new("sendinput", false);
        let mut routed = RoutedInput::with_sinks(
            Some(Box::new(Flaky {
                fail: Arc::new(Mutex::new(true)),
            })),
            Box::new(fb),
        );
        for _ in 0..6 {
            routed.send(&key_a()).unwrap();
        }
        assert!(!routed.degraded(), "交替成功不能让 HID 永久降级");
        assert_eq!(routed.status().consecutive_failures, 0);
    }

    #[test]
    fn no_hid_means_degraded_from_the_start() {
        let (fb, fb_seen) = FakeSink::new("sendinput", false);
        let mut routed = RoutedInput::with_sinks(None, Box::new(fb));
        assert!(routed.degraded());
        routed.send(&key_a()).unwrap();
        assert_eq!(fb_seen.lock().unwrap().len(), 1);
        assert_eq!(routed.status().describe(), "输入：SendInput（HID 已降级）");
    }

    #[test]
    fn rearm_returns_to_hid_only_when_explicitly_asked() {
        let (hid, _hid_seen) = FakeSink::new("hid", true);
        let (fb, _fb_seen) = FakeSink::new("sendinput", false);
        let mut routed = RoutedInput::with_sinks(Some(Box::new(hid)), Box::new(fb));
        for _ in 0..3 {
            routed.send(&key_a()).unwrap();
        }
        assert!(routed.degraded());
        routed.rearm();
        assert!(!routed.degraded());
        assert_eq!(routed.status().consecutive_failures, 0);
    }

    #[test]
    fn proto_mapping_covers_keys_buttons_wheel() {
        let cursor = (100, 200);
        let down = hid_event_to_proto(&key_a(), cursor).unwrap();
        assert_eq!(
            down,
            vec![InputEvent::KeyDown {
                vk: 0x41,
                scan: 0,
                extended: false
            }]
        );

        let up = hid_event_to_proto(
            &HidInputEvent::Key {
                key: HidKey::LeftCtrl,
                down: false,
            },
            cursor,
        )
        .unwrap();
        assert_eq!(
            up,
            vec![InputEvent::KeyUp {
                vk: 0xA2,
                scan: 0,
                extended: false
            }]
        );

        let btn = hid_event_to_proto(
            &HidInputEvent::MouseButton {
                button: 1,
                down: true,
            },
            cursor,
        )
        .unwrap();
        assert_eq!(
            btn,
            vec![InputEvent::MouseButtonDown {
                button: 1,
                x: 100,
                y: 200
            }]
        );

        let wheel = hid_event_to_proto(&HidInputEvent::Wheel { delta: 120 }, cursor).unwrap();
        assert_eq!(
            wheel,
            vec![InputEvent::Wheel {
                delta: 120,
                x: 100,
                y: 200
            }]
        );
    }

    #[test]
    fn proto_events_map_into_hid_and_unsupported_return_none() {
        // 按键：vk → HID Usage
        assert_eq!(
            proto_to_hid_event(&InputEvent::KeyDown {
                vk: 0x41,
                scan: 0,
                extended: false
            }),
            Some(HidInputEvent::Key {
                key: HidKey::A,
                down: true
            })
        );
        // 相对移动与滚轮原样透传
        assert_eq!(
            proto_to_hid_event(&InputEvent::MouseMoveRelative { dx: 7, dy: -7 }),
            Some(HidInputEvent::MouseMoveRelative { dx: 7, dy: -7 })
        );
        assert_eq!(
            proto_to_hid_event(&InputEvent::Wheel {
                delta: -120,
                x: 1,
                y: 2
            }),
            Some(HidInputEvent::Wheel { delta: -120 })
        );
        // 绝对移动 / 触摸：HID 键鼠表达不了，必须交给 SendInput
        assert_eq!(
            proto_to_hid_event(&InputEvent::MouseMove { x: 10, y: 20 }),
            None
        );
        // 没有 vk 映射的键也不能硬造一个：那会把用户的按键打错。
        assert_eq!(
            proto_to_hid_event(&InputEvent::KeyDown {
                vk: 0x0000,
                scan: 0,
                extended: false
            }),
            None
        );
    }

    #[test]
    fn unmappable_events_are_explicit_errors() {
        // 侧键：协议只有 3 键
        assert!(hid_event_to_proto(
            &HidInputEvent::MouseButton {
                button: 3,
                down: true
            },
            (0, 0)
        )
        .is_err());
        // 水平滚轮：协议没有
        assert!(hid_event_to_proto(&HidInputEvent::Pan { delta: 120 }, (0, 0)).is_err());
    }

    #[test]
    fn sendinput_sink_uses_existing_injector() {
        // 用 RecordingInjector 证明回退真的走 hrafnspan-input 的公开 API。
        let recorder = hrafnspan_input::RecordingInjector::new();
        let mut sink = SendInputSink::from_injector(Box::new(recorder));
        sink.send(&key_a()).unwrap();
        assert_eq!(sink.backend_name(), "recording");
        assert_eq!(sink.name(), "sendinput");
    }
}
