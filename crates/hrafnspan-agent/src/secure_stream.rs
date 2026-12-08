//! 安全桌面串流：SYSTEM 助手（hrafnspan-elevate）经只读共享内存交来画面，输入走命名管道。
//! 包装成 Capture 透传进既有编码链路；UAC 提示与登录界面在 Winlogon 桌面上，用户会话采不到。

#![allow(dead_code)]

use std::collections::HashSet;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use hrafnspan_capture::{Capture, CaptureError, FrameData};
use hrafnspan_proto::InputEvent;

use hrafnspan_elevate::ctl::{CtlClient, Input, Msg, Reply};
use hrafnspan_elevate::episode;
use hrafnspan_elevate::shm::{Frame, FrameReader};

/// 探测助手是否出现的间隔。
///
const PROBE_INTERVAL: Duration = Duration::from_millis(100);

/// 连续多久取不到新帧就认为这批画面结束。
///
/// 助手每帧都会推进 frame_id；20 fps 下 1 秒就是 20 帧。取 1.5 秒是为了容忍
/// 一次 UAC 弹窗的静止（桌面没变化时助手仍然写帧，所以这里比的是 frame_id 而不是像素）。
const STALE_AFTER: Duration = Duration::from_millis(1500);

/// 当前进程所在会话号：写进共享内存与控制管道名字，便于排查多用户登录时的命名冲突。
pub fn current_session() -> u32 {
    #[cfg(windows)]
    {
        use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
        let mut session = 0u32;
        // SAFETY: 只传本进程 PID 与一个栈上 u32 指针，失败时保持 0。
        if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) }.is_ok() {
            return session;
        }
        0
    }
    #[cfg(not(windows))]
    {
        0
    }
}

/// 助手出现/消失时给控制端的一条通告。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transition {
    /// 开始串流安全桌面（宽、高、是否真的在安全桌面上）。
    Entered {
        width: u32,
        height: u32,
        secure: bool,
    },
    /// 安全桌面结束，画面回到普通桌面采集。
    Left,
    /// 串流过程中失败（原因直接给人看）。
    Failed(String),
}

impl Transition {
    /// 给控制端的一句话。用通告通道而不是新消息：老控制端不认识新消息会断连。
    pub fn notice_text(&self) -> String {
        match self {
            Self::Entered {
                width,
                height,
                secure,
            } => format!(
                "{}已接管：{}x{}（Ctrl+Alt+Del 可发送安全注意序列）",
                if *secure { "安全桌面" } else { "桌面" },
                width,
                height
            ),
            Self::Left => "安全桌面已结束，画面回到本机桌面".to_string(),
            Self::Failed(why) => format!("安全桌面串流失败：{why}"),
        }
    }
}

/// 安全桌面串流的本端状态。
struct Bridge {
    reader: FrameReader,
    first_frame: Option<Frame>,
    ctl: Option<CtlClient>,
    pending_ctl: Option<mpsc::Receiver<anyhow::Result<CtlClient>>>,
    nonce: u64,
}

/// 安全桌面画面源（采集线程与输入分发共用一个实例，外面套 Arc Mutex）。
pub struct SecureDesktop {
    session: u32,
    /// 策略开关（--secure-desktop on|off）。关闭时连探测都不做：
    /// 企业策略要求"安全桌面完全不串流"，日志里也不该出现反复的失败告警。
    enabled: bool,
    bridge: Option<Bridge>,
    /// 上一次探测助手的时间。
    last_probe: Instant,
    /// 上一次观测到新帧的时间（frame_id 变化才算）。
    last_frame_at: Instant,
    last_frame_id: u64,
    /// 当前画面尺寸（助手写进共享内存头里的值）。
    size: (u32, u32),
    /// 已经按下的键，用于退出时统一放开：安全桌面里 Ctrl 卡住会让人连密码都打不进去。
    pressed: HashSet<u16>,
    /// Ctrl / Alt / Delete 是否各自按下，用来识别安全注意序列。
    ctrl: bool,
    alt: bool,
    del: bool,
    /// 待上报的状态变化（采集线程取走后转成通告）。
    pending: Option<Transition>,
    /// 最近一次失败原因，只在跨越失败边界时上报一次。
    last_error: Option<String>,
    /// 当前 episode 第一次被看到的时间：服务先写 episode.json 再派生助手，
    /// 助手建共享内存需要 1-2 秒；这段时间内的"还没建段"不是故障，不该报给用户。
    seen_nonce: Option<u64>,
    seen_at: Instant,
    /// 输入序号：助手用它给 Ack 编号，方便确认「这条真的被处理了」。
    seq: u32,
}

