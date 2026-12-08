//! 输入注入：把协议层的 InputEvent 翻译成操作系统输入事件。
//!
//! # 安全边界
//!
//! - 注入只应在已鉴权会话内发生（由调用方保证）。
//! - 坐标必须按虚拟桌面范围钳制，不能把指针送出桌面。
//! - 被控端默认不开启注入；无人值守的自测与回环验证一律用 [RecordingInjector]，绝不触碰真实输入栈。
//!
//! # 为什么用 SendInput
//!
//! 不需要驱动、不需要管理员权限，覆盖绝大多数场景；需要绕过 UIPI 高完整性窗口的场景另说。

use hrafnspan_proto::InputEvent;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// 一个注入后端额外具备的输入能力。
/// 让能力位有唯一事实来源：HelloAck 里的 CAP_TOUCH / CAP_PEN 必须与注入器实际情况一致，否则控制端要么一直发注定失败的事件、要么用户永远用不上。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputCaps {
    pub touch: bool,
    pub pen: bool,
}

/// 注入器抽象。真实实现走系统 API，测试实现只记录。
pub trait Injector: Send {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError>;

    /// 直接注入一段文本。
    /// 默认返回不支持：文本通道是另一条注入路径（真机走 UNICODE 码点，测试实现只记录），不支持就明确报不支持，而不是静默丢弃。
    fn inject_text(&mut self, _text: &str) -> Result<(), InputError> {
        Err(InputError::Unsupported("当前注入后端不支持文本注入"))
    }

    fn name(&self) -> &'static str;

    /// 这个后端额外具备哪些输入能力。
    ///
    /// 默认没有任何额外能力：只支持键鼠的后端不必关心它。
    fn caps(&self) -> InputCaps {
        InputCaps::default()
    }
}

/// 虚拟桌面矩形（像素）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VirtualScreen {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl VirtualScreen {
    /// 构造并校验。宽高必须为正，否则无法做归一化。
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Result<Self, InputError> {
        if width <= 0 || height <= 0 {
            return Err(InputError::Invalid(format!(
                "虚拟桌面尺寸非法: {width}x{height}"
            )));
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    /// 把一个桌面坐标钳制到范围内。
    pub fn clamp(&self, x: i32, y: i32) -> (i32, i32) {
        let max_x = self.x + self.width - 1;
        let max_y = self.y + self.height - 1;
        (x.clamp(self.x, max_x), y.clamp(self.y, max_y))
    }

    /// 转成 SendInput 需要的绝对坐标（0..=65535）。
    ///
    /// 分母用 width-1，保证右边界映射到 65535 而不是溢出的 65536。
    pub fn to_absolute(&self, x: i32, y: i32) -> (i32, i32) {
        let (cx, cy) = self.clamp(x, y);
        let dx = (i64::from(cx - self.x) * 65535) / i64::from(self.width - 1).max(1);
        let dy = (i64::from(cy - self.y) * 65535) / i64::from(self.height - 1).max(1);
        (dx as i32, dy as i32)
    }
}

/// 只记录不注入，用于测试与演练。
#[derive(Debug, Default)]
pub struct RecordingInjector {
    events: Vec<InputEvent>,
    texts: Vec<String>,
}

impl RecordingInjector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&self) -> &[InputEvent] {
        &self.events
    }

    /// 记录到的文本片段（与键鼠事件分开：它们不是同一类东西）。
    pub fn texts(&self) -> &[String] {
        &self.texts
    }

    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

impl Injector for RecordingInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        // 仍然做合法性校验，保证测试覆盖到的路径与真实实现一致
        validate(event)?;
        self.events.push(event.clone());
        Ok(())
    }

    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        if text.is_empty() {
            return Err(InputError::Invalid("文本不能为空".into()));
        }
        self.texts.push(text.to_string());
        Ok(())
    }

    fn name(&self) -> &'static str {
        "recording"
    }
}

/// 坐标平移注入器：把「采集画面内的像素坐标」翻成「虚拟桌面坐标」。
/// 多显示器时被控端可能只采集第二块屏，帧坐标从 0 开始，而 SendInput 要整个虚拟桌面的坐标；少加偏移就会「点左边、右边动」。
/// 放在注入器外面而不是事件处理里：切换采集后端时只需换掉内层，校验与钳制逻辑不动。
pub struct OffsetInjector {
    inner: Box<dyn Injector>,
    dx: i32,
    dy: i32,
    /// 画面尺寸：用于把局部坐标夹进画面范围（黑边或窗口坐标溢出时会发生）。
    width: i32,
    height: i32,
}

impl OffsetInjector {
    pub fn new(inner: Box<dyn Injector>, dx: i32, dy: i32, width: i32, height: i32) -> Self {
        Self {
            inner,
            dx,
            dy,
            width: width.max(1),
            height: height.max(1),
        }
    }

