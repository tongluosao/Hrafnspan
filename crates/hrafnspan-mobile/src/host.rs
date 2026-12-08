//! 被控端（host）模式：安卓当被控端时的监听、握手、推流与收输入。
//!
//! 与控制端（crate::OrSession）方向相反，但线上格式完全一样：同一条 TCP 连接上先 Hello/鉴权/HelloAck，再 StartStream，之后被控端发 Video、控制端发 Input。
//! 这里**不碰** hrafnspan-agent（那是桌面被控端），只复用 hrafnspan-proto 的消息与分片、hrafnspan-transport 的 Listener/Connection、hrafnspan-auth 的身份与配对证明。
//!
//! 线程模型：Java 侧 orm_host_start 起一条后台线程（自带 current-thread runtime），编码线程用 orm_host_push_frame 往有界队列里塞整帧，网络线程负责分片与发送；
//! 输入事件反方向进另一个队列，Java 的注入线程用 orm_host_poll_input 取。两边都不在 UI 线程上阻塞，也不跨 FFI 传引用。

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, CStr};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hrafnspan_auth::{
    derive_pair_key, random_bytes, verify_pair_proof, Argon2Params, DeviceIdentity,
};
use hrafnspan_proto::{
    fragment_frame, Argon2Wire, AuthChallenge, AuthResult, CodecId, FrameMeta, HelloAck,
    InputEvent, Message, Notice, NoticeCode, NoticeLevel, StatsReport, CAP_BITRATE_CONTROL,
    CAP_FPS_CONTROL, CAP_KEYFRAME_REQUEST, PROTOCOL_VERSION,
};
use hrafnspan_transport::{Connection, Listener};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

/// 被控端状态：0 空闲 / 1 监听中 / 2 正在推流 / 3 出错。与 Java 侧 HostStats.state 一致。
pub const HOST_IDLE: i32 = 0;
pub const HOST_LISTENING: i32 = 1;
pub const HOST_STREAMING: i32 = 2;
pub const HOST_ERROR: i32 = 3;

/// 单帧上限。与控制端侧一致：超过它说明参数配置不正常，宁可丢也不要无界分配。
const MAX_HOST_FRAME: usize = 8 * 1024 * 1024;
/// 视频分片大小。32 KiB 比默认 1 MiB 小一个量级：一帧 1080p 关键帧通常几十 KB，
/// 切成 1~4 片既能尽快把首帧推出去，也不会把发送队列堵成一整帧的粒度。
const FRAG_SIZE: usize = 32 * 1024;
/// 待发帧队列深度。编码速度偶尔快过网络时允许积 4 帧；再多就是链路跟不上，
/// 继续堆只会把延迟越拉越长（实时桌面宁可丢帧）。
const FRAME_QUEUE: usize = 4;
/// 待注入输入队列深度。注入通常比网络快，256 条足够吸收一次连续滑动。
const INPUT_QUEUE: usize = 256;
/// 握手与鉴权各自的超时：对端连上却不说话，不能把监听线程拖住。
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// 连接空闲多久判定对端没了。控制端每 3 秒一次 Ping，30 秒足够宽松。
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// 一条待注入的输入。字段压成四个整数，跨 FFI 只读四个 Int。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostInput {
    /// 0 移动 / 1 按下 / 2 抬起 / 3 滚轮 / 4 按键按下 / 5 按键抬起 / 6 相对移动。
    kind: i32,
    a: i32,
    b: i32,
    c: i32,
}

impl HostInput {
    fn from_event(ev: &InputEvent) -> Option<Self> {
        match *ev {
            InputEvent::MouseMove { x, y } => Some(Self {
                kind: 0,
                a: x,
                b: y,
                c: 0,
            }),
            InputEvent::MouseButtonDown { button, x, y } => Some(Self {
                kind: 1,
                a: i32::from(button),
                b: x,
                c: y,
            }),
            InputEvent::MouseButtonUp { button, x, y } => Some(Self {
                kind: 2,
                a: i32::from(button),
                b: x,
                c: y,
            }),
            InputEvent::Wheel { delta, x, y } => Some(Self {
                kind: 3,
                a: i32::from(delta),
                b: x,
                c: y,
            }),
            InputEvent::KeyDown { vk, scan, extended } => Some(Self {
                kind: 4,
                a: i32::from(vk),
                b: i32::from(scan),
                c: i32::from(extended),
            }),
            InputEvent::KeyUp { vk, scan, extended } => Some(Self {
                kind: 5,
                a: i32::from(vk),
                b: i32::from(scan),
                c: i32::from(extended),
            }),
            InputEvent::MouseMoveRelative { dx, dy } => Some(Self {
                kind: 6,
                a: dx,
                b: dy,
                c: 0,
            }),
            // 安卓被控端（M5，已暂停）只有无障碍点按/拖动通道，没有原始多指与笔注入。
            // 返回 None 让上层如实记「未支持」，不要把触摸悄悄降级成鼠标。
            InputEvent::Touch { .. } | InputEvent::Pen { .. } => None,
        }
    }
}

/// 编码线程交过来的一整帧（Annex-B）。跨线程只搬所有权，不做解析。
struct HostFrame {
    data: Vec<u8>,
    keyframe: bool,
    pts_us: u64,
}

/// 网络线程的命令。UI 线程只发命令，不直接碰 socket。
enum HostCmd {
    Stop,
    ForceKeyframe,
    Notice { level: u8, code: u8, text: String },
}

/// 跨线程共享的状态。字段全部是原子量或短锁，网络线程是唯一的写者。
struct HostShared {
    state: AtomicU32,
    frames: AtomicU64,
    bytes: AtomicU64,
    dropped: AtomicU64,
    clients: AtomicU32,
    /// 编码器下一次出帧时应当强制 IDR（控制端请求关键帧 / 旋转重建后）。
    need_keyframe: AtomicBool,
    fps_x10: AtomicU32,
    fps_win: Mutex<(Instant, u32)>,
    inputs: Mutex<VecDeque<HostInput>>,
    /// 最近一条输入的原文，日志与验收对时用。
    last_input: Mutex<String>,
    error: Mutex<String>,
    pair_code: Mutex<String>,
    auth_enabled: AtomicBool,
    width: AtomicU32,
    height: AtomicU32,
    /// 桥接编码线程与网络线程；start 之前是 None。
    frame_tx: Mutex<Option<mpsc::Sender<HostFrame>>>,
}

