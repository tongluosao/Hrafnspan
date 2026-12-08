//! Windows 原生触摸注入（合成指针设备，经典 API 兜底）。
//!
//! SendInput 只能产生鼠标事件：应用侧看到的是 WM_MOUSEMOVE 而不是 WM_POINTER，捏合、双指滚动这类手势就不存在，所以必须走指针注入。
//!
//! 两条路径：CreateSyntheticPointerDevice(PT_TOUCH, n) + InjectSyntheticPointerInput（Win10 1803+，唯一可用路径）；
//! InitializeTouchInjection + InjectTouchInput（Win8+）在没有触摸硬件的机器上初始化成功但注入恒失败（0x80070057），只作老系统兜底。
//! 两者都用 LoadLibraryW + GetProcAddress 动态解析：静态导入在缺少导出的系统上会让进程加载失败，而这里只需要返回「不支持」交给上层降级。
//!
//! 要点：
//! - 坐标是屏幕像素，不是 SendInput 的 0..=65535 归一化空间。
//! - 必须命中一个可见窗口（隐藏窗口收到 0 条消息），不要求在前台。
//! - 没有数字化仪时同一帧里 ≥3 个触点会被静默丢弃，所以按「每个触点自己的 flags」组帧：新手指 DOWN、已在的 UPDATE。
//! - UP 帧的坐标必须与上一帧 UPDATE 一致，否则系统报 E_INVALIDARG 并取消整个手势。
//!
//! 这些规则都在 TouchPlanner 里实现，系统调用隔离在 TouchSink 之后，组帧逻辑可以用假 sink 单测。

use hrafnspan_proto::{TouchPhase, TouchPoint, MAX_TOUCH_POINTS};

use crate::{Injector, InputError, VirtualScreen};

/// 一个触点在某一帧里的注入参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PointerContact {
    pub id: u8,
    pub x: i32,
    pub y: i32,
    pub radius_x: u32,
    pub radius_y: u32,
    /// 主触点：系统要求一帧里至多一个，通常是最先落下的那根手指。
    pub primary: bool,
    /// Win32 POINTER_FLAG_* 的位。
    pub flags: u32,
}

// POINTER_FLAG_*（winuser.h）。这里用裸常量而不是 windows crate 的 POINTER_FLAGS：
// 组帧逻辑要能在任何平台上单测，不能依赖平台类型。
const FLAG_INRANGE: u32 = 0x0002;
const FLAG_INCONTACT: u32 = 0x0004;
const FLAG_PRIMARY: u32 = 0x2000;
const FLAG_CANCELED: u32 = 0x8000;
const FLAG_DOWN: u32 = 0x0001_0000;
const FLAG_UPDATE: u32 = 0x0002_0000;
const FLAG_UP: u32 = 0x0004_0000;

/// 触摸压感固定值：真机触摸（非笔）没有压力维度，给一个居中的常量。
/// 不给的话部分应用会把 pressure=0 当成「没接触」。
const TOUCH_PRESSURE: u32 = 320;

/// 手势组帧器：把协议里的 TouchPhase 翻成「每个触点各自的 pointerFlags」。
/// End/Cancel 允许不带坐标（见协议注释），而 Windows 要求 UP 帧坐标与上一帧 UPDATE 完全一致，所以必须记住上一个位置。
pub(crate) struct TouchPlanner {
    screen: VirtualScreen,
    /// 还在接触中的触点：(id, x, y)，顺序即落下顺序。
    active: Vec<(u8, i32, i32)>,
    /// 主触点 id（手势期间不变）。
    primary: Option<u8>,
}

impl TouchPlanner {
    pub(crate) fn new(screen: VirtualScreen) -> Self {
        Self {
            screen,
            active: Vec::new(),
            primary: None,
        }
    }

