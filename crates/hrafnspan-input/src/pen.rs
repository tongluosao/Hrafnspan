//! Windows Ink 手写笔注入（合成指针设备 PT_PEN）。
//!
//! 经典触摸接口只能产生 PT_TOUCH，笔的压感/倾斜/旋转/橡皮擦必须走 CreateSyntheticPointerDevice(PT_PEN, 1)，
//! 且 maxCount 必须是 1（大于 1 创建失败）。
//! 协议的 pen flags 位（ERASER=1 / BARREL=2 / INVERTED=4）与 Win32 的 PEN_FLAG_*（BARREL=1 / INVERTED=2 / ERASER=4）
//! 数值不同，必须显式映射，否则「用橡皮擦」会变成「按住笔杆键」。
//! 老系统没有 CreateSyntheticPointerDevice 时构造返回 Unsupported，agent 不声明 CAP_PEN，控制端退回鼠标。

use crate::{Injector, InputError, VirtualScreen};

/// 笔的一帧注入参数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PenContact {
    pub x: i32,
    pub y: i32,
    /// 0..=1024，直接给 POINTER_PEN_INFO.pressure。
    pub pressure: u32,
    /// 0..=359。
    pub rotation: u32,
    /// -90..=90。
    pub tilt_x: i32,
    pub tilt_y: i32,
    /// Win32 PEN_FLAG_*（不是协议的位）。
    pub pen_flags: u32,
    /// Win32 POINTER_FLAG_*。
    pub flags: u32,
}

/// 一次笔事件里与坐标无关的属性。
/// 打包成一个结构是为了让 plan() 的参数不至于一长串：属性几乎总是一起出现；分开传容易错位（压力与旋转都是整数，传反了编译期发现不了）。
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PenProps {
    pub pressure: u16,
    pub rotation: u16,
    pub tilt_x: i16,
    pub tilt_y: i16,
    pub flags: u8,
}

// POINTER_FLAG_*（winuser.h）：与 touch.rs 用的是同一组位，plan 里只读不写系统状态。
const FLAG_INRANGE: u32 = 0x0002;
const FLAG_INCONTACT: u32 = 0x0004;
const FLAG_PRIMARY: u32 = 0x2000;
const FLAG_CANCELED: u32 = 0x8000;
const FLAG_DOWN: u32 = 0x0001_0000;
const FLAG_UPDATE: u32 = 0x0002_0000;
const FLAG_UP: u32 = 0x0004_0000;

// PEN_FLAG_*（winuser.h）。注意与协议的 PEN_FLAG_* 数值不同，见模块注释。
const WIN_PEN_FLAG_BARREL: u32 = 0x0001;
const WIN_PEN_FLAG_INVERTED: u32 = 0x0002;
const WIN_PEN_FLAG_ERASER: u32 = 0x0004;

/// 把协议的笔标志翻成 Win32 的 PEN_FLAG_*。
pub(crate) fn pen_flags_to_win(flags: u8) -> u32 {
    let mut out = 0;
    if flags & hrafnspan_proto::PEN_FLAG_ERASER != 0 {
        out |= WIN_PEN_FLAG_ERASER;
    }
    if flags & hrafnspan_proto::PEN_FLAG_BARREL != 0 {
        out |= WIN_PEN_FLAG_BARREL;
    }
    if flags & hrafnspan_proto::PEN_FLAG_INVERTED != 0 {
        out |= WIN_PEN_FLAG_INVERTED;
    }
    out
}

/// 笔的手势组帧器：Down/Move/Up/Cancel → 每帧一个 PenContact。
/// 记住最后位置的理由和触摸一样：Windows 要求 UP 帧坐标与上一帧一致，而抬笔瞬间的抖动坐标对我们毫无意义。
pub(crate) struct PenPlanner {
    screen: VirtualScreen,
    /// 笔是否还在接触中，以及最后注入的位置。
    last: Option<(i32, i32)>,
}

impl PenPlanner {
    pub(crate) fn new(screen: VirtualScreen) -> Self {
        Self { screen, last: None }
    }