impl HostShared {
    fn new() -> Self {
        Self {
            state: AtomicU32::new(HOST_IDLE as u32),
            frames: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            clients: AtomicU32::new(0),
            need_keyframe: AtomicBool::new(false),
            fps_x10: AtomicU32::new(0),
            fps_win: Mutex::new((Instant::now(), 0)),
            inputs: Mutex::new(VecDeque::new()),
            last_input: Mutex::new(String::new()),
            error: Mutex::new(String::new()),
            pair_code: Mutex::new(String::new()),
            auth_enabled: AtomicBool::new(true),
            width: AtomicU32::new(0),
            height: AtomicU32::new(0),
            frame_tx: Mutex::new(None),
        }
    }

    fn set_error(&self, message: impl Into<String>) {
        if let Ok(mut slot) = self.error.lock() {
            *slot = message.into();
        }
        self.state.store(HOST_ERROR as u32, Ordering::Relaxed);
    }

    fn push_input(&self, input: HostInput) {
        let Ok(mut q) = self.inputs.lock() else {
            return;
        };
        if q.len() >= INPUT_QUEUE {
            q.pop_front();
        }
        q.push_back(input);
    }

    /// 每秒一格的编码帧率（乘 10），与控制端 OrStats.fps_x10 同一口径。
    fn tick_fps(&self) {
        let Ok(mut win) = self.fps_win.lock() else {
            return;
        };
        win.1 += 1;
        let elapsed = win.0.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let fps = f64::from(win.1) / elapsed.as_secs_f64();
            self.fps_x10
                .store((fps * 10.0).round() as u32, Ordering::Relaxed);
            *win = (Instant::now(), 0);
        }
    }
}

/// C ABI 句柄：一个被控端会话（监听 + 最多一条推流连接）。
pub struct HostSession {
    shared: Arc<HostShared>,
    cmd_tx: mpsc::UnboundedSender<HostCmd>,
    cmd_rx: Option<mpsc::UnboundedReceiver<HostCmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl HostSession {
    fn new() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        Self {
            shared: Arc::new(HostShared::new()),
            cmd_tx,
            cmd_rx: Some(cmd_rx),
            handle: None,
        }
    }
}

/// 统计布局：i32,i32,i64,i64,i64,i32,i32,i32,i32。Java 侧按固定偏移读。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct HostStats {
    pub state: i32,
    pub clients: i32,
    pub frames: i64,
    pub bytes: i64,
    pub dropped: i64,
    pub queued: i32,
    pub fps_x10: i32,
    pub width: i32,
    pub height: i32,
}

fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: 调用方保证指针指向以 NUL 结尾的字符串（JNI 侧由 getString 产生）。
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .ok()
        .map(|s| s.to_string())
}