impl SecureDesktop {
    pub fn new(session: u32, enabled: bool) -> Self {
        Self {
            session,
            enabled,
            bridge: None,
            // 立刻允许第一次探测：会话刚建立就该知道服务在不在。
            last_probe: Instant::now() - PROBE_INTERVAL,
            last_frame_at: Instant::now(),
            last_frame_id: 0,
            size: (0, 0),
            pressed: HashSet::new(),
            ctrl: false,
            alt: false,
            del: false,
            pending: None,
            last_error: None,
            seen_nonce: None,
            seen_at: Instant::now(),
            seq: 0,
        }
    }

    /// 现在是否由安全桌面供帧。
    pub fn active(&self) -> bool {
        self.bridge.is_some()
    }

    /// 当前画面尺寸；未接管时返回 None（采集线程据此决定要不要换编码器尺寸）。
    pub fn size(&self) -> Option<(u32, u32)> {
        self.bridge.as_ref().map(|_| self.size)
    }

    /// 取走一条待上报的状态变化。
    pub fn take_transition(&mut self) -> Option<Transition> {
        self.pending.take()
    }

    /// 定期探测助手：出现了就连上，消失了就退回普通采集。
    /// 由采集线程每帧调用（内部按 PROBE_INTERVAL 节流），这样没有输入事件也能发现 UAC 出现。
    pub fn maintain(&mut self) {
        if !self.enabled {
            return;
        }
        if let Some(bridge) = self.bridge.as_mut() {
            match bridge.pending_ctl.as_ref().map(mpsc::Receiver::try_recv) {
                Some(Ok(result)) => {
                    bridge.pending_ctl = None;
                    match result {
                        Ok(ctl) => bridge.ctl = Some(ctl),
                        Err(err) => tracing::warn!(%err, "安全桌面输入管道未就绪"),
                    }
                }
                Some(Err(mpsc::TryRecvError::Disconnected)) => bridge.pending_ctl = None,
                _ => {}
            }
        }
        let now = Instant::now();
        if now.duration_since(self.last_probe) < PROBE_INTERVAL {
            // 已接管时顺带检查画面是否还在推进，避免助手崩了而我们一直播最后一帧。
            self.check_stale(now);
            return;
        }
        self.last_probe = now;
        let out_dir = hrafnspan_elevate::feed::out_dir();
        match episode::current(&out_dir, self.session) {
            Some(info) => {
                if self.bridge.as_ref().is_some_and(|b| b.nonce == info.nonce) {
                    self.check_stale(now);
                    return;
                }
                if self.seen_nonce != Some(info.nonce) {
                    self.seen_nonce = Some(info.nonce);
                    self.seen_at = now;
                }
                // nonce 变了说明这是新的一次安全桌面（比如用户连点了两次 UAC）。
                self.close_bridge();
                match self.open_bridge(info.nonce) {
                    Ok(()) => {
                        self.last_error = None;
                        self.pending = Some(Transition::Entered {
                            width: self.size.0,
                            height: self.size.1,
                            secure: info.secure,
                        });
                        tracing::info!(
                            event = "secure_desktop_enter",
                            session = self.session,
                            nonce = info.nonce,
                            width = self.size.0,
                            height = self.size.1,
                            "安全桌面画面接入成功"
                        );
                    }
                    Err(e) => {
                        // 助手建段前的启动窗口：UAC 约 1 秒，锁屏要等输入桌面切到 Winlogon（可到 10 秒）；
                        // 这段时间静默重试，否则控制端会先闪一条「安全桌面串流失败」再恢复。
                        if self.seen_at.elapsed() >= Duration::from_secs(12) {
                            let why = format!("{e:#}");
                            self.report_failure(why);
                        }
                    }
                }
            }
            None => {
                if self.bridge.is_some() {
                    self.close_bridge();
                    self.pending = Some(Transition::Left);
                    tracing::info!(event = "secure_desktop_leave", "安全桌面结束，恢复本机采集");
                }
            }
        }
        self.check_stale(Instant::now());
    }