    /// 只平移带坐标的事件；键盘没有坐标，原样转发。
    fn shift(&self, event: &InputEvent) -> InputEvent {
        let map = |x: i32, y: i32| -> (i32, i32) {
            let lx = x.clamp(0, self.width - 1);
            let ly = y.clamp(0, self.height - 1);
            (lx + self.dx, ly + self.dy)
        };
        match *event {
            InputEvent::MouseMove { x, y } => {
                let (x, y) = map(x, y);
                InputEvent::MouseMove { x, y }
            }
            InputEvent::MouseButtonDown { button, x, y } => {
                let (x, y) = map(x, y);
                InputEvent::MouseButtonDown { button, x, y }
            }
            InputEvent::MouseButtonUp { button, x, y } => {
                let (x, y) = map(x, y);
                InputEvent::MouseButtonUp { button, x, y }
            }
            InputEvent::Wheel { delta, x, y } => {
                let (x, y) = map(x, y);
                InputEvent::Wheel { delta, x, y }
            }
            InputEvent::KeyDown { vk, scan, extended } => {
                InputEvent::KeyDown { vk, scan, extended }
            }
            InputEvent::KeyUp { vk, scan, extended } => InputEvent::KeyUp { vk, scan, extended },
            // 相对移动是增量，跟画面在屏幕上的位置无关，平移没有意义。
            InputEvent::MouseMoveRelative { dx, dy } => InputEvent::MouseMoveRelative { dx, dy },
            // 触摸与笔的坐标同样是画面像素，平移规则与鼠标一致。
            InputEvent::Touch { phase, ref points } => InputEvent::Touch {
                phase,
                points: points
                    .iter()
                    .map(|p| {
                        let (x, y) = map(p.x, p.y);
                        hrafnspan_proto::TouchPoint { x, y, ..*p }
                    })
                    .collect(),
            },
            InputEvent::Pen {
                phase,
                x,
                y,
                pressure,
                tilt_x,
                tilt_y,
                rotation,
                flags,
            } => {
                let (x, y) = map(x, y);
                InputEvent::Pen {
                    phase,
                    x,
                    y,
                    pressure,
                    tilt_x,
                    tilt_y,
                    rotation,
                    flags,
                }
            }
        }
    }
}

impl Injector for OffsetInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        let shifted = self.shift(event);
        self.inner.inject(&shifted)
    }

    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        // 文本没有坐标，不需要平移，直接交给内层。
        self.inner.inject_text(text)
    }

    fn name(&self) -> &'static str {
        // 名字仍然用内层的：日志里要能看出到底是 SendInput 还是 dry-run，
        // 平移只是包装，不是另一种后端。
        self.inner.name()
    }

    fn caps(&self) -> InputCaps {
        // 平移层不改变能力，只是坐标变换。
        self.inner.caps()
    }
}

/// 一个还按着的键（抬起时要原样送回去，所以 scan 与 extended 也要记住）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldKey {
    pub vk: u16,
    pub scan: u16,
    pub extended: bool,
}

/// 同时按住的键上限：正常人远达不到；对端如果刷 KeyDown 也不能让记录无限长。
const MAX_HELD_KEYS: usize = 32;

/// 记录「当前还按着什么」，用于会话结束时把这些状态收回去。
/// 断线或被杀时没有人替你发 KeyUp，远端会一直按着最后那个键（Ctrl 卡住后所有按键都变快捷键），所以会话必须记住自己按下了什么。
#[derive(Clone, Debug, Default)]
pub struct HeldInput {
    keys: Vec<HeldKey>,
    buttons: Vec<u8>,
    /// 最后一次见到的光标位置：鼠标键抬起要带坐标。
    last: (i32, i32),
}

impl HeldInput {
    pub fn new() -> Self {
        Self::default()
    }

    /// 观察一条事件，更新「按下了什么」。
    /// 调用方应当在注入成功之后再调用：注入失败的按键并没有真的按下，记下来只会在结束时多发一个多余的抬起。
    pub fn observe(&mut self, event: &InputEvent) {
        match *event {
            InputEvent::KeyDown { vk, scan, extended } => {
                let key = HeldKey { vk, scan, extended };
                // 按住不放会周期性地重复 KeyDown，重复记录会让释放时多发抬起。
                if !self.keys.contains(&key) && self.keys.len() < MAX_HELD_KEYS {
                    self.keys.push(key);
                }
            }
            InputEvent::KeyUp { vk, scan, extended } => {
                let key = HeldKey { vk, scan, extended };
                self.keys.retain(|k| *k != key);
            }
            InputEvent::MouseButtonDown { button, x, y } => {
                self.last = (x, y);
                if !self.buttons.contains(&button) {
                    self.buttons.push(button);
                }
            }
            InputEvent::MouseButtonUp { button, x, y } => {
                self.last = (x, y);
                self.buttons.retain(|b| *b != button);
            }
            InputEvent::MouseMove { x, y } | InputEvent::Wheel { x, y, .. } => {
                self.last = (x, y);
            }
            // 相对移动只带增量，绝对位置未知，不能拿它更新 last。
            InputEvent::MouseMoveRelative { .. } => {}
            // 触摸/笔用第一个触点更新「最后一次位置」，断线收尾时松开鼠标键才有坐标可填。
            // 没有触点（抬指的 End）就保持原值，不要退化成 (0, 0) 把光标甩到左上角。
            InputEvent::Touch { ref points, .. } => {
                if let Some(p) = points.first() {
                    self.last = (p.x, p.y);
                }
            }
            InputEvent::Pen { x, y, .. } => {
                self.last = (x, y);
            }
        }
    }