/// 设备身份落盘：与桌面被控端同一套 identity.bin 格式，丢了就换设备 id。
fn load_or_create_identity(dir: &str) -> Result<DeviceIdentity, String> {
    let path = std::path::Path::new(dir).join("host-identity.bin");
    if let Ok(bytes) = std::fs::read(&path) {
        match DeviceIdentity::from_bytes(&bytes) {
            Ok(id) => return Ok(id),
            Err(e) => warn!(path = %path.display(), error = %e, "被控端身份文件损坏，重新生成"),
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| format!("无法创建数据目录 {dir}: {e}"))?;
    let id = DeviceIdentity::generate();
    std::fs::write(&path, id.to_bytes()).map_err(|e| format!("无法写身份文件: {e}"))?;
    Ok(id)
}

/// 鉴权：发挑战 -> 收响应 -> 校验配对证明。返回 Ok(true) 通过，Ok(false) 已拒绝并回过消息。
async fn authenticate(
    conn: &mut Connection<TcpStream>,
    identity: &DeviceIdentity,
    pair_code: &str,
    peer: SocketAddr,
) -> Result<bool, String> {
    let nonce: [u8; 32] = random_bytes();
    let device_id = identity.device_id();
    let salt: [u8; 16] = random_bytes();
    let params = Argon2Params::default();
    conn.send(&Message::AuthChallenge(AuthChallenge {
        nonce: nonce.to_vec(),
        device_id: device_id.to_vec(),
        salt: Some(salt.to_vec()),
        argon2: Some(Argon2Wire {
            m_kib: params.m_kib,
            t_cost: params.t_cost,
            p_cost: params.p_cost,
        }),
    }))
    .await
    .map_err(|e| format!("发送鉴权挑战失败: {e}"))?;

    let response = match tokio::time::timeout(AUTH_TIMEOUT, conn.recv()).await {
        Ok(Ok(Message::AuthResponse(r))) => r,
        Ok(Ok(other)) => {
            let _ = conn
                .send(&Message::AuthResult(AuthResult::denied("期望鉴权响应")))
                .await;
            let _ = conn.send(&Message::Bye).await;
            return Err(format!("鉴权阶段收到意外消息: {other:?}"));
        }
        Ok(Err(e)) => return Err(format!("读取鉴权响应失败: {e}")),
        Err(_) => {
            warn!(%peer, "鉴权超时");
            return Ok(false);
        }
    };

    let ok = match derive_pair_key(pair_code, &salt, &params) {
        Ok(key) => verify_pair_proof(
            &key,
            &nonce,
            &response.client_id,
            &device_id,
            &response.proof,
        ),
        Err(e) => {
            warn!(error = %e, "配对码派生失败");
            false
        }
    };
    if !ok {
        let _ = conn
            .send(&Message::AuthResult(AuthResult::denied("配对码不正确")))
            .await;
        let _ = conn.send(&Message::Bye).await;
        warn!(%peer, "鉴权失败：配对码不正确");
        return Ok(false);
    }
    conn.send(&Message::AuthResult(AuthResult::ok()))
        .await
        .map_err(|e| format!("发送鉴权结果失败: {e}"))?;
    info!(%peer, "鉴权通过");
    Ok(true)
}

/// 把一帧按协议分片发出去。返回发出的字节数。
async fn send_frame(
    conn: &mut Connection<TcpStream>,
    frame: &HostFrame,
    frame_id: u32,
    width: u16,
    height: u16,
) -> Result<usize, String> {
    let meta = FrameMeta::new(width, height, CodecId::H264AnnexB, frame.keyframe);
    let frags = fragment_frame(frame_id, frame.pts_us, meta, &frame.data, FRAG_SIZE)
        .map_err(|e| format!("分片失败: {e}"))?;
    let mut sent = 0usize;
    for frag in frags {
        sent += frag.len();
        conn.send(&Message::Video(frag))
            .await
            .map_err(|e| format!("发送视频帧失败: {e}"))?;
    }
    Ok(sent)
}

/// 处理一条已建立连接的会话，直到对端断开或收到 Stop。
async fn serve_client(
    shared: Arc<HostShared>,
    identity: Arc<DeviceIdentity>,
    mut conn: Connection<TcpStream>,
    peer: SocketAddr,
    frame_rx: &mut mpsc::Receiver<HostFrame>,
    cmd_rx: &mut mpsc::UnboundedReceiver<HostCmd>,
) -> Result<(), String> {
    let hello = match tokio::time::timeout(HANDSHAKE_TIMEOUT, conn.recv()).await {
        Ok(Ok(Message::Hello(h))) => h,
        Ok(Ok(other)) => {
            let _ = conn.send(&Message::Bye).await;
            return Err(format!("握手阶段收到意外消息: {other:?}"));
        }
        Ok(Err(e)) => return Err(format!("读取 Hello 失败: {e}")),
        Err(_) => return Err("握手超时".to_string()),
    };
    if hello.protocol_version != PROTOCOL_VERSION {
        let _ = conn.send(&Message::Bye).await;
        return Err(format!(
            "协议版本不匹配：本端 {PROTOCOL_VERSION}，对端 {}",
            hello.protocol_version
        ));
    }

    if shared.auth_enabled.load(Ordering::Relaxed) {
        let code = shared
            .pair_code
            .lock()
            .map(|c| c.clone())
            .unwrap_or_default();
        if code.is_empty() {
            let _ = conn
                .send(&Message::AuthResult(AuthResult::denied(
                    "被控端未设置配对码",
                )))
                .await;
            let _ = conn.send(&Message::Bye).await;
            return Err("没有配对码，拒绝连接".to_string());
        }
        if !authenticate(&mut conn, &identity, &code, peer).await? {
            return Ok(());
        }
    } else {
        warn!(%peer, "未启用鉴权（--no-auth 调试模式），本次连接没有任何身份校验");
    }

    let width = shared.width.load(Ordering::Relaxed) as u16;
    let height = shared.height.load(Ordering::Relaxed) as u16;
    let caps = CAP_KEYFRAME_REQUEST | CAP_BITRATE_CONTROL | CAP_FPS_CONTROL;
    conn.send(&Message::HelloAck(HelloAck {
        protocol_version: PROTOCOL_VERSION,
        server_name: "Hrafnspan Android 被控端".to_string(),
        // 设备列表显示用。没有额外 JNI 依赖，先给一个通用默认：
        // 手机型号要 JNI（Build.MODEL），等 Android 侧自己传进来再换。
        device_name: "Android 设备".to_string(),
        session_id: 1,
        width,
        height,
        caps,
        device_pubkey: identity.public_key().to_vec(),
        device_id: identity.device_id().to_vec(),
    }))
    .await
    .map_err(|e| format!("发送 HelloAck 失败: {e}"))?;
    info!(%peer, width, height, client = %hello.client_name, "控制端已握手");

    let mut streaming = false;
    let mut frame_id = 0u32;
    let mut stats_at = Instant::now();

    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(HostCmd::Stop) => return Ok(()),
                    Some(HostCmd::ForceKeyframe) => {
                        shared.need_keyframe.store(true, Ordering::Relaxed);
                    }
                    Some(HostCmd::Notice { level, code, text }) => {
                        let notice = Notice::new(level_from(level), code_from(code), text);
                        if let Err(e) = conn.send(&Message::Notice(notice)).await {
                            return Err(format!("发送通告失败: {e}"));
                        }
                    }
                }
            }
            frame = frame_rx.recv() => {
                let Some(frame) = frame else { return Ok(()) };
                if streaming {
                    match send_frame(&mut conn, &frame, frame_id, width, height).await {
                        Ok(n) => {
                            frame_id = frame_id.wrapping_add(1);
                            shared.frames.fetch_add(1, Ordering::Relaxed);
                            shared.bytes.fetch_add(n as u64, Ordering::Relaxed);
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
            msg = tokio::time::timeout(IDLE_TIMEOUT, conn.recv()) => {
                let msg = match msg {
                    Err(_) => return Err("对端空闲超时".to_string()),
                    Ok(Err(e)) => return Err(format!("接收失败: {e}")),
                    Ok(Ok(m)) => m,
                };
                match msg {
                    Message::StartStream(start) => {
                        streaming = true;
                        shared.state.store(HOST_STREAMING as u32, Ordering::Relaxed);
                        shared.need_keyframe.store(true, Ordering::Relaxed);
                        info!(
                            codec = ?start.codec,
                            fps = start.fps,
                            kbps = start.max_kbps,
                            "控制端开始拉流"
                        );
                    }
                    Message::StopStream => {
                        streaming = false;
                        shared.state.store(HOST_LISTENING as u32, Ordering::Relaxed);
                    }
                    Message::RequestKeyframe => {
                        shared.need_keyframe.store(true, Ordering::Relaxed);
                        info!("控制端请求关键帧");
                    }
                    Message::Input(ev) => {
                        // 开流前的输入没有意义：此时还不知道画面对应哪块屏，
                        // 注入下去只会点错地方。控制端正常流程是先 StartStream。
                        if !streaming {
                            debug!("开流前的输入已忽略: {ev:?}");
                            continue;
                        }
                        if let Some(input) = HostInput::from_event(&ev) {
                            if let Ok(mut slot) = shared.last_input.lock() {
                                *slot = format!("{ev:?}");
                            }
                            shared.push_input(input);
                        }
                    }
                    Message::Ping(t) => {
                        if let Err(e) = conn.send(&Message::Pong(t)).await {
                            return Err(format!("回复心跳失败: {e}"));
                        }
                    }
                    Message::SetBitrate(b) => {
                        info!(kbps = b.kbps, "控制端请求码率（M5 不重配编码器，以设置页为准）");
                    }
                    Message::SetFps(f) => {
                        info!(fps = f.fps, "控制端请求帧率（M5 不重配编码器，以设置页为准）");
                    }
                    Message::Bye => return Ok(()),
                    other => {
                        warn!(?other, "被控端忽略未处理的消息");
                    }
                }
            }
            _ = tokio::time::sleep(Duration::from_millis(250)) => {
                // 每秒给控制端一条统计，viewer 的码率自适应面板要用。
                if streaming && stats_at.elapsed() >= Duration::from_secs(1) {
                    let report = StatsReport {
                        frames_sent: shared.frames.load(Ordering::Relaxed),
                        frames_dropped: shared.dropped.load(Ordering::Relaxed),
                        bytes_sent: shared.bytes.load(Ordering::Relaxed),
                        capture_us_avg: 0,
                        encode_us_avg: 33_000,
                    };
                    if conn.send(&Message::Stats(report)).await.is_err() {
                        return Err("发送统计失败".to_string());
                    }
                    stats_at = Instant::now();
                }
            }
        }
    }
}

fn level_from(v: u8) -> NoticeLevel {
    match v {
        2 => NoticeLevel::Error,
        1 => NoticeLevel::Warn,
        _ => NoticeLevel::Info,
    }
}

fn code_from(v: u8) -> NoticeCode {
    match v {
        1 => NoticeCode::CaptureUnavailable,
        2 => NoticeCode::CaptureResumed,
        3 => NoticeCode::InputDisabled,
        _ => NoticeCode::Generic,
    }
}

/// 监听循环：同一时刻只服务一条推流连接。忙时新连接收到 Bye，
/// 因为两路控制端同时注入输入只会互相打架。
async fn run_host(
    shared: Arc<HostShared>,
    identity: Arc<DeviceIdentity>,
    port: u16,
    frame_rx: mpsc::Receiver<HostFrame>,
    cmd_rx: mpsc::UnboundedReceiver<HostCmd>,
) {
    let addr = format!("0.0.0.0:{port}");
    let listener = match Listener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            shared.set_error(format!("监听 {addr} 失败: {e}"));
            return;
        }
    };
    serve_listener(listener, shared, identity, frame_rx, cmd_rx).await;
}