    fn check_stale(&mut self, now: Instant) {
        if self.bridge.is_none() {
            return;
        }
        if now.duration_since(self.last_frame_at) > STALE_AFTER {
            // 画面停了：可能是助手在切桌面时被系统挂住，也可能是助手进程死了而
            // 共享内存还没被回收。两种情况都退回本机采集，让用户至少能看到桌面。
            self.close_bridge();
            self.report_failure("安全桌面画面停止推进（1.5 秒没有新帧）".to_string());
        }
    }

    fn report_failure(&mut self, why: String) {
        if self.last_error.as_deref() == Some(why.as_str()) {
            return;
        }
        self.last_error = Some(why.clone());
        tracing::warn!(event = "secure_desktop_failed", error = %why, "安全桌面串流失败");
        self.pending = Some(Transition::Failed(why));
    }

    /// 下一条输入序号（按事件递增，回绕也无所谓：只用来配对 Ack）。
    fn next_seq(&mut self) -> u32 {
        self.seq = self.seq.wrapping_add(1);
        self.seq
    }

    fn open_bridge(&mut self, nonce: u64) -> anyhow::Result<()> {
        let mut reader = FrameReader::open(self.session, nonce)
            .map_err(|e| anyhow::anyhow!("打开安全桌面共享内存失败：{e}"))?;
        // 共享段可以先于首个可读帧出现。首帧就绪后才切换画面源和编码尺寸。
        let first_frame = reader
            .next(Duration::ZERO)
            .ok_or_else(|| anyhow::anyhow!("安全桌面首帧尚未就绪"))?;
        let size = (first_frame.width, first_frame.height);
        let session = self.session;
        let (tx, pending_ctl) = mpsc::channel();
        let pending_ctl = match std::thread::Builder::new()
            .name("secure-input-handshake".into())
            .spawn(move || {
                let result = (|| {
                    let ctl = CtlClient::connect(session, nonce, Duration::from_millis(800))?;
                    ctl.send(&Msg::Hello {
                        client_pid: std::process::id(),
                        client_exe: std::env::current_exe()?.display().to_string(),
                    })?;
                    if !matches!(
                        ctl.recv(Duration::from_millis(800))?,
                        Some(Reply::HelloAck {
                            session: actual_session,
                            nonce: actual_nonce,
                            ..
                        }) if actual_session == session && actual_nonce == nonce
                    ) {
                        anyhow::bail!("安全桌面输入管道握手未通过");
                    }
                    Ok(ctl)
                })();
                let _ = tx.send(result);
            }) {
            Ok(_) => Some(pending_ctl),
            Err(err) => {
                tracing::warn!(%err, "无法启动安全桌面输入管道握手线程");
                None
            }
        };
        self.size = size;
        self.last_frame_at = Instant::now();
        self.last_frame_id = 0;
        self.bridge = Some(Bridge {
            reader,
            first_frame: Some(first_frame),
            ctl: None,
            pending_ctl,
            nonce,
        });
        Ok(())
    }