    /// 生成收回全部按下状态的事件。
    /// 先放鼠标键再放键盘：正拖着窗口时先松修饰键会改变这次拖拽的语义。
    pub fn release_events(&self) -> Vec<InputEvent> {
        let mut out = Vec::with_capacity(self.keys.len() + self.buttons.len());
        let (x, y) = self.last;
        for button in &self.buttons {
            out.push(InputEvent::MouseButtonUp {
                button: *button,
                x,
                y,
            });
        }
        for key in &self.keys {
            out.push(InputEvent::KeyUp {
                vk: key.vk,
                scan: key.scan,
                extended: key.extended,
            });
        }
        out
    }

    pub fn pressed_keys(&self) -> usize {
        self.keys.len()
    }

    pub fn pressed_buttons(&self) -> usize {
        self.buttons.len()
    }

    pub fn is_idle(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// 收回之后清空记录：重复调用 release_events 不该重复发抬起事件。
    pub fn forget(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }
}

/// 与后端无关的合法性校验。
pub fn validate(event: &InputEvent) -> Result<(), InputError> {
    match event {
        InputEvent::MouseButtonDown { button, .. } | InputEvent::MouseButtonUp { button, .. } => {
            if *button > 2 {
                return Err(InputError::Invalid(format!("未知鼠标按键: {button}")));
            }
            Ok(())
        }
        InputEvent::Wheel { delta, .. } => {
            if *delta == 0 {
                return Err(InputError::Invalid("滚轮增量为 0".into()));
            }
            Ok(())
        }
        InputEvent::KeyDown { .. } | InputEvent::KeyUp { .. } => Ok(()),
        InputEvent::MouseMove { .. } => Ok(()),
        InputEvent::MouseMoveRelative { dx, dy } => {
            // 用 unsigned_abs：i32::MIN 取绝对值会溢出，攻击面虽然是本机协议栈，
            // 但一个 panic 就足够让被控端掉线，不值得省这一行。
            let limit = hrafnspan_proto::MAX_RELATIVE_DELTA.unsigned_abs();
            if dx.unsigned_abs() > limit || dy.unsigned_abs() > limit {
                return Err(InputError::Invalid(format!(
                    "相对移动过大: ({dx}, {dy})，上限 ±{limit}"
                )));
            }
            Ok(())
        }
        // 触摸：只校验触点数，坐标本身由注入端按屏幕边界钳制。
        InputEvent::Touch { points, .. } => {
            if points.len() > hrafnspan_proto::MAX_TOUCH_POINTS {
                return Err(InputError::Invalid(format!(
                    "触点过多: {} 个，上限 {}",
                    points.len(),
                    hrafnspan_proto::MAX_TOUCH_POINTS
                )));
            }
            Ok(())
        }
        // 笔：压力与角度越界在注入端会被系统拒绝，这里提前挡掉，错误信息带原始值。
        InputEvent::Pen {
            pressure,
            tilt_x,
            tilt_y,
            rotation,
            ..
        } => {
            if *pressure > 1024 {
                return Err(InputError::Invalid(format!(
                    "笔压力越界: {pressure}（0..=1024）"
                )));
            }
            if !(-90..=90).contains(tilt_x) || !(-90..=90).contains(tilt_y) {
                return Err(InputError::Invalid(format!(
                    "笔倾斜越界: ({tilt_x}, {tilt_y})，范围 -90..=90"
                )));
            }
            if *rotation >= 360 {
                return Err(InputError::Invalid(format!(
                    "笔旋转越界: {rotation}（0..=359）"
                )));
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::WindowsInjector;

mod touch;
pub use touch::TouchInjector;
mod pen;
pub use pen::PenInjector;

/// 让进程按物理像素工作（每显示器 DPI 感知）。
/// 必须在任何坐标相关调用之前执行：否则 GetSystemMetrics 报的是被缩放的逻辑尺寸，与 DXGI 帧的物理像素对不上，远程点击会整体偏移。
#[cfg(windows)]
pub fn ensure_dpi_aware() -> bool {
    win::ensure_dpi_aware()
}

/// 非 Windows 平台没有 DPI 虚拟化，直接返回 false（无操作）。
#[cfg(not(windows))]
pub fn ensure_dpi_aware() -> bool {
    false
}

/// 当前光标位置（像素，虚拟桌面坐标）。只读查询，用于"注入后读回"的验证。
#[cfg(windows)]
pub fn cursor_position() -> Result<(i32, i32), InputError> {
    win::read_cursor_position()
}

/// 当前虚拟桌面范围。
#[cfg(windows)]
pub fn virtual_screen() -> Result<VirtualScreen, InputError> {
    Ok(WindowsInjector::new()?.screen())
}

/// 触摸 / 笔注入的可用性（会话开始前问一次，用来决定能力位）。
#[derive(Clone, Debug)]
pub struct TouchPenAvailability {
    /// 触摸注入后端建不起来的原因；可用时是 Ok(()).
    pub touch: Result<(), String>,
    pub pen: Result<(), String>,
}

impl TouchPenAvailability {
    pub fn touch_ready(&self) -> bool {
        self.touch.is_ok()
    }

    pub fn pen_ready(&self) -> bool {
        self.pen.is_ok()
    }

    /// 供日志用的一句话原因（不可用时）。
    pub fn reason(&self) -> Option<&str> {
        self.touch
            .as_ref()
            .err()
            .or(self.pen.as_ref().err())
            .map(String::as_str)
    }
}

/// 探测触摸与笔能不能注入。
/// HelloAck 早于注入器构造（注入器要在采集/音频就绪后才建），能力位却必须在那时就报出去；这里真的建一次合成指针设备再销毁，比猜系统版本可靠。
#[cfg(windows)]
pub fn touch_pen_availability() -> TouchPenAvailability {
    TouchPenAvailability {
        touch: TouchInjector::new().map(|_| ()).map_err(|e| e.to_string()),
        pen: PenInjector::new().map(|_| ()).map_err(|e| e.to_string()),
    }
}

#[cfg(not(windows))]
pub fn touch_pen_availability() -> TouchPenAvailability {
    TouchPenAvailability {
        touch: Err("当前平台没有触摸注入实现".into()),
        pen: Err("当前平台没有手写笔注入实现".into()),
    }
}

/// 组合注入器：键鼠走 SendInput，触摸与笔各自分发。
/// 三者系统接口、设备生命周期与失败模式都不同；分开之后老系统上触摸/笔建不起来也不影响键鼠。
pub struct TouchPenInjector {
    mouse: WindowsInjector,
    touch: Option<TouchInjector>,
    touch_reason: Option<String>,
    pen: Option<PenInjector>,
    pen_reason: Option<String>,
}

#[cfg(windows)]
impl TouchPenInjector {
    /// 建组合注入器。键鼠失败才算失败；触摸/笔失败只记原因。
    pub fn new() -> Result<Self, InputError> {
        let mouse = WindowsInjector::new()?;
        let (touch, touch_reason) = match TouchInjector::new() {
            Ok(t) => (Some(t), None),
            Err(e) => (None, Some(e.to_string())),
        };
        let (pen, pen_reason) = match PenInjector::new() {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(e.to_string())),
        };
        Ok(Self {
            mouse,
            touch,
            touch_reason,
            pen,
            pen_reason,
        })
    }

    /// 触摸后端没建起来的原因（建起来了就是 None）。
    pub fn touch_reason(&self) -> Option<&str> {
        self.touch_reason.as_deref()
    }

    pub fn pen_reason(&self) -> Option<&str> {
        self.pen_reason.as_deref()
    }
}

impl Injector for TouchPenInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        match event {
            InputEvent::Touch { .. } => match self.touch.as_mut() {
                Some(t) => {
                    #[cfg(windows)]
                    t.refresh_screen()?;
                    t.inject(event)
                }
                // 后端没建起来：安静丢弃。能力位没声明，正常控制端不会发；
                // 逐个事件刷 warn 只会把日志淹了。
                None => Ok(()),
            },
            InputEvent::Pen { .. } => match self.pen.as_mut() {
                Some(p) => {
                    #[cfg(windows)]
                    p.refresh_screen()?;
                    p.inject(event)
                }
                None => Ok(()),
            },
            _ => self.mouse.inject(event),
        }
    }

    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        // 文本注入和触摸无关，仍然走键鼠那条路径。
        self.mouse.inject_text(text)
    }

    fn caps(&self) -> InputCaps {
        InputCaps {
            touch: self.touch.is_some(),
            pen: self.pen.is_some(),
        }
    }

    fn name(&self) -> &'static str {
        match (self.touch.is_some(), self.pen.is_some()) {
            (true, true) => "sendinput+touch+pen",
            (true, false) => "sendinput+touch",
            (false, true) => "sendinput+pen",
            (false, false) => "sendinput",
        }
    }
}