    /// 规划一次完整的 Windows 触点帧。
    ///
    /// 返回空列表表示「没有需要提交的东西」（重复的 End），调用方直接当成功处理。
    pub(crate) fn plan(
        &mut self,
        phase: TouchPhase,
        points: &[TouchPoint],
    ) -> Result<Vec<Vec<PointerContact>>, InputError> {
        if points.len() > MAX_TOUCH_POINTS {
            return Err(InputError::Invalid(format!(
                "触点过多: {} 个，上限 {}",
                points.len(),
                MAX_TOUCH_POINTS
            )));
        }
        Ok(match phase {
            TouchPhase::Start | TouchPhase::Move => self.move_or_touch(points),
            TouchPhase::End => self.release(points, false),
            TouchPhase::Cancel => self.release(points, true),
        })
    }

    /// 移动：已在接触里的给 UPDATE，中途落下的新手指给 DOWN。
    /// 真实的多指手势就是这样到达的（手指不是同时落下）。
    fn move_or_touch(&mut self, points: &[TouchPoint]) -> Vec<Vec<PointerContact>> {
        // 没有 Start 就见 Move：当作第一次落点，否则会一条都发不出去。
        if self.active.is_empty() && self.primary.is_none() {
            self.primary = points.first().map(|p| p.id);
        }
        let mut frame = Vec::with_capacity(points.len());
        for p in points {
            let (x, y) = self.screen.clamp(p.x, p.y);
            let primary = Some(p.id) == self.primary;
            match self.active.iter_mut().find(|(id, _, _)| *id == p.id) {
                Some(slot) => {
                    slot.1 = x;
                    slot.2 = y;
                    frame.push(self.contact(
                        p,
                        x,
                        y,
                        primary,
                        FLAG_UPDATE | FLAG_INRANGE | FLAG_INCONTACT,
                    ));
                }
                None => {
                    if self.active.len() == MAX_TOUCH_POINTS {
                        continue;
                    }
                    self.active.push((p.id, x, y));
                    frame.push(self.contact(
                        p,
                        x,
                        y,
                        primary,
                        FLAG_DOWN | FLAG_INRANGE | FLAG_INCONTACT,
                    ));
                }
            }
        }
        for &(id, x, y) in &self.active {
            if !points.iter().any(|point| point.id == id) {
                frame.push(self.existing_contact(
                    id,
                    x,
                    y,
                    FLAG_UPDATE | FLAG_INRANGE | FLAG_INCONTACT,
                ));
            }
        }
        if frame.is_empty() {
            Vec::new()
        } else {
            vec![frame]
        }
    }

    /// 抬起：坐标一律用上一次注入的位置，忽略协议带来的新坐标。
    /// 系统规定 UP 帧坐标与上一帧 UPDATE 不同就整个手势作废，而抬指瞬间的抖动坐标对我们毫无意义。
    fn release(&mut self, points: &[TouchPoint], cancel: bool) -> Vec<Vec<PointerContact>> {
        if self.active.is_empty() {
            // 没有任何接触中的触点：协议允许空点的 End，重复收尾不该报错。
            return Vec::new();
        }
        let released =
            |id| cancel || points.is_empty() || points.iter().any(|point| point.id == id);
        let frame = self
            .active
            .iter()
            .map(|&(id, x, y)| {
                let flags = if released(id) {
                    FLAG_UP | FLAG_INRANGE | if cancel { FLAG_CANCELED } else { 0 }
                } else {
                    FLAG_UPDATE | FLAG_INRANGE | FLAG_INCONTACT
                };
                self.existing_contact(id, x, y, flags)
            })
            .collect();
        self.active.retain(|(id, _, _)| !released(*id));
        if self.active.is_empty() {
            self.primary = None;
        }
        vec![frame]
    }

    fn existing_contact(&self, id: u8, x: i32, y: i32, flags: u32) -> PointerContact {
        let primary = Some(id) == self.primary;
        PointerContact {
            id,
            x,
            y,
            radius_x: 2,
            radius_y: 2,
            primary,
            flags: if primary { flags | FLAG_PRIMARY } else { flags },
        }
    }

    fn contact(&self, p: &TouchPoint, x: i32, y: i32, primary: bool, flags: u32) -> PointerContact {
        PointerContact {
            id: p.id,
            x,
            y,
            radius_x: p.radius_x,
            radius_y: p.radius_y,
            primary,
            flags: if primary { flags | FLAG_PRIMARY } else { flags },
        }
    }
}