    fn close_bridge(&mut self) {
        let seq = self.next_seq();
        if let Some(mut b) = self.bridge.take() {
            // 先放开按键再断：助手可能已经把注入失败当成错误，但放开是幂等的。
            let keys: Vec<u16> = self.pressed.drain().collect();
            if let Some(ctl) = b.ctl.as_mut() {
                if !keys.is_empty() {
                    let items: Vec<Input> = keys
                        .into_iter()
                        .map(|vk| Input::Key { vk, down: false })
                        .collect();
                    let _ = ctl.send(&Msg::Input { seq, items });
                }
                let _ = ctl.send(&Msg::Bye {});
            }
            self.ctrl = false;
            self.alt = false;
            self.del = false;
            self.size = (0, 0);
        }
    }

    /// 取一帧安全桌面画面。没有接管时返回 None（调用方退回本机采集）。
    ///
    /// 返回 (width, height, bgra, stride)。像素是 top-down BGRA，和 FrameData 的约定一致。
    pub fn next_frame(&mut self, timeout: Duration) -> Option<(u32, u32, Vec<u8>, usize)> {
        // 先只借用 bridge 取一帧，再回到 &mut self：排空应答要同时改 self 的字段。
        let bridge = self.bridge.as_mut()?;
        let frame = bridge
            .first_frame
            .take()
            .or_else(|| bridge.reader.next(timeout))?;
        if frame.frame_id != self.last_frame_id {
            self.last_frame_id = frame.frame_id;
            self.last_frame_at = Instant::now();
            self.size = (frame.width, frame.height);
        }
        self.drain_replies(4);
        Some((
            frame.width,
            frame.height,
            frame.pixels,
            frame.stride as usize,
        ))
    }