    /// 规划一帧；返回 None 表示没有需要提交的东西（例如没有 Down 就收到 Up）。
    pub(crate) fn plan(
        &mut self,
        phase: hrafnspan_proto::PenPhase,
        x: i32,
        y: i32,
        props: PenProps,
    ) -> Option<PenContact> {
        use hrafnspan_proto::PenPhase;
        let PenProps {
            pressure,
            rotation,
            tilt_x,
            tilt_y,
            flags,
        } = props;
        let (cx, cy) = self.screen.clamp(x, y);
        let base = |x: i32, y: i32, pointer_flags: u32| PenContact {
            x,
            y,
            // 压力与角度在这里再夹一次：协议校验挡的是越界输入，这里挡的是
            // 「将来协议放宽了范围、系统却只认 0..=1024」的兼容问题。
            pressure: u32::from(pressure).min(1024),
            rotation: u32::from(rotation) % 360,
            tilt_x: i32::from(tilt_x).clamp(-90, 90),
            tilt_y: i32::from(tilt_y).clamp(-90, 90),
            pen_flags: pen_flags_to_win(flags),
            flags: pointer_flags,
        };
        match phase {
            PenPhase::Down => {
                self.last = Some((cx, cy));
                Some(base(
                    cx,
                    cy,
                    FLAG_DOWN | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY,
                ))
            }
            PenPhase::Move => match self.last {
                Some(_) => {
                    self.last = Some((cx, cy));
                    Some(base(
                        cx,
                        cy,
                        FLAG_UPDATE | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY,
                    ))
                }
                // 没收到 Down 先来 Move：当成第一次落笔，否则整条笔画都发不出去。
                None => {
                    self.last = Some((cx, cy));
                    Some(base(
                        cx,
                        cy,
                        FLAG_DOWN | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY,
                    ))
                }
            },
            PenPhase::Up | PenPhase::Cancel => {
                let (lx, ly) = self.last.take()?;
                let mut c = base(
                    lx,
                    ly,
                    FLAG_UP
                        | FLAG_INRANGE
                        | FLAG_PRIMARY
                        | if phase == PenPhase::Cancel {
                            FLAG_CANCELED
                        } else {
                            0
                        },
                );
                // 抬笔帧的笔属性用最后一帧的坐标，压力归零：应用据此结束这一笔。
                c.pressure = 0;
                Some(c)
            }
        }
    }
}

/// 真正提交一帧的系统后端。
pub(crate) trait PenSink: Send {
    fn deliver(&mut self, contact: &PenContact) -> Result<(), InputError>;
}

/// 手写笔注入器。
pub struct PenInjector {
    planner: PenPlanner,
    sink: Box<dyn PenSink>,
    backend: &'static str,
}

impl PenInjector {
    #[cfg(windows)]
    pub(crate) fn refresh_screen(&mut self) -> Result<(), InputError> {
        let screen = crate::win::screen_metrics()?;
        if self.planner.screen != screen {
            self.planner = PenPlanner::new(screen);
        }
        Ok(())
    }

    /// 明确不可用的注入器：调用时返回 Unsupported（老系统没有 PT_PEN 合成设备）。
    /// 只用于测试：生产路径下 agent 建不起来就不声明 CAP_PEN，控制端不会发笔事件。
    #[cfg(test)]
    pub(crate) fn unavailable(reason: &'static str) -> Self {
        Self {
            planner: PenPlanner::new(VirtualScreen {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }),
            sink: Box::new(UnavailablePenSink(reason)),
            backend: "pen-unavailable",
        }
    }

    #[cfg(test)]
    fn with_sink(screen: VirtualScreen, sink: Box<dyn PenSink>) -> Self {
        Self {
            planner: PenPlanner::new(screen),
            sink,
            backend: "pen-test",
        }
    }

    pub fn backend(&self) -> &'static str {
        self.backend
    }
}

impl Injector for PenInjector {
    fn inject(&mut self, event: &hrafnspan_proto::InputEvent) -> Result<(), InputError> {
        let hrafnspan_proto::InputEvent::Pen {
            phase,
            x,
            y,
            pressure,
            tilt_x,
            tilt_y,
            rotation,
            flags,
        } = event
        else {
            return Err(InputError::Invalid("PenInjector 只接受 Pen 事件".into()));
        };
        crate::validate(event)?;
        let props = PenProps {
            pressure: *pressure,
            rotation: *rotation,
            tilt_x: *tilt_x,
            tilt_y: *tilt_y,
            flags: *flags,
        };
        if let Some(c) = self.planner.plan(*phase, *x, *y, props) {
            self.sink.deliver(&c)?;
        }
        Ok(())
    }

    fn name(&self) -> &'static str {
        self.backend
    }
}