/// 采集画面尺寸（编码后的实际宽高）。
///
/// 控制端发来的坐标是画面像素，注入需要的是屏幕像素；只在「采集分辨率 == 屏幕分辨率」时相等，
/// `--auto-scale` 降档、合成源、或只采某块屏后都会差一个比例（症状是「点右下角，光标只走到屏幕中间」）。
/// 写入方是采集线程（每帧一次）、读取方是注入器（每事件一次），都在热路径上，所以用原子量而不是加锁。
#[derive(Debug, Default)]
pub struct VideoDims {
    size: AtomicU64,
}

impl VideoDims {
    pub fn new() -> Self {
        Self::default()
    }

    /// 采集线程每帧写一次。宽高为 0 表示「还不知道」，换算时退回 1:1。
    pub fn set(&self, width: u32, height: u32) {
        self.size.store(
            (u64::from(width) << 32) | u64::from(height),
            Ordering::Relaxed,
        );
    }

    pub fn get(&self) -> (u32, u32) {
        let packed = self.size.load(Ordering::Relaxed);
        ((packed >> 32) as u32, packed as u32)
    }
}

/// 画面像素 → 屏幕像素的换算注入器。
/// 只做比例换算不做平移（多显示器屏幕原点偏移仍由 [OffsetInjector] 负责），顺序必须是先换算后平移。
pub struct ScaleInjector {
    inner: Box<dyn Injector>,
    dims: Arc<VideoDims>,
    dst_width: i32,
    dst_height: i32,
}

impl ScaleInjector {
    pub fn new(
        inner: Box<dyn Injector>,
        dims: Arc<VideoDims>,
        dst_width: i32,
        dst_height: i32,
    ) -> Self {
        Self {
            inner,
            dims,
            dst_width: dst_width.max(1),
            dst_height: dst_height.max(1),
        }
    }

    /// 只换算带坐标的事件；键盘与相对移动原样转发。
    fn scale(&self, event: &InputEvent) -> InputEvent {
        let (src_w, src_h) = self.dims.get();
        let map = |x: i32, y: i32| -> (i32, i32) {
            scale_point(
                x,
                y,
                src_w as i32,
                src_h as i32,
                self.dst_width,
                self.dst_height,
            )
        };
        map_coordinates(event, map)
    }
}