    /// 排空管道应答（Ack / Stats / Sas）：不读会填满 64 KiB 管道并阻塞助手写线程，表现为键鼠停摆；
    /// 只在刚发过事件或取到帧后调用。助手每帧一次 write_all，PeekNamedPipe 有数据即整帧。
    fn drain_replies(&mut self, max: usize) {
        let Some(b) = self.bridge.as_mut() else {
            return;
        };
        let Some(ctl) = b.ctl.as_mut() else {
            return;
        };
        for _ in 0..max {
            // 0 超时 = 只取已经到达的整帧，没数据立刻返回（见 ctl::Pipe::read_frame）。
            match ctl.recv(Duration::ZERO) {
                Ok(Some(Reply::Stats { .. })) | Ok(Some(Reply::Ack { .. })) => {}
                Ok(Some(Reply::Sas { ok, error })) => {
                    if ok {
                        tracing::info!(event = "secure_desktop_sas_ok", "安全注意序列已投递");
                    } else {
                        tracing::warn!(
                            event = "secure_desktop_sas_failed",
                            error = ?error,
                            "安全注意序列未生效"
                        );
                    }
                }
                Ok(Some(Reply::Bye {})) => {
                    tracing::info!(event = "secure_desktop_bye", "助手已结束本次画面");
                }
                Ok(Some(Reply::HelloAck { .. })) => {}
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(event = "secure_desktop_ctl_read_failed", error = %e);
                    break;
                }
            }
        }
    }

    /// 把一条输入事件转给助手。返回 true 表示已被安全桌面消费（不要再本地注入）。
    /// 不返回 Result：输入是尽力而为的旁路，失败证据在助手侧落日志，主链路只需知道吞掉还是走本地。
    pub fn handle_input(&mut self, ev: &InputEvent) -> bool {
        let seq = self.next_seq();
        if self.bridge.is_none() {
            return false;
        }
        // Ctrl+Alt+Del 不是普通按键：安全桌面只认内核投递的 SAS，普通注入在那里无效。
        // 这里识别「三个键都按下」的那一刻并转成 Sas 消息，其余按键照常转发。
        let mut items: Vec<Input> = Vec::new();
        let mut sas = false;
        match ev {
            InputEvent::KeyDown { vk, .. } => {
                self.track_key(*vk, true);
                if *vk == 0x2E && self.ctrl && self.alt {
                    sas = true;
                }
                items.push(Input::Key {
                    vk: *vk,
                    down: true,
                });
            }
            InputEvent::KeyUp { vk, .. } => {
                self.track_key(*vk, false);
                items.push(Input::Key {
                    vk: *vk,
                    down: false,
                });
            }
            InputEvent::MouseMove { x, y } => items.push(Input::MoveAbs { x: *x, y: *y }),
            InputEvent::MouseMoveRelative { dx, dy } => {
                items.push(Input::MoveRel { dx: *dx, dy: *dy })
            }
            InputEvent::MouseButtonDown { button, x, y } => {
                // 先定位再按下：安全桌面的按钮位置取决于分辨率，只发按键会点到别处。
                items.push(Input::MoveAbs { x: *x, y: *y });
                items.push(Input::Button {
                    button: *button,
                    down: true,
                });
            }
            InputEvent::MouseButtonUp { button, x, y } => {
                items.push(Input::MoveAbs { x: *x, y: *y });
                items.push(Input::Button {
                    button: *button,
                    down: false,
                });
            }
            InputEvent::Wheel { delta, x, y } => {
                items.push(Input::MoveAbs { x: *x, y: *y });
                items.push(Input::Wheel {
                    delta: i32::from(*delta),
                });
            }
            // 触摸/手写笔在安全桌面上没有对应注入路径（UAC 对话框只认键鼠）。
            // 返回 false 让调用方走既有路径，至少日志里能看到「没被消费」。
            InputEvent::Touch { .. } | InputEvent::Pen { .. } => return false,
        }
        let Some(b) = self.bridge.as_mut() else {
            return false;
        };
        let Some(ctl) = b.ctl.as_mut() else {
            // 没有控制管道时不要把输入吞掉：本地注入虽然打不进安全桌面，
            // 但退回本机桌面后仍然有效，用户不会觉得「键全都不见了」。
            return false;
        };
        if !items.is_empty() {
            if let Err(e) = ctl.send(&Msg::Input { seq, items }) {
                tracing::warn!(event = "secure_desktop_input_failed", error = %e);
                return false;
            }
        }
        if sas {
            match ctl.send(&Msg::Sas {}) {
                Ok(()) => {
                    // SAS 之后系统会切走桌面，这里不再重复上报，由 maintain 发现帧停止。
                    tracing::info!(event = "secure_desktop_sas", "已请求安全注意序列");
                }
                Err(e) => {
                    tracing::warn!(event = "secure_desktop_sas_failed", error = %e);
                }
            }
        }
        // 刚发过事件：把助手回过来的 Ack 顺手排掉，别让管道攒满。
        self.drain_replies(2);
        true
    }

    /// 文本注入（走 Message::InputText，不是 InputEvent）。
    /// 助手按 KEYEVENTF_UNICODE 逐字符发，绕开 IME，安全桌面里的用户名/密码框才能上屏。
    pub fn send_text(&mut self, text: &str) -> bool {
        let seq = self.next_seq();
        let Some(b) = self.bridge.as_mut() else {
            return false;
        };
        let Some(ctl) = b.ctl.as_mut() else {
            return false;
        };
        if text.is_empty() {
            return false;
        }
        let sent = match ctl.send(&Msg::Input {
            seq,
            items: vec![Input::Text(text.to_string())],
        }) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(event = "secure_desktop_text_failed", error = %e);
                false
            }
        };
        self.drain_replies(2);
        sent
    }

    fn track_key(&mut self, vk: u16, down: bool) {
        // 左/右 Ctrl 与 Alt 都要算：控制端发来的是具体左右键码
        // （0xA2/0xA3、0xA4/0xA5），只认 0x11/0x12 会让一半键盘识别不出来。
        match vk {
            0x11 | 0xA2 | 0xA3 => self.ctrl = down,
            0x12 | 0xA4 | 0xA5 => self.alt = down,
            0x2E => self.del = down,
            _ => {}
        }
        if down {
            self.pressed.insert(vk);
        } else {
            self.pressed.remove(&vk);
        }
    }

    /// 会话结束：放开所有按键、通知助手退出、释放共享内存。
    pub fn shutdown(&mut self) {
        let seq = self.next_seq();
        if let Some(mut b) = self.bridge.take() {
            let keys: Vec<u16> = self.pressed.drain().collect();
            if let Some(ctl) = b.ctl.as_mut() {
                for vk in keys {
                    let _ = ctl.send(&Msg::Input {
                        seq,
                        items: vec![Input::Key { vk, down: false }],
                    });
                }
                let _ = ctl.send(&Msg::Stop {});
            }
        }
    }

    /// 给会话日志/状态条的一句话。
    pub fn describe(&self) -> String {
        if !self.enabled {
            return "安全桌面：已关闭（策略 --secure-desktop off）".to_string();
        }
        match &self.bridge {
            None => "安全桌面：待命（画面由本机桌面采集提供）".to_string(),
            Some(b) => format!(
                "安全桌面：串流中 {}x{}（nonce {:#x}{}）",
                self.size.0,
                self.size.1,
                b.nonce,
                if b.ctl.is_some() {
                    ""
                } else {
                    "，输入未接通"
                }
            ),
        }
    }
}