/// 真正提交一帧的系统后端。测试里换成记录用的假 sink。
pub(crate) trait TouchSink: Send {
    fn deliver(&mut self, frame: &[PointerContact]) -> Result<(), InputError>;
}

/// 触摸注入器。
pub struct TouchInjector {
    planner: TouchPlanner,
    sink: Box<dyn TouchSink>,
    backend: &'static str,
}

impl TouchInjector {
    #[cfg(windows)]
    pub(crate) fn refresh_screen(&mut self) -> Result<(), InputError> {
        let screen = crate::win::screen_metrics()?;
        if self.planner.screen != screen {
            // Windows cancels active contacts during a display change.
            self.planner = TouchPlanner::new(screen);
        }
        Ok(())
    }

    /// 明确不可用的注入器：调用时返回 Unsupported。
    /// 把「后端没建起来」变成可测的行为，而不是让调用方拿到静默成功的假象。
    #[cfg(test)]
    pub(crate) fn unavailable(reason: &'static str) -> Self {
        Self {
            planner: TouchPlanner::new(VirtualScreen {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            sink: Box::new(UnavailableSink(reason)),
            backend: "touch-unavailable",
        }
    }

    #[cfg(test)]
    fn with_sink(screen: VirtualScreen, sink: Box<dyn TouchSink>) -> Self {
        Self {
            planner: TouchPlanner::new(screen),
            sink,
            backend: "touch-test",
        }
    }

    pub fn backend(&self) -> &'static str {
        self.backend
    }
}

impl Injector for TouchInjector {
    fn inject(&mut self, event: &hrafnspan_proto::InputEvent) -> Result<(), InputError> {
        let hrafnspan_proto::InputEvent::Touch { phase, points } = event else {
            return Err(InputError::Invalid(
                "TouchInjector 只接受 Touch 事件".into(),
            ));
        };
        crate::validate(event)?;
        for frame in self.planner.plan(*phase, points)? {
            if !frame.is_empty() {
                self.sink.deliver(&frame)?;
            }
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        self.backend
    }
}

#[cfg(test)]
struct UnavailableSink(&'static str);

#[cfg(test)]
impl TouchSink for UnavailableSink {
    fn deliver(&mut self, _frame: &[PointerContact]) -> Result<(), InputError> {
        Err(InputError::Unsupported(self.0))
    }
}

/// Windows 平台实现：动态解析 user32 导出，把组帧结果提交给系统。
#[cfg(windows)]
mod imp {
    use std::sync::OnceLock;

    use windows::Win32::Foundation::{GetLastError, HMODULE, POINT, RECT};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Controls::{POINTER_TYPE_INFO, POINTER_TYPE_INFO_0};
    use windows::Win32::UI::Input::Pointer::{POINTER_FLAGS, POINTER_TOUCH_INFO};
    use windows::Win32::UI::WindowsAndMessaging::{
        PT_TOUCH, TOUCH_MASK_CONTACTAREA, TOUCH_MASK_PRESSURE,
    };

    use super::{PointerContact, TouchSink, TOUCH_PRESSURE};
    use crate::InputError;
    use hrafnspan_proto::MAX_TOUCH_POINTS;

    /// 合成指针设备创建：CreateSyntheticPointerDevice(POINTER_INPUT_TYPE, ULONG, POINTER_FEEDBACK_MODE)。
    /// 参数与返回值都按 C 的标量写，避免依赖 windows crate 里那些新类型的 ABI 细节。
    pub(super) type CreateSyntheticFn =
        unsafe extern "system" fn(i32, u32, u32) -> *mut core::ffi::c_void;
    pub(super) type InjectSyntheticFn =
        unsafe extern "system" fn(*mut core::ffi::c_void, *const POINTER_TYPE_INFO, u32) -> i32;
    pub(super) type DestroySyntheticFn = unsafe extern "system" fn(*mut core::ffi::c_void);
    pub(super) type InitializeTouchFn = unsafe extern "system" fn(u32, u32) -> i32;
    pub(super) type InjectTouchFn =
        unsafe extern "system" fn(u32, *const POINTER_TOUCH_INFO) -> i32;

    /// 动态解析出来的 user32 导出。缺失项是 None：老系统上就是这种状态。
    pub(super) struct User32Api {
        pub create_synthetic: Option<CreateSyntheticFn>,
        pub inject_synthetic: Option<InjectSyntheticFn>,
        pub destroy_synthetic: Option<DestroySyntheticFn>,
        pub init_touch: Option<InitializeTouchFn>,
        pub inject_touch: Option<InjectTouchFn>,
    }

    /// 触摸注入 API（Win8 的经典接口 + Win10 1803 的合成指针设备）。
    pub(super) fn user32_api() -> &'static User32Api {
        static API: OnceLock<User32Api> = OnceLock::new();
        API.get_or_init(load)
    }

    fn load() -> User32Api {
        // SAFETY: 只加载模块并读导出表；user32 在任何 GUI 进程里都已加载，
        // 这里 LoadLibraryW 只是保证句柄可用，失败就当作全部不可用。
        let module = unsafe { LoadLibraryW(windows::core::w!("user32.dll")) }.ok();
        // GetProcAddress 本身返回 FARPROC（就是 Option<函数指针>）：没这个导出时是 None。
        type RawFn = unsafe extern "system" fn() -> isize;
        let resolve = |h: Option<HMODULE>, name: windows::core::PCSTR| -> Option<RawFn> {
            let h = h?;
            unsafe { GetProcAddress(h, name) }
        };
        User32Api {
            // SAFETY: 函数指针签名与 winuser.h 完全一致（标量参数 + 指针/句柄）。
            create_synthetic: resolve(module, windows::core::s!("CreateSyntheticPointerDevice"))
                .map(|p| unsafe { std::mem::transmute::<RawFn, CreateSyntheticFn>(p) }),
            inject_synthetic: resolve(module, windows::core::s!("InjectSyntheticPointerInput"))
                .map(|p| unsafe { std::mem::transmute::<RawFn, InjectSyntheticFn>(p) }),
            destroy_synthetic: resolve(module, windows::core::s!("DestroySyntheticPointerDevice"))
                .map(|p| unsafe { std::mem::transmute::<RawFn, DestroySyntheticFn>(p) }),
            init_touch: resolve(module, windows::core::s!("InitializeTouchInjection"))
                .map(|p| unsafe { std::mem::transmute::<RawFn, InitializeTouchFn>(p) }),
            inject_touch: resolve(module, windows::core::s!("InjectTouchInput"))
                .map(|p| unsafe { std::mem::transmute::<RawFn, InjectTouchFn>(p) }),
        }
    }

    /// 合成指针设备后端（Win10 1803+）。
    struct SyntheticSink {
        /// 句柄按整数存：裸指针不是 Send，而注入器要能在线程之间移动。
        device: usize,
        inject: InjectSyntheticFn,
        destroy: DestroySyntheticFn,
    }

    impl TouchSink for SyntheticSink {
        fn deliver(&mut self, frame: &[PointerContact]) -> Result<(), InputError> {
            let infos: Vec<POINTER_TYPE_INFO> = frame
                .iter()
                .map(|c| POINTER_TYPE_INFO {
                    r#type: PT_TOUCH,
                    Anonymous: POINTER_TYPE_INFO_0 {
                        touchInfo: touch_info(c),
                    },
                })
                .collect();
            // SAFETY: infos 是本地有效切片，长度与 count 一致；设备由 open() 创建且未销毁。
            let device = self.device as *mut core::ffi::c_void;
            let ok = unsafe { (self.inject)(device, infos.as_ptr(), infos.len() as u32) };
            if ok == 0 {
                Err(platform_error("InjectSyntheticPointerInput"))
            } else {
                Ok(())
            }
        }
    }

    impl Drop for SyntheticSink {
        fn drop(&mut self) {
            // SAFETY: 只销毁本结构持有、且从未被别处销毁的设备。
            unsafe { (self.destroy)(self.device as *mut core::ffi::c_void) };
        }
    }

    /// 经典触摸注入后端（Win8+）。
    struct ClassicSink {
        inject: InjectTouchFn,
    }

    impl TouchSink for ClassicSink {
        fn deliver(&mut self, frame: &[PointerContact]) -> Result<(), InputError> {
            let contacts: Vec<POINTER_TOUCH_INFO> = frame.iter().map(touch_info).collect();
            // SAFETY: contacts 是本地有效切片，长度与 count 一致。
            let ok = unsafe { (self.inject)(contacts.len() as u32, contacts.as_ptr()) };
            if ok == 0 {
                Err(platform_error("InjectTouchInput"))
            } else {
                Ok(())
            }
        }
    }

    fn touch_info(c: &PointerContact) -> POINTER_TOUCH_INFO {
        let rx = c.radius_x.max(2) as i32;
        let ry = c.radius_y.max(2) as i32;
        let mut ti = POINTER_TOUCH_INFO::default();
        ti.pointerInfo.pointerType = PT_TOUCH;
        ti.pointerInfo.pointerId = u32::from(c.id);
        ti.pointerInfo.pointerFlags = POINTER_FLAGS(c.flags);
        ti.pointerInfo.ptPixelLocation = POINT { x: c.x, y: c.y };
        ti.pointerInfo.ptPixelLocationRaw = POINT { x: c.x, y: c.y };
        ti.touchMask = TOUCH_MASK_CONTACTAREA | TOUCH_MASK_PRESSURE;
        ti.rcContact = RECT {
            left: c.x - rx,
            top: c.y - ry,
            right: c.x + rx,
            bottom: c.y + ry,
        };
        ti.rcContactRaw = ti.rcContact;
        ti.pressure = TOUCH_PRESSURE;
        ti
    }

    fn platform_error(what: &str) -> InputError {
        // SAFETY: GetLastError 无参数、无副作用。
        let code = unsafe { GetLastError().0 };
        InputError::Platform(format!("{what} 失败（win32={code}）"))
    }

    /// 建一个能用的后端：合成指针设备优先，经典 API 兜底。
    pub(super) fn open() -> Option<(Box<dyn TouchSink>, &'static str)> {
        let api = user32_api();
        if let (Some(create), Some(inject), Some(destroy)) = (
            api.create_synthetic,
            api.inject_synthetic,
            api.destroy_synthetic,
        ) {
            // SAFETY: 参数是枚举常量与触点上限，无外部指针。
            let device = unsafe {
                create(
                    PT_TOUCH.0,
                    MAX_TOUCH_POINTS as u32,
                    windows::Win32::UI::Controls::POINTER_FEEDBACK_DEFAULT.0 as u32,
                )
            };
            if !device.is_null() {
                return Some((
                    Box::new(SyntheticSink {
                        device: device as usize,
                        inject,
                        destroy,
                    }),
                    "touch-synthetic",
                ));
            }
        }
        if let (Some(init), Some(inject)) = (api.init_touch, api.inject_touch) {
            // SAFETY: 无指针参数，只设置注入上限与反馈模式。
            let ok = unsafe {
                init(
                    MAX_TOUCH_POINTS as u32,
                    windows::Win32::UI::Input::Pointer::TOUCH_FEEDBACK_DEFAULT.0,
                )
            };
            if ok != 0 {
                return Some((Box::new(ClassicSink { inject }), "touch-classic"));
            }
        }
        None
    }
}

#[cfg(windows)]
impl TouchInjector {
    /// 建一个能用的触摸注入器：合成指针设备优先，经典 API 兜底。
    pub fn new() -> Result<Self, InputError> {
        let screen = crate::win::screen_metrics()?;
        match imp::open() {
            Some((sink, backend)) => Ok(Self {
                planner: TouchPlanner::new(screen),
                sink,
                backend,
            }),
            None => Err(InputError::Unsupported(
                "系统没有可用的触摸注入 API（需 Windows 8+ 的 InitializeTouchInjection，或 Windows 10 1803+ 的 CreateSyntheticPointerDevice）",
            )),
        }
    }
}

#[cfg(not(windows))]
impl TouchInjector {
    pub fn new() -> Result<Self, InputError> {
        Err(InputError::Unsupported("当前平台没有触摸注入实现"))
    }
}
#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use hrafnspan_proto::{InputEvent, TouchPhase};