/// 拒绝第二条控制端：发 Bye 后把对端已发来的字节读掉再关。
///
/// 直接 close 一个还有未读数据的套接字，内核会发 RST，排队中的 Bye 会被丢掉，对端只看到「连接被重置」。
async fn reject_busy(mut conn: Connection<TcpStream>, peer: SocketAddr) {
    warn!(%peer, "已有控制端在推流，拒绝第二条连接");
    let _ = conn.send(&Message::Bye).await;
    let deadline = Instant::now() + Duration::from_millis(300);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        if tokio::time::timeout(left, conn.recv()).await.is_err() {
            break;
        }
    }
}

/// 已绑定端口的接入循环。拆出来是为了让单测能用系统分配的端口
/// （bind "127.0.0.1:0"），否则测试只能猜端口，碰上占用就随机变红。
async fn serve_listener(
    listener: Listener,
    shared: Arc<HostShared>,
    identity: Arc<DeviceIdentity>,
    mut frame_rx: mpsc::Receiver<HostFrame>,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCmd>,
) {
    let local = listener
        .local_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|_| "未知地址".to_string());
    shared.state.store(HOST_LISTENING as u32, Ordering::Relaxed);
    info!(addr = %local, "被控端开始监听");

    loop {
        tokio::select! {
            biased;
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(HostCmd::Stop) => break,
                    Some(_) => {}
                }
            }
            accepted = listener.accept() => {
                let (conn, peer) = match accepted {
                    Ok(v) => v,
                    Err(e) => {
                        warn!(error = %e, "接受连接失败");
                        continue;
                    }
                };
                if shared.clients.load(Ordering::Relaxed) > 0 {
                    reject_busy(conn, peer).await;
                    continue;
                }
                shared.clients.store(1, Ordering::Relaxed);
                shared.state.store(HOST_LISTENING as u32, Ordering::Relaxed);
                info!(%peer, "控制端已连接");
                // 会话进行中也要继续 accept：否则第二条控制端会卡在 TCP
                // 队列里一直等到第一路断开，而不是立刻收到「忙」的 Bye。
                let session = serve_client(
                    shared.clone(),
                    identity.clone(),
                    conn,
                    peer,
                    &mut frame_rx,
                    &mut cmd_rx,
                );
                tokio::pin!(session);
                let result = loop {
                    tokio::select! {
                        r = &mut session => break r,
                        accepted = listener.accept() => {
                            match accepted {
                                Ok((extra, extra_peer)) => {
                                    reject_busy(extra, extra_peer).await;
                                }
                                Err(e) => warn!(error = %e, "接受连接失败"),
                            }
                        }
                    }
                };
                shared.clients.store(0, Ordering::Relaxed);
                if shared.state.load(Ordering::Relaxed) != HOST_ERROR as u32 {
                    shared.state.store(HOST_LISTENING as u32, Ordering::Relaxed);
                }
                match result {
                    Ok(()) => info!(%peer, "控制端已断开"),
                    Err(e) => warn!(%peer, error = %e, "会话结束"),
                }
            }
        }
    }
    shared.state.store(HOST_IDLE as u32, Ordering::Relaxed);
    info!("被控端已停止监听");
}

// ---- C ABI ----

/// 建被控端对象。返回 null 表示失败。
#[no_mangle]
pub extern "C" fn orm_host_new() -> *mut HostSession {
    Box::into_raw(Box::new(HostSession::new()))
}