#[cfg(test)]
struct UnavailablePenSink(&'static str);

#[cfg(test)]
impl PenSink for UnavailablePenSink {
    fn deliver(&mut self, _contact: &PenContact) -> Result<(), InputError> {
        Err(InputError::Unsupported(self.0))
    }
}

/// Windows 平台实现：动态解析 user32 的合成指针设备导出。
/// 与 touch.rs 各自解析自己用到的导出：依赖集合不同，共享会让「缺一个笔导出」连带影响触摸侧的判定。
#[cfg(windows)]
mod imp {
    use std::sync::OnceLock;

    use windows::Win32::Foundation::{GetLastError, HMODULE, POINT};
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::UI::Controls::{POINTER_TYPE_INFO, POINTER_TYPE_INFO_0};
    use windows::Win32::UI::Input::Pointer::{POINTER_FLAGS, POINTER_PEN_INFO};
    use windows::Win32::UI::WindowsAndMessaging::{
        PEN_MASK_PRESSURE, PEN_MASK_ROTATION, PEN_MASK_TILT_X, PEN_MASK_TILT_Y, PT_PEN,
    };

    use super::{PenContact, PenSink};
    use crate::InputError;

    type RawFn = unsafe extern "system" fn() -> isize;
    pub(super) type CreateSyntheticFn =
        unsafe extern "system" fn(i32, u32, u32) -> *mut core::ffi::c_void;
    pub(super) type InjectSyntheticFn =
        unsafe extern "system" fn(*mut core::ffi::c_void, *const POINTER_TYPE_INFO, u32) -> i32;
    pub(super) type DestroySyntheticFn = unsafe extern "system" fn(*mut core::ffi::c_void);

    struct Api {
        create: Option<CreateSyntheticFn>,
        inject: Option<InjectSyntheticFn>,
        destroy: Option<DestroySyntheticFn>,
    }

    fn api() -> &'static Api {
        static API: OnceLock<Api> = OnceLock::new();
        API.get_or_init(|| {
            // SAFETY: 只加载模块并读导出表（user32 在任何 GUI 进程里都已加载）。
            let module = unsafe { LoadLibraryW(windows::core::w!("user32.dll")) }.ok();
            let resolve = |h: Option<HMODULE>, name: windows::core::PCSTR| -> Option<RawFn> {
                let h = h?;
                unsafe { GetProcAddress(h, name) }
            };
            // SAFETY: 函数指针签名与 winuser.h 一致（标量 + 指针/句柄）。
            Api {
                create: resolve(module, windows::core::s!("CreateSyntheticPointerDevice"))
                    .map(|p| unsafe { std::mem::transmute::<RawFn, CreateSyntheticFn>(p) }),
                inject: resolve(module, windows::core::s!("InjectSyntheticPointerInput"))
                    .map(|p| unsafe { std::mem::transmute::<RawFn, InjectSyntheticFn>(p) }),
                destroy: resolve(module, windows::core::s!("DestroySyntheticPointerDevice"))
                    .map(|p| unsafe { std::mem::transmute::<RawFn, DestroySyntheticFn>(p) }),
            }
        })
    }

    struct PenSyntheticSink {
        /// 句柄按整数存：裸指针不是 Send。
        device: usize,
        inject: InjectSyntheticFn,
        destroy: DestroySyntheticFn,
    }

    impl PenSink for PenSyntheticSink {
        fn deliver(&mut self, c: &PenContact) -> Result<(), InputError> {
            let frames = [POINTER_TYPE_INFO {
                r#type: PT_PEN,
                Anonymous: POINTER_TYPE_INFO_0 {
                    penInfo: pen_info(c),
                },
            }];
            let device = self.device as *mut core::ffi::c_void;
            // SAFETY: frames 是本地有效数组，count=1 与长度一致；设备由 open() 创建。
            let ok = unsafe { (self.inject)(device, frames.as_ptr(), 1) };
            if ok == 0 {
                // SAFETY: GetLastError 无参数、无副作用。
                let code = unsafe { GetLastError().0 };
                Err(InputError::Platform(format!(
                    "InjectSyntheticPointerInput(PT_PEN) 失败（win32={code}）"
                )))
            } else {
                Ok(())
            }
        }
    }

    impl Drop for PenSyntheticSink {
        fn drop(&mut self) {
            // SAFETY: 只销毁本结构持有的设备。
            unsafe { (self.destroy)(self.device as *mut core::ffi::c_void) };
        }
    }

    fn pen_info(c: &PenContact) -> POINTER_PEN_INFO {
        let mut pi = POINTER_PEN_INFO::default();
        pi.pointerInfo.pointerType = PT_PEN;
        pi.pointerInfo.pointerFlags = POINTER_FLAGS(c.flags);
        pi.pointerInfo.ptPixelLocation = POINT { x: c.x, y: c.y };
        pi.pointerInfo.ptPixelLocationRaw = POINT { x: c.x, y: c.y };
        // 没声明的分量系统会用默认值，声明的才会真的送到应用。
        pi.penMask = PEN_MASK_PRESSURE | PEN_MASK_ROTATION | PEN_MASK_TILT_X | PEN_MASK_TILT_Y;
        pi.penFlags = c.pen_flags;
        pi.pressure = c.pressure;
        pi.rotation = c.rotation;
        pi.tiltX = c.tilt_x;
        pi.tiltY = c.tilt_y;
        pi
    }

    /// 建一个 PT_PEN 合成设备。maxCount 必须是 1：大于 1 时创建失败。
    pub(super) fn open() -> Option<(Box<dyn PenSink>, &'static str)> {
        let api = api();
        let (Some(create), Some(inject), Some(destroy)) = (api.create, api.inject, api.destroy)
        else {
            return None;
        };
        // SAFETY: 参数是枚举常量与固定上限，无外部指针。
        let device = unsafe {
            create(
                PT_PEN.0,
                1,
                windows::Win32::UI::Controls::POINTER_FEEDBACK_DEFAULT.0 as u32,
            )
        };
        if device.is_null() {
            return None;
        }
        Some((
            Box::new(PenSyntheticSink {
                device: device as usize,
                inject,
                destroy,
            }),
            "pen-synthetic",
        ))
    }
}