impl Injector for ScaleInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        let scaled = self.scale(event);
        self.inner.inject(&scaled)
    }

    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        self.inner.inject_text(text)
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn caps(&self) -> InputCaps {
        self.inner.caps()
    }
}

/// Apply one coherent mapping to all absolute coordinates in an event.
fn map_coordinates(event: &InputEvent, map: impl Fn(i32, i32) -> (i32, i32)) -> InputEvent {
    match *event {
        InputEvent::MouseMove { x, y } => {
            let (x, y) = map(x, y);
            InputEvent::MouseMove { x, y }
        }
        InputEvent::MouseButtonDown { button, x, y } => {
            let (x, y) = map(x, y);
            InputEvent::MouseButtonDown { button, x, y }
        }
        InputEvent::MouseButtonUp { button, x, y } => {
            let (x, y) = map(x, y);
            InputEvent::MouseButtonUp { button, x, y }
        }
        InputEvent::Wheel { delta, x, y } => {
            let (x, y) = map(x, y);
            InputEvent::Wheel { delta, x, y }
        }
        InputEvent::KeyDown { vk, scan, extended } => InputEvent::KeyDown { vk, scan, extended },
        InputEvent::KeyUp { vk, scan, extended } => InputEvent::KeyUp { vk, scan, extended },
        // 相对移动是增量，单位本来就是屏幕像素，不参与换算。
        InputEvent::MouseMoveRelative { dx, dy } => InputEvent::MouseMoveRelative { dx, dy },
        InputEvent::Touch { phase, ref points } => InputEvent::Touch {
            phase,
            points: points
                .iter()
                .map(|p| {
                    let (x, y) = map(p.x, p.y);
                    hrafnspan_proto::TouchPoint { x, y, ..*p }
                })
                .collect(),
        },
        InputEvent::Pen {
            phase,
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
            rotation,
            flags,
        } => {
            let (x, y) = map(x, y);
            InputEvent::Pen {
                phase,
                x,
                y,
                pressure,
                tilt_x,
                tilt_y,
                rotation,
                flags,
            }
        }
    }
}

/// Video dimensions and the desktop rectangle are published together after a
/// capture/output change. Input never combines the new width with an old origin.
#[derive(Clone, Copy, Debug)]
pub struct StreamGeometry {
    pub video_width: u32,
    pub video_height: u32,
    pub screen: VirtualScreen,
}

pub struct DynamicDisplayInjector {
    inner: Box<dyn Injector>,
    geometry: Arc<RwLock<StreamGeometry>>,
}

impl DynamicDisplayInjector {
    pub fn new(inner: Box<dyn Injector>, geometry: Arc<RwLock<StreamGeometry>>) -> Self {
        Self { inner, geometry }
    }

    fn map(&self, event: &InputEvent) -> InputEvent {
        let g = *self.geometry.read().unwrap_or_else(|e| e.into_inner());
        map_coordinates(event, |x, y| {
            let (x, y) = scale_point(
                x,
                y,
                g.video_width as i32,
                g.video_height as i32,
                g.screen.width,
                g.screen.height,
            );
            (x.saturating_add(g.screen.x), y.saturating_add(g.screen.y))
        })
    }
}

impl Injector for DynamicDisplayInjector {
    fn inject(&mut self, event: &InputEvent) -> Result<(), InputError> {
        self.inner.inject(&self.map(event))
    }
    fn inject_text(&mut self, text: &str) -> Result<(), InputError> {
        self.inner.inject_text(text)
    }
    fn name(&self) -> &'static str {
        self.inner.name()
    }
    fn caps(&self) -> InputCaps {
        self.inner.caps()
    }
}

/// 纯换算：画面内的 (x, y) → 屏幕内的 (x', y')。
/// 源尺寸未知时原样返回（宁可不换算，也不要把坐标算成 0）；结果夹在目标范围内，避免越界值把光标送出桌面。
pub fn scale_point(x: i32, y: i32, src_w: i32, src_h: i32, dst_w: i32, dst_h: i32) -> (i32, i32) {
    if src_w <= 0 || src_h <= 0 || dst_w <= 0 || dst_h <= 0 {
        return (x, y);
    }
    let nx = i64::from(x) * i64::from(dst_w) / i64::from(src_w);
    let ny = i64::from(y) * i64::from(dst_h) / i64::from(src_h);
    (
        nx.clamp(0, i64::from(dst_w - 1)) as i32,
        ny.clamp(0, i64::from(dst_h - 1)) as i32,
    )
}

/// 创建当前平台的真实注入器。
#[cfg(windows)]
pub fn create() -> Result<Box<dyn Injector>, InputError> {
    Ok(Box::new(TouchPenInjector::new()?))
}

/// 非 Windows 平台没有注入实现。
#[cfg(not(windows))]
pub fn create() -> Result<Box<dyn Injector>, InputError> {
    Err(InputError::Unsupported("当前平台没有输入注入实现"))
}