/// 启动监听。
///
/// pair_code 为空时自动生成 8 位数字码（用 orm_host_pair_code 读回来显示）；
/// no_auth 非 0 则显式关闭鉴权——只用于调试，日志会 WARN。
///
/// 返回 0 已启动 / -1 空句柄 / -2 参数非法 / -3 已经启动过 / -4 身份或目录失败。
///
/// # Safety
///
/// h 必须是 orm_host_new 返回且未被 orm_host_free 释放的指针。
#[no_mangle]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn orm_host_start(
    h: *mut HostSession,
    port: c_int,
    width: c_int,
    height: c_int,
    fps: c_int,
    kbps: c_int,
    pair_code: *const c_char,
    data_dir: *const c_char,
    no_auth: c_int,
) -> c_int {
    let Some(sess) = (unsafe { h.as_mut() }) else {
        return -1;
    };
    if !(1..=65535).contains(&port) || width <= 0 || height <= 0 {
        return -2;
    }
    // fps/kbps 在 M5 里只是显示与日志口径：编码器参数由设置页决定，这里不重配。
    let _ = (fps, kbps);
    let Some(dir) = cstr(data_dir) else {
        return -2;
    };
    let Some(cmd_rx) = sess.cmd_rx.take() else {
        return -3;
    };
    let identity = match load_or_create_identity(&dir) {
        Ok(id) => Arc::new(id),
        Err(e) => {
            sess.shared.set_error(e);
            return -4;
        }
    };
    let code = cstr(pair_code).unwrap_or_default();
    let code = if code.trim().is_empty() {
        random_pair_code()
    } else {
        code.trim().to_string()
    };
    if let Ok(mut slot) = sess.shared.pair_code.lock() {
        *slot = code;
    }
    sess.shared
        .auth_enabled
        .store(no_auth == 0, Ordering::Relaxed);
    sess.shared.width.store(width as u32, Ordering::Relaxed);
    sess.shared.height.store(height as u32, Ordering::Relaxed);

    let (frame_tx, frame_rx) = mpsc::channel(FRAME_QUEUE);
    if let Ok(mut slot) = sess.shared.frame_tx.lock() {
        *slot = Some(frame_tx);
    }

    let shared = sess.shared.clone();
    let port = port as u16;
    let handle = std::thread::Builder::new()
        .name("orm-host".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    shared.set_error(format!("无法创建运行时: {e}"));
                    return;
                }
            };
            rt.block_on(run_host(shared, identity, port, frame_rx, cmd_rx));
        });
    match handle {
        Ok(handle) => {
            sess.handle = Some(handle);
            0
        }
        Err(e) => {
            sess.shared.set_error(format!("无法启动监听线程: {e}"));
            -4
        }
    }
}

/// 8 位数字配对码。与桌面被控端的生成口径一致（1 亿种，靠限时与退避防爆破）。
fn random_pair_code() -> String {
    let bytes: [u8; 4] = random_bytes();
    let value = u32::from_le_bytes(bytes) % 100_000_000;
    format!("{value:08}")
}

/// 编码器产出一帧 Annex-B 后调用。立即返回；队列满时丢帧并累计 dropped。
///
/// 返回 0 已入队 / -1 空句柄 / -2 还没启动 / -3 参数非法或帧过大 / -4 队列满或已关。
///
/// # Safety
///
/// data 必须可读 len 字节；h 同 orm_host_start。
#[no_mangle]
pub unsafe extern "C" fn orm_host_push_frame(
    h: *mut HostSession,
    data: *const u8,
    len: c_int,
    keyframe: c_int,
    pts_us: i64,
) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if data.is_null() || len <= 0 || len as usize > MAX_HOST_FRAME {
        return -3;
    }
    // SAFETY: 调用方保证 data 可读 len 字节；拷贝后不再持有该指针。
    let bytes = unsafe { std::slice::from_raw_parts(data, len as usize) }.to_vec();
    let tx = match sess.shared.frame_tx.lock() {
        Ok(slot) => slot.clone(),
        Err(_) => return -2,
    };
    let Some(tx) = tx else {
        return -2;
    };
    let frame = HostFrame {
        data: bytes,
        keyframe: keyframe != 0,
        pts_us: pts_us.max(0) as u64,
    };
    match tx.try_send(frame) {
        Ok(()) => {
            sess.shared.tick_fps();
            0
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            sess.shared.dropped.fetch_add(1, Ordering::Relaxed);
            // 丢帧后画面会花，下一次拿到关键帧之前都不对：主动要一个 IDR。
            sess.shared.need_keyframe.store(true, Ordering::Relaxed);
            -4
        }
        Err(mpsc::error::TrySendError::Closed(_)) => -4,
    }
}

/// 取一条待注入输入：out[0..4] = kind,a,b,c。返回 1 取到 / 0 没有 / -1 空句柄。
///
/// # Safety
///
/// out 必须可写 4 个 i32。
#[no_mangle]
pub unsafe extern "C" fn orm_host_poll_input(h: *mut HostSession, out: *mut c_int) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if out.is_null() {
        return -1;
    }
    let Ok(mut q) = sess.shared.inputs.lock() else {
        return -1;
    };
    let Some(input) = q.pop_front() else {
        return 0;
    };
    // SAFETY: out 已判非空，调用方保证可写 4 个 i32。
    unsafe {
        std::ptr::write(out, input.kind);
        std::ptr::write(out.add(1), input.a);
        std::ptr::write(out.add(2), input.b);
        std::ptr::write(out.add(3), input.c);
    }
    1
}

/// 编码器是否需要立刻产出一个关键帧。取走即清（Java 侧每个节拍问一次）。
///
/// # Safety
///
/// h 必须是 `orm_host_new` 返回且尚未释放的指针；传 null 也安全（返回 0）。
#[no_mangle]
pub unsafe extern "C" fn orm_host_take_keyframe_request(h: *mut HostSession) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return 0;
    };
    if sess.shared.need_keyframe.swap(false, Ordering::Relaxed) {
        1
    } else {
        0
    }
}

/// 主动要求下一次出帧为 IDR（旋转重建编码器后调用）。
///
/// # Safety
///
/// h 必须是 `orm_host_new` 返回且尚未释放的指针。
#[no_mangle]
pub unsafe extern "C" fn orm_host_force_keyframe(h: *mut HostSession) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    sess.shared.need_keyframe.store(true, Ordering::Relaxed);
    let _ = sess.cmd_tx.send(HostCmd::ForceKeyframe);
    0
}