    use super::*;

    /// 记录型 sink：只收集帧，不碰输入栈（与本机有没有触摸硬件无关）。
    #[derive(Clone, Default)]
    struct MockSink(Arc<Mutex<Vec<Vec<PointerContact>>>>);

    impl TouchSink for MockSink {
        fn deliver(&mut self, frame: &[PointerContact]) -> Result<(), InputError> {
            self.0.lock().unwrap().push(frame.to_vec());
            Ok(())
        }
    }

    impl MockSink {
        fn frames(&self) -> Vec<Vec<PointerContact>> {
            self.0.lock().unwrap().clone()
        }
    }

    fn screen() -> VirtualScreen {
        VirtualScreen::new(0, 0, 1920, 1080).unwrap()
    }

    fn point(id: u8, x: i32, y: i32) -> TouchPoint {
        TouchPoint {
            id,
            x,
            y,
            radius_x: 3,
            radius_y: 4,
        }
    }

    fn touch(phase: TouchPhase, points: Vec<TouchPoint>) -> InputEvent {
        InputEvent::Touch { phase, points }
    }

    /// 建一个假后端注入器，返回句柄用来读帧。
    fn injector() -> (TouchInjector, MockSink) {
        let sink = MockSink::default();
        let inj = TouchInjector::with_sink(screen(), Box::new(sink.clone()));
        (inj, sink)
    }