#[derive(Debug, thiserror::Error)]
pub enum InputError {
    #[error("平台不支持: {0}")]
    Unsupported(&'static str),
    #[error("平台 API 失败: {0}")]
    Platform(String),
    #[error("事件非法: {0}")]
    Invalid(String),
    /// 环境不让注入：远程会话/安全桌面占着指针，或者别的程序正在接管光标。
    /// 与 [`InputError::Platform`] 分开是因为责任在环境而不在代码：调用方据此降级，而不是把夜间验证刷成红色。
    #[error("注入被环境拒绝: {0}")]
    EnvironmentBlocked(String),
}

impl InputError {
    /// 是不是「环境不让注入」而不是代码故障。
    pub fn is_environment_blocked(&self) -> bool {
        matches!(self, Self::EnvironmentBlocked(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_keeps_points_inside() {
        let vs = VirtualScreen::new(-1920, 0, 3840, 1080).unwrap();
        assert_eq!(vs.clamp(-5000, 5000), (-1920, 1079));
        assert_eq!(vs.clamp(0, 0), (0, 0));
    }

    #[test]
    fn absolute_maps_edges_exactly() {
        let vs = VirtualScreen::new(0, 0, 1920, 1080).unwrap();
        assert_eq!(vs.to_absolute(0, 0), (0, 0));
        assert_eq!(vs.to_absolute(1919, 1079), (65535, 65535));
    }

    #[test]
    fn absolute_never_overflows_on_single_pixel_screen() {
        let vs = VirtualScreen::new(0, 0, 1, 1).unwrap();
        assert_eq!(vs.to_absolute(0, 0), (0, 0));
    }

    #[test]
    fn rejects_zero_sized_screen() {
        assert!(VirtualScreen::new(0, 0, 0, 100).is_err());
        assert!(VirtualScreen::new(0, 0, 100, 0).is_err());
    }

    #[test]
    fn only_environment_blocked_is_treated_as_environmental() {
        // 区分「环境接管了指针」与「我们的调用写错了」：只有前者允许降级成跳过。
        assert!(InputError::EnvironmentBlocked("x".into()).is_environment_blocked());
        assert!(
            !InputError::Platform("SetCursorPos 失败: 拒绝访问".into()).is_environment_blocked()
        );
        assert!(!InputError::Unsupported("不在 Windows").is_environment_blocked());
        assert!(!InputError::Invalid("坐标越界".into()).is_environment_blocked());
    }

    #[test]
    fn offset_injector_shifts_mouse_coordinates() {
        // 平移只影响带坐标的事件：键盘必须原样通过，否则远端会丢按键。
        let probe = OffsetInjector::new(Box::new(RecordingInjector::new()), 1920, 0, 1920, 1080);
        assert_eq!(
            probe.shift(&InputEvent::MouseMove { x: 10, y: 20 }),
            InputEvent::MouseMove { x: 1930, y: 20 }
        );
        assert_eq!(
            probe.shift(&InputEvent::Wheel {
                delta: 120,
                x: 1,
                y: 2
            }),
            InputEvent::Wheel {
                delta: 120,
                x: 1921,
                y: 2
            }
        );
        let key = InputEvent::KeyDown {
            vk: 65,
            scan: 30,
            extended: false,
        };
        assert_eq!(probe.shift(&key), key);
    }

    #[test]
    fn offset_injector_clamps_inside_output() {
        let probe = OffsetInjector::new(Box::new(RecordingInjector::new()), -1920, 0, 100, 50);
        // 负数与越界都夹回画面内，再加偏移：不会把光标送到虚拟桌面之外。
        assert_eq!(
            probe.shift(&InputEvent::MouseMove { x: -50, y: 999 }),
            InputEvent::MouseMove { x: -1920, y: 49 }
        );
    }

    #[test]
    fn live_display_changes_update_origin_and_size_for_mouse_touch_and_pen() {
        let geometry = Arc::new(RwLock::new(StreamGeometry {
            video_width: 960,
            video_height: 540,
            screen: VirtualScreen::new(0, 0, 1920, 1080).unwrap(),
        }));
        let probe =
            DynamicDisplayInjector::new(Box::new(RecordingInjector::new()), geometry.clone());
        assert_eq!(
            probe.map(&InputEvent::MouseMove { x: 480, y: 270 }),
            InputEvent::MouseMove { x: 960, y: 540 }
        );
        *geometry.write().unwrap() = StreamGeometry {
            video_width: 1280,
            video_height: 800,
            screen: VirtualScreen::new(-2560, 120, 2560, 1600).unwrap(),
        };
        assert_eq!(
            probe.map(&InputEvent::MouseMove { x: 640, y: 400 }),
            InputEvent::MouseMove { x: -1280, y: 920 }
        );
        let touch = InputEvent::Touch {
            phase: hrafnspan_proto::TouchPhase::Start,
            points: vec![hrafnspan_proto::TouchPoint {
                id: 1,
                x: 640,
                y: 400,
                radius_x: 0,
                radius_y: 0,
            }],
        };
        if let InputEvent::Touch { points, .. } = probe.map(&touch) {
            assert_eq!((points[0].x, points[0].y), (-1280, 920));
        } else {
            panic!("touch kind changed");
        }
        let key = InputEvent::KeyDown {
            vk: 65,
            scan: 30,
            extended: false,
        };
        assert_eq!(probe.map(&key), key);
        let relative = InputEvent::MouseMoveRelative { dx: 12, dy: -8 };
        assert_eq!(probe.map(&relative), relative);
    }

    #[test]
    fn scale_injector_maps_video_pixels_onto_screen() {
        // 真实故障：--auto-scale 把 2400x1080 降到 1200x540 后，控制端发来的还是
        // 画面像素（0..1200），屏幕却有 2400 宽。原样注入的结果是"点右下角，
        // 光标只走到屏幕正中"——这正是这一层要修的东西。
        let dims = Arc::new(VideoDims::new());
        dims.set(1200, 540);
        let probe = ScaleInjector::new(Box::new(RecordingInjector::new()), dims, 2400, 1080);
        assert_eq!(
            probe.scale(&InputEvent::MouseMove { x: 600, y: 270 }),
            InputEvent::MouseMove { x: 1200, y: 540 }
        );
        assert_eq!(
            probe.scale(&InputEvent::MouseButtonDown {
                button: 0,
                x: 1199,
                y: 539
            }),
            InputEvent::MouseButtonDown {
                button: 0,
                x: 2398,
                y: 1078
            }
        );
    }

    #[test]
    fn scale_injector_is_identity_when_sizes_match() {
        let dims = Arc::new(VideoDims::new());
        dims.set(1920, 1080);
        let probe = ScaleInjector::new(Box::new(RecordingInjector::new()), dims, 1920, 1080);
        assert_eq!(
            probe.scale(&InputEvent::MouseMove { x: 1234, y: 567 }),
            InputEvent::MouseMove { x: 1234, y: 567 }
        );
    }

    #[test]
    fn scale_injector_passes_keys_and_relative_moves() {
        let dims = Arc::new(VideoDims::new());
        dims.set(1600, 1000);
        let probe = ScaleInjector::new(Box::new(RecordingInjector::new()), dims, 2400, 1080);
        let key = InputEvent::KeyDown {
            vk: 65,
            scan: 30,
            extended: false,
        };
        assert_eq!(probe.scale(&key), key);
        assert_eq!(
            probe.scale(&InputEvent::MouseMoveRelative { dx: 5, dy: -7 }),
            InputEvent::MouseMoveRelative { dx: 5, dy: -7 }
        );
    }

    #[test]
    fn scale_injector_scales_every_touch_point() {
        let dims = Arc::new(VideoDims::new());
        dims.set(1000, 1000);
        let probe = ScaleInjector::new(Box::new(RecordingInjector::new()), dims, 2000, 2000);
        let points = vec![
            hrafnspan_proto::TouchPoint {
                id: 1,
                x: 100,
                y: 200,
                radius_x: 4,
                radius_y: 4,
            },
            hrafnspan_proto::TouchPoint {
                id: 2,
                x: 900,
                y: 800,
                radius_x: 4,
                radius_y: 4,
            },
        ];
        match probe.scale(&InputEvent::Touch {
            phase: hrafnspan_proto::TouchPhase::Move,
            points,
        }) {
            InputEvent::Touch { points, .. } => {
                assert_eq!((points[0].x, points[0].y), (200, 400));
                assert_eq!((points[1].x, points[1].y), (1800, 1600));
            }
            other => panic!("期望 Touch，得到 {other:?}"),
        }
    }

    #[test]
    fn scale_point_falls_back_when_source_is_unknown() {
        // 尺寸还没写进来（采集线程还没出第一帧）时不换算：宁可偏一次，
        // 也不能把整屏坐标压成 0。
        assert_eq!(scale_point(10, 20, 0, 0, 2400, 1080), (10, 20));
        assert_eq!(scale_point(10, 20, 1600, 1000, 0, 0), (10, 20));
    }

    #[test]
    fn scale_point_clamps_out_of_range_values() {
        assert_eq!(scale_point(-40, 9999, 1600, 1000, 2400, 1080), (0, 1079));
    }

    #[test]
    fn video_dims_round_trip() {
        let dims = VideoDims::new();
        assert_eq!(dims.get(), (0, 0));
        dims.set(1600, 1000);
        assert_eq!(dims.get(), (1600, 1000));
    }

    #[test]
    fn offset_injector_keeps_inner_backend_name() {
        let inj = OffsetInjector::new(Box::new(RecordingInjector::new()), 0, 0, 10, 10);
        assert_eq!(inj.name(), "recording");
    }

    #[test]
    fn recording_injector_records_and_validates() {
        let mut inj = RecordingInjector::new();
        inj.inject(&InputEvent::MouseMove { x: 5, y: 6 }).unwrap();
        assert_eq!(inj.len(), 1);
        assert_eq!(inj.name(), "recording");
        assert!(inj
            .inject(&InputEvent::MouseButtonDown {
                button: 9,
                x: 0,
                y: 0
            })
            .is_err());
        assert_eq!(inj.len(), 1, "非法事件不应被记录");
    }

    #[test]
    fn zero_wheel_delta_is_invalid() {
        let mut inj = RecordingInjector::new();
        assert!(inj
            .inject(&InputEvent::Wheel {
                delta: 0,
                x: 0,
                y: 0
            })
            .is_err());
    }

    #[test]
    fn recording_injector_keeps_text_separate_from_events() {
        // 文本不是"多一个按键"：它有自己的入口，也不该混进事件流里被当成键鼠回放。
        let mut inj = RecordingInjector::new();
        inj.inject_text("中文 😀").unwrap();
        assert_eq!(inj.texts(), ["中文 😀".to_string()]);
        assert!(inj.is_empty(), "文本不应该出现在键鼠事件列表里");
    }

    #[test]
    fn empty_text_is_rejected() {
        let mut inj = RecordingInjector::new();
        assert!(inj.inject_text("").is_err());
        assert!(inj.texts().is_empty());
    }

    #[test]
    fn offset_injector_passes_text_through() {
        // 文本没有坐标，平移层不该改它，也不该把它丢掉。
        let mut probe =
            OffsetInjector::new(Box::new(RecordingInjector::new()), 1920, 0, 1920, 1080);
        probe.inject_text("abc").unwrap();
    }

    #[test]
    fn held_input_releases_keys_and_buttons() {
        let mut held = HeldInput::new();
        held.observe(&InputEvent::KeyDown {
            vk: 0x11,
            scan: 0x1D,
            extended: false,
        });
        held.observe(&InputEvent::MouseButtonDown {
            button: 0,
            x: 100,
            y: 50,
        });
        assert_eq!((held.pressed_keys(), held.pressed_buttons()), (1, 1));
        let events = held.release_events();
        assert_eq!(events.len(), 2);
        // 先鼠标后键盘：拖着东西时不能先松修饰键。
        assert_eq!(
            events[0],
            InputEvent::MouseButtonUp {
                button: 0,
                x: 100,
                y: 50
            }
        );
        assert_eq!(
            events[1],
            InputEvent::KeyUp {
                vk: 0x11,
                scan: 0x1D,
                extended: false
            }
        );
    }

    #[test]
    fn repeated_key_down_is_recorded_once() {
        // 按住不放会周期性重复 KeyDown；重复记录会让释放时多发抬起。
        let mut held = HeldInput::new();
        for _ in 0..5 {
            held.observe(&InputEvent::KeyDown {
                vk: 65,
                scan: 0x1E,
                extended: false,
            });
        }
        assert_eq!(held.pressed_keys(), 1);
    }

    #[test]
    fn repeat_burst_is_injected_per_frame_but_released_once() {
        // 长按一个键时控制端会连发很多 KeyDown（同 vk 的连续按下帧）且中间没有 KeyUp，两件事必须同时成立：
        //   1) 注入层逐帧注入 —— 去重发生在注入之后，不能把重复吃掉；
        //   2) 记账层只记一次 —— 否则断线收尾会给对端发 N 条抬起。
        let mut inj = RecordingInjector::new();
        let mut held = HeldInput::new();
        for _ in 0..12 {
            let ev = InputEvent::KeyDown {
                vk: 65,
                scan: 0x1E,
                extended: false,
            };
            inj.inject(&ev).expect("重复帧必须逐条注入");
            held.observe(&ev);
        }
        assert_eq!(inj.events().len(), 12, "12 帧重复必须原样注入 12 次");
        assert_eq!(held.pressed_keys(), 1, "重复按下只算一个「还按着」的键");

        let up = InputEvent::KeyUp {
            vk: 65,
            scan: 0x1E,
            extended: false,
        };
        inj.inject(&up).expect("抬起");
        held.observe(&up);
        assert!(held.is_idle());
        assert!(
            held.release_events().is_empty(),
            "真正抬起之后，收尾不该再多发一条抬起"
        );
    }

    #[test]
    fn key_up_clears_the_record() {
        let mut held = HeldInput::new();
        held.observe(&InputEvent::KeyDown {
            vk: 65,
            scan: 0x1E,
            extended: false,
        });
        held.observe(&InputEvent::KeyUp {
            vk: 65,
            scan: 0x1E,
            extended: false,
        });
        assert!(held.is_idle(), "已经抬起的键不该再被释放一次");
    }

    #[test]
    fn release_uses_last_cursor_position() {
        let mut held = HeldInput::new();
        held.observe(&InputEvent::MouseButtonDown {
            button: 1,
            x: 10,
            y: 20,
        });
        held.observe(&InputEvent::MouseMove { x: 700, y: 400 });
        assert_eq!(
            held.release_events()[0],
            InputEvent::MouseButtonUp {
                button: 1,
                x: 700,
                y: 400
            },
            "抬起要落在最后看到的位置，否则会把抬起送到旧坐标"
        );
    }

    #[test]
    fn relative_move_does_not_clobber_position() {
        let mut held = HeldInput::new();
        held.observe(&InputEvent::MouseButtonDown {
            button: 0,
            x: 5,
            y: 6,
        });
        held.observe(&InputEvent::MouseMoveRelative { dx: 300, dy: -200 });
        assert_eq!(
            held.release_events()[0],
            InputEvent::MouseButtonUp {
                button: 0,
                x: 5,
                y: 6
            }
        );
    }

    #[test]
    fn forget_prevents_duplicate_release() {
        let mut held = HeldInput::new();
        held.observe(&InputEvent::KeyDown {
            vk: 17,
            scan: 0x1D,
            extended: false,
        });
        let first = held.release_events();
        assert_eq!(first.len(), 1);
        held.forget();
        assert!(held.release_events().is_empty(), "收回过的状态不该再发一次");
    }

    #[test]
    fn held_keys_are_capped() {
        // 对端狂刷不同 vk 时记录不能无限增长（否则释放会变成一次按键洪水）。
        let mut held = HeldInput::new();
        for vk in 0..(MAX_HELD_KEYS as u16 + 8) {
            held.observe(&InputEvent::KeyDown {
                vk,
                scan: vk,
                extended: false,
            });
        }
        assert_eq!(held.pressed_keys(), MAX_HELD_KEYS);
    }
}