/// 给控制端发一条通告（锁屏暂停 / 恢复 / 旋转重建）。
/// code：0 普通 / 1 采集不可用 / 2 已恢复 / 3 输入不可用。
///
/// # Safety
///
/// text 必须是可空、以 NUL 结尾的 UTF-8 字符串。
#[no_mangle]
pub unsafe extern "C" fn orm_host_send_notice(
    h: *mut HostSession,
    level: c_int,
    code: c_int,
    text: *const c_char,
) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    let Some(text) = cstr(text) else {
        return -2;
    };
    let cmd = HostCmd::Notice {
        level: level.clamp(0, 2) as u8,
        code: code.clamp(0, 3) as u8,
        text,
    };
    match sess.cmd_tx.send(cmd) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 读统计。返回 0 成功 / -1 空句柄或空指针。
///
/// # Safety
///
/// out 必须可写 sizeof(HostStats) 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_host_stats(h: *mut HostSession, out: *mut HostStats) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if out.is_null() {
        return -1;
    }
    let queued = sess.shared.inputs.lock().map(|q| q.len()).unwrap_or(0);
    let stats = HostStats {
        state: sess.shared.state.load(Ordering::Relaxed) as i32,
        clients: sess.shared.clients.load(Ordering::Relaxed) as i32,
        frames: sess.shared.frames.load(Ordering::Relaxed) as i64,
        bytes: sess.shared.bytes.load(Ordering::Relaxed) as i64,
        dropped: sess.shared.dropped.load(Ordering::Relaxed) as i64,
        queued: queued as i32,
        fps_x10: sess.shared.fps_x10.load(Ordering::Relaxed) as i32,
        width: sess.shared.width.load(Ordering::Relaxed) as i32,
        height: sess.shared.height.load(Ordering::Relaxed) as i32,
    };
    // SAFETY: out 已判非空，布局由 repr(C) + Java 侧按偏移读保证。
    unsafe { std::ptr::write(out, stats) };
    0
}

/// 读当前生效的配对码（自动生成时页面要显示它）。返回写入字节数，-1 空句柄，-2 缓冲太小。
///
/// # Safety
///
/// out 必须可写 cap 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_host_pair_code(
    h: *mut HostSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 0 {
        return -2;
    }
    let code = sess
        .shared
        .pair_code
        .lock()
        .map(|c| c.clone())
        .unwrap_or_default();
    let bytes = code.as_bytes();
    if bytes.len() + 1 > cap as usize {
        return -2;
    }
    // SAFETY: out 可写 cap 字节，且上面已保证 len+1 <= cap。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as c_int
}

/// 最近一条收到的输入原文（调试/验收用，形如 MouseButtonDown { ... }）。
///
/// # Safety
///
/// out 必须可写 cap 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_host_last_input(
    h: *mut HostSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 0 {
        return -1;
    }
    let text = sess
        .shared
        .last_input
        .lock()
        .map(|e| e.clone())
        .unwrap_or_default();
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: out 可写 cap 字节，n <= cap-1。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 最近一次错误的文本。返回写入字节数；0 表示没有错误。
///
/// # Safety
///
/// out 必须可写 cap 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_host_last_error(
    h: *mut HostSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 0 {
        return -1;
    }
    let text = sess
        .shared
        .error
        .lock()
        .map(|e| e.clone())
        .unwrap_or_default();
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: out 可写 cap 字节，n <= cap-1。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 停止监听并断开当前控制端。立即返回，不等线程退出（UI 线程上等会 ANR）。
///
/// # Safety
///
/// h 必须是 `orm_host_new` 返回且尚未释放的指针；停止后对象仍可继续 `orm_host_free`。
#[no_mangle]
pub unsafe extern "C" fn orm_host_stop(h: *mut HostSession) -> c_int {
    let Some(sess) = (unsafe { h.as_ref() }) else {
        return -1;
    };
    if let Ok(mut slot) = sess.shared.frame_tx.lock() {
        *slot = None;
    }
    let _ = sess.cmd_tx.send(HostCmd::Stop);
    0
}