#[cfg(windows)]
impl PenInjector {
    /// 建一个手写笔注入器：只有 PT_PEN 合成设备一条路。
    pub fn new() -> Result<Self, InputError> {
        let screen = crate::win::screen_metrics()?;
        match imp::open() {
            Some((sink, backend)) => Ok(Self {
                planner: PenPlanner::new(screen),
                sink,
                backend,
            }),
            None => Err(InputError::Unsupported(
                "系统没有可用的手写笔注入 API（需 Windows 10 1803+ 的 CreateSyntheticPointerDevice(PT_PEN)）",
            )),
        }
    }
}

#[cfg(not(windows))]
impl PenInjector {
    pub fn new() -> Result<Self, InputError> {
        Err(InputError::Unsupported("当前平台没有手写笔注入实现"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use hrafnspan_proto::{InputEvent, PenPhase};

    use super::*;

    #[derive(Clone, Default)]
    struct MockSink(Arc<Mutex<Vec<PenContact>>>);

    impl PenSink for MockSink {
        fn deliver(&mut self, contact: &PenContact) -> Result<(), InputError> {
            self.0.lock().unwrap().push(*contact);
            Ok(())
        }
    }

    impl MockSink {
        fn frames(&self) -> Vec<PenContact> {
            self.0.lock().unwrap().clone()
        }
    }

    fn screen() -> VirtualScreen {
        VirtualScreen::new(0, 0, 1920, 1080).unwrap()
    }

    fn injector() -> (PenInjector, MockSink) {
        let sink = MockSink::default();
        let inj = PenInjector::with_sink(screen(), Box::new(sink.clone()));
        (inj, sink)
    }

    fn pen(phase: PenPhase, x: i32, y: i32, pressure: u16, flags: u8) -> InputEvent {
        InputEvent::Pen {
            phase,
            x,
            y,
            pressure,
            tilt_x: 10,
            tilt_y: -20,
            rotation: 45,
            flags,
        }
    }

    #[test]
    fn down_move_up_follow_windows_rules() {
        let (mut inj, sink) = injector();
        inj.inject(&pen(PenPhase::Down, 100, 100, 200, 0)).unwrap();
        inj.inject(&pen(PenPhase::Move, 120, 130, 500, 0)).unwrap();
        inj.inject(&pen(PenPhase::Up, 130, 140, 0, 0)).unwrap();
        let f = sink.frames();
        assert_eq!(f.len(), 3);
        assert_eq!(
            f[0].flags,
            FLAG_DOWN | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY
        );
        assert_eq!(
            f[1].flags,
            FLAG_UPDATE | FLAG_INRANGE | FLAG_INCONTACT | FLAG_PRIMARY
        );
        assert_eq!(f[2].flags, FLAG_UP | FLAG_INRANGE | FLAG_PRIMARY);
        assert_eq!(f[2].pressure, 0, "抬笔帧压力归零");
    }

    #[test]
    fn up_reuses_the_last_injected_position() {
        let (mut inj, sink) = injector();
        inj.inject(&pen(PenPhase::Down, 100, 100, 200, 0)).unwrap();
        inj.inject(&pen(PenPhase::Move, 300, 200, 800, 0)).unwrap();
        // 抬笔时的抖动坐标不能改变 UP 帧位置（系统会整帧拒绝）。
        inj.inject(&pen(PenPhase::Up, 999, 999, 0, 0)).unwrap();
        let last = sink.frames().pop().unwrap();
        assert_eq!((last.x, last.y), (300, 200));
    }

    #[test]
    fn up_without_down_is_a_no_op() {
        let (mut inj, sink) = injector();
        inj.inject(&pen(PenPhase::Up, 10, 10, 0, 0)).unwrap();
        assert!(sink.frames().is_empty(), "没有落笔就不该发 UP");
    }

    #[test]
    fn move_without_down_starts_the_stroke() {
        // 控制端中途接上（或丢了 Down）时，整条笔画不该被丢掉。
        let (mut inj, sink) = injector();
        inj.inject(&pen(PenPhase::Move, 50, 60, 300, 0)).unwrap();
        let f = sink.frames();
        assert_eq!(f.len(), 1);
        assert!(f[0].flags & FLAG_DOWN != 0);
    }

    #[test]
    fn eraser_flag_is_mapped_to_the_windows_bit() {
        // 协议 ERASER=1，Win32 ERASER=4：映射错了就变成按侧键。
        assert_eq!(pen_flags_to_win(hrafnspan_proto::PEN_FLAG_ERASER), 4);
        assert_eq!(pen_flags_to_win(hrafnspan_proto::PEN_FLAG_BARREL), 1);
        assert_eq!(pen_flags_to_win(hrafnspan_proto::PEN_FLAG_INVERTED), 2);
        assert_eq!(
            pen_flags_to_win(hrafnspan_proto::PEN_FLAG_ERASER | hrafnspan_proto::PEN_FLAG_BARREL),
            5
        );
        assert_eq!(pen_flags_to_win(0), 0);
    }

    #[test]
    fn angles_are_clamped_and_rotation_wraps() {
        let mut planner = PenPlanner::new(screen());
        let c = planner
            .plan(
                PenPhase::Down,
                10,
                10,
                PenProps {
                    pressure: 1024,
                    rotation: 720,
                    tilt_x: 200,
                    tilt_y: -200,
                    flags: 0,
                },
            )
            .unwrap();
        assert_eq!(c.rotation, 0, "720 度折回 0");
        assert_eq!((c.tilt_x, c.tilt_y), (90, -90));
        assert_eq!(c.pressure, 1024);
    }

    #[test]
    fn coordinates_are_clamped_to_the_screen() {
        let mut planner = PenPlanner::new(screen());
        let c = planner
            .plan(
                PenPhase::Down,
                -10,
                5000,
                PenProps {
                    pressure: 100,
                    ..PenProps::default()
                },
            )
            .unwrap();
        assert_eq!((c.x, c.y), (0, 1079));
    }

    #[test]
    fn cancel_sets_the_canceled_flag() {
        let (mut inj, sink) = injector();
        inj.inject(&pen(PenPhase::Down, 10, 10, 100, 0)).unwrap();
        inj.inject(&pen(PenPhase::Cancel, 10, 10, 0, 0)).unwrap();
        let last = sink.frames().pop().unwrap();
        assert!(last.flags & FLAG_CANCELED != 0);
        assert!(last.flags & FLAG_UP != 0);
    }

    #[test]
    fn unavailable_injector_returns_unsupported() {
        let mut inj = PenInjector::unavailable("user32 缺少 CreateSyntheticPointerDevice");
        let err = inj.inject(&pen(PenPhase::Down, 1, 1, 1, 0)).unwrap_err();
        assert!(matches!(err, InputError::Unsupported(_)));
    }

    #[test]
    fn non_pen_events_are_rejected() {
        let (mut inj, _sink) = injector();
        assert!(inj.inject(&InputEvent::MouseMove { x: 1, y: 2 }).is_err());
    }
}