/// 把安全桌面包装成普通采集源：平时透传内层采集器，助手出现时改由共享内存供帧。
/// 编码器重建、静态帧判断、断流重连这些逻辑只认 Capture，因此一行都不用改。
pub struct SwitchableCapture {
    inner: Box<dyn Capture>,
    secure: Arc<Mutex<SecureDesktop>>,
    /// 最近一次判定：安全桌面供帧时 size() 必须立刻反映新尺寸，
    /// 否则编码器会按旧尺寸建好又马上重建一次。
    secure_size: Option<(u32, u32)>,
}

impl SwitchableCapture {
    pub fn new(inner: Box<dyn Capture>, secure: Arc<Mutex<SecureDesktop>>) -> Self {
        Self {
            inner,
            secure,
            secure_size: None,
        }
    }
}

impl Capture for SwitchableCapture {
    fn size(&self) -> (u32, u32) {
        match self.secure_size {
            Some((w, h)) => (w, h),
            None => self.inner.size(),
        }
    }

    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<FrameData>, CaptureError> {
        let mut guard = match self.secure.lock() {
            Ok(g) => g,
            // 采集线程被毒化锁挡住时宁可退回本机采集，也不要在这里 panic。
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.maintain();
        match guard.size() {
            Some((w, h)) => {
                self.secure_size = Some((w, h));
                match guard.next_frame(Duration::ZERO) {
                    Some((fw, fh, bgra, stride)) => {
                        let mut frame = FrameData::new(fw, fh, bgra);
                        // 助手给的 stride 可能大于 width*4（对齐），以它为准。
                        frame.stride = stride;
                        Ok(Some(frame))
                    }
                    // 短超时内没有新帧是正常的（助手可能只有 15 fps）：返回 None 让上层继续等。
                    None => Ok(None),
                }
            }
            None => {
                if self.secure_size.take().is_some() {
                    tracing::info!(
                        event = "secure_desktop_restore",
                        "安全桌面结束，采集源回到本机"
                    );
                }
                drop(guard);
                self.inner.next_frame(timeout_ms)
            }
        }
    }

    fn backend(&self) -> &'static str {
        if self.secure_size.is_some() {
            "secure-desktop"
        } else {
            self.inner.backend()
        }
    }

    fn outputs_gpu_frames(&self) -> bool {
        self.inner.outputs_gpu_frames()
    }

    fn supports_static_skip(&self) -> bool {
        self.inner.supports_static_skip()
    }

    fn set_static_skip(&mut self, enabled: bool) {
        self.inner.set_static_skip(enabled);
    }

    fn recycle(&mut self, frame: FrameData) {
        self.inner.recycle(frame);
    }
}