/// 释放被控端对象。
///
/// # Safety
///
/// 同一个指针只能传进来一次；释放后再用就是 use-after-free。
#[no_mangle]
pub unsafe extern "C" fn orm_host_free(h: *mut HostSession) {
    if h.is_null() {
        return;
    }
    let _ = unsafe { orm_host_stop(h) };
    // SAFETY: 指针来自 orm_host_new 的 Box::into_raw，只在这里收回一次。
    let mut boxed = unsafe { Box::from_raw(h) };
    if let Some(handle) = boxed.handle.take() {
        drop(handle);
    }
    info!("被控端对象已释放");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_events_map_to_injection_kinds() {
        let cases = [
            (InputEvent::MouseMove { x: 10, y: 20 }, 0),
            (
                InputEvent::MouseButtonDown {
                    button: 0,
                    x: 1,
                    y: 2,
                },
                1,
            ),
            (
                InputEvent::MouseButtonUp {
                    button: 0,
                    x: 1,
                    y: 2,
                },
                2,
            ),
            (
                InputEvent::Wheel {
                    delta: -3,
                    x: 5,
                    y: 6,
                },
                3,
            ),
            (
                InputEvent::KeyDown {
                    vk: 13,
                    scan: 28,
                    extended: false,
                },
                4,
            ),
            (
                InputEvent::KeyUp {
                    vk: 13,
                    scan: 28,
                    extended: false,
                },
                5,
            ),
            (InputEvent::MouseMoveRelative { dx: -4, dy: 5 }, 6),
        ];
        for (ev, kind) in cases {
            let mapped = HostInput::from_event(&ev).expect("每个变体都要能映射");
            assert_eq!(mapped.kind, kind, "事件 {ev:?} 的注入类型不对");
        }
    }

    #[test]
    fn wheel_and_keys_keep_their_payload() {
        let wheel = HostInput::from_event(&InputEvent::Wheel {
            delta: -2,
            x: 7,
            y: 8,
        })
        .unwrap();
        assert_eq!((wheel.a, wheel.b, wheel.c), (-2, 7, 8));
        let key = HostInput::from_event(&InputEvent::KeyDown {
            vk: 65,
            scan: 30,
            extended: true,
        })
        .unwrap();
        assert_eq!((key.a, key.b, key.c), (65, 30, 1));
    }

    #[test]
    fn generated_pair_codes_are_eight_digits() {
        let a = random_pair_code();
        let b = random_pair_code();
        assert_eq!(a.len(), 8);
        assert!(a.chars().all(|c| c.is_ascii_digit()));
        assert_eq!(b.len(), 8);
    }

    #[test]
    fn pair_proof_roundtrip_matches_client_side() {
        // 模拟控制端：同一份 code/salt/nonce 派生出的证明必须被被控端校验通过。
        let code = "12345678";
        let salt = [7u8; 16];
        let nonce = [9u8; 32];
        let device_id = [3u8; 16];
        let key = derive_pair_key(code, &salt, &Argon2Params::fast_for_tests()).unwrap();
        let proof = hrafnspan_auth::pair_proof(&key, &nonce, &[1u8; 16], &device_id);
        assert!(verify_pair_proof(
            &key, &nonce, &[1u8; 16], &device_id, &proof
        ));
        assert!(!verify_pair_proof(
            &key, &nonce, &[2u8; 16], &device_id, &proof
        ));
    }
    use hrafnspan_auth::ClientIdentity;
    use hrafnspan_proto::{AuthResponse, FrameHeader, Hello, StartStream, FRAME_HEADER_LEN};

    /// current_thread 运行时足够：这些测试只跑真实 TCP 与 tokio 定时器。
    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("建运行时失败")
    }

    /// 起一对已连通的 loopback 连接（服务端在 accept 侧）。
    async fn tcp_pair() -> (Connection<TcpStream>, Connection<TcpStream>) {
        let listener = Listener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().unwrap().to_string();
        let (accepted, connected) = tokio::join!(listener.accept_tcp(), Connection::connect(&addr));
        let (stream, _) = accepted.expect("accept");
        (Connection::from_tcp(stream), connected.expect("connect"))
    }

    /// 控制端视角：Hello → 收挑战 → 回证明 → 收 AuthResult → 收 HelloAck。
    /// 被拒或忙时返回 Err 文本，交给测试断言。
    async fn client_connect(
        addr: SocketAddr,
        code: &str,
    ) -> Result<(Connection<TcpStream>, HelloAck), String> {
        let mut conn = Connection::connect(&addr.to_string())
            .await
            .map_err(|e| format!("连接失败: {e}"))?;
        let id = ClientIdentity::generate();
        conn.send(&Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "单测控制端".into(),
            caps: 0,
            client_id: id.client_id().to_vec(),
            client_pubkey: id.public_key().to_vec(),
        }))
        .await
        .map_err(|e| format!("发 Hello 失败: {e}"))?;
        let challenge = match conn.recv().await {
            Ok(Message::AuthChallenge(c)) => c,
            Ok(Message::Bye) => return Err("被控端忙，已拒绝".to_string()),
            Ok(other) => return Err(format!("期望挑战，收到 {other:?}")),
            Err(e) => return Err(format!("收挑战失败: {e}")),
        };
        let salt = challenge.salt.clone().unwrap_or_default();
        let params = challenge
            .argon2
            .map(|a| Argon2Params {
                m_kib: a.m_kib,
                t_cost: a.t_cost,
                p_cost: a.p_cost,
            })
            .unwrap_or_default();
        let key =
            derive_pair_key(code, &salt, &params).map_err(|e| format!("配对码派生失败: {e}"))?;
        let proof = hrafnspan_auth::pair_proof(
            &key,
            &challenge.nonce,
            &id.client_id(),
            &challenge.device_id,
        );
        conn.send(&Message::AuthResponse(AuthResponse {
            client_id: id.client_id().to_vec(),
            proof: proof.to_vec(),
        }))
        .await
        .map_err(|e| format!("发证明失败: {e}"))?;
        match conn.recv().await {
            Ok(Message::AuthResult(r)) if !r.ok => return Err(format!("鉴权被拒: {}", r.reason)),
            Ok(Message::AuthResult(_)) => {}
            Ok(Message::Bye) => return Err("鉴权阶段被断开".to_string()),
            Ok(other) => return Err(format!("期望鉴权结果，收到 {other:?}")),
            Err(e) => return Err(format!("收鉴权结果失败: {e}")),
        }
        match conn.recv().await {
            Ok(Message::HelloAck(ack)) => Ok((conn, ack)),
            Ok(Message::Bye) => Err("被控端忙，已拒绝".to_string()),
            Ok(other) => Err(format!("期望 HelloAck，收到 {other:?}")),
            Err(e) => Err(format!("收 HelloAck 失败: {e}")),
        }
    }

    #[test]
    fn wrong_pair_code_is_rejected() {
        let rt = rt();
        rt.block_on(async {
            let listener = Listener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let identity = DeviceIdentity::generate();
            let server = async {
                let (mut conn, peer) = listener.accept().await.unwrap();
                authenticate(&mut conn, &identity, "12345678", peer).await
            };
            // 客户端故意用错误配对码派生证明。
            let client = async {
                let mut conn = Connection::connect(&addr.to_string()).await.unwrap();
                let challenge = match conn.recv().await.unwrap() {
                    Message::AuthChallenge(c) => c,
                    other => panic!("期望挑战，收到 {other:?}"),
                };
                let salt = challenge.salt.clone().unwrap_or_default();
                let params = challenge
                    .argon2
                    .map(|a| Argon2Params {
                        m_kib: a.m_kib,
                        t_cost: a.t_cost,
                        p_cost: a.p_cost,
                    })
                    .unwrap_or_default();
                let key = derive_pair_key("87654321", &salt, &params).unwrap();
                let proof = hrafnspan_auth::pair_proof(
                    &key,
                    &challenge.nonce,
                    &[1u8; 16],
                    &challenge.device_id,
                );
                conn.send(&Message::AuthResponse(AuthResponse {
                    client_id: vec![1u8; 16],
                    proof: proof.to_vec(),
                }))
                .await
                .unwrap();
                let mut reason = String::new();
                loop {
                    match conn.recv().await.unwrap() {
                        Message::AuthResult(r) => {
                            assert!(!r.ok, "错误配对码必须判失败");
                            reason = r.reason;
                        }
                        Message::Bye => break,
                        other => panic!("收到意外消息 {other:?}"),
                    }
                }
                reason
            };
            let (server_res, reason) = tokio::join!(server, client);
            assert!(
                !server_res.expect("鉴权不应报错"),
                "被控端必须拒绝错误配对码"
            );
            assert!(
                reason.contains("配对码"),
                "拒绝原因应说明配对码，实际是 {reason}"
            );
        });
    }

    #[test]
    fn input_before_start_stream_is_ignored() {
        let rt = rt();
        rt.block_on(async {
            let listener = Listener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let shared = Arc::new(HostShared::new());
            *shared.pair_code.lock().unwrap() = "12345678".to_string();
            let identity = Arc::new(DeviceIdentity::generate());
            let (_frame_tx, mut frame_rx) = mpsc::channel::<HostFrame>(FRAME_QUEUE);
            let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<HostCmd>();
            let server_shared = shared.clone();
            let server = tokio::spawn(async move {
                let (conn, peer) = listener.accept().await.unwrap();
                server_shared.clients.store(1, Ordering::Relaxed);
                serve_client(
                    server_shared,
                    identity,
                    conn,
                    peer,
                    &mut frame_rx,
                    &mut cmd_rx,
                )
                .await
            });

            let (mut conn, _ack) = client_connect(addr, "12345678").await.expect("握手应通过");
            // 开流之前的输入：不能进注入队列。
            conn.send(&Message::Input(InputEvent::MouseButtonDown {
                button: 0,
                x: 10,
                y: 20,
            }))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(150)).await;
            assert!(
                shared.inputs.lock().unwrap().is_empty(),
                "开流前的输入必须被丢弃"
            );

            conn.send(&Message::StartStream(StartStream {
                codec: CodecId::H264AnnexB,
                fps: 30,
                max_kbps: 8000,
            }))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            conn.send(&Message::Input(InputEvent::MouseButtonDown {
                button: 0,
                x: 640,
                y: 360,
            }))
            .await
            .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            {
                // 锁只在这段里持有：跨 await 持 std Mutex 会把网络线程一起卡住。
                let q = shared.inputs.lock().unwrap();
                assert_eq!(q.len(), 1, "开流后的输入应恰好入队一条");
                // 按下事件字段顺序：kind/按键号/x/y。
                assert_eq!((q[0].kind, q[0].a, q[0].b, q[0].c), (1, 0, 640, 360));
            }

            let _ = cmd_tx.send(HostCmd::Stop);
            let res = tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("服务端应退出")
                .expect("服务端任务不应 panic");
            assert!(res.is_ok(), "会话应以 Ok 结束: {res:?}");
        });
    }

    #[test]
    fn video_fragments_match_declared_length() {
        const PAYLOAD: usize = 100_000;
        let rt = rt();
        rt.block_on(async {
            let (mut server, mut client) = tcp_pair().await;
            let frame = HostFrame {
                data: vec![0xA5u8; PAYLOAD],
                keyframe: true,
                pts_us: 4_000_000,
            };
            let frag_count = PAYLOAD.div_ceil(FRAG_SIZE);
            let send = async {
                send_frame(&mut server, &frame, 7, 800, 1280)
                    .await
                    .expect("发帧")
            };
            let recv = async {
                let mut sum = 0usize;
                for i in 0..frag_count {
                    match client.recv().await.expect("收分片") {
                        Message::Video(v) => {
                            let h = FrameHeader::decode(&v).expect("解帧头");
                            assert_eq!(h.frame_id, 7);
                            assert_eq!(h.frag_count as usize, frag_count);
                            assert_eq!(h.frag_index as usize, i);
                            assert_eq!(h.total_len as usize, PAYLOAD);
                            assert!(h.is_keyframe());
                            assert_eq!(h.is_last_fragment(), i + 1 == frag_count);
                            sum += v.len() - FRAME_HEADER_LEN;
                        }
                        other => panic!("期望视频分片，收到 {other:?}"),
                    }
                }
                sum
            };
            let (sent, received) = tokio::join!(send, recv);
            assert_eq!(
                sent,
                PAYLOAD + frag_count * FRAME_HEADER_LEN,
                "发出去的字节数应等于载荷加上每片帧头"
            );
            assert_eq!(received, PAYLOAD, "分片载荷之和应等于整帧长度");
        });
    }

    #[test]
    fn second_client_is_rejected_while_first_is_served() {
        let rt = rt();
        rt.block_on(async {
            let listener = Listener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let shared = Arc::new(HostShared::new());
            *shared.pair_code.lock().unwrap() = "12345678".to_string();
            let identity = Arc::new(DeviceIdentity::generate());
            let (_frame_tx, frame_rx) = mpsc::channel::<HostFrame>(FRAME_QUEUE);
            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<HostCmd>();
            let server_shared = shared.clone();
            let server = tokio::spawn(async move {
                serve_listener(listener, server_shared, identity, frame_rx, cmd_rx).await;
            });

            let (conn, _ack) = client_connect(addr, "12345678")
                .await
                .expect("第一个应连上");
            assert_eq!(
                shared.clients.load(Ordering::Relaxed),
                1,
                "第一个控制端应已登记"
            );
            let err = match client_connect(addr, "12345678").await {
                Ok(_) => panic!("第二个控制端必须被拒"),
                Err(e) => e,
            };
            assert!(err.contains("忙"), "拒绝原因应为忙，实际是 {err}");

            drop(conn);
            // 会话里先吃掉一条 Stop；监听循环回到 accept 状态后再吃一条才退出。
            for _ in 0..3 {
                let _ = cmd_tx.send(HostCmd::Stop);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            tokio::time::timeout(Duration::from_secs(2), server)
                .await
                .expect("监听应退出")
                .expect("监听任务不应 panic");
        });
    }
}