    #[test]
    fn phase_flags_follow_windows_rules() {
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::Start, vec![point(0, 100, 200)]))
            .unwrap();
        inj.inject(&touch(TouchPhase::Move, vec![point(0, 150, 240)]))
            .unwrap();
        // 抬指允许不带坐标：协议就是这么定义的。
        inj.inject(&touch(TouchPhase::End, Vec::new())).unwrap();

        let frames = sink.frames();
        assert_eq!(frames.len(), 3, "Start/Move/End 各一帧");
        assert_eq!(
            frames[0][0].flags,
            FLAG_DOWN | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY,
            "按下必须是 DOWN|INRANGE|INCONTACT"
        );
        assert_eq!(
            frames[1][0].flags,
            FLAG_UPDATE | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY,
            "移动必须是 UPDATE|INRANGE|INCONTACT"
        );
        assert_eq!(
            frames[2][0].flags,
            FLAG_UP | FLAG_INRANGE | FLAG_PRIMARY,
            "抬起必须是 UP|INRANGE|PRIMARY"
        );
    }

    #[test]
    fn cancel_is_an_up_with_cancel_flag() {
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::Start, vec![point(0, 10, 10)]))
            .unwrap();
        inj.inject(&touch(TouchPhase::Cancel, Vec::new())).unwrap();
        let frames = sink.frames();
        let last = frames.last().unwrap();
        assert_eq!(last.len(), 1);
        assert!(last[0].flags & FLAG_CANCELED != 0, "取消要带 CANCELED 位");
        assert!(last[0].flags & FLAG_UP != 0, "CANCELED 也要以 UP 收尾");
    }

    #[test]
    fn coordinates_are_clamped_to_the_screen() {
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::Start, vec![point(0, -500, 5000)]))
            .unwrap();
        let c = sink.frames()[0][0];
        assert_eq!((c.x, c.y), (0, 1079), "越界坐标必须夹回桌面内");
    }

    #[test]
    fn more_than_ten_contacts_is_rejected() {
        let (mut inj, _sink) = injector();
        let points: Vec<TouchPoint> = (0..=MAX_TOUCH_POINTS as u8)
            .map(|i| point(i, i as i32, 50))
            .collect();
        assert_eq!(points.len(), MAX_TOUCH_POINTS + 1);
        assert!(
            inj.inject(&touch(TouchPhase::Start, points)).is_err(),
            "超过上限要明确报错，不能截断后当成成功"
        );
    }

    #[test]
    fn ten_contacts_fit_in_one_frame() {
        let (mut inj, sink) = injector();
        let points: Vec<TouchPoint> = (0..MAX_TOUCH_POINTS as u8)
            .map(|i| point(i, 100 + i as i32 * 10, 200))
            .collect();
        inj.inject(&touch(TouchPhase::Start, points)).unwrap();
        assert_eq!(sink.frames()[0].len(), MAX_TOUCH_POINTS);
    }

    #[test]
    fn end_reuses_the_last_injected_position() {
        // 系统要求 UP 与上一帧 UPDATE 坐标一致，否则整帧 E_INVALIDARG。
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::Start, vec![point(0, 10, 20)]))
            .unwrap();
        inj.inject(&touch(TouchPhase::Move, vec![point(0, 500, 400)]))
            .unwrap();
        inj.inject(&touch(TouchPhase::End, vec![point(0, 999, 999)]))
            .unwrap();
        let last = sink.frames().pop().unwrap();
        assert_eq!((last[0].x, last[0].y), (500, 400));
    }

    #[test]
    fn second_finger_lands_as_down() {
        // 真实多指是逐个落下的：新手指 DOWN，已在接触的 UPDATE。
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::Start, vec![point(0, 100, 100)]))
            .unwrap();
        inj.inject(&touch(
            TouchPhase::Move,
            vec![point(0, 110, 100), point(1, 300, 100)],
        ))
        .unwrap();
        let frame = sink.frames().pop().unwrap();
        assert_eq!(frame.len(), 2);
        assert_eq!(
            frame[0].flags & (FLAG_DOWN | FLAG_UPDATE),
            FLAG_UPDATE,
            "已在接触的触点走 UPDATE"
        );
        assert_eq!(
            frame[1].flags & (FLAG_DOWN | FLAG_UPDATE),
            FLAG_DOWN,
            "中途落下的触点必须走 DOWN"
        );
    }

    #[test]
    fn only_one_contact_is_primary() {
        let (mut inj, sink) = injector();
        let points: Vec<TouchPoint> = (0..3).map(|i| point(i, 100 * i as i32 + 10, 50)).collect();
        inj.inject(&touch(TouchPhase::Start, points)).unwrap();
        let frame = sink.frames().pop().unwrap();
        assert_eq!(
            frame.iter().filter(|c| c.flags & FLAG_PRIMARY != 0).count(),
            1,
            "一帧只能有一个主触点"
        );
    }

    #[test]
    fn duplicate_end_is_a_no_op() {
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::End, Vec::new())).unwrap();
        assert!(sink.frames().is_empty(), "没有接触时抬指不该发帧");
    }

    #[test]
    fn independent_finger_transitions_keep_other_contacts_active() {
        let (mut inj, sink) = injector();
        inj.inject(&touch(TouchPhase::Start, vec![point(0, 10, 10)]))
            .unwrap();
        inj.inject(&touch(TouchPhase::Start, vec![point(1, 30, 30)]))
            .unwrap();
        inj.inject(&touch(TouchPhase::End, vec![point(1, 30, 30)]))
            .unwrap();
        let frames = sink.frames();
        assert_eq!(frames.len(), 3);
        assert!(frames[1]
            .iter()
            .any(|p| p.id == 0 && p.flags & FLAG_UPDATE != 0));
        assert!(frames[1]
            .iter()
            .any(|p| p.id == 1 && p.flags & FLAG_DOWN != 0));
        assert!(frames[2]
            .iter()
            .any(|p| p.id == 0 && p.flags & FLAG_UPDATE != 0));
        assert!(frames[2]
            .iter()
            .any(|p| p.id == 1 && p.flags & FLAG_UP != 0));
    }

    #[test]
    fn unavailable_injector_returns_unsupported() {
        // 「建不起来」必须表现为错误，而不是静默成功。
        let mut inj = TouchInjector::unavailable("user32 缺少 CreateSyntheticPointerDevice");
        let err = inj
            .inject(&touch(TouchPhase::Start, vec![point(0, 1, 1)]))
            .unwrap_err();
        assert!(matches!(err, InputError::Unsupported(_)));
    }

    #[test]
    fn non_touch_events_are_rejected() {
        let (mut inj, _sink) = injector();
        assert!(inj.inject(&InputEvent::MouseMove { x: 1, y: 2 }).is_err());
    }
}
