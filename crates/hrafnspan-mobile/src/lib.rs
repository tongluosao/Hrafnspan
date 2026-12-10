//! Android 控制端的原生核心。
//!
//! 只做三件事：把会话立起来、把 H.264 码流整帧交给 Java 侧、把触摸事件回传给被控端。
//! 解码与渲染交给系统 MediaCodec（Surface 直出），这里刻意不碰像素，否则手机上一次解码要多走两趟内存拷贝。
//!
//! 生命周期：Java 侧 orm_session_new 建对象，orm_connect 起后台线程（自带 current-thread runtime），orm_poll_frame 在解码线程里阻塞取帧，orm_stop / orm_free 收尾。
//! 所有函数都不 panic：失败都通过返回值 + orm_last_error 报告，跨 FFI 的 panic 会直接把 App 带走。

mod account_udp;
#[cfg(target_os = "android")]
mod jni_glue;

// 被控端（安卓当 host）：与上面的 OrSession 方向相反，但共用协议与传输层。
// 单独成模块，避免把「收流解码」和「推流编码」两套线程模型搅在一起。
pub mod host;
mod presence;
mod windows_sessions;

pub use host::{
    orm_host_force_keyframe, orm_host_free, orm_host_last_error, orm_host_last_input, orm_host_new,
    orm_host_pair_code, orm_host_poll_input, orm_host_push_frame, orm_host_send_notice,
    orm_host_start, orm_host_stats, orm_host_stop, orm_host_take_keyframe_request, HostSession,
    HostStats,
};

use std::collections::VecDeque;
use std::ffi::{c_char, c_int, CStr};
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

use hrafnspan_client::{
    bitrate::{BitrateController, BitratePolicy},
    Client, ClientConfig, ClientError, ClientEvent, DecoderFactory, FecController, FecPolicy,
    RelayEndpoint, SessionStage, SessionState, SessionStateHook, TlsMode, Transport,
};
use hrafnspan_codec::{CodecError, DecodedFrame, DecoderConfig, VideoDecoder};
use hrafnspan_proto::{
    CodecId, InputEvent, PenPhase, TouchPhase, TouchPoint, CAP_CODEC_HEVC, CAP_DISPLAY_MODE,
    CAP_PEN, CAP_TOUCH, MAX_TOUCH_POINTS, PEN_FLAG_BARREL, PEN_FLAG_ERASER, PEN_FLAG_INVERTED,
};
use tracing::{debug, error, info, warn};

/// 会话状态：Java 侧据此决定界面显示（连接中 / 出画 / 已断开 / 出错）。
pub const STATE_IDLE: i32 = 0;
pub const STATE_CONNECTING: i32 = 1;
pub const STATE_STREAMING: i32 = 2;
pub const STATE_CLOSED: i32 = 3;
pub const STATE_ERROR: i32 = 4;
pub const STATE_PAIR_CODE_REQUIRED: i32 = 5;
pub const STATE_PAIR_CODE_REJECTED: i32 = 6;
pub const STATE_AUTH_FAILED: i32 = 7;

/// 一帧码流的上限。4 Mbps 30fps 的平均帧只有十几 KB，关键帧也就几百 KB；8 MiB 是给 4K 关键帧留的余量。
///
/// 取 16 MiB 是为了裸 BGRA（对照用的 RawBgra）：一帧就是 宽×高×4，1080p 已经 8.29 MB，8 MiB 会让 raw 在 1080p 上**每帧都被丢**。
/// Java 侧 DecoderLoop 的上限与之对齐。
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// 录制音频旁路的内存上限：30 分钟 Opus 远小于这个数，留 200 MB 是给高码率音乐/异常长包的余量。
///
/// 超过就停止收音频、只继续录视频——宁可录成无声，也不能把手机内存撑爆。
const REC_AUDIO_MAX_BYTES: usize = 200 * 1024 * 1024;

/// `orm_poll_frame` 的 out_flags 位定义（与 Java 侧 DecoderLoop 的常量一一对应）。
///
/// bit0 关键帧（H.264 只有 IDR、H.265 是 IRAP）、bit1 该帧是裸 BGRA、bit2 解码器重建通告（不是码流：8 字节「宽、高」小端）。
pub const FLAG_KEYFRAME: c_int = 1;
pub const FLAG_RAW: c_int = 2;
pub const FLAG_RESET: c_int = 4;

/// 队列上限。手机上解码偶尔比网络慢，排队 16 帧（约半秒）足够吸收抖动；
/// 再多只会让画面越来越滞后——延迟优先是这类产品的铁律。
const MAX_QUEUED_FRAMES: usize = 16;

/// 音频包队列上限。Opus 一包 20 ms，100 包 = 2 秒：再长就只能丢——声音晚两秒还不如没有声音。
/// 待播 PCM 队列的**目标深度**：10 块 = 10 × 20 ms ≈ 200 ms。
///
/// 不用「满 100 块才丢」的纯上限：那样网络抖一下就会积 2 秒，声音比画面慢两秒。
/// 延迟优先，超过 200 ms 就丢最旧的块（听得出一次咔哒，但时间轴立刻回到正轨）。
const AUDIO_TARGET_DEPTH: usize = 10;
/// 开播前的预热深度：播放线程还没开始取包时允许积压 1 秒，避免连接瞬间丢音。
const AUDIO_WARMUP_DEPTH: usize = 50;
/// 队列的硬上限：消费端卡住时的兜底，绝不无限长。
const MAX_QUEUED_AUDIO_PACKETS: usize = 100;

/// 自适应码率的下限。再低画质就没法看了，宁可让画面变卡也别把它压到这个数以下。
const ABR_MIN_KBPS: u32 = 600;

/// 换网迁移的观察窗口：rebind 只是把 QUIC 端点换到一个新套接字，QUIC 的路径校验与对端 NAT 是否放行是另一回事
/// （打洞过的 P2P 路径尤其可能失败，因为对端 NAT 里放行的是旧端口）。
/// 所以「迁移成功」只能靠「还能不能收到帧」判定：窗口内收到新帧就记 `quic_migrated`，到点还没有就回退完整重连。
const MIGRATE_GRACE: Duration = Duration::from_secs(6);
const DIRECT_PEER_IDLE_TIMEOUT: Duration = Duration::from_secs(10);

/// 剪贴板图片的字节上限（24 MiB ≈ 6.3 MP 的 BGRA）。
///
/// 4K 全屏截图 33 MB 会直接顶满一个进程的堆预算，所以宁可拒收并如实告诉用户；发送方向由协议本身再校验一次。
const MAX_CLIP_IMAGE_BYTES: usize = 24 * 1024 * 1024;

/// 交互统计，布局固定，Java 侧按 48 字节 ByteBuffer 直接读。
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct OrStats {
    pub state: i32,
    pub width: i32,
    pub height: i32,
    /// 最近一秒的解码帧率乘 10（避免浮点跨 FFI）。
    pub fps_x10: i32,
    pub frames: i64,
    pub bytes: i64,
    pub dropped: i64,
    pub queued: i32,
    pub _pad: i32,
}

/// Java 侧轮询到的一帧。
struct OrFrame {
    data: Vec<u8>,
    keyframe: bool,
    /// 是否裸 BGRA（RawBgra 编码）。false = H.264 Annex-B。
    ///
    /// 一帧来自哪种编码必须随帧走，不能靠「当前设置是什么」去猜：切换编码会重建会话，队列里可能还压着上一编码的帧，Java 侧按错的那条路解就是黑屏或崩溃。
    raw: bool,
    /// 「解码器已重建」通告（不是码流）：data 里是 8 字节「宽、高」小端。
    ///
    /// 被控端换分辨率时会按新尺寸重建编码器，控制端 client 看到帧头尺寸变了就会重建「透传解码器」，而 Java 侧那个 MediaCodec 实例并没有人动它。
    /// 没有这条通告，新码流会被继续喂进按旧尺寸 configure 的 MediaCodec，现象就是满屏绿块/蓝块的花屏、状态行还停在旧分辨率。
    /// 所以解码器一重建就往队列里压一条通告，Java 侧见到就 release + 等新关键帧重配。
    reset: bool,
}

/// 码流队列：Rust 线程往里塞，Java 解码线程阻塞取。
struct FrameQueue {
    items: Mutex<VecDeque<OrFrame>>,
    ready: Condvar,
    closed: AtomicBool,
    dropped: AtomicU64,
    /// 累计入队帧数。码率自适应要拿它和「目标帧率」比，判断链路是不是供不上。
    pushed: AtomicU64,
    /// 队列里帧的编码。关键帧判定必须按编码走：H.264 看 IDR（NAL 5），H.265 看 IRAP（NAL 16..21）。
    ///
    /// 固定按 H.264 判会让 H.265 的关键帧永远被标成非关键帧，Java 侧会一直等一个永远不来的起点。
    codec: AtomicU8,
}

impl FrameQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::new()),
            ready: Condvar::new(),
            closed: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            pushed: AtomicU64::new(0),
            codec: AtomicU8::new(CodecId::H264AnnexB.as_u8()),
        }
    }

    /// 记住本次会话的编码（解码器工厂建好队列后立刻调，早于第一帧入队）。
    fn set_codec(&self, codec: CodecId) {
        self.codec.store(codec.as_u8(), Ordering::Relaxed);
    }

    fn push(&self, data: &[u8]) -> bool {
        self.push_inner(data, false)
    }

    /// 裸帧入队：整帧（8 字节宽高头 + BGRA 像素）原样交给 Java。
    ///
    /// 连头一起给：Java 侧不必再调一次 FFI 问宽高，少一次跨语言调用，也少一个「尺寸从哪来」的时序依赖。
    fn push_raw(&self, data: &[u8]) {
        self.push_inner(data, true);
    }

    /// 压一条「解码器已重建」通告（width/height 为 0 表示尺寸未知，只要求重新 configure）。
    ///
    /// 先清空队列：旧帧是按旧尺寸/旧参数集编的，喂给重建后的解码器只会花屏；通告不涨 pushed（码率自适应按 pushed 算帧率）。
    fn push_reset(&self, width: u32, height: u32) {
        self.clear();
        let mut data = Vec::with_capacity(8);
        data.extend_from_slice(&width.to_le_bytes());
        data.extend_from_slice(&height.to_le_bytes());
        let mut items = match self.items.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        items.push_back(OrFrame {
            data,
            keyframe: false,
            raw: false,
            reset: true,
        });
        self.ready.notify_one();
    }

    /// 丢掉队列里现有的帧（切换编码时用：上一编码的帧对新解码路径毫无意义）。
    fn clear(&self) {
        match self.items.lock() {
            Ok(mut g) => g.clear(),
            Err(poisoned) => poisoned.into_inner().clear(),
        }
    }

    fn push_inner(&self, data: &[u8], raw: bool) -> bool {
        let oversized = data.len() > MAX_FRAME_BYTES;
        if oversized {
            warn!(bytes = data.len(), "单帧超出上限，丢弃");
        }
        let keyframe = raw || (!oversized && is_keyframe(data, self.codec.load(Ordering::Relaxed)));
        let mut items = match self.items.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !raw && (oversized || items.len() >= MAX_QUEUED_FRAMES) {
            // A dropped reference invalidates queued deltas. Keep the format
            // reset marker, so the next keyframe opens on the right surface.
            let before = items.len();
            items.retain(|frame| frame.reset);
            let dropped = before - items.len() + usize::from(!keyframe);
            self.dropped.fetch_add(dropped as u64, Ordering::Relaxed);
            if !keyframe {
                return false;
            }
        } else if oversized {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        } else if items.len() >= MAX_QUEUED_FRAMES {
            items.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        items.push_back(OrFrame {
            data: data.to_vec(),
            // 裸帧天然可独立解码，不存在 P 帧依赖。
            keyframe,
            raw,
            reset: false,
        });
        self.pushed.fetch_add(1, Ordering::Relaxed);
        self.ready.notify_one();
        true
    }

    fn pop(&self, timeout: Duration) -> Option<OrFrame> {
        let deadline = Instant::now() + timeout;
        let mut items = match self.items.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if let Some(frame) = items.pop_front() {
                return Some(frame);
            }
            if self.closed.load(Ordering::Relaxed) {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let wait = deadline - now;
            let (guard, _) = match self.ready.wait_timeout(items, wait) {
                Ok(pair) => pair,
                Err(poisoned) => poisoned.into_inner(),
            };
            items = guard;
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        self.ready.notify_all();
    }

    fn pushed(&self) -> u64 {
        self.pushed.load(Ordering::Relaxed)
    }

    fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn len(&self) -> usize {
        match self.items.lock() {
            Ok(g) => g.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        }
    }
}

/// 建解码器之前必须做的两件事：把这一路的尺寸写进 stats、给 Java 压一条重建通告。
///
/// 这是链路的契约：client 每重建一次解码器（首连、换分辨率、换编码）都会调它，Java 侧收到通告就 release 旧 MediaCodec 并按新尺寸重配。
/// 尺寸以 dec_cfg 为准而不是自己从码流解析：HEVC 的 SPS 这里没有解析器，而 client 手里的尺寸来自协议帧头（被控端按采集器真实尺寸填），两种编码都准。
fn prepare_decoder(queue: &FrameQueue, dims: &(AtomicU32, AtomicU32), cfg: &DecoderConfig) {
    if cfg.width > 0 && cfg.height > 0 {
        dims.0.store(cfg.width, Ordering::Relaxed);
        dims.1.store(cfg.height, Ordering::Relaxed);
    }
    queue.push_reset(cfg.width, cfg.height);
}

/// 记一次帧到达，顺手更新「帧间隔」。
///
/// 放在解码器入口而不是 client 里：手机端的解码器就是 client 的 `decode` 回调，两边拿到的是同一帧，不必为这一个数字再往 client 加计数。
fn note_frame_arrival(shared: &Shared) {
    let now = Instant::now();
    if let Ok(mut g) = shared.last_frame_at.lock() {
        if let Some(prev) = *g {
            // 上限 2 s：手机休眠/切后台回来时间隔会到几十秒，显示它没有意义。
            let ms = now.duration_since(prev).as_millis().min(2_000) as u32;
            let avg = smooth_frame_ms(shared.frame_ms.load(Ordering::Relaxed), ms);
            shared.frame_ms.store(avg, Ordering::Relaxed);
        }
        *g = Some(now);
    }
}

/// 平滑后的帧间隔（毫秒）：新样本占 1/8 权重。
///
/// 不能直接存「上一帧到这一帧」：补发/突发到达会让单帧间隔瞬间掉到几毫秒（看起来像 250 fps，而实际只有 26 fps）；
/// 指数平均两秒内就能收敛，又不会被单次突发带跑。prev 为 0 表示还没有样本。
fn smooth_frame_ms(prev_avg: u32, ms: u32) -> u32 {
    if prev_avg == 0 {
        ms
    } else {
        // +4 是四舍五入：整数除法下 40 与 33 的差只剩 7 时向下取整会卡住，平均值永远回不到新值。
        (prev_avg * 7 + ms + 4) / 8
    }
}

/// 透传解码器：不解码，只把整帧 Annex-B 交给队列，由 MediaCodec 解。
///
/// 借助 client 的解码器注入点，等于免费复用了它全部的收帧、补发、关键帧请求与重连逻辑。
struct PassthroughDecoder {
    queue: Arc<FrameQueue>,
    dims: Arc<(AtomicU32, AtomicU32)>,
    /// 只用来记"相邻两帧的到达间隔"，不参与解码。
    shared: Arc<Shared>,
    /// 本会话的编码：H.265 会话必须如实上报，否则等于对上层撒谎。
    codec: CodecId,
}

impl VideoDecoder for PassthroughDecoder {
    fn codec(&self) -> CodecId {
        self.codec
    }

    fn name(&self) -> &'static str {
        "android-passthrough"
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>, CodecError> {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        // 尺寸的正常来源是解码器工厂：client 每一次建解码器都会把尺寸写进 dims。
        // 这里只在 dims 还是 0（工厂没拿到尺寸，例如对端 HelloAck 报 0）时从 SPS 兜一次底——SPS 在码流里周期性重发，不需要每帧解析。
        if self.dims.0.load(Ordering::Relaxed) == 0 {
            if let Some((w, h)) = sps_dimensions(data) {
                self.dims.0.store(w, Ordering::Relaxed);
                self.dims.1.store(h, Ordering::Relaxed);
                info!(width = w, height = h, "从 SPS 解析到画面尺寸");
            }
        }
        note_frame_arrival(&self.shared);
        if !self.queue.push(data) {
            return Err(CodecError::Platform("安卓视频队列丢失参考帧".into()));
        }
        Ok(Vec::new())
    }
}

/// 裸帧透传解码器：不转码，只校验 8 字节宽高头、记下尺寸，再把整帧交给队列。
///
/// 不用 client 自带的 RawDecoder：那会走 ClientEvent::Frame，多一次 BGRA→BGRA 的整帧拷贝（5–8 MB/帧），而 Java 侧反正要按 Bitmap 再排一次。
/// 这里复用与 H.264 同一条队列，Java 侧只按帧上的 raw 标志分叉。
struct RawPassthroughDecoder {
    queue: Arc<FrameQueue>,
    dims: Arc<(AtomicU32, AtomicU32)>,
    shared: Arc<Shared>,
}

impl VideoDecoder for RawPassthroughDecoder {
    fn codec(&self) -> CodecId {
        CodecId::RawBgra
    }

    fn name(&self) -> &'static str {
        "android-raw-passthrough"
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>, CodecError> {
        // 布局与 hrafnspan-codec::raw 一致：宽、高（小端 u32）+ 逐行 BGRA。
        if data.len() < 8 {
            return Err(CodecError::InvalidStream("裸帧数据过短".into()));
        }
        let w = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let h = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        if w == 0 || h == 0 || w > 16384 || h > 16384 {
            return Err(CodecError::InvalidStream(format!("裸帧尺寸非法: {w}x{h}")));
        }
        let need = w as usize * h as usize * 4;
        if data.len() < 8 + need {
            return Err(CodecError::InvalidStream(format!(
                "裸帧像素不足: 期望 {need} 实际 {}",
                data.len() - 8
            )));
        }
        // 尺寸先写再入队：Java 侧拿到帧时 stats 里已经有真实分辨率（触摸坐标映射要用）。
        self.dims.0.store(w, Ordering::Relaxed);
        self.dims.1.store(h, Ordering::Relaxed);
        note_frame_arrival(&self.shared);
        self.queue.push_raw(&data[..8 + need]);
        Ok(Vec::new())
    }
}

/// Java 侧发过来的异步动作。
enum Cmd {
    Input(InputEvent),
    Presence(presence::Presence),
    /// 输入法提交的文本：走 InputText 通道，由被控端按 Unicode 注入，
    /// 不受键盘布局影响（中文、日文、emoji 都靠这条路径）。
    Text(String),
    Keyframe,
    /// 上传文件到被控端（控制端 → 被控端）。`dir` 是远端落盘目录，空串表示对端默认目录。
    Upload {
        path: String,
        dir: String,
    },
    /// 同上，但强制按「目录树的一层」发送：`dir` 为空时也走 FileStartTree，
    /// 接收端才会把这一层记进目录清单（否则它分不清单文件和树根文件）。
    UploadTree {
        path: String,
        dir: String,
    },
    /// 请求被控端把某个路径推过来（被控端 → 控制端，落进 `recv_dir`）。
    Pull {
        path: String,
    },
    /// 本机剪贴板文本（控制端 → 被控端）。
    Clipboard(String),
    /// 本机剪贴板图片（控制端 → 被控端），自上而下 32bpp BGRA。
    ///
    /// 带尺寸而不是只带裸字节：接收端要按尺寸分配/校验，尺寸错了就是越界读。
    ClipboardImage {
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    },
    /// 麦克风 PCM（48 kHz 单声道）上行；会话线程里排队编码成 Opus 再发 VoiceFrame。
    Voice(Vec<i16>),
    /// 会话中改目标码率（kbps）：请求被控端编码器调整，是否接受由它决定。
    Bitrate(u32),
    /// 会话中改采集帧率：被控端不重建采集器，只重排下一帧的截止时间。
    Fps(u8),
    /// 切换编码（H.264 ↔ 裸 BGRA）。
    ///
    /// 必须重连：被控端只在 StartStream 里读一次 codec 并据此建编码器（agent main.rs:4910-5009），会话中途的 StartStream 会被静默忽略。
    /// 这里改掉 cfg.codec 后结束本段会话，由外层重连循环用新编码重新握手——界面上只是画面闪一下，不换 Activity、不丢会话设置。
    Codec(CodecId),
    /// 切换被控端采集的显示器（多屏机器上「换一块屏看」）。
    SetOutput(u32),
    /// 请求被控端每块显示器的真实模式表（分辨率预设要用它，不能自己瞎编）。
    RequestModes,
    Management(hrafnspan_proto::ManagementRequest),
    /// 按显示器序号切换显示模式。refresh=0 表示沿用当前刷新率。
    SetOutputMode {
        follow_controller: bool,
        output: u32,
        width: u32,
        height: u32,
        refresh: u32,
    },
    /// 开始把收到的画面录到 `path`（`.h264` 裸流 + 同名索引，停止时再导 MP4）。
    RecordStart {
        path: String,
    },
    /// 停止录制并收尾：写索引、导出 MP4，结果写进 `Shared.rec_*`。
    RecordStop,
    Stop,
}

/// 文件传输的对外状态：Java 侧每秒读一次，用来在状态条上显示进度。
#[derive(Default)]
struct Transfer {
    /// 是否有传输在推进（上传期间为 true）。
    active: bool,
    /// 最近一次传输是否成功（active=false 之后才有意义）。
    ok: bool,
    name: String,
    sent: u64,
    total: u64,
    /// 失败原因；成功或未开始为空。
    err: String,
    /// 本次传输的续传起点：对端在 FileAccept 里报的「已有字节数」，0 表示从头传。
    ///
    /// 不复用 sent：sent 会一路增长，而「这次是续传、跳过了多少」是本次传输的固定属性；界面据此显示「继续传输 N%」。
    resume_from: u64,
}

/// 一块屏的模式表：屏号、当前模式、驱动报出的可选模式（宽, 高, 刷新率）。
///
/// 用元组而不是 proto 结构体：FFI 只把它拼成文本；四层嵌套写在字段声明上会被 clippy 判成「类型过于复杂」，所以起个名字。
type ModeEntry = (u32, (u32, u32, u32), Vec<(u32, u32, u32)>);

/// 每秒刷新的几项统计，专门喂状态栏。
///
/// 不直接从 Client 读：stats() 会推进内部窗口，界面线程随时可能在读；落在这里，UI 就不会因为读到半个窗口而显示跳变的数字。
#[derive(Clone, Copy, Default)]
struct StatsBrief {
    stream_settings: Option<hrafnspan_proto::StreamSettings>,
    /// 本会话收到的总帧数（loss 的分母）。
    frames: u64,
    /// 稳态缺帧数（不含启动窗口），分子只用它：启动期的缺帧不是链路问题。
    gaps_steady: u64,
    /// 靠 FEC 救回来的分片数。
    fec_recovered: u64,
    /// 窗口内瞬时码率（Mbps）。
    mbps: f64,
    /// 帧间隔抖动（微秒）：界面必须除以 1000 再显示，否则 7.9 ms 会打成「7889 ms」。
    jitter_us: u64,
    /// 当前 ABR 目标码率（kbps）。0 表示这次会话没有跑自适应（用户自己管码率），界面这时只该显示实测码率。
    ///
    /// 来源是 BitrateController::current_kbps()：面板写死用户设定值时，用户完全看不出链路已经降级。
    target_kbps: u32,
    /// 接收队列里还没被解码器取走的帧数。和丢包是两件事：它高说明本机解码跟不上，
    /// 丢包高才是链路问题，界面分开显示才不会互相甩锅。
    queue: u32,
}

impl StatsBrief {
    /// 从一次统计快照抄出状态栏要的几项。
    ///
    /// 调用方必须保证「一拍只取一次 stats()」——它会推进统计窗口，连取两次的那一次窗口会被上一次清空，mbps 就变成 0.0。
    fn from_stats(s: &hrafnspan_client::StatsSnapshot) -> Self {
        Self {
            stream_settings: s.stream_settings,
            frames: s.frames,
            gaps_steady: s.gaps_steady,
            fec_recovered: s.fec_recovered,
            mbps: s.window_mbps,
            jitter_us: s.jitter_us,
            // 这两个不在 StatsSnapshot 里：目标码率是 ABR 控制器的决定，队列深度是本机接收队列的长度，都由会话线程在同一个 tick 补齐（见 with_session）。
            target_kbps: 0,
            queue: 0,
        }
    }

    /// 补齐会话级的两个数字：ABR 当前目标、接收队列深度。
    ///
    /// 刻意不塞进 from_stats：那个函数的契约是「一次快照的逐字段搬运」，多两个它拿不到的值会让人以为 StatsSnapshot 里也有。
    fn with_session(mut self, target_kbps: u32, queue: u32) -> Self {
        self.target_kbps = target_kbps;
        self.queue = queue;
        self
    }

    /// 丢包率百分比（0..=100）。
    ///
    /// 一帧都没收到时给 0 而不是 NaN/100：那是「还没开始」，不是「全丢了」。
    fn loss_pct(&self) -> f64 {
        if self.frames == 0 {
            return 0.0;
        }
        let pct = self.gaps_steady as f64 * 100.0 / self.frames as f64;
        pct.clamp(0.0, 100.0)
    }

    /// 一行统计文本，给 Android 状态栏直接贴。
    ///
    /// 保持 key=value 空格分隔：Java 侧逐个 token 取值，多两个字段对老解析器只是「不认识的 key」；target=0 表示没有 ABR 目标。
    fn line(&self) -> String {
        let mut line = format!(
            "loss={:.1} fec={} gap={} mbps={:.1} jitter={} target={} queue={}",
            self.loss_pct(),
            self.fec_recovered,
            self.gaps_steady,
            self.mbps,
            self.jitter_us,
            self.target_kbps,
            self.queue
        );
        if let Some(settings) = self.stream_settings {
            line.push_str(&format!(
                " requested={} applied={} requested_fps={} applied_fps={}",
                settings.requested_kbps,
                settings.applied_kbps,
                settings.requested_fps,
                settings.applied_fps
            ));
        }
        line
    }
}

#[derive(Default)]
struct RemoteCursor {
    x: i32,
    y: i32,
    visible: bool,
    shape: Option<hrafnspan_proto::CursorShape>,
}

struct Shared {
    cursor: Mutex<RemoteCursor>,
    session_selection: hrafnspan_client::SessionSelectionHub,
    session_choices: Mutex<String>,
    queue: Arc<FrameQueue>,
    dims: Arc<(AtomicU32, AtomicU32)>,
    /// 期望/当前编码（CodecId 的数值）。连上之前是用户偏好，连上之后是实际在跑的编码；
    /// 会话线程每一轮握手前读它，切换编码时写它。
    codec: AtomicU32,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<Cmd>,
    state: AtomicU32,
    /// 会话阶段（SessionStage 的 code，0..=6）。比 state 细一档：state 只回答「连上了没有」，阶段回答「卡在解析地址还是等首帧」。
    ///
    /// 用户看到的「一直在转圈」必须能分清是哪一段，否则排障只能靠猜。
    stage_code: AtomicU32,
    /// 进入当前阶段后经过的毫秒数，用来显示"已等待 N ms"。
    stage_elapsed_ms: AtomicU64,
    /// 阶段的补充说明（换腿时"正在切换到中继"/"正在重连"）；空串表示沿用阶段自带文案。
    stage_note: Mutex<&'static str>,
    /// 媒体实际路径（Client::route()）：direct / punch / relay。空串 = 还没连上。
    ///
    /// 「中继回退」在用户那里表现为「突然糊了/变慢了」，没有这一项就没法解释，也没法核实打洞到底成没成。
    route: Mutex<String>,
    peer_host: Mutex<String>,
    /// 相邻两帧的到达间隔（毫秒），0 = 还没有两帧可比。
    ///
    /// 这是**本机实测**的入队节奏，不是端到端延迟：跨机两端时钟不同源，拿 capture_ts 相减会得出负值或天上掉下来的数；界面上标注为「帧间隔」。
    frame_ms: AtomicU32,
    /// 上一帧进入解码器的时刻：只给 frame_ms 用。
    last_frame_at: Mutex<Option<Instant>>,
    /// 握手协商出的对端能力位（HelloAck.caps，0 表示还没握手）。
    ///
    /// 原始触摸/手写笔的 FFI 入口拿它当闸门：对端没声明对应能力就明确回「未启用」，而不是把事件发过去让对端当未知变体丢掉。
    peer_caps: AtomicU64,
    /// 握手时对端回报的设备公钥指纹（SHA-256 前 8 字节，16 位小写十六进制）。
    ///
    /// 空串 = 还没握手完成。每轮拨号前清空、握手成功后写入——Android 侧靠它做 TOFU 首连确认与指纹变化告警，不能拿上一次连接的值冒充这一次。
    peer_fp: Mutex<String>,
    /// 握手时对端自报的设备友好名（HelloAck.device_name，可空）。
    ///
    /// 和 peer_fp 同一时刻写入：每轮拨号前清空、握手成功后写入。空串 = 还没握手或对端没配名字——Android 侧据此决定「标题用设备名还是回落地址」。
    peer_name: Mutex<String>,
    presence_trust: Mutex<String>,
    frames: AtomicU64,
    bytes: AtomicU64,
    fps_x10: AtomicU32,
    last_error: Mutex<String>,
    closed: AtomicBool,
    auto_reconnect: AtomicBool,
    stop_notify: tokio::sync::Notify,
    /// 帧率统计窗口：(窗口起点, 这一窗里的帧数)。Java 侧每秒读一次 fps_x10。
    fps_win: Mutex<(Instant, u32)>,
    /// 文件传输状态。控制面只有一个线程在改，锁只为了跨 FFI 读。
    transfer: Mutex<Transfer>,
    /// 拉取方向的接收状态（进度与最近结果），同上：会话线程写、FFI 读。
    recv: Mutex<RecvState>,
    /// 对端推来的剪贴板文本，等 UI 线程来取（拉模型：会话线程只写，取走即清空）。
    clipboard_in: Mutex<Option<String>>,
    /// 被控端发来的剪贴板图片（宽、高、BGRA 像素）；只保留最新一张，Java 侧读完即清。
    clip_img_in: Mutex<Option<(u32, u32, Vec<u8>)>>,
    /// 被控端声明的音频参数 (采样率, 声道)。None 表示还没收到 AudioFormat。
    audio_fmt: Mutex<Option<(u32, u32)>>,
    /// 待播放的 PCM 队列（48 kHz 立体声交错 i16）。Rust 侧解好 Opus，Java 只管写 AudioTrack。
    audio_pcm: Mutex<std::collections::VecDeque<Vec<i16>>>,
    /// 因为队列超过目标深度而丢掉的音频块数（丢 20ms 比拖慢整条链路好）。
    audio_dropped: AtomicU64,
    /// 用 PLC（丢包隐藏）补出来的音频块数。
    audio_plc: AtomicU64,
    /// 播放线程已经从队列里取走的块数。用来区分「刚开播还没开始消费」和「真的在消费」。
    audio_pops: AtomicU64,
    /// 待上行的麦克风 PCM。有界：麦克风比网络快时丢最旧的，宁可少一段也不要越积越久。
    mic_q: Mutex<std::collections::VecDeque<Vec<i16>>>,
    /// 上行语音已发送的块数，信息面板用。
    mic_blocks: AtomicU64,
    /// 因为队列满而丢掉的麦克风块数。
    mic_dropped: AtomicU64,
    /// 被控端推来的显示器列表：(序号, 单行描述)。没有多屏时也至少有一条。
    ///
    /// 拉模型：会话线程收到 OutputList 就整表替换，FFI 读的时候只加锁拷贝一次。
    outputs: Mutex<Vec<(u32, String)>>,
    /// 每块屏的模式表：序号、当前模式、驱动报出的可选模式；FFI 只要拼文本，没必要把 proto 类型也暴露出去。
    modes: Mutex<Vec<ModeEntry>>,
    management_reply: Mutex<String>,
    display_mode_reply: Mutex<Option<hrafnspan_proto::DisplayModeResult>>,
    capture_waiting: AtomicBool,
    offline_return: Mutex<String>,
    account_udp: Mutex<Option<account_udp::Prepared>>,
    connected_target: Mutex<String>,
    /// 最近一次 ping/pong 的往返时延（毫秒）。0 表示还没测到。
    ///
    /// 显示它是为了分清「卡」是本地没帧（丢帧/队列满）还是路上绕远了（时延高）——两者处置完全不同。
    rtt_ms: AtomicU64,
    /// 最近一次统计快照里 UI 要用的几项（每秒刷新）。FFI 只读。
    brief: Mutex<StatsBrief>,
    /// 录制状态：是否在录、正在写的文件、已写字节、上一次失败原因。
    ///
    /// 会话线程是唯一写者，FFI 只读：用一个锁把四个字段绑在一起，免得 UI 读到「在录但路径还是上一段的」。
    rec: Mutex<RecordState>,
}

/// 录制状态。`path` 在录制中是 `.h264` 裸流路径，停止后换成导出的 `.mp4`。
///
/// 前四个字段是 Java 侧一直以来的契约（`active|path|bytes|err`），后四个是带声音后追加的音频信息；老解析代码只读前四段，多出来的段不会破坏它。
#[derive(Default, Clone)]
struct RecordState {
    active: bool,
    path: String,
    bytes: u64,
    err: String,
    /// 本次录制是否尝试带声音（默认 true；对端没开音频时会是「有意图但无包」）。
    audio_enabled: bool,
    /// 实际旁路保存的 Opus 包数。
    audio_packets: u64,
    /// 旁路保存的 Opus 字节数。
    audio_bytes: u64,
    /// 音频侧的提示（不是失败）：超限、没有收到包、丢包等。
    audio_note: String,
}

/// 拉取（被控端 → 控制端）的接收状态：正在收什么、收到哪，以及最近一次的结局。
///
/// 文件多大、叫什么、收到多少只有 Rust 侧的接收器知道；而「上次没下完」的记录要在重连后显示真实进度、并在收成功后清掉，所以这几个数必须跨 FFI 露出去。
/// 一次只允许一个传输，因此一个结构体就够。
#[derive(Default, Clone)]
struct RecvState {
    /// 是否正在接收（FileStart 之后、FileFinish/Cancel 之前）。
    active: bool,
    /// 对端声明的文件名。
    name: String,
    /// 已收字节。
    written: u64,
    /// 对端声明的大小。
    total: u64,
    /// 最近一次收完是否成功；从没收到过也为 false。
    last_ok: bool,
    /// 最近一次收完的落盘路径（失败时为空）。
    last_path: String,
}

/// 录制期间的 Opus 旁路缓冲。
///
/// 不落单独文件：手机端最终只交付一个 MP4，多写一份 `.opus` 既占空间还要多删一次。
/// 包按到达顺序保存，导出时一个包一个 MP4 sample；每包固定 20 ms（960 个 48 kHz 采样），与 `Mp4Opus::new` 的约定一致。
struct RecordAudio {
    packets: Vec<Vec<u8>>,
    bytes: usize,
    /// 到达过的最大 seq，用来数缺口；不按时间戳重排（Opus 包按解码顺序写）。
    last_seq: Option<u32>,
    gaps: u64,
    capped: bool,
}

/// 旁路写入结果：正常保存、空包跳过、或刚刚撞上内存上限。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioPush {
    Saved,
    Skipped,
    Capped,
}

impl RecordAudio {
    fn new() -> Self {
        Self {
            packets: Vec::new(),
            bytes: 0,
            last_seq: None,
            gaps: 0,
            capped: false,
        }
    }

    /// 收一个包。`data` 是移动进来的，不再复制一次。
    fn push(&mut self, seq: u32, _capture_ts_us: u64, data: Vec<u8>) -> AudioPush {
        if self.capped || data.is_empty() {
            return AudioPush::Skipped;
        }
        if self.bytes + data.len() > REC_AUDIO_MAX_BYTES {
            self.capped = true;
            return AudioPush::Capped;
        }
        if let Some(last) = self.last_seq {
            if seq > last.saturating_add(1) {
                self.gaps += u64::from(seq - last - 1);
            }
        }
        self.last_seq = Some(match self.last_seq {
            Some(last) => last.max(seq),
            None => seq,
        });
        self.bytes += data.len();
        self.packets.push(data);
        AudioPush::Saved
    }

    fn note(&self) -> String {
        if self.capped {
            return format!(
                "音频旁路超过 {} MB，已停止收音频（视频继续）",
                REC_AUDIO_MAX_BYTES / 1024 / 1024
            );
        }
        if self.packets.is_empty() {
            return "没有收到音频包，已导出无声视频".to_string();
        }
        if self.gaps > 0 {
            return format!("音频丢包 {} 包，未补静音（时间轴可能偏移）", self.gaps);
        }
        String::new()
    }
}

impl Shared {
    fn update_cursor(
        &self,
        snapshot: Option<(i32, i32, bool, Option<&hrafnspan_proto::CursorShape>)>,
    ) {
        let mut current = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        let Some((x, y, visible, shape)) = snapshot else {
            *current = RemoteCursor::default();
            return;
        };
        current.x = x;
        current.y = y;
        current.visible = visible;
        if current.shape.as_ref().map(|shape| shape.id) != shape.map(|shape| shape.id) {
            current.shape = shape.cloned();
        }
    }

    fn set_error(&self, msg: impl Into<String>) {
        let msg = msg.into();
        warn!(error = %msg, "会话错误");
        if let Ok(mut g) = self.last_error.lock() {
            *g = msg;
        }
    }

    /// 记一帧并滚动计算帧率。窗口到 1 秒就把结果写进 fps_x10，避免 UI 自己算。
    fn note_frame(&self) {
        let mut g = match self.fps_win.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let elapsed = g.0.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let fps10 = (g.1 as f64 * 10.0 / elapsed.as_secs_f64()) as u32;
            self.fps_x10.store(fps10, Ordering::Relaxed);
            *g = (Instant::now(), 1);
        } else {
            g.1 += 1;
        }
    }

    fn transfer_begin(&self, name: &str, total: u64) {
        let mut g = self.transfer.lock().unwrap_or_else(|p| p.into_inner());
        *g = Transfer {
            active: true,
            ok: false,
            name: name.to_owned(),
            sent: 0,
            total,
            err: String::new(),
            resume_from: 0,
        };
    }

    /// 记下本次续传的起点（对端已有的字节数）。0 不用调用——[Self::transfer_begin] 已经置零。
    fn transfer_resume(&self, offset: u64) {
        let mut g = self.transfer.lock().unwrap_or_else(|p| p.into_inner());
        g.resume_from = offset;
    }

    fn transfer_progress(&self, sent: u64, total: u64) {
        let mut g = self.transfer.lock().unwrap_or_else(|p| p.into_inner());
        g.sent = sent;
        if total > 0 {
            g.total = total;
        }
    }

    fn transfer_done(&self, ok: bool, err: impl Into<String>) {
        let mut g = self.transfer.lock().unwrap_or_else(|p| p.into_inner());
        g.active = false;
        g.ok = ok;
        g.err = err.into();
    }

    /// 给 Java 侧的一行状态：`active|ok|name|sent|total|err|resume_from`。
    ///
    /// 分隔符用竖线，名字里的竖线/换行替换掉（给人看的，不需要可逆）；第七段是后加的续传起点，老解析代码只读前六段。
    fn transfer_text(&self) -> String {
        let g = self.transfer.lock().unwrap_or_else(|p| p.into_inner());
        format_transfer(&g)
    }

    /// 同步拉取方向：live 是接收器此刻的（文件名、已收、总大小）；None 表示不在收。
    ///
    /// 不在收时只清 active 与 written，保留上次的结局——Java 侧要拿它判断那条「上次没下完」的记录是删掉还是留下。
    fn recv_sync(&self, live: Option<(&str, u64, u64)>) {
        let mut g = self.recv.lock().unwrap_or_else(|p| p.into_inner());
        match live {
            Some((name, written, total)) => {
                g.active = true;
                g.name = name.to_owned();
                g.written = written;
                if total > 0 {
                    g.total = total;
                }
            }
            None => {
                g.active = false;
                g.written = 0;
            }
        }
    }

    /// 收完一份对端推来的文件（成功或失败）：把结局记下来供 Java 侧清记录。
    fn recv_done(&self, ok: bool, path: &str) {
        let mut g = self.recv.lock().unwrap_or_else(|p| p.into_inner());
        g.active = false;
        g.last_ok = ok;
        g.last_path = path.to_owned();
    }

    /// 给 Java 侧一行拉取状态：active|name|written|total|last_ok|last_path。
    fn recv_text(&self) -> String {
        let g = self.recv.lock().unwrap_or_else(|p| p.into_inner());
        format_recv(&g)
    }
}

/// 把传输状态拼成一行。独立成函数是为了能脱离 [Shared] 单测（Shared 要拉起整个会话结构）。
fn format_transfer(t: &Transfer) -> String {
    let name = t.name.replace(['|', '\n', '\r'], "_");
    let err = t.err.replace(['|', '\n', '\r'], " ");
    format!(
        "{}|{}|{}|{}|{}|{}|{}",
        u8::from(t.active),
        u8::from(t.ok),
        name,
        t.sent,
        t.total,
        err,
        t.resume_from
    )
}

/// 把拉取状态拼成一行。与 format_transfer 一样独立成函数，方便脱离 Shared 单测；竖线/换行替换成下划线（给人看，不需要可逆）。
fn format_recv(r: &RecvState) -> String {
    let name = r.name.replace(['|', '\n', '\r'], "_");
    let path = r.last_path.replace(['|', '\n', '\r'], "_");
    format!(
        "{}|{}|{}|{}|{}|{}",
        u8::from(r.active),
        name,
        r.written,
        r.total,
        u8::from(r.last_ok),
        path
    )
}

pub struct OrSession {
    shared: Arc<Shared>,
    /// 命令通道的收端：只在建会话时创建一次，启动线程时被取走。
    cmd_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Cmd>>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// 连接码原文：Some 时首次连接改走「按码里的候选地址逐个拨号 + 核对指纹」，
    /// 成功一次就清掉（之后换网重连钉在已解析出的地址上）。
    code: Option<String>,
    presence: Option<presence::Presence>,
}

mod sps {
    //! 最小 SPS 解析：只取宽高，为了把触摸坐标映射到桌面像素。
    //!
    //! 不为读两个整数去引入 FFmpeg/OpenH264——那是几百 KB 的依赖和一次解码器初始化。

    struct Bits<'a> {
        data: &'a [u8],
        pos: usize,
    }

    impl<'a> Bits<'a> {
        fn new(data: &'a [u8]) -> Self {
            Self { data, pos: 0 }
        }

        fn bit(&mut self) -> Option<u32> {
            let byte = *self.data.get(self.pos / 8)?;
            let shift = 7 - (self.pos % 8);
            self.pos += 1;
            Some(((byte >> shift) & 1) as u32)
        }

        fn bits(&mut self, n: u32) -> Option<u32> {
            let mut v = 0u32;
            for _ in 0..n {
                v = (v << 1) | self.bit()?;
            }
            Some(v)
        }

        fn ue(&mut self) -> Option<u32> {
            let mut zeros = 0u32;
            while self.bit()? == 0 {
                zeros += 1;
                if zeros > 31 {
                    return None;
                }
            }
            if zeros == 0 {
                return Some(0);
            }
            let rest = self.bits(zeros)?;
            Some((1u32 << zeros) - 1 + rest)
        }

        fn se(&mut self) -> Option<i32> {
            let ue = self.ue()?;
            let v = if ue % 2 == 0 {
                -((ue / 2) as i32)
            } else {
                ue.div_ceil(2) as i32
            };
            Some(v)
        }
    }

    /// 去掉防竞争字节（00 00 03 -> 00 00），否则位偏移会被 0x03 带歪。
    fn unescape(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(payload.len());
        let mut zeros = 0;
        for &b in payload {
            if zeros >= 2 && b == 3 {
                zeros = 0;
                continue;
            }
            if b == 0 {
                zeros += 1;
            } else {
                zeros = 0;
            }
            out.push(b);
        }
        out
    }

    fn skip_scaling_list(bits: &mut Bits<'_>, size: usize) -> Option<()> {
        let mut last: i32 = 8;
        let mut next: i32 = 8;
        for _ in 0..size {
            if next != 0 {
                let delta = bits.se()?;
                next = (last + delta + 256) % 256;
            }
            if next != 0 {
                last = next;
            }
        }
        Some(())
    }

    fn parse_sps(payload: &[u8]) -> Option<(u32, u32)> {
        let rbsp = unescape(payload);
        let mut bits = Bits::new(&rbsp);
        let profile_idc = bits.bits(8)?;
        bits.bits(8)?;
        bits.bits(8)?;
        bits.ue()?; // seq_parameter_set_id
        let high_profiles = [
            100u32, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135,
        ];
        if high_profiles.contains(&profile_idc) {
            let chroma = bits.ue()?;
            if chroma == 3 {
                bits.bit()?; // separate_colour_plane_flag
            }
            bits.ue()?; // bit_depth_luma_minus8
            bits.ue()?; // bit_depth_chroma_minus8
            bits.bit()?; // qpprime_y_zero_transform_bypass_flag
            if bits.bit()? == 1 {
                let lists = if chroma == 3 { 12 } else { 8 };
                for i in 0..lists {
                    if bits.bit()? == 1 {
                        let size = if i < 6 { 16 } else { 64 };
                        skip_scaling_list(&mut bits, size)?;
                    }
                }
            }
        }
        bits.ue()?; // log2_max_frame_num_minus4
        let poc_type = bits.ue()?;
        if poc_type == 0 {
            bits.ue()?;
        } else if poc_type == 1 {
            bits.bit()?;
            bits.se()?;
            bits.se()?;
            let n = bits.ue()?;
            for _ in 0..n {
                bits.se()?;
            }
        }
        bits.ue()?; // max_num_ref_frames
        bits.bit()?; // gaps_in_frame_num_value_allowed_flag
        let width_mbs = bits.ue()?.checked_add(1)?;
        let height_units = bits.ue()?.checked_add(1)?;
        let frame_mbs_only = bits.bit()?;
        if frame_mbs_only == 0 {
            bits.bit()?; // mb_adaptive_frame_field_flag
        }
        bits.bit()?; // direct_8x8_inference_flag
        let (mut crop_l, mut crop_r, mut crop_t, mut crop_b) = (0u32, 0u32, 0u32, 0u32);
        if bits.bit()? == 1 {
            crop_l = bits.ue()?;
            crop_r = bits.ue()?;
            crop_t = bits.ue()?;
            crop_b = bits.ue()?;
        }
        let width = width_mbs
            .checked_mul(16)?
            .saturating_sub((crop_l + crop_r) * 2);
        let height_units = if frame_mbs_only == 1 {
            height_units
        } else {
            height_units.checked_mul(2)?
        };
        let height = height_units
            .checked_mul(16)?
            .saturating_sub((crop_t + crop_b) * 2);
        if width == 0 || height == 0 {
            return None;
        }
        Some((width, height))
    }

    /// 遍历 Annex-B 开始码，返回每个 NAL 的（头字节位置、载荷起点、载荷终点）。
    pub(super) fn nal_units(au: &[u8]) -> Vec<(usize, usize, usize)> {
        let mut starts = Vec::new();
        let mut i = 0;
        while i + 2 < au.len() {
            if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
                starts.push(i + 3);
                i += 3;
            } else {
                i += 1;
            }
        }
        let mut out = Vec::with_capacity(starts.len());
        for (idx, &header) in starts.iter().enumerate() {
            if header >= au.len() {
                continue;
            }
            let end = if idx + 1 < starts.len() {
                starts[idx + 1].saturating_sub(3)
            } else {
                au.len()
            };
            if end > header + 1 {
                out.push((header, header + 1, end));
            }
        }
        out
    }

    pub(super) fn sps_dimensions(au: &[u8]) -> Option<(u32, u32)> {
        for (header, payload_start, end) in nal_units(au) {
            let nal_type = au[header] & 0x1f;
            if nal_type == 7 {
                if let Some(dims) = parse_sps(&au[payload_start..end]) {
                    return Some(dims);
                }
            }
        }
        None
    }
}

/// 从 SPS 里读画面尺寸（失败返回 None，不影响串流）。
fn sps_dimensions(au: &[u8]) -> Option<(u32, u32)> {
    sps::sps_dimensions(au)
}

/// 整帧里有没有关键帧。MediaCodec 必须从关键帧开始解码，判错就一直黑屏。
///
/// H.264 看 IDR（NAL 类型 5，`b & 0x1f`）；H.265 看 IRAP（NAL 类型 16..21，`(b >> 1) & 0x3f`）——按 H.264 的取法去判 H.265，关键帧永远被判成 P 帧。
fn is_keyframe(au: &[u8], codec: u8) -> bool {
    let hevc = codec == CodecId::H265AnnexB.as_u8();
    for (header, _, _) in sps::nal_units(au) {
        let b = au[header];
        if hevc {
            let nal_type = (b >> 1) & 0x3f;
            // 16=BLA_W_LP … 21=CRA：都带完整参考链，可以独立起播。
            if (16..=21).contains(&nal_type) {
                return true;
            }
        } else if b & 0x1f == 5 {
            return true;
        }
    }
    false
}

// ---- 日志 ----

static LOG_INIT: Once = Once::new();

/// 写文件的日志出口。Android 的 App 进程里 stderr 会被丢掉，
/// 所以这里必须落文件，出了问题 adb pull 出来看。
#[derive(Clone)]
struct FileSink(Arc<Mutex<std::fs::File>>);

impl Write for FileSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self.0.lock() {
            Ok(mut f) => f.write(buf),
            Err(_) => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.0.lock() {
            Ok(mut f) => f.flush(),
            Err(_) => Ok(()),
        }
    }
}

/// 初始化文件日志，返回 0 表示成功。可重复调用（只有第一次生效）。
#[no_mangle]
pub extern "C" fn orm_init_log(dir: *const c_char) -> c_int {
    let Some(dir) = cstr(dir) else {
        return -1;
    };
    let dir = PathBuf::from(dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return -2;
    }
    let path = dir.join("hrafnspan-mobile.log");
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(f) => f,
        Err(_) => return -3,
    };
    LOG_INIT.call_once(|| {
        let sink = FileSink(Arc::new(Mutex::new(file)));
        let filter = tracing_subscriber::EnvFilter::new("info");
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(true)
            .with_ansi(false)
            .with_writer(move || sink.clone())
            .try_init();
    });
    0
}

fn cstr(p: *const c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: 调用方保证指针指向一个以 NUL 结尾的可读字符串（JNI 侧的 CString）。
    let s = unsafe { CStr::from_ptr(p) };
    s.to_str().ok().map(|s| s.to_string())
}

impl OrSession {
    /// 当前音频参数。锁只为跨 FFI 读，拿到就放。
    fn audio_fmt_now(&self) -> Option<(u32, u32)> {
        match self.shared.audio_fmt.lock() {
            Ok(g) => *g,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    fn new() -> Self {
        let queue = Arc::new(FrameQueue::new());
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            cursor: Mutex::new(RemoteCursor::default()),
            queue,
            dims: Arc::new((AtomicU32::new(0), AtomicU32::new(0))),
            codec: AtomicU32::new(CodecId::H264AnnexB.as_u8() as u32),
            cmd_tx,
            state: AtomicU32::new(STATE_IDLE as u32),
            stage_code: AtomicU32::new(SessionStage::Resolving.code() as u32),
            stage_elapsed_ms: AtomicU64::new(0),
            stage_note: Mutex::new(""),
            route: Mutex::new(String::new()),
            peer_host: Mutex::new(String::new()),
            session_selection: hrafnspan_client::SessionSelectionHub::default(),
            session_choices: Mutex::new(String::new()),
            frame_ms: AtomicU32::new(0),
            last_frame_at: Mutex::new(None),
            peer_caps: AtomicU64::new(0),
            peer_fp: Mutex::new(String::new()),
            peer_name: Mutex::new(String::new()),
            presence_trust: Mutex::new(String::new()),
            frames: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            fps_x10: AtomicU32::new(0),
            last_error: Mutex::new(String::new()),
            closed: AtomicBool::new(false),
            auto_reconnect: AtomicBool::new(true),
            stop_notify: tokio::sync::Notify::new(),
            fps_win: Mutex::new((Instant::now(), 0)),
            brief: Mutex::new(StatsBrief::default()),
            transfer: Mutex::new(Transfer::default()),
            recv: Mutex::new(RecvState::default()),
            clipboard_in: Mutex::new(None),
            clip_img_in: Mutex::new(None),
            audio_fmt: Mutex::new(None),
            rec: Mutex::new(RecordState::default()),
            audio_pcm: Mutex::new(std::collections::VecDeque::new()),
            audio_dropped: AtomicU64::new(0),
            audio_plc: AtomicU64::new(0),
            audio_pops: AtomicU64::new(0),
            mic_q: Mutex::new(std::collections::VecDeque::new()),
            mic_blocks: AtomicU64::new(0),
            mic_dropped: AtomicU64::new(0),
            outputs: Mutex::new(Vec::new()),
            modes: Mutex::new(Vec::new()),
            management_reply: Mutex::new(String::new()),
            display_mode_reply: Mutex::new(None),
            capture_waiting: AtomicBool::new(false),
            offline_return: Mutex::new(String::new()),
            account_udp: Mutex::new(None),
            connected_target: Mutex::new(String::new()),
            rtt_ms: AtomicU64::new(0),
        });
        Self {
            shared,
            cmd_rx: Some(cmd_rx),
            handle: None,
            code: None,
            presence: None,
        }
    }
}

/// 把一块解好的 PCM 排进播放队列，并按目标深度裁掉最旧的块。
///
/// 裁在**入队**侧而不是播放侧：播放线程只管以最快速度把队首交给 AudioTrack、按它的缓冲节奏自然阻塞；
/// 所有「要不要丢」的决策集中在生产者，逻辑简单，也方便单测（不用起线程）。
fn push_audio_block(shared: &Shared, samples: Vec<i16>) {
    let Ok(mut q) = shared.audio_pcm.lock() else {
        return;
    };
    let mut dropped: u64 = 0;
    // 开播前留一个更深的缓冲：播放线程还没开始取（AudioTrack 正在建），这时按 10 块裁会把刚连上时的前 200 ms 声音直接丢掉。
    // 第一块被取走之后，回到正常的 200 ms 目标深度。
    let target = if shared.audio_pops.load(Ordering::Relaxed) == 0 {
        AUDIO_WARMUP_DEPTH
    } else {
        AUDIO_TARGET_DEPTH
    };
    // 先按目标深度裁：正常情况下队列只有 0–3 块，这段不会触发。
    while q.len() >= target {
        q.pop_front();
        dropped += 1;
    }
    // 硬上限兜底：万一消费端卡死，也不能让队列无限长。
    while q.len() >= MAX_QUEUED_AUDIO_PACKETS {
        q.pop_front();
        dropped += 1;
    }
    q.push_back(samples);
    if dropped > 0 {
        shared.audio_dropped.fetch_add(dropped, Ordering::Relaxed);
    }
}

/// 麦克风队列上限：50 块 × 20 ms ≈ 1 秒。超过就丢最旧的——
/// 语音宁可断一小段，也不要越积越久（延迟一秒钟人立刻能听出来）。
const MAX_QUEUED_MIC_BLOCKS: usize = 50;

impl Shared {
    /// 把一段麦克风 PCM 塞进上行队列，满了丢最旧的一块。
    fn push_mic(&self, samples: Vec<i16>) {
        let mut q = self.mic_q.lock().unwrap_or_else(|p| p.into_inner());
        let mut dropped = 0u64;
        while q.len() >= MAX_QUEUED_MIC_BLOCKS {
            q.pop_front();
            dropped += 1;
        }
        q.push_back(samples);
        if dropped > 0 {
            self.mic_dropped.fetch_add(dropped, Ordering::Relaxed);
        }
    }

    /// 取一块待上行的 PCM；没有就返回 None。
    fn pop_mic(&self) -> Option<Vec<i16>> {
        self.mic_q
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pop_front()
    }
}

/// 上行语音的编码状态：编码器、序号、是否已把 AudioFormat 告诉对端。
struct MicState {
    enc: Option<hrafnspan_audio::OpusAudioEncoder>,
    seq: u32,
    started: bool,
}

impl MicState {
    fn new() -> Self {
        Self {
            enc: None,
            seq: 0,
            started: false,
        }
    }
}

/// 把手机的单声道 PCM 上混成 48 kHz 立体声交错采样。
///
/// hrafnspan_audio 的编码器与被控端解码器统一按「48 kHz 立体声 20 ms / 1920 交错采样」工作（单声道设备在上游完成上混）；
/// 手机麦克风天生是单声道 960 采样，直接塞进编码器会被判成「长度不是一帧」而整条语音链路静默失败。
/// 上混就是把每个采样复制到左右两个声道：麦克风本身没有方位信息，复制不会引入相位差。
fn upmix_mono(samples: &[i16]) -> Vec<i16> {
    use hrafnspan_audio::FRAME_INTERLEAVED;
    if samples.len() == FRAME_INTERLEAVED {
        // 已经是立体声交错数据（未来接立体声采集时），原样返回。
        return samples.to_vec();
    }
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.push(s);
        out.push(s);
    }
    out
}

/// 把队列里的麦克风 PCM 全部编码并发出。
///
/// 只在收到 Cmd::Voice 时调用：Java 侧每 20 ms 写一块，队列通常只有一块；顺带把「一拍多块」的积压一起清掉，延迟不会被积压拖长。
async fn drain_mic(client: &mut Client, state: &mut MicState, shared: &Shared) {
    use hrafnspan_audio::PcmChunk;
    while let Some(samples) = shared.pop_mic() {
        if !state.started {
            // 参数固定 48 kHz 单声道：手机麦克风天然就是这个采样率，
            // 重采样只会白花 CPU 还引入相位误差。
            if let Err(e) = client
                .send_voice_format(hrafnspan_proto::AudioFormat::new(
                    48_000,
                    hrafnspan_audio::CHANNELS,
                ))
                .await
            {
                warn!(error = %e, "上行语音格式发送失败");
                return;
            }
            state.started = true;
            info!(event = "mic_start", "开始上行麦克风");
        }
        if state.enc.is_none() {
            // 32 kbps 对语音足够（Opus 语音模式 24 kbps 就能听清），
            // 比 64 kbps 省一半带宽，弱网下更稳。
            match hrafnspan_audio::OpusAudioEncoder::new(32) {
                Ok(mut e) => {
                    if let Err(err) = e.set_voice() {
                        debug!(error = %err, "切到语音模式失败，按通用模式编码");
                    }
                    state.enc = Some(e);
                }
                Err(e) => {
                    warn!(error = %e, "上行语音编码器创建失败");
                    return;
                }
            }
        }
        let Some(enc) = state.enc.as_mut() else {
            return;
        };
        // 单声道上混成编码器要求的立体声交错帧（长度不符会被编码器拒绝）。
        let chunk = PcmChunk::new(upmix_mono(&samples));
        let data = match enc.encode(&chunk) {
            Ok(d) => d,
            Err(e) => {
                warn!(error = %e, "上行语音编码失败");
                continue;
            }
        };
        let frame = hrafnspan_proto::AudioFrame {
            seq: state.seq,
            capture_ts_us: 0,
            data,
        };
        if let Err(e) = client.send_voice_frame(frame).await {
            warn!(error = %e, "上行语音发送失败");
            return;
        }
        state.seq = state.seq.wrapping_add(1);
        shared.mic_blocks.fetch_add(1, Ordering::Relaxed);
    }
}

enum Step {
    Cursor,
    Event(Result<ClientEvent, ClientError>),
    Cmd(Option<Cmd>),
    /// 每秒一次：按上一秒的丢帧与到达帧数决定要不要调码率。
    Abr,
    /// 每两秒一次：本机网络路径（默认路由源地址）是否变了。
    ///
    /// 手机换 Wi-Fi/蜂窝是常态：QUIC 通路在那一刻就废了，但等它自己的空闲超时要几十秒，用户看到的是画面黑着不动。
    /// 这里自己发现并立刻重连，重连时会按新网络重新握手（打洞也重新交换候选地址）。
    Path,
}

/// 按当前上限造一个码率控制器；cap 为 0（用户自己管）时返回 None。
///
/// 下限沿用手机端的 600 kbps 地板：手机屏小、硬解帧率高，再低不是「糊一点」而是文字完全不可读；上限来自用户设置，所以 max_kbps = cap。
fn abr_controller(cap_kbps: u32, fps: u8) -> Option<BitrateController> {
    if cap_kbps == 0 {
        return None;
    }
    let mut policy = BitratePolicy::for_max(cap_kbps);
    policy.min_kbps = policy.min_kbps.max(ABR_MIN_KBPS).min(policy.max_kbps);
    policy.frame_budget_us = 1_000_000 / u32::from(fps.max(1));
    Some(BitrateController::new(policy))
}

/// 把客户端上报的会话阶段写进 Shared，并同步打一条日志。
///
/// Java 侧不轮询事件，只在需要时读 `orm_session_stage`：这里必须是「写内存」，不能依赖有人消费事件队列。
fn write_stage(shared: &Shared, st: SessionState) {
    shared
        .stage_code
        .store(st.stage.code() as u32, Ordering::Relaxed);
    shared
        .stage_elapsed_ms
        .store(st.elapsed_ms, Ordering::Relaxed);
    if let Ok(mut g) = shared.stage_note.lock() {
        *g = st.note;
    }
    info!(
        event = "session_state",
        stage = st.stage.as_str(),
        detail = st.detail(),
        elapsed_ms = st.elapsed_ms,
        "会话阶段"
    );
}

fn session_stage_hook(shared: Arc<Shared>) -> SessionStateHook {
    SessionStateHook::new(move |st: SessionState| {
        write_stage(&shared, st);
    })
}

/// 本地阶段（不经过 client）：换编码这类由 App 自己发起的空窗，client 那一侧
/// 已经在断会话了，没有 hook 可挂，必须自己写一次，否则界面停在 streaming。
fn set_local_stage(shared: &Shared, stage: SessionStage) {
    write_stage(shared, SessionState::new(stage, 0));
}

fn spawn_session(sess: &mut OrSession, cfg: ClientConfig) {
    let shared = sess.shared.clone();
    // 阶段回调挂在这里而不是 mobile_client_cfg 里：那里是纯参数构造函数，拿不到本会话的 Shared。
    // 重连时 spawn_session 会重新走一遍，hook 也跟着换新，不会把上一轮的阶段写进新会话。
    let mut cfg = cfg;
    cfg.state_hook = Some(session_stage_hook(shared.clone()));
    let selection_shared = shared.clone();
    cfg.session_selector = Some(shared.session_selection.selector(move |update| {
        let text = update
            .and_then(|update| serde_json::to_string(&update).ok())
            .unwrap_or_default();
        *selection_shared
            .session_choices
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = text;
    }));
    let Some(cmd_rx) = sess.cmd_rx.take() else {
        shared.set_error("会话已经启动过了");
        return;
    };
    // 连接码在首次连接时消费掉；之后的重连用已经解析出的地址。
    let code = sess.code.take();
    let presence = sess
        .presence
        .take()
        .filter(|_| code.is_none() && presence::Presence::supports(&cfg));
    if let Some(presence) = &presence {
        presence.pin(&mut cfg);
    }
    if cfg.session_broker {
        if let Some(target) = cfg
            .trusted_peer
            .as_ref()
            .and_then(|peer| windows_sessions::load(&cfg, &peer.device_id))
        {
            shared.session_selection.prefer(target);
        }
    }
    let queue = shared.queue.clone();
    let dims = shared.dims.clone();

    let handle = std::thread::Builder::new()
        .name("orm-session".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    shared.set_error(format!("无法创建运行时: {e}"));
                    shared.state.store(STATE_ERROR as u32, Ordering::Relaxed);
                    return;
                }
            };
            rt.block_on(run_session(
                shared, cfg, code, presence, cmd_rx, queue, dims,
            ));
            // 地址服务可能还在系统 DNS 解析中，结束会话时不等那条后台任务。
            rt.shutdown_background();
        });

    match handle {
        Ok(h) => sess.handle = Some(h),
        Err(e) => {
            sess.shared.set_error(format!("无法启动会话线程: {e}"));
            sess.shared
                .state
                .store(STATE_ERROR as u32, Ordering::Relaxed);
        }
    }
}

/// 起一次上传（单文件或目录树的一层），并把进度写进 Shared 交给 Java 轮询。
///
/// `as_tree` 走 begin_upload_tree：即使 `dir` 是空串也发 FileStartTree，接收端才会把这份文件记进目录清单——页面目录上传时正是靠它保持层级。
async fn start_upload(
    client: &mut Client,
    shared: &Shared,
    path: String,
    dir: String,
    as_tree: bool,
) {
    let name = Path::new(&path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.clone());
    let total = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    shared.transfer_begin(&name, total);
    let started = if as_tree {
        client.begin_upload_tree(Path::new(&path), &dir).await
    } else {
        client.begin_upload(Path::new(&path), &dir).await
    };
    match started {
        Ok(id) => {
            // 对端在 FileAccept 里已经报过「我从第几字节开始要」：begin_upload 内部已 seek 到那里，而此刻 pump_upload 还没跑过，所以 sent 就是续传起点。
            // 不从 client 里新开字段（那是桌面/共享 crate），这里读到的也是同一个值。
            let resume_from = client.upload_progress().map(|p| p.sent).unwrap_or(0);
            if resume_from > 0 {
                shared.transfer_resume(resume_from);
                info!(
                    event = "upload_resume",
                    id,
                    path = %path,
                    resume_from,
                    total,
                    "对端已有部分内容，从该偏移续发"
                );
            }
            info!(
                event = "upload_begin",
                id,
                path = %path,
                dir = %dir,
                tree = as_tree,
                total,
                resume_from,
                "开始上传文件"
            );
        }
        Err(e) => {
            shared.transfer_done(false, e.to_string());
            warn!(error = %e, path = %path, "上传失败");
        }
    }
}

/// 改录制状态。会话线程是唯一写者，读方是 FFI（拉模型）。
fn set_record(shared: &Shared, f: impl FnOnce(&mut RecordState)) {
    match shared.rec.lock() {
        Ok(mut g) => f(&mut g),
        Err(poisoned) => f(&mut poisoned.into_inner()),
    }
}

/// 开始录制。失败只记一条 warn 并写进状态，绝不打断会话——录制是旁路。
fn begin_record(
    client: &mut Client,
    shared: &Shared,
    path: String,
    audio: &mut Option<RecordAudio>,
) {
    *audio = None;
    if client.recording() {
        set_record(shared, |r| r.err = "已经在录制了".into());
        return;
    }
    if path.trim().is_empty() {
        set_record(shared, |r| r.err = "录制路径为空".into());
        return;
    }
    let file = PathBuf::from(&path);
    if let Some(dir) = file.parent() {
        if !dir.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                warn!(error = %e, dir = %dir.display(), "创建录制目录失败");
                set_record(shared, |r| r.err = format!("创建目录失败: {e}"));
                return;
            }
        }
    }
    match client.start_recording(&file) {
        Ok(()) => {
            info!(event = "record_start", path = %file.display(), "开始录制会话");
            *audio = Some(RecordAudio::new());

            set_record(shared, |r| {
                r.active = true;
                r.path = file.display().to_string();
                r.bytes = 0;
                r.err.clear();
                r.audio_enabled = true;
                r.audio_packets = 0;
                r.audio_bytes = 0;
                r.audio_note.clear();
            });
        }
        Err(e) => {
            warn!(event = "record_fail", error = %e, "录制无法开始");
            set_record(shared, |r| {
                r.audio_enabled = false;
                r.err = format!("无法开始录制: {e}");
            });
        }
    }
}

/// 把裸流 + 索引导出成 MP4；`audio` 非空时同时封装 Opus 音轨。
///
/// 音轨封装走 `hrafnspan_record::export_mp4_with_opus`，与桌面端同一份实现；手机侧只负责把旁路缓冲交进来。
fn export_recorded(
    raw: &Path,
    index_path: &Path,
    audio: &[Vec<u8>],
) -> Result<hrafnspan_record::Mp4Summary, hrafnspan_record::RecordError> {
    let mp4 = raw.with_extension("mp4");
    if audio.is_empty() {
        hrafnspan_record::export_mp4(raw, index_path, &mp4)
    } else {
        let index = hrafnspan_record::read_index(index_path)?;
        let track = hrafnspan_record::Mp4Opus::new(audio, 2);
        hrafnspan_record::export_mp4_with_opus(raw, &index, &track, &mp4)
    }
}

/// 停止录制并收尾：写索引、导出 MP4（有 Opus 包就带音轨）。
///
/// 音频失败只回退成无声视频，绝不丢视频：先记下带音轨封装失败的原因，再用同一条裸流只导视频轨，
/// 这样用户至少拿到能播的画面，状态里也能看到「声音为什么没了」。
fn end_record(client: &mut Client, shared: &Shared, audio: &mut Option<RecordAudio>) {
    let Some(rec) = client.take_recording() else {
        *audio = None;
        set_record(shared, |r| {
            r.active = false;
            r.err = "没有在录制".into();
        });
        return;
    };
    // 不要在这里先把 active 置 0：收尾要写索引、导 MP4，可能几十到几百毫秒；Java 每拍只看「active 从 1 变 0」去拿 path，
    // 提前置 0 会让它读到还是 .h264 的旧路径，于是把刚导出的 MP4 直接丢掉。收尾各分支自己写最终状态。
    let (packets, note, packet_count, audio_bytes) = match audio.take() {
        Some(a) => {
            let note = a.note();
            let count = a.packets.len() as u64;
            let bytes = a.bytes as u64;
            (a.packets, note, count, bytes)
        }
        None => (Vec::new(), String::new(), 0, 0),
    };
    let audio_attempted = !packets.is_empty();
    match rec.finish() {
        Ok(sum) => {
            info!(
                event = "record_saved",
                path = %sum.path.display(),
                frames = sum.frames,
                bytes = sum.bytes,
                duration_ms = sum.duration_ms,
                kbps = sum.kbps(),
                "录制已保存（裸流 + 索引）"
            );
            let mp4 = sum.path.with_extension("mp4");
            match export_recorded(&sum.path, &sum.index_path, &packets) {
                Ok(m) => {
                    info!(
                        event = "record_mp4",
                        path = %mp4.display(),
                        duration_ms = m.duration_ms,
                        bytes = m.bytes,
                        audio_packets = packet_count,
                        audio_bytes,
                        note = %note,
                        "已导出 MP4"
                    );
                    set_record(shared, |r| {
                        r.active = false;
                        r.path = mp4.display().to_string();
                        r.bytes = m.bytes;
                        r.err.clear();
                        r.audio_packets = packet_count;
                        r.audio_bytes = audio_bytes;
                        r.audio_note = note;
                    });
                }
                Err(audio_err) if audio_attempted => {
                    warn!(
                        error = %audio_err,
                        packets = packet_count,
                        "带音轨导出 MP4 失败，回退为无声视频"
                    );
                    let fallback_err = format!("音频封装失败，已回退为无声视频: {audio_err}");
                    match export_recorded(&sum.path, &sum.index_path, &[]) {
                        Ok(m) => {
                            info!(
                                event = "record_mp4_fallback",
                                path = %mp4.display(),
                                bytes = m.bytes,
                                "回退导出无声 MP4 成功"
                            );
                            set_record(shared, |r| {
                                r.active = false;
                                r.path = mp4.display().to_string();
                                r.bytes = m.bytes;
                                r.err = fallback_err;
                                r.audio_packets = packet_count;
                                r.audio_bytes = audio_bytes;
                                r.audio_note = note;
                            });
                        }
                        Err(video_err) => {
                            warn!(error = %video_err, "回退导出视频也失败（裸流与索引仍然可用）");
                            set_record(shared, |r| {
                                r.active = false;
                                r.path = sum.path.display().to_string();
                                r.bytes = sum.bytes;
                                r.err = format!(
                                    "音频封装失败: {audio_err}; 视频导出也失败: {video_err}"
                                );
                                r.audio_packets = packet_count;
                                r.audio_bytes = audio_bytes;
                                r.audio_note = note;
                            });
                        }
                    }
                }
                Err(e) => {
                    warn!(error = %e, "导出 MP4 失败（裸流与索引仍然可用）");
                    set_record(shared, |r| {
                        r.active = false;
                        r.path = sum.path.display().to_string();
                        r.bytes = sum.bytes;
                        r.err = format!("导出 MP4 失败: {e}");
                        r.audio_note = note;
                    });
                }
            }
        }
        Err(e) => {
            warn!(error = %e, "录制收尾失败");
            set_record(shared, |r| {
                r.active = false;
                r.err = format!("录制收尾失败: {e}");
            });
        }
    }
}
/// 把录制状态拼成一行：`active|path|bytes|err|audio_enabled|audio_packets|audio_bytes|audio_note`。
///
/// 前四段是安卓侧一直以来的契约（路径里不会出现 `|`，都走应用私有目录），后四段是带声音后追加的；老代码 `split("|")` 只读前四段仍然成立。
fn format_record_state(state: &RecordState) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        if state.active { 1 } else { 0 },
        state.path,
        state.bytes,
        state.err,
        if state.audio_enabled { 1 } else { 0 },
        state.audio_packets,
        state.audio_bytes,
        state.audio_note
    )
}

/// 按连接码里的候选地址逐个拨号，握手成功后核对对端设备指纹。
///
/// 顺序试而不是并发：局域网里通常只有一条地址能通，并发会让对端多收几次半开连接；每次 2.5 秒上限，躲在防火墙后的地址不会把整轮拖到几十秒。
/// 码里不含传输方式，所以先按配置的 transport 试一轮，全失败再用另一种重试一轮。
/// 拨号顺序：调用方挑出来的地址（入口页按本机网段选的）排最前，其余按码里的顺序。
/// 码里可能带着本机 TUN/虚拟网卡的地址（198.18.0.0 这类），先试它只会白等一轮超时；重复的地址只留一次。
fn ordered_candidates(preferred: &str, from_code: Vec<String>) -> Vec<String> {
    let mut out = Vec::with_capacity(from_code.len() + 1);
    for candidate in std::iter::once(preferred.trim().to_owned()).chain(from_code) {
        let address = candidate
            .split_once("://")
            .map_or(candidate.as_str(), |(_, addr)| addr);
        let synthetic_tun = address.parse::<std::net::SocketAddr>().is_ok_and(|addr| {
            match hrafnspan_punch::unmap_addr(addr).ip() {
                std::net::IpAddr::V4(ip) => matches!(ip.octets(), [198, 18..=19, ..]),
                std::net::IpAddr::V6(_) => false,
            }
        });
        if !candidate.is_empty() && !synthetic_tun && !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// 手机端连接码候选的竞速策略。
///
/// 优先级：JNI 设置 > 环境变量 > 默认值（stagger / 3 / 250ms）。与桌面端共用 hrafnspan_client::race::RacePolicy：同一个类型、同一套默认值、同一组环境变量。
/// Android 没有 CLI，所以额外给 Kotlin 一个显式设置入口（orm_set_connect_race）；未调用时就是默认值。
static RACE_MODE: AtomicU32 = AtomicU32::new(u32::MAX);
static RACE_MAX: AtomicU32 = AtomicU32::new(0);
static RACE_STAGGER_MS: AtomicU32 = AtomicU32::new(0);

fn mobile_race_policy() -> hrafnspan_client::race::RacePolicy {
    let mut policy = hrafnspan_client::race::RacePolicy::from_env();
    let mode = RACE_MODE.load(Ordering::Relaxed);
    if mode != u32::MAX {
        policy.mode = match mode {
            0 => hrafnspan_client::race::RaceMode::Serial,
            1 => hrafnspan_client::race::RaceMode::Parallel,
            _ => hrafnspan_client::race::RaceMode::Stagger,
        };
    }
    let n = RACE_MAX.load(Ordering::Relaxed);
    if n > 0 {
        policy.max_parallel = (n as usize).clamp(1, 8);
    }
    let ms = RACE_STAGGER_MS.load(Ordering::Relaxed);
    if ms > 0 {
        policy.stagger = Duration::from_millis(u64::from(ms).min(5_000));
    }
    policy
}

/// 设置手机端连接码候选的竞速参数。mode：0=serial 1=parallel 2=stagger；传负数恢复「跟随环境变量/默认值」。
/// max_parallel <= 0 表示不改，stagger_ms 同理；参数非法时返回 -1（不影响已经生效的值）。
///
/// 返回值 0 = 成功。只写几个原子变量，可以在任何线程调用。
#[no_mangle]
pub extern "C" fn orm_set_connect_race(
    mode: c_int,
    max_parallel: c_int,
    stagger_ms: c_int,
) -> c_int {
    if !(-1..=2).contains(&mode) {
        return -1;
    }
    if max_parallel > 8 || stagger_ms > 5_000 {
        return -1;
    }
    RACE_MODE.store(
        if mode < 0 { u32::MAX } else { mode as u32 },
        Ordering::Relaxed,
    );
    if max_parallel > 0 {
        RACE_MAX.store(max_parallel as u32, Ordering::Relaxed);
    }
    if stagger_ms >= 0 {
        RACE_STAGGER_MS.store(stagger_ms as u32, Ordering::Relaxed);
    }
    0
}

/// 本机控制端身份的公钥（base64），写进 out；返回写入字节数。
///
/// 账号模式下 Android 也要先把自己注册成服务端设备（POST /api/devices 只收公钥），而身份文件就在连接用的同一个 data_dir/identity.json 里：
/// 这里必须走同一套读取/生成逻辑，否则注册的是另一把钥匙，建立会话时服务端会说不认识发起设备。
///
/// 返回 -1 文件读写/解析失败，-2 缓冲太小，-3 data_dir 不是合法 UTF-8；data_dir 必须是 NUL 结尾的有效 C 字符串，out 必须可写 cap 字节。
///
/// # Safety
/// 指针参数必须按上面的约定指向调用期间有效的 NUL 结尾字符串或可写缓冲；调用方负责保证长度与可写性。
#[no_mangle]
pub unsafe extern "C" fn orm_client_public_key(
    data_dir: *const c_char,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(dir) = cstr(data_dir) else {
        return -1;
    };
    let Ok(key) =
        hrafnspan_client::client_identity_public_key(&Path::new(&dir).join("identity.json"))
    else {
        return -1;
    };
    let text = hrafnspan_signal::encode_b64(&key);
    unsafe { copy_complete_text(&text, out, cap) }
}

/// 手机端的中继/打洞设置（进程级，和竞速策略同一套写法）。
///
/// 中继地址、房间名、STUN 服务器是「这台设备怎么上网」的一部分，不随某一次连接变化；放进 ClientConfig 只会让 orm_connect / orm_connect_code 各多三个参数。
/// 手机端此前写死为 None，于是只能同网段直连——手机用蜂窝、电脑用宽带时根本连不上。
struct RelaySetting {
    addr: Option<String>,
    room: Option<String>,
    /// 中继鉴权 token（账号会话的短期 token）：只影响 relay hello，不进 URL/日志。
    token: Option<String>,
    stun: Option<String>,
    stun_alt: Option<String>,
}

static RELAY: Mutex<Option<RelaySetting>> = Mutex::new(None);

/// 设置中继与打洞参数；四个都传 None 就是关掉（回到纯直连）。
///
/// - addr：中继地址 host:port，room：房间名（两端一致，中继据此配对）
/// - stun / stun_alt：给了 stun 就会在配对后尝试打洞，打通则媒体改走 QUIC 直连，失败自动回退中继
///
/// 返回 0 = 已设置；-1 = 参数不合法（地址没有端口、房间名为空或超长）；-2 = 锁中毒，此时设置不生效。三个指针都可为空，非空时必须指向调用期间有效的 NUL 结尾字符串。
///
/// # Safety
/// 指针参数必须按上面的约定指向调用期间有效的 NUL 结尾字符串或可写缓冲；调用方负责保证长度与可写性。
#[no_mangle]
pub unsafe extern "C" fn orm_set_relay(
    relay_addr: *const c_char,
    room: *const c_char,
    stun: *const c_char,
    stun_alt: *const c_char,
) -> c_int {
    let (addr, room, stun, stun_alt) = (cstr(relay_addr), cstr(room), cstr(stun), cstr(stun_alt));
    let stun = stun.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let stun_alt = stun_alt
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let setting = match (addr, room) {
        (Some(addr), Some(room)) => {
            let addr = addr.trim();
            let room = room.trim();
            if addr.is_empty() || room.is_empty() || room.len() > hrafnspan_relay::MAX_ROOM_LEN {
                return -1;
            }
            // 地址必须带端口：没有端口时中继连接会在 DNS 之后随机失败，
            // 那种错误要到用户点连接之后才现形，不如在这里就拒绝。
            if !addr.rsplit_once(':').is_some_and(|(_, port)| {
                !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
            }) {
                return -1;
            }
            Some(RelaySetting {
                addr: Some(addr.to_string()),
                room: Some(room.to_string()),
                // 换地址/房间等于换中继：旧 token 不能带过去。
                token: None,
                stun,
                stun_alt,
            })
        }
        // 只给了一半（有地址没房间 / 有房间没地址）视为配置错误，不要静默按直连。
        (Some(_), None) | (None, Some(_)) => return -1,
        (None, None) if stun.is_some() || stun_alt.is_some() => Some(RelaySetting {
            addr: None,
            room: None,
            token: None,
            stun,
            stun_alt,
        }),
        (None, None) => None,
    };
    let Ok(mut slot) = RELAY.lock() else {
        return -2;
    };
    *slot = setting;
    0
}

/// 给当前中继设置配一个鉴权 token；空指针/空串表示清掉（回到无鉴权）。
///
/// 单独一个入口而不是改 `orm_set_relay` 的四参签名：扩参会让老 .so 与新 Java 互相 UnsatisfiedLinkError。
/// token 必须与地址/房间同批生效，所以只接受「已经设了中继」的状态；没有中继时返回 -1，避免静默存一个永不使用的值。
///
/// # Safety
/// 指针参数必须按上面的约定指向调用期间有效的 NUL 结尾字符串或可写缓冲；调用方负责保证长度与可写性。
#[no_mangle]
pub unsafe extern "C" fn orm_set_relay_token(token: *const c_char) -> c_int {
    let raw = cstr(token);
    let token = raw.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if let Some(value) = token.as_ref() {
        if value.len() > 256 {
            return -1;
        }
    }
    let Ok(mut slot) = RELAY.lock() else {
        return -2;
    };
    match slot.as_mut() {
        Some(setting) if setting.addr.is_some() && setting.room.is_some() => {
            setting.token = token;
            0
        }
        _ => -1,
    }
}

/// 读出当前中继设置；没设置过就是纯直连。
fn relay_setting() -> (Option<RelayEndpoint>, Option<hrafnspan_relay::PunchConfig>) {
    let Ok(slot) = RELAY.lock() else {
        return (None, None);
    };
    let Some(setting) = slot.as_ref() else {
        return (None, None);
    };
    let (Some(addr), Some(room)) = (setting.addr.clone(), setting.room.clone()) else {
        return (None, None);
    };
    let punch = setting.stun.as_ref().map(|stun| {
        let mut cfg = hrafnspan_relay::PunchConfig::with_stun(stun.clone());
        if let Some(alt) = setting.stun_alt.clone() {
            cfg = cfg.with_stun_alt(alt);
        }
        // 手填候选随设置一起进 PunchConfig：连接时按会话下发，不落进
        // 每一个 orm_connect 的参数表（那会让 Java 侧多传十几次）。
        cfg.extra = punch_extra();
        cfg.physical_only = physical_only();
        cfg
    });
    (
        Some(RelayEndpoint {
            addr,
            room,
            token: setting.token.clone(),
        }),
        punch,
    )
}

/// 用户手填的额外出口 IP 上限。
///
/// 候选行有硬上限（hrafnspan_punch::MAX_CANDIDATES = 8），自动候选已占 2 条（STUN 反射 + 中继那条 TCP 选中的本机地址），超了整行会被对端直接拒绝。
pub const MAX_PUNCH_EXTRA: usize = 6;

static PUNCH_EXTRA: Mutex<Vec<hrafnspan_punch::ExtraEgress>> = Mutex::new(Vec::new());

/// 「仅使用物理网络设备」开关（Android 设置页的「打洞只走物理网卡」）。
///
/// 打开后打洞套接字绑到物理网卡地址（例如 wlan0），绕开 TUN。Android 的系统级 VPN 走 per-uid 路由规则，源地址绑定不一定能绕开它；
/// 这个开关至少保证候选 IP 不用 TUN 内网地址。
static PHYSICAL_ONLY: AtomicBool = AtomicBool::new(false);
static PUNCH_ONLY: AtomicBool = AtomicBool::new(false);

/// 设置手填出口 IP（逗号分隔，只有 IP；空串表示清空）。
///
/// 端口不在这里填：打洞时会按本会话 STUN 观测到的同族映射补齐（见 `hrafnspan_punch::expand_extra_ips`）；带端口的写法一律拒绝并返回 -1，静默接受会让人以为端口生效了。
///
/// 返回 0 = 已设置；-1 = 有非法条目或超过上限；-2 = 锁中毒，此时设置不生效。`csv` 可为空，非空时必须指向调用期间有效的 NUL 结尾字符串。
///
/// # Safety
/// 指针参数必须按上面的约定指向调用期间有效的 NUL 结尾字符串或可写缓冲；调用方负责保证长度与可写性。
#[no_mangle]
pub unsafe extern "C" fn orm_set_punch_extra(csv: *const c_char) -> c_int {
    let text = cstr(csv).unwrap_or_default();
    let mut parsed: Vec<hrafnspan_punch::ExtraEgress> = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        // 条目可带 NAT 标注（`203.0.113.5#nat4`）；不带即 auto。
        let Ok(entry) = hrafnspan_punch::ExtraEgress::parse(part) else {
            return -1;
        };
        match parsed.iter_mut().find(|seen| seen.ip == entry.ip) {
            Some(seen) => {
                if seen.nat == hrafnspan_punch::NatKind::Auto
                    && entry.nat != hrafnspan_punch::NatKind::Auto
                {
                    *seen = entry;
                }
            }
            None => parsed.push(entry),
        }
    }
    if parsed.len() > MAX_PUNCH_EXTRA {
        return -1;
    }
    let Ok(mut slot) = PUNCH_EXTRA.lock() else {
        return -2;
    };
    *slot = parsed;
    0
}

fn punch_extra() -> Vec<hrafnspan_punch::ExtraEgress> {
    PUNCH_EXTRA.lock().map(|s| s.clone()).unwrap_or_default()
}

/// 设置「仅使用物理网络设备」（Java: `Native.setPhysicalOnly`）。0 = 关，非 0 = 开；下一次连接时读取，总是返回 0。
#[no_mangle]
pub extern "C" fn orm_set_physical_only(on: c_int) -> c_int {
    PHYSICAL_ONLY.store(on != 0, Ordering::Relaxed);
    0
}

/// 公网打洞调试模式，下一次连接时生效。
#[no_mangle]
pub extern "C" fn orm_set_punch_only(on: c_int) -> c_int {
    PUNCH_ONLY.store(on != 0, Ordering::Relaxed);
    0
}

fn physical_only() -> bool {
    PHYSICAL_ONLY.load(Ordering::Relaxed)
}

/// 一次性 STUN 探测：返回本机在这台 STUN 上的公网映射地址。
///
/// 设置页要显示「你现在的出口 IP 是哪个」，用户据此判断是不是多出口。这条映射的端口不能直接当候选用：会话里打洞的是另一个套接字，NAT 端口不同。
pub fn orm_probe_stun(stun: &str, timeout: Duration) -> Result<SocketAddr, String> {
    // 探测即「用户照着填的出口地址」：开关打开时必须和会话走同一块物理网卡，
    // 否则安卓设置页显示的是代理出口，手填 IP 与真实打洞路径对不上。
    let socket = match physical_only() {
        true => {
            let Some(iface) = hrafnspan_punch::physical_iface() else {
                return Err("仅使用物理网络设备已打开，但没找到可用的物理网卡".to_string());
            };
            hrafnspan_punch::bind_socket_family_on(
                0,
                hrafnspan_punch::AddrFamily::V4,
                Some(iface.ip),
            )
        }
        false => hrafnspan_punch::bind_socket(0),
    }
    .map_err(|e| e.to_string())?;
    hrafnspan_punch::stun_reflexive_host(&socket, stun, timeout).map_err(|e| e.to_string())
}

/// 按连接码里的候选地址拨号，握手成功后核对对端设备指纹。
///
/// 候选**并发**尝试（默认 Happy-Eyeballs：首选立即、每 250ms 追加一个），首个「握手完成且指纹一致」的胜出，其余立即 drop。
/// 形态与间隔由 mobile_race_policy() 决定；串行回退开关是 HRAFNSPAN_CONNECT_RACE=serial（或 orm_set_connect_race(0, 1, 0)）。
/// 每个候选的上限默认 2500ms（可用 HRAFNSPAN_CONNECT_ATTEMPT_MS 覆盖）：局域网握手实测 40~62ms，2.5s 是给 TUN/弱网留的余量。
/// 码里不含传输方式，所以先按配置的 transport 试一轮，全失败再用另一种重试一轮；拨号顺序：调用方挑的地址排最前，其余按码里的顺序。
async fn connect_by_code(
    cfg: &ClientConfig,
    text: &str,
    factory: DecoderFactory,
    shared: &Shared,
) -> Result<(Client, String), ClientError> {
    use hrafnspan_client::race::{
        race_candidates, should_try_next_transport, AltRound, AttemptError,
    };

    if text.trim().starts_with("ORP1-") {
        let (stun, alternate) = RELAY
            .lock()
            .ok()
            .and_then(|setting| {
                setting
                    .as_ref()
                    .map(|s| (s.stun.clone(), s.stun_alt.clone()))
            })
            .unwrap_or_default();
        let stun = stun.unwrap_or_else(|| "stun.miwifi.com:3478".into());
        let bind = if physical_only() {
            hrafnspan_punch::physical_iface().map(|iface| iface.ip)
        } else {
            None
        };
        let prepared = hrafnspan_client::offline::prepare_with_egress(
            cfg,
            text,
            &stun,
            bind,
            &punch_extra(),
            alternate.as_deref(),
        )
        .await?;
        *shared
            .offline_return
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = prepared.return_code();
        let result = prepared
            .connect_with(Duration::from_secs(120), Some(factory))
            .await;
        shared
            .offline_return
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        return result.map(|client| {
            let target = format!("quic://{}", client.connected_target());
            *shared
                .connected_target
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = target.clone();
            (client, target)
        });
    }
    let invitation = hrafnspan_linkcode::parse_invitation(text)
        .map_err(|e| ClientError::LinkCode(e.to_string()))?;
    let code = invitation.code;
    let mut invitation_cfg = cfg.clone();
    invitation_cfg.session_broker |= invitation.session_broker;
    if invitation.pair_code.is_some() {
        invitation_cfg.pair_code = invitation.pair_code;
    }
    if let Some(tls) = invitation.tls {
        invitation_cfg.trusted_peer = Some(hrafnspan_client::TrustedPeer {
            device_id: tls.device_id,
            certificate: tls.certificate,
        });
        invitation_cfg.tls = hrafnspan_client::TlsMode::Require;
        if invitation_cfg.session_broker {
            if let Some(target) = windows_sessions::load(&invitation_cfg, &tls.device_id) {
                shared.session_selection.prefer(target);
            }
        }
    }
    if invitation_cfg.punch.is_none() && !invitation_cfg.punch_only {
        if let Some(quic) = invitation.quic {
            invitation_cfg.transport = if quic {
                Transport::Quic
            } else {
                Transport::Tcp
            };
        }
    }
    let cfg = &invitation_cfg;
    let expect = *code.fingerprint();
    let mut candidates = ordered_candidates(&cfg.connect, hrafnspan_linkcode::candidates(&code));
    if candidates.is_empty() {
        return Err(ClientError::LinkCode("连接码里没有可用地址".into()));
    }
    let alt = match cfg.transport {
        Transport::Quic => Transport::Tcp,
        Transport::Tcp => Transport::Quic,
    };
    // 配了打洞就把竞速压成串行：每条尝试都会各自去中继占一个 Role::Punch 等待位，同一设备的多条尝试会在中继里互相配对、在局域网里假打通。判据与桌面端共用一份实现。
    let policy = Client::effective_race_policy(cfg, &mobile_race_policy());
    let attempt_ms = if cfg.session_broker {
        Duration::from_secs(180)
    } else if cfg.punch_only {
        candidates.truncate(1);
        Duration::from_secs(60)
    } else {
        hrafnspan_client::race::attempt_timeout_from_env(2500)
    };
    let mut last = String::from("没有地址响应");
    // 至少有一次「握手成功但指纹不符」时，以它作为最终错误（比「都连不上」更准确）。
    let mut rejected: Option<String> = None;
    // 连接码里没有传输方式，只能「先试一种、失败再换一种」。第二轮要不要跑由第一轮的失败形状决定（见 hrafnspan_client::race::should_try_next_transport）：
    // 全部等满上限说明对端在这个传输上毫无回应，换一种只会再等一遍。
    let alt_policy = AltRound::from_env();
    for (round, transport) in [cfg.transport, alt].into_iter().enumerate() {
        if (cfg.punch_only || cfg.session_broker) && round > 0 {
            break;
        }
        let auth_error = Mutex::new(None);
        let outcome = race_candidates(&policy, &candidates, attempt_ms, |addr| {
            let mut one = cfg.clone();
            one.connect = addr.clone();
            one.transport = transport;
            let factory = factory.clone();
            let auth_error = &auth_error;
            async move {
                info!(event = "linkcode_connecting", connect = %addr, ?transport, "按连接码拨号");
                match Client::connect_with(&one, Some(factory)).await {
                    Ok(client) => match client.peer_fingerprint() {
                        Some(fp) if fp == expect => Ok(client),
                        Some(fp) => {
                            // 指纹不符：这台不是码指的设备（拨号偏好指错时很常见）。
                            // 手机端继续试别的候选，全部失败时再把它作为最终原因。
                            error!(
                                event = "linkcode_rejected",
                                connect = %addr,
                                fingerprint = %hrafnspan_linkcode::short_fingerprint(&fp),
                                expect = %hrafnspan_linkcode::short_fingerprint(&expect),
                            );
                            Err(AttemptError::Failed(format!(
                                "指纹不一致：期望 {}，实际 {}（连接码指的不是这台设备，已断开）",
                                hrafnspan_linkcode::short_fingerprint(&expect),
                                hrafnspan_linkcode::short_fingerprint(&fp)
                            )))
                        }
                        None => {
                            warn!(
                                event = "linkcode_rejected",
                                connect = %addr,
                                error = "对端未提供设备公钥"
                            );
                            Err(AttemptError::Failed(
                                "对端未提供设备公钥，无法核对连接码".to_string(),
                            ))
                        }
                    },
                    Err(e) => {
                        let reason = e.to_string();
                        if e.is_auth_error() {
                            // 保留结构化错误。其他候选仍可能连上，等本轮没有胜者再提示配对。
                            auth_error.lock().unwrap().get_or_insert(e);
                        }
                        Err(AttemptError::Failed(reason))
                    }
                }
            }
        })
        .await;
        if let Some((client, addr)) = outcome.winner {
            info!(
                event = "linkcode_accepted",
                connect = %addr,
                fingerprint = %hrafnspan_linkcode::short_fingerprint(&expect),
                elapsed_ms = outcome.elapsed_ms,
            );
            return Ok((client, addr));
        }
        for (addr, why) in &outcome.failures {
            if why.contains("指纹不一致") {
                rejected = Some(format!("{why}（{addr}）"));
            }
            last = format!("{addr} {why}");
        }
        if let Some(e) = auth_error.into_inner().unwrap() {
            return Err(rejected.map(ClientError::LinkCode).unwrap_or(e));
        }
        if outcome.failures.is_empty() {
            if let Some(msg) = &outcome.fatal {
                last = msg.clone();
            }
        }
        if round == 0 && !should_try_next_transport(alt_policy, &outcome) {
            info!(
                event = "linkcode_alt_round_skipped",
                policy = alt_policy.as_str(),
                timed_out = outcome.timed_out,
                failures = outcome.failures.len(),
                elapsed_ms = outcome.elapsed_ms,
                "第一轮全是纯超时，跳过另一种传输方式的重试"
            );
            break;
        }
    }
    if let Some(msg) = rejected {
        return Err(ClientError::LinkCode(msg));
    }
    Err(ClientError::NoRoute(format!(
        "连接码里的地址都连不上（最近一次：{last}）"
    )))
}

async fn run_session(
    shared: Arc<Shared>,
    mut cfg: ClientConfig,
    mut code: Option<String>,
    mut presence: Option<presence::Presence>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<Cmd>,
    queue: Arc<FrameQueue>,
    dims: Arc<(AtomicU32, AtomicU32)>,
) {
    let mut backoff = 1u64;
    let mut offline_route: Option<hrafnspan_client::offline::RetainedRoute> = None;
    loop {
        if shared.closed.load(Ordering::Relaxed) {
            break;
        }
        // 新一轮拨号：先清掉上一次的对端指纹与设备名，避免这次握手失败时 UI 拿旧值比对。
        if let Ok(mut g) = shared.peer_fp.lock() {
            g.clear();
        }
        if let Ok(mut g) = shared.peer_name.lock() {
            g.clear();
        }
        if let Ok(mut g) = shared.presence_trust.lock() {
            g.clear();
        }
        shared
            .state
            .store(STATE_CONNECTING as u32, Ordering::Relaxed);
        // 编码以 Shared 里的偏好为准：orm_set_codec 在连上之前写它，连上之后靠 Cmd::Codec 改它并结束本段会话，下一轮就按新值握手。
        // 未知值一律回落 H.264——被控端可能比手机旧，但绝不能因为认不出编码就断在那儿。
        cfg.codec = match CodecId::from_u8(shared.codec.load(Ordering::Relaxed) as u8) {
            Some(c) => c,
            None => CodecId::H264AnnexB,
        };
        let q = queue.clone();
        let d = dims.clone();
        let sh = shared.clone();
        let codec = cfg.codec;
        let factory: DecoderFactory = Arc::new(
            move |dec_cfg: DecoderConfig| -> Result<Box<dyn VideoDecoder>, CodecError> {
                // 队列要知道这一轮是 H.264 还是 H.265：关键帧判定按编码走。
                q.set_codec(codec);
                // 解码器是按「这一个尺寸」建的：client 在帧头尺寸变化（显示器改分辨率、插拔屏、换采集器）时会重建解码器并把新尺寸放进 dec_cfg。
                // 这里是 Android 侧唯一能同时拿到「新尺寸」与「重建时机」的地方——HEVC 的 SPS 我们不解析，尺寸只能从这条路传下去。
                // 两件事必须一起做：
                // 1) 把尺寸写进 stats：状态行的分辨率与 Java 侧 configure 的 MediaFormat 都读它；
                // 2) 给 Java 压一条重建通告：不 release + 重配就会把新码流喂进旧尺寸的 MediaCodec（绿/蓝块花屏）。
                prepare_decoder(&q, &d, &dec_cfg);
                Ok(match codec {
                    CodecId::RawBgra => Box::new(RawPassthroughDecoder {
                        queue: q.clone(),
                        dims: d.clone(),
                        shared: sh.clone(),
                    }) as Box<dyn VideoDecoder>,
                    // H.265 与 H.264 一样是 Annex-B 码流，同样原样交给 Java 的 MediaCodec：
                    // MIME、csd（H.265 的 VPS/SPS/PPS）与关键帧判定都在 DecoderLoop 里按码流来。
                    CodecId::H264AnnexB | CodecId::H265AnnexB => Box::new(PassthroughDecoder {
                        queue: q.clone(),
                        dims: d.clone(),
                        shared: sh.clone(),
                        codec,
                    }),
                })
            },
        );
        // 有连接码时首次连接按码里的候选地址逐个试、握手后核对设备指纹；
        // 成功一次就把地址钉进 cfg，之后换网重连沿用同一个地址。
        let mut account_route_connected = false;
        let mut account_udp_attempted = false;
        let attempt = tokio::select! {
            _ = shared.stop_notify.notified() => break,
            result = async {
                match (code.as_deref(), &presence) {
                    (Some(text), _) => connect_by_code(&cfg, text, factory.clone(), &shared)
                        .await
                        .map(|(client, addr)| (client, Some(addr), false)),
                    (None, Some(presence)) => presence.connect(&cfg, factory)
                        .await
                        .map(|(client, found)| (client, None, found)),
                    (None, None) => {
                        let udp = shared.account_udp.lock().unwrap_or_else(|e| e.into_inner()).take();
                        if let Some(udp) = udp {
                            account_udp_attempted = true;
                            match udp.connect(&cfg, factory.clone()).await {
                                Ok(client) => {
                                    account_route_connected = true;
                                    return Ok((client, None, false));
                                }
                                Err(error) if cfg.punch_only => return Err(error),
                                Err(error) => warn!(%error, "账号 UDP 未接通，继续使用已有连接地址"),
                            }
                        }
                        let client = match &offline_route {
                            Some(route) => route.connect(&cfg, Some(factory)).await,
                            None => Client::connect_with(&cfg, Some(factory)).await,
                        };
                        client.map(|client| (client, None, false))
                    },
                }
            } => result,
        };
        match attempt {
            Err(e) => {
                let was_offline = code
                    .as_deref()
                    .is_some_and(|text| text.starts_with("ORP1-"));
                let (state, message) = match e {
                    ClientError::PairCodeRequired => {
                        (STATE_PAIR_CODE_REQUIRED, "被控端要求配对码".to_string())
                    }
                    ClientError::PairCodeRejected(reason) => (STATE_PAIR_CODE_REJECTED, reason),
                    ClientError::Auth(reason) => (STATE_AUTH_FAILED, reason),
                    other => (STATE_ERROR, format!("连接失败: {other}")),
                };
                shared.set_error(message);
                if state != STATE_ERROR
                    || was_offline
                    || (account_udp_attempted && cfg.punch_only)
                    || !shared.auto_reconnect.load(Ordering::Relaxed)
                {
                    shared.state.store(state as u32, Ordering::Relaxed);
                    queue.close();
                    return;
                }
                shared.state.store(STATE_ERROR as u32, Ordering::Relaxed);
                tokio::select! {
                    _ = shared.stop_notify.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {},
                }
                backoff = (backoff * 2).min(5);
                continue;
            }
            Ok((mut client, resolved, via_presence)) => {
                // Account racing may use a rendezvous-only address and transport.
                // Preserve the original TCP/relay configuration for a later retry.
                if !account_route_connected {
                    cfg.transport = client.transport();
                }
                cfg.session_broker = client.uses_session_broker();
                if cfg.session_broker {
                    cfg.tls = TlsMode::Require;
                }
                if let Some(session) = client.selected_windows_session() {
                    if let Err(error) =
                        windows_sessions::save(&cfg, client.peer_device_id(), &session.target)
                    {
                        warn!(%error,"保存 Windows 会话偏好失败");
                    }
                }
                if code
                    .as_deref()
                    .is_some_and(|text| text.starts_with("ORP1-"))
                {
                    offline_route = client.retained_quic_route();
                    cfg.transport = Transport::Quic;
                    cfg.relay = None;
                    cfg.punch = None;
                    cfg.punch_only = false;
                    *shared
                        .connected_target
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) =
                        format!("quic://{}", client.connected_target());
                }
                if let Ok(mut host) = shared.peer_host.lock() {
                    *host = client
                        .peer_ip()
                        .map(|ip| ip.to_string())
                        .unwrap_or_default();
                }
                client.set_direct_relink_enabled(false);
                if let Some(addr) = resolved {
                    info!(event = "linkcode_connected", connect = %addr, "连接码直连成功");
                    cfg.connect = split_transport(&addr).0;
                    let target = if cfg.session_broker {
                        format!("session://{}", cfg.connect)
                    } else if client.transport() == Transport::Quic {
                        format!("quic://{}", cfg.connect)
                    } else {
                        cfg.connect.clone()
                    };
                    *shared
                        .connected_target
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = target;
                    // 码用一次就够：之后重连不该再受 60 秒有效期约束。
                    code = None;
                }
                // 路径与"帧间隔"都是本段会话的实测值：换一段会话就得重新算，
                // 否则界面会拿着上一段（甚至是中继时代）的数字解释现在的画面。
                {
                    let route = if via_presence {
                        "presence"
                    } else {
                        client.route()
                    };
                    if let Ok(mut g) = shared.route.lock() {
                        *g = route.to_owned();
                    }
                    shared.frame_ms.store(0, Ordering::Relaxed);
                    if let Ok(mut g) = shared.last_frame_at.lock() {
                        *g = None;
                    }
                    info!(event = "route", route = %route, connect = %client.connected_target(), "会话建立，开始收帧");
                }
                // 握手已完成：记下对端能力位。原始触摸/手写笔的 FFI 入口据此决定
                // 是发送还是明确回「未启用」——不能静默丢弃，否则现场只能看到「没反应」。
                shared.capture_waiting.store(false, Ordering::Relaxed);
                shared
                    .peer_caps
                    .store(client.peer_caps(), Ordering::Relaxed);
                // 握手完成才有对端公钥：先写指纹再把 state 置成 STREAMING，
                // 保证 Java 侧看到「已连接」时这个值一定可读。
                {
                    let fp = client
                        .peer_fingerprint()
                        .map(|fp| hrafnspan_linkcode::fingerprint_hex(&fp))
                        .unwrap_or_default();
                    if let Ok(mut g) = shared.peer_fp.lock() {
                        *g = fp;
                    }
                    // 设备名和指纹同一拍写入：列表只有在指纹核对通过后才采用它。
                    if let Ok(mut g) = shared.peer_name.lock() {
                        *g = client.peer_device_name().to_string();
                    }
                    if let Ok(mut g) = shared.presence_trust.lock() {
                        *g = presence::trust_for(&client, &cfg);
                    }
                }
                // 本段已通过鉴权，重连继续使用安装身份。
                cfg.pair_code = None;
                shared
                    .state
                    .store(STATE_STREAMING as u32, Ordering::Relaxed);
                if let Ok(mut g) = shared.last_error.lock() {
                    g.clear();
                }
                backoff = 1;
                // 码率自适应：复用与控制端同一个 BitrateController（client::bitrate）。
                // 它有五路输入（缺帧率/解码失败/RTT/接收积压/编码耗时）和四道迟滞闸（连续坏窗才降、5 s 冷却、10 s 升冷却、单次幅度 ≤25%），
                // 就地写一条「排队丢帧就砍 15%」会在网络抖动时连砍两三刀，网络一好又立刻升回去，典型拍频。
                // cap 之所以可变：用户在「画质」面板里手动选的码率就是新的上限，否则 ABR 下一拍会把他刚选的 12 Mbps 又拉回自己算出的值。
                let mut cap_kbps = cfg.max_kbps;
                let mut abr_ctl = abr_controller(cap_kbps, cfg.fps);
                // FEC 自适应：只有被控端声明 CAP_FEC_CONTROL（即 QUIC 会话）才有意义——TCP 路径的可靠性由传输层保证，再叠校验片只是白费带宽。
                let mut fec_ctl = if client.supports_fec_control() {
                    info!(
                        event = "fec_adapt_on",
                        "FEC 自适应已启用（按丢包率调整校验片强度）"
                    );
                    Some(FecController::new(FecPolicy::default()))
                } else {
                    None
                };
                let mut abr_tick = tokio::time::interval(Duration::from_secs(1));
                abr_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // 控制器要的是「本窗口收到多少帧」，所以记的是队列入队数而不是丢帧数。
                let mut abr_frames_mark = queue.pushed();
                // 队列溢出（解码跟不上）与链路丢帧是两件事：前者该降分辨率/码率，
                // 后者才是网络问题。日志里分开记，排障时不会互相甩锅。
                let mut abr_drop_mark = queue.dropped();
                // 路径监视：会话开始即立基线，之后每 2 秒采一次。
                let mut path_monitor = hrafnspan_punch::PathMonitor::new();
                // 迁移观察窗口：(截止时刻, 迁移那一刻的入队帧数)。
                // None 表示当前没有在等迁移结果；有值时每秒查一次有没有新帧。
                let mut migrate_deadline: Option<(Instant, u64)> = None;
                // Opus 解码器跟着会话走：断开重连就重建，避免把上一次的预测状态带进来。
                let mut audio_dec: Option<hrafnspan_audio::OpusAudioDecoder> = None;
                // 上一个音频包序号：用来发现丢包并补帧。
                let mut audio_last_seq: Option<u32> = None;
                // 录制期间的内存 Opus 旁路：停录时交给 MP4 封装。None 表示没在录。
                let mut rec_audio: Option<RecordAudio> = None;
                path_monitor.update(hrafnspan_punch::local_path_addrs(
                    &hrafnspan_punch::DEFAULT_PATH_PROBES,
                ));
                let mut path_tick = tokio::time::interval(Duration::from_secs(2));
                path_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // 第一次 tick 会立刻返回（tokio interval 的语义），跳过它避免空采一次。
                path_tick.tick().await;
                // 上行语音状态活在「这一次连接」里：重连后编码器重建、序号从 0 开始，
                // 对端也就不会把新会话的包当成老会话的重传。
                let mut mic = MicState::new();
                client.enable_cursor_events();
                shared.update_cursor(None);
                let mut cursor_tick = tokio::time::interval(Duration::from_millis(33));
                cursor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut pending_cmds: std::collections::VecDeque<Cmd> =
                    std::collections::VecDeque::new();
                let stop = loop {
                    let animating_cursor = client.cursor_animating();
                    let step = if let Some(cmd) = pending_cmds.pop_front() {
                        Step::Cmd(Some(cmd))
                    } else {
                        tokio::select! {
                            biased;
                            cmd = cmd_rx.recv() => Step::Cmd(cmd),
                            ev = client.next_event() => Step::Event(ev),
                            _ = abr_tick.tick() => Step::Abr,
                            _ = path_tick.tick() => Step::Path,
                            _ = cursor_tick.tick(), if animating_cursor => Step::Cursor,
                        }
                    };
                    match step {
                        Step::Cursor => shared.update_cursor(client.cursor_snapshot()),
                        Step::Event(Ok(ev)) => match ev {
                            ClientEvent::CursorChanged => {
                                shared.update_cursor(client.cursor_snapshot())
                            }
                            // 透传解码器不出像素，所以 Frame 不会出现；留着是为了
                            // 万一将来换成软解，这里不用改。
                            ClientEvent::Frame(frame) => {
                                debug!(w = frame.width, h = frame.height, "解码帧");
                            }
                            ClientEvent::Kicked(k) => {
                                warn!(retry_after_sec = k.retry_after_sec, "被被控端踢出会话");
                                shared.set_error(format!(
                                    "被控端断开（{} 秒后可重试）",
                                    k.retry_after_sec
                                ));
                                shared.closed.store(true, Ordering::Relaxed);
                                break true;
                            }
                            ClientEvent::Notice(n) => {
                                match n.code {
                                    hrafnspan_proto::NoticeCode::CaptureUnavailable => {
                                        shared.capture_waiting.store(true, Ordering::Relaxed)
                                    }
                                    hrafnspan_proto::NoticeCode::CaptureResumed => {
                                        shared.capture_waiting.store(false, Ordering::Relaxed)
                                    }
                                    _ => {}
                                }
                                info!(level = ?n.level, "被控端通告: {}", n.text);
                            }
                            ClientEvent::FileResult(r) => {
                                if r.ok {
                                    shared.transfer_progress(r.written, r.written);
                                    shared.transfer_done(true, "");
                                    info!(
                                        event = "upload_done",
                                        id = r.transfer_id,
                                        written = r.written,
                                        "文件已送达被控端"
                                    );
                                } else {
                                    shared.transfer_done(false, r.error.clone());
                                    warn!(event = "upload_fail", id = r.transfer_id, error = %r.error, "文件上传失败");
                                }
                            }
                            ClientEvent::Clipboard(u) => {
                                let len = u.text.chars().count();
                                if let Ok(mut g) = shared.clipboard_in.lock() {
                                    *g = Some(u.text);
                                }
                                info!(event = "clipboard_in", len, "收到被控端剪贴板");
                            }
                            ClientEvent::AudioFormat(fmt) => {
                                if let Ok(mut g) = shared.audio_fmt.lock() {
                                    *g = Some((fmt.sample_rate, fmt.channels as u32));
                                }
                                match hrafnspan_audio::OpusAudioDecoder::new() {
                                    Ok(dec) => audio_dec = Some(dec),
                                    Err(e) => warn!(error = %e, "创建 Opus 解码器失败，声音关闭"),
                                }
                                info!(
                                    event = "audio_format",
                                    rate = fmt.sample_rate,
                                    channels = fmt.channels,
                                    "被控端音频参数"
                                );
                            }
                            ClientEvent::Audio(frame) => {
                                // 在 Rust 里解 Opus：Android 的 MediaCodec Opus 解码器要求
                                // csd-0 带 OpusHead，而协议里只有采样率/声道，绕开它更省事。
                                match audio_dec.as_mut() {
                                    Some(dec) => {
                                        // 丢包补齐：FEC 只能救紧邻的一帧，更早的丢包退回 PLC。
                                        // 不补的话每丢一包音频时间轴就提前 20 ms，几十包之后声音会明显早于画面，还伴随咔哒声。
                                        if let Some(prev) = audio_last_seq {
                                            let gap = frame.seq.saturating_sub(prev + 1).min(5);
                                            for i in 0..gap {
                                                let filled = if i == 0 {
                                                    dec.decode_fec(&frame.data)
                                                } else {
                                                    dec.decode_plc()
                                                };
                                                match filled {
                                                    Ok(chunk) => {
                                                        shared
                                                            .audio_plc
                                                            .fetch_add(1, Ordering::Relaxed);
                                                        push_audio_block(&shared, chunk.samples);
                                                    }
                                                    Err(e) => {
                                                        debug!(error = %e, "丢包补齐失败，放弃这一帧");
                                                        break;
                                                    }
                                                }
                                            }
                                        }
                                        audio_last_seq = Some(frame.seq);
                                        match dec.decode(&frame.data) {
                                            Ok(chunk) => push_audio_block(&shared, chunk.samples),
                                            Err(e) => {
                                                warn!(error = %e, seq = frame.seq, "音频解码失败，跳过这一包");
                                            }
                                        }
                                    }
                                    None => debug!("收到音频包但还没有 AudioFormat，丢弃"),
                                }
                                // 旁路保存放在解码之后：解码只借用 &frame.data，这里把包整体
                                // move 进缓冲，不复制；即使上面解码失败，声音仍然留住。
                                if let Some(buf) = rec_audio.as_mut() {
                                    match buf.push(frame.seq, frame.capture_ts_us, frame.data) {
                                        AudioPush::Saved => {
                                            // UI 每秒拉几次状态；不把包数同步出去，Java 就永远
                                            // 以为「没收到声音」，录制中也就不会显示「含声音」。
                                            let packets = buf.packets.len() as u64;
                                            let bytes = buf.bytes as u64;
                                            set_record(&shared, |r| {
                                                r.audio_packets = packets;
                                                r.audio_bytes = bytes;
                                            });
                                        }
                                        AudioPush::Capped => {
                                            let note = buf.note();
                                            warn!(
                                                packets = buf.packets.len(),
                                                bytes = buf.bytes,
                                                "音频旁路超过内存上限，停止收音频（视频继续）"
                                            );
                                            set_record(&shared, |r| r.audio_note = note);
                                        }
                                        AudioPush::Skipped => {}
                                    }
                                }
                            }
                            ClientEvent::Management { id, result } => {
                                *shared
                                    .management_reply
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) =
                                    serde_json::to_string(&hrafnspan_proto::Management::Reply {
                                        id,
                                        result: result.clone(),
                                    })
                                    .unwrap_or_default();
                                if matches!(
                                    result,
                                    hrafnspan_proto::ManagementResult::PairingRevoked
                                ) {
                                    shared.closed.store(true, Ordering::Relaxed);
                                    break true;
                                }
                            }
                            ClientEvent::DisplayModes(table) => {
                                let mut g = shared.modes.lock().unwrap_or_else(|p| p.into_inner());
                                g.clear();
                                for o in &table.outputs {
                                    let cur =
                                        (o.current.width, o.current.height, o.current.refresh);
                                    let list = o
                                        .modes
                                        .iter()
                                        .map(|m| (m.width, m.height, m.refresh))
                                        .collect::<Vec<_>>();
                                    g.push((o.index, cur, list));
                                }
                                info!(
                                    event = "display_modes",
                                    outputs = g.len(),
                                    "收到显示器模式表"
                                );
                            }
                            ClientEvent::DisplayModeResult(r) => {
                                *shared
                                    .display_mode_reply
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = Some(r.clone());
                                if r.ok {
                                    let _ = client.request_display_modes().await;
                                    info!(
                                        event = "display_mode_ok",
                                        width = r.width,
                                        height = r.height,
                                        refresh = r.refresh,
                                        message = %r.message,
                                        "显示模式已切换"
                                    );
                                } else {
                                    warn!(
                                        event = "display_mode_fail",
                                        message = %r.message,
                                        "显示模式切换失败"
                                    );
                                }
                            }
                            ClientEvent::OutputList(list) => {
                                // 整表替换：被控端的显示器集合只会在会话开始（或热插拔）变一次。
                                let mut g =
                                    shared.outputs.lock().unwrap_or_else(|p| p.into_inner());
                                g.clear();
                                for o in &list.outputs {
                                    g.push((o.index, o.describe()));
                                }
                                info!(event = "output_list", count = g.len(), "收到显示器列表");
                            }
                            ClientEvent::ClipboardImage(img) => {
                                // 只留最新一张，且超限直接丢：一张 4K 截图就是 33 MB，
                                // 存多张会把手机的堆吃干净。真正落盘由 Java 侧读完就清。
                                let bytes = img.bgra.len();
                                if bytes <= MAX_CLIP_IMAGE_BYTES {
                                    info!(
                                        event = "clipboard_image_in",
                                        w = img.width,
                                        h = img.height,
                                        bytes,
                                        "收到被控端剪贴板图片"
                                    );
                                    if let Ok(mut g) = shared.clip_img_in.lock() {
                                        *g = Some((img.width, img.height, img.bgra));
                                    }
                                } else {
                                    warn!(
                                        event = "clipboard_image_skip",
                                        w = img.width,
                                        h = img.height,
                                        bytes,
                                        "剪贴板图片超过上限，丢弃"
                                    );
                                }
                            }
                            ClientEvent::FileReceived {
                                path,
                                written,
                                ok,
                                error,
                                ..
                            } => {
                                if ok {
                                    info!(event = "file_received", path = %path, bytes = written, "收到被控端推送的文件");
                                } else {
                                    warn!(event = "file_receive_fail", path = %path, error = %error, "接收文件失败");
                                }
                                // 成败都要记：Java 侧靠它决定那条「上次没下完」的记录删还是留。
                                shared.recv_done(ok, &path);
                            }
                            _ => {}
                        },
                        Step::Event(Err(e)) => {
                            warn!(error = %e, "会话中断");
                            shared.set_error(format!("会话中断: {e}"));
                            set_local_stage(&shared, SessionStage::Restarting);
                            break false;
                        }
                        Step::Cmd(None) | Step::Cmd(Some(Cmd::Stop)) => {
                            // 断开前先收尾录制：不收尾的 .h264 没有索引，导不出 MP4。
                            if client.recording() {
                                end_record(&mut client, &shared, &mut rec_audio);
                            }
                            shared.closed.store(true, Ordering::Relaxed);
                            break true;
                        }
                        Step::Cmd(Some(Cmd::RecordStart { path })) => {
                            begin_record(&mut client, &shared, path, &mut rec_audio);
                        }
                        Step::Cmd(Some(Cmd::Presence(confirmed))) => {
                            if presence::Presence::supports(&cfg) {
                                confirmed.pin(&mut cfg);
                                presence = Some(confirmed);
                            }
                        }
                        Step::Cmd(Some(Cmd::RecordStop)) => {
                            end_record(&mut client, &shared, &mut rec_audio);
                        }
                        Step::Cmd(Some(Cmd::Input(ev))) => {
                            let mut batch = vec![ev];
                            while let Ok(next_cmd) = cmd_rx.try_recv() {
                                match next_cmd {
                                    Cmd::Input(next_ev) => batch.push(next_ev),
                                    other => {
                                        pending_cmds.push_back(other);
                                        break;
                                    }
                                }
                            }
                            if let Err(e) = client.send_inputs(batch).await {
                                warn!(error = %e, "输入发送失败");
                            }
                        }
                        Step::Cmd(Some(Cmd::Text(text))) => {
                            if let Err(e) = client.send_text(text).await {
                                warn!(error = %e, "文本发送失败");
                            }
                        }
                        Step::Cmd(Some(Cmd::Keyframe)) => {
                            let _ = client.request_keyframe().await;
                        }
                        Step::Cmd(Some(Cmd::Upload { path, dir })) => {
                            start_upload(&mut client, &shared, path, dir, false).await;
                        }
                        Step::Cmd(Some(Cmd::UploadTree { path, dir })) => {
                            start_upload(&mut client, &shared, path, dir, true).await;
                        }
                        Step::Cmd(Some(Cmd::Clipboard(text))) => {
                            let len = text.chars().count();
                            match client.send_clipboard(text).await {
                                Ok(()) => info!(event = "clipboard_out", len, "剪贴板已发往被控端"),
                                Err(e) => warn!(error = %e, "剪贴板发送失败"),
                            }
                        }
                        Step::Cmd(Some(Cmd::ClipboardImage {
                            width,
                            height,
                            bgra,
                        })) => {
                            let bytes = bgra.len();
                            match client.send_clipboard_image(width, height, bgra).await {
                                Ok(()) => info!(
                                    event = "clipboard_image_out",
                                    w = width,
                                    h = height,
                                    bytes,
                                    "剪贴板图片已发往被控端"
                                ),
                                Err(e) => warn!(error = %e, "剪贴板图片发送失败"),
                            }
                        }
                        Step::Cmd(Some(Cmd::Voice(samples))) => {
                            shared.push_mic(samples);
                            drain_mic(&mut client, &mut mic, &shared).await;
                        }
                        Step::Cmd(Some(Cmd::Bitrate(kbps))) => {
                            // 用户手动选码率 = 新的上限：同时把自适应目标钉在这个值上，
                            // 让它从「当前这个码率」重新开始降/升，而不是被自己算出的旧值覆盖。
                            cap_kbps = kbps;
                            cfg.max_kbps = kbps;
                            // 换上限等于换策略：旧控制器的冷却/干净窗口计数都基于上一个
                            // 上限，直接沿用会让第一次调整被无谓地推迟 5~10 秒。
                            abr_ctl = abr_controller(cap_kbps, cfg.fps);
                            // 只是把意图发过去：硬件编码器可能拒绝，效果要看后续帧字节数。
                            match client.set_bitrate_limit(kbps).await {
                                Ok(()) => info!(
                                    event = "set_bitrate",
                                    kbps, "已请求被控端改码率（并作为自适应新上限）"
                                ),
                                Err(e) => warn!(error = %e, kbps, "请求改码率失败"),
                            }
                        }
                        Step::Cmd(Some(Cmd::RequestModes)) => {
                            match client.request_display_modes().await {
                                Ok(()) => info!(event = "request_modes", "已请求显示器模式表"),
                                Err(e) => warn!(error = %e, "请求显示器模式表失败"),
                            }
                        }
                        Step::Cmd(Some(Cmd::Management(request))) => {
                            let id = request.id;
                            if let Err(error) = client.manage(request).await {
                                *shared
                                    .management_reply
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) =
                                    serde_json::to_string(&hrafnspan_proto::Management::Reply {
                                        id,
                                        result: hrafnspan_proto::ManagementResult::Error(
                                            error.to_string().chars().take(160).collect(),
                                        ),
                                    })
                                    .unwrap_or_default();
                            }
                        }
                        Step::Cmd(Some(Cmd::SetOutputMode {
                            output,
                            width,
                            height,
                            refresh,
                            follow_controller,
                        })) => match if follow_controller {
                            client
                                .follow_controller(output, width, height, refresh)
                                .await
                        } else {
                            client
                                .send_output_mode(output, width, height, refresh)
                                .await
                        } {
                            Ok(()) => {
                                info!(event = "set_output_mode", output, width, height, refresh)
                            }
                            Err(e) => warn!(error = %e, output, "切换显示模式失败"),
                        },
                        Step::Cmd(Some(Cmd::SetOutput(index))) => match client
                            .send_output(index)
                            .await
                        {
                            Ok(()) => info!(event = "set_output", index, "已请求切换采集显示器"),
                            Err(e) => warn!(error = %e, index, "切换采集显示器失败"),
                        },
                        Step::Cmd(Some(Cmd::Fps(fps))) => {
                            cfg.fps = fps;
                            if let Some(ctl) = abr_ctl.as_mut() {
                                ctl.set_frame_budget_us(1_000_000 / u32::from(fps.max(1)));
                            }
                            match client.send_fps(fps).await {
                                Ok(()) => info!(event = "set_fps", fps, "已请求被控端改帧率"),
                                Err(e) => warn!(error = %e, fps, "请求改帧率失败"),
                            }
                        }
                        Step::Cmd(Some(Cmd::Codec(codec))) => {
                            if cfg.codec == codec {
                                continue;
                            }
                            // 先落偏好再断：外层的下一轮会读到它，Java 侧也立刻可读。
                            shared.codec.store(codec.as_u8() as u32, Ordering::Relaxed);
                            info!(
                                event = "set_codec",
                                from = ?cfg.codec,
                                to = ?codec,
                                "切换编码：结束本段会话，按新编码重新握手"
                            );
                            // 队列里压着旧编码的帧，对新的解码路径毫无意义，直接清空。
                            queue.clear();
                            dims.0.store(0, Ordering::Relaxed);
                            dims.1.store(0, Ordering::Relaxed);
                            shared.set_error("正在切换编码…");
                            // 本段会话即将结束，client 的 hook 不会再上报新阶段：
                            // 这里自己写一次 restarting，界面才不会停在 streaming。
                            set_local_stage(&shared, SessionStage::Restarting);
                            break false;
                        }
                        Step::Cmd(Some(Cmd::Pull { path })) => {
                            match client.request_pull(vec![path.clone()]).await {
                                Ok(()) => {
                                    info!(event = "pull_request", path = %path, "已请求被控端推送文件")
                                }
                                Err(e) => warn!(error = %e, path = %path, "拉取请求失败"),
                            }
                        }
                        Step::Path => {
                            let current = hrafnspan_punch::local_path_addrs(
                                &hrafnspan_punch::DEFAULT_PATH_PROBES,
                            );
                            if let Some(change) = path_monitor.update(current) {
                                let offline = change.went_offline();
                                // 先试「原地迁移」：QUIC 允许客户端换源地址而不重握手（RFC 9000 §9），成功的话画面几乎不中断，也省掉一次完整重握手 + 重建编码器。
                                // 手机默认仍是 TCP（can_migrate 为假），此时照旧报网络已切换并重连。
                                if client.can_migrate() {
                                    if offline {
                                        // 没网时 rebind 只是把观察窗口耗在空档里：换了套接字后网络可能还要 5~8 秒才回来，6 秒窗口在「还没网」时就到期了。
                                        // 记一笔等下一次采样——网络回来那次才是要迁移的时刻。
                                        info!(
                                            event = "path_offline",
                                            transition = %change.describe(),
                                            "本机网络已断开，等待恢复后再迁移 QUIC 端点"
                                        );
                                        continue;
                                    }
                                    match client.rebind_local() {
                                        Ok(desc) => {
                                            info!(
                                                event = "quic_migrate",
                                                transition = %desc,
                                                path = %change.describe(),
                                                "换网：把 QUIC 端点就地迁移到新路径"
                                            );
                                            migrate_deadline = Some((
                                                Instant::now() + MIGRATE_GRACE,
                                                queue.pushed(),
                                            ));
                                            continue;
                                        }
                                        Err(e) => warn!(
                                            error = %e,
                                            "换网：迁移套接字失败，改为重连"
                                        ),
                                    }
                                }
                                info!(
                                    event = "path_change",
                                    transition = %change.describe(),
                                    offline,
                                    "本机网络路径变化，结束本段会话并按新网络重新握手"
                                );
                                shared.set_error("网络已切换，正在重连");
                                break false;
                            }
                        }
                        Step::Abr => {
                            if cfg.relay.is_none()
                                && migrate_deadline.is_none()
                                && client.peer_idle_for() >= DIRECT_PEER_IDLE_TIMEOUT
                            {
                                warn!(event = "direct_peer_idle", "直连未收到心跳，重新查找设备");
                                shared.set_error("对端未响应，正在重连");
                                set_local_stage(&shared, SessionStage::Restarting);
                                break false;
                            }
                            // 迁移观察窗口：一收到新帧就算成功（不必等满窗口），到点还没帧才算失败。
                            // 借这一秒一拍的定时器查，粒度对 6 秒窗口足够，也不用再起一个定时器。
                            if let Some((deadline, frames_at)) = migrate_deadline {
                                let pushed = queue.pushed();
                                if pushed > frames_at {
                                    migrate_deadline = None;
                                    info!(
                                        event = "quic_migrated",
                                        frames = pushed - frames_at,
                                        "迁移成功：新路径上已经收到画面"
                                    );
                                } else if Instant::now() >= deadline {
                                    warn!(
                                        event = "quic_migrate_failed",
                                        frames_at, "迁移后没有恢复收帧，回退完整重连"
                                    );
                                    shared.set_error("网络已切换，正在重连");
                                    break false;
                                }
                            }
                            // 时延一秒一刷：ping 由 client 自己发，这里只把最近一次结果抄出来。
                            // stats() 每次调用都会推进（并清空）统计窗口，所以这一拍只能取一次，下面码率/FEC 复用同一个快照；
                            // 否则第二次取到的窗口是「刚被清空后的几微秒」，window_mbps 恒为 0.0。
                            let stats = client.stats();
                            let rtt = stats.rtt_us / 1000;
                            shared.rtt_ms.store(rtt, Ordering::Relaxed);
                            // 录制进度：写入是带缓冲的，文件长度会滞后，所以问录制器自己。
                            if let Some(bytes) = client.recording_bytes() {
                                set_record(&shared, |r| r.bytes = bytes);
                            }
                            // 拉取进度同样秒级同步：接收器在 next_event 里写盘，这里只读。
                            // 不在收时传 None，只清 active，保留上一次的结局。
                            match client.recv_progress() {
                                Some((name, written, total)) => {
                                    shared.recv_sync(Some((&name, written, total)))
                                }
                                None => shared.recv_sync(None),
                            }
                            // 上传进度秒级同步：发送端在 next_event 里自己推进块，这里只是读。
                            if let Some(up) = client.upload_progress() {
                                shared.transfer_progress(up.sent, up.total);
                            } else {
                                // upload 字段被清掉了：如果已按 total 发满，就先把进度标成完成；
                                // 真正的成败仍以 FileResult 事件为准。
                                let done = shared
                                    .transfer
                                    .lock()
                                    .map(|g| g.active && g.total > 0 && g.sent >= g.total)
                                    .unwrap_or(false);
                                if done {
                                    shared.transfer_done(true, "");
                                }
                            }
                            // 统计快照只取一次（见上面 rtt 处）：stats() 会推进内部窗口，后取的那个窗口永远是空的。
                            // 状态栏要的几项单独存一份：界面线程随时在读，不能让它为了两个数字去抢 stats() 的窗口推进。
                            // 目标码率取自这一拍开始时的 ABR 控制器状态（上一拍的决策）；cap 为 0 时没有控制器，目标记 0，界面只显示实测码率。
                            let abr_target =
                                abr_ctl.as_ref().map(|c| c.current_kbps()).unwrap_or(0);
                            let queue_depth = u32::try_from(queue.len()).unwrap_or(u32::MAX);
                            if let Ok(mut b) = shared.brief.lock() {
                                *b = StatsBrief::from_stats(&stats)
                                    .with_session(abr_target, queue_depth);
                            }
                            // 换腿是在 client 内部完成的（不让上层收事件），所以 route 变了
                            // 这里才发现：每秒同步一次，状态栏才会从 punch 变成 relay。
                            let route_now = match client.route() {
                                "direct" if via_presence => "presence",
                                route => route,
                            };
                            if let Ok(mut host) = shared.peer_host.lock() {
                                *host = client
                                    .peer_ip()
                                    .map(|ip| ip.to_string())
                                    .unwrap_or_default();
                            }
                            let changed = shared
                                .route
                                .lock()
                                .map(|g| g.as_str() != route_now)
                                .unwrap_or(false);
                            if changed {
                                if let Ok(mut g) = shared.route.lock() {
                                    *g = route_now.to_string();
                                }
                                info!(event = "route", route = route_now, "媒体路径已变化（换腿）");
                            }
                            let pushed = queue.pushed();
                            let window_frames = pushed.saturating_sub(abr_frames_mark);
                            abr_frames_mark = pushed;
                            // FEC 决策与码率决策同窗但互相独立：码率决定发多少，
                            // FEC 决定怎么抗丢。cap 为 0（用户自己管码率）时 FEC 仍然该动。
                            if let Some(fec) = fec_ctl.as_mut() {
                                if let Some(group) = fec.update(
                                    stats.gaps,
                                    stats.decode_errors,
                                    window_frames,
                                    stats.fec_recovered,
                                    stats.avg_frame_bytes,
                                ) {
                                    if let Err(e) = client.send_fec(group).await {
                                        warn!(error = %e, group, "下发 FEC 强度失败");
                                    } else {
                                        info!(
                                            event = "fec_adapt",
                                            group,
                                            gaps = stats.gaps,
                                            decode_errors = stats.decode_errors,
                                            recovered = stats.fec_recovered,
                                            "调整 FEC 强度（0 = 关闭）"
                                        );
                                    }
                                }
                            }
                            // 没给上限就不参与码率自适应：那表示用户/上层自己管。
                            let Some(ctl) = abr_ctl.as_mut() else {
                                continue;
                            };
                            let dropped = queue.dropped().saturating_sub(abr_drop_mark);
                            abr_drop_mark = queue.dropped();
                            // 编码耗时只在被控端：它能把「链路慢」与「编码器追不上」
                            // 分开，后者的正确动作也是降码率（否则延迟堆在编码器里）。
                            let encode_us = client.encoder_stats().map(|(_, us)| us).unwrap_or(0);
                            // 接收积压是真拥塞信号：只描述帧在路上排了多久，
                            // 不像 RTT 那样会被本端解码速度污染。
                            ctl.observe_backlog(stats.rx_backlog_us);
                            if let Some(kbps) = ctl.update(
                                stats.gaps,
                                stats.decode_errors,
                                window_frames,
                                stats.rtt_us,
                                encode_us,
                            ) {
                                if let Err(e) = client.send_bitrate(kbps).await {
                                    warn!(error = %e, kbps, "码率调整下发失败");
                                } else {
                                    info!(
                                        event = "abr",
                                        kbps,
                                        dropped,
                                        frames = window_frames,
                                        rtt_us = stats.rtt_us,
                                        backlog_us = stats.rx_backlog_us,
                                        encode_us,
                                        "按链路情况调整码率"
                                    );
                                }
                            }
                        }
                    }
                };
                client.shutdown().await;
                if stop
                    || shared.closed.load(Ordering::Relaxed)
                    || !shared.auto_reconnect.load(Ordering::Relaxed)
                {
                    break;
                }
                // 普通中断：退避后重连，界面不必知道（画面会在连上后自动恢复）。
                shared
                    .state
                    .store(STATE_CONNECTING as u32, Ordering::Relaxed);
                tokio::select! {
                    _ = shared.stop_notify.notified() => break,
                    _ = tokio::time::sleep(Duration::from_secs(backoff)) => {},
                }
                backoff = (backoff * 2).min(5);
            }
        }
    }
    queue.close();
    shared.state.store(STATE_CLOSED as u32, Ordering::Relaxed);
    info!("会话线程退出");
}

// ---- C ABI ----

/// 建会话对象。返回 null 表示失败。
#[no_mangle]
pub extern "C" fn orm_session_new() -> *mut OrSession {
    Box::into_raw(Box::new(OrSession::new()))
}

/// Configure the native worker's retry policy before connecting.
/// # Safety
/// `sess` is a live session owned by the caller.
#[no_mangle]
pub unsafe extern "C" fn orm_set_auto_reconnect(sess: *mut OrSession, enabled: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    sess.shared
        .auto_reconnect
        .store(enabled != 0, Ordering::Relaxed);
    0
}

/// Whether this session's worker is still resolving, retrying or streaming.
/// # Safety
/// `sess` is live and this call does not race with `orm_free`.
#[no_mangle]
pub unsafe extern "C" fn orm_session_active(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    i32::from(
        sess.handle
            .as_ref()
            .is_some_and(|thread| !thread.is_finished()),
    )
}

/// 设置地址服务。会话启动后，仅接受刚确认的对端身份。
///
/// # Safety
/// sess 是有效、未释放的会话，由调用方独占。server 和 trust 各指向以 NUL 结尾的字符串。
#[no_mangle]
pub unsafe extern "C" fn orm_set_presence(
    sess: *mut OrSession,
    server: *const c_char,
    trust: *const c_char,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_mut() }) else {
        return -1;
    };
    let (Some(server), Some(trust)) = (cstr(server), cstr(trust)) else {
        return -2;
    };
    let Some(presence) = presence::Presence::new(server, &trust) else {
        return -2;
    };
    if sess.cmd_rx.is_some() {
        sess.presence = Some(presence);
        return 0;
    }
    if sess.shared.state.load(Ordering::Relaxed) != STATE_STREAMING as u32
        || !sess
            .shared
            .presence_trust
            .lock()
            .is_ok_and(|current| *current == trust)
    {
        return -2;
    }
    sess.shared
        .cmd_tx
        .send(Cmd::Presence(presence))
        .map_or(-1, |()| 0)
}

/// 读本次加密连接的设备身份和固定证书摘要。
///
/// # Safety
/// sess 是有效、未释放的会话。out 可写 cap 字节，至少需要 97 字节返回完整记录。
#[no_mangle]
pub unsafe extern "C" fn orm_peer_presence_trust(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Ok(trust) = sess.shared.presence_trust.lock() else {
        return -1;
    };
    if out.is_null() || cap <= trust.len() as c_int {
        return -2;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(trust.as_ptr(), out.cast::<u8>(), trust.len());
        *out.add(trust.len()) = 0;
    }
    trust.len() as c_int
}

/// 设备指纹的文本形式：16 位小写十六进制，与 Device.fingerprint、连接码里的 fingerprint8 同口径。
///
/// 不带冒号：整段扫描结果是「制表符分列、换行分行」的文本协议，指纹列多一个分隔符就得让 Java 侧多一套归一逻辑。
fn fingerprint_hex(fp: &[u8; hrafnspan_discovery::FINGERPRINT_LEN]) -> String {
    let mut out = String::with_capacity(fp.len() * 2);
    for byte in fp {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 把扫描结果拼成「名字\t地址\t指纹\n」多行文本（无指纹时第三列为空）。
///
/// 单独抽出来是为了能在主机上单测：真正扫网段要发 UDP 广播，测试环境不一定通。
fn format_discovered(list: &[(String, String, Option<String>)]) -> String {
    let mut text = String::new();
    for (name, addr, fingerprint) in list {
        // 名字里的制表符/换行会把一行拆成两列或两行，Java 侧按行解析就会错位。
        // 广播内容来自网络，不能假设它干净。
        let clean: String = name
            .chars()
            .map(|c| {
                if c == '\t' || c == '\n' || c == '\r' {
                    ' '
                } else {
                    c
                }
            })
            .collect();
        text.push_str(&format!(
            "{clean}\t{addr}\t{}\n",
            fingerprint.as_deref().unwrap_or("")
        ));
    }
    text
}

/// 扫描局域网，最多等 timeout_ms 毫秒，返回「名字\t地址\n」多行文本。
///
/// 扫描是阻塞的（UDP 接收带超时），调用方必须放在工作线程上。
pub(crate) fn discover_text(timeout_ms: i32) -> Result<String, String> {
    // 200 ms 太短会漏包，15 s 已经超过任何用户的耐心；两端夹住，防止调用方传 0 或天量值。
    let ms = timeout_ms.clamp(200, 15_000) as u64;
    let found = hrafnspan_discovery::scan(Duration::from_millis(ms)).map_err(|e| e.to_string())?;
    // 第三列是设备指纹（老 agent 没有，留空）：Android 侧靠它认「同一台设备换了
    // IP / 换了端口」，没有指纹时退回「名字 + 同 /24」保守匹配。
    let pairs: Vec<(String, String, Option<String>)> = found
        .iter()
        .map(|a| {
            (
                a.beacon.name.clone(),
                a.connect_addr(),
                a.beacon.fingerprint.as_ref().map(fingerprint_hex),
            )
        })
        .collect();
    info!(
        event = "discover",
        ms = ms,
        count = pairs.len(),
        "局域网发现完成"
    );
    Ok(format_discovered(&pairs))
}

/// 局域网发现，写成「名字\t地址\n」多行文本。
///
/// 返回写入的字节数（不含结尾 NUL）；-1 参数非法；-2 缓冲太小；-3 扫描失败
/// （最常见是 47980 端口被另一台扫描器占着，或系统防火墙拦了入站广播）。
///
/// # Safety
///
/// out 必须可写 cap 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_discover(timeout_ms: c_int, out: *mut c_char, cap: c_int) -> c_int {
    if out.is_null() || cap <= 1 || timeout_ms <= 0 {
        return -1;
    }
    let text = match discover_text(timeout_ms) {
        Ok(text) => text,
        Err(e) => {
            warn!(error = %e, "局域网发现失败");
            return -3;
        }
    };
    let bytes = text.as_bytes();
    let want = bytes.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, want);
        *out.add(want) = 0;
    }
    want as c_int
}

/// 连接码重放缓存：同一台设备（指纹）的同一个 nonce 在有效期内只允许用一次。
///
/// 只活在进程内存里：连接码本身只有 60 秒有效期，重启丢掉没有风险，反而少一份可能被误删的持久化状态。
static LINKCODE_CACHE: OnceLock<Mutex<hrafnspan_linkcode::ReplayCache>> = OnceLock::new();

fn linkcode_cache() -> &'static Mutex<hrafnspan_linkcode::ReplayCache> {
    LINKCODE_CACHE.get_or_init(|| Mutex::new(hrafnspan_linkcode::ReplayCache::new()))
}

/// JSON 字符串转义。错误文案目前只有中文与全角标点，仍然按规矩转义，
/// 免得以后加英文原文（带引号/反斜杠）时 JSON 被截断。
fn json_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// 解析连接码并编成 Java 侧可直接显示的 JSON。
///
/// 成功：{"ok":true,"fingerprint":"AB12-CD34","expiresIn":42,"endpoints":["10.0.0.2:9711"]}；失败：{"ok":false,"error":"连接码已过期，请让对方重新生成"}
///
/// 解析成功后再过一遍进程内重放缓存：同一个（指纹, nonce）在有效期内只放行一次——「有有效期」与「只能用一次」要一起才成立。
pub(crate) fn linkcode_json(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "{\"ok\":false,\"error\":\"连接码是空的\"}".to_string();
    }
    if text.starts_with("ORP1-") {
        return match parse_offline_offer(text) {
            Ok(offer) => {
                let fp = hrafnspan_linkcode::fingerprint_of(offer.public_key());
                let endpoints = offer
                    .candidates()
                    .iter()
                    .map(|a| format!("\"quic://{a}\""))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{{\"ok\":true,\"offline\":true,\"fingerprint\":\"{}\",\"fingerprint8\":\"{}\",\"expiresAt\":{},\"expiresIn\":{},\"endpoints\":[{}]}}",
                    hrafnspan_linkcode::short_fingerprint(&fp), hrafnspan_linkcode::fingerprint_hex(&fp),
                    offer.expires(), offer.expires().saturating_sub(hrafnspan_proto::linkcode::now_unix()), endpoints)
            }
            Err(error) => format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&error.to_string())
            ),
        };
    }
    let code = match hrafnspan_linkcode::parse(text) {
        Ok(code) => code,
        Err(err) => {
            return format!(
                "{{\"ok\":false,\"error\":\"{}\"}}",
                json_escape(&err.to_string())
            );
        }
    };
    let admitted = match linkcode_cache().lock() {
        Ok(mut cache) => cache.admit(&code, hrafnspan_proto::linkcode::now_unix()),
        // 锁中毒说明前面有 panic 落在了临界区；宁可放行，也不要让功能永久不可用。
        Err(_) => true,
    };
    if !admitted {
        return "{\"ok\":false,\"error\":\"这个连接码刚用过，请让对方重新生成\"}".to_string();
    }
    let endpoints = hrafnspan_linkcode::candidates(&code);
    let short = hrafnspan_linkcode::short_fingerprint(code.fingerprint());
    let expires_in = code
        .expires_at()
        .saturating_sub(hrafnspan_proto::linkcode::now_unix());
    info!(
        event = "linkcode_parsed",
        endpoints = endpoints.len(),
        expires_in,
        fingerprint = %short,
        "连接码已解析"
    );
    // fingerprint8 给需要原始 8 字节的地方（跟已配对设备比对），短指纹只给人看；
    // expiresAt 是绝对 unix 秒，跨进程判断「这段码还作不作数」时不用再猜时间基准。
    let mut out = String::from("{\"ok\":true,\"fingerprint\":\"");
    out.push_str(&short);
    out.push_str("\",\"fingerprint8\":\"");
    for byte in code.fingerprint() {
        out.push_str(&format!("{byte:02x}"));
    }
    out.push_str("\",\"expiresAt\":");
    out.push_str(&(code.expires_at() as u64).to_string());
    out.push_str(",\"expiresIn\":");
    out.push_str(&expires_in.to_string());
    out.push_str(",\"endpoints\":[");
    for (i, ep) in endpoints.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push('"');
        // 候选地址只可能是数字、点、冒号与十六进制，没有需要转义的字符。
        out.push_str(ep);
        out.push('"');
    }
    out.push_str("]}");
    out
}

fn parse_offline_offer(
    text: &str,
) -> Result<hrafnspan_linkcode::offline::Exchange, hrafnspan_linkcode::offline::ExchangeError> {
    let offer =
        hrafnspan_linkcode::offline::Exchange::decode(text, hrafnspan_proto::linkcode::now_unix())?;
    if offer.kind() != hrafnspan_linkcode::offline::Kind::Offer {
        return Err(hrafnspan_linkcode::offline::ExchangeError::WrongOffer);
    }
    Ok(offer)
}

/// Copy a complete pending return code. Never truncate a signed payload.
/// # Safety
/// `sess` must be live and `out` must provide `cap` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn orm_offline_return(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let text = sess
        .shared
        .offline_return
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    unsafe { copy_complete_text(&text, out, cap) }
}

/// Copy the actual dialable QUIC target after offline authentication.
/// # Safety
/// `sess` must be live and `out` must provide `cap` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn orm_connected_target(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let text = sess
        .shared
        .connected_target
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    unsafe { copy_complete_text(&text, out, cap) }
}

/// Copy the bounded pending Windows session catalog as complete JSON.
/// # Safety
/// `sess` is live and `out` provides `cap` writable bytes.
#[no_mangle]
pub unsafe extern "C" fn orm_windows_sessions(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let text = sess
        .shared
        .session_choices
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    unsafe { copy_complete_text(&text, out, cap) }
}

/// Submit only a target from the current authenticated catalog.
/// # Safety
/// `sess` is live and `target` is a NUL-terminated UTF-8 JSON target.
#[no_mangle]
pub unsafe extern "C" fn orm_select_windows_session(
    sess: *mut OrSession,
    request: u32,
    target: *const c_char,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(target) = cstr(target).filter(|value| value.len() <= 512) else {
        return -2;
    };
    let Ok(target) = serde_json::from_str::<hrafnspan_proto::WindowsSessionTarget>(&target) else {
        return -2;
    };
    if sess.shared.session_selection.submit(request, target) {
        0
    } else {
        -3
    }
}

unsafe fn copy_complete_text(text: &str, out: *mut c_char, cap: c_int) -> c_int {
    if out.is_null() || cap <= 0 || text.len() >= cap as usize {
        return -2;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(text.as_ptr(), out.cast(), text.len());
        *out.add(text.len()) = 0;
    }
    text.len() as c_int
}

/// 解析一个连接码，结果以 JSON 写进 out。
///
/// 返回写入的字节数（不含结尾 NUL）；-1 参数非法；-2 缓冲太小。
///
/// # Safety
///
/// text 必须是 NUL 结尾的有效 C 字符串，out 必须可写 cap 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_linkcode_parse(
    text: *const c_char,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(text) = cstr(text) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -1;
    }
    let json = linkcode_json(&text);
    let bytes = json.as_bytes();
    if bytes.len() + 1 > cap as usize {
        return -2;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as c_int
}

/// 拆出地址里的传输前缀：`quic://host:port`（或 `udp://`）走 QUIC，其余走 TCP。
///
/// 用前缀而不是再加一个 JNI 参数：入口页、设备列表与局域网发现都只传一行地址，加前缀不牵动已经跑通的 Intent 契约（`--es addr`），也能在纯 Rust 单测里覆盖。
/// 只有 QUIC 能做连接迁移：换网时端点可以 rebind 到新套接字而不重握手；TCP 只能重连。
fn split_transport(addr: &str) -> (String, Transport) {
    let text = addr.trim();
    for (prefix, transport) in [
        ("quic://", Transport::Quic),
        ("udp://", Transport::Quic),
        ("tcp://", Transport::Tcp),
        ("tls://", Transport::Tcp),
        ("session://", Transport::Tcp),
    ] {
        // get(..) 只在字符边界上返回值：非 ASCII 开头不会 panic，只是匹配不上。
        if text
            .get(..prefix.len())
            .map(|head| head.eq_ignore_ascii_case(prefix))
            .unwrap_or(false)
        {
            return (text[prefix.len()..].to_string(), transport);
        }
    }
    (text.to_string(), Transport::Tcp)
}

/// 连接并开始串流。参数：
/// - addr：host:port；带 `quic://` / `udp://` 前缀时走 QUIC（视频走 datagram，可连接迁移）；
/// - data_dir：身份文件与指纹目录（App 私有目录，必须可写）；
/// - pair_code：首次配对码，可为 NULL；fps / kbps：期望帧率与码率上限（kbps，0 = 不限制）；tls：0 明文 / 1 自动 / 2 强制。
///
/// 返回 0 表示已开始（连接在后台进行），负数表示参数错误。
///
/// # Safety
///
/// `sess` 必须是 `orm_new` 返回、且尚未被 `orm_free` 释放的指针，调用方还要保证它不会与 `orm_free` 并发执行（Java 侧只在 UI 线程用）；
/// `addr` / `data_dir` 必须是以 NUL 结尾的有效 C 字符串，`pair_code` 可为 NULL，三者在调用返回前都要保持有效。
#[no_mangle]
pub unsafe extern "C" fn orm_connect(
    sess: *mut OrSession,
    addr: *const c_char,
    data_dir: *const c_char,
    pair_code: *const c_char,
    fps: c_int,
    kbps: c_int,
    tls: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_mut() }) else {
        return -1;
    };
    let (Some(addr), Some(data_dir)) = (cstr(addr), cstr(data_dir)) else {
        return -2;
    };
    let mut cfg = match mobile_client_cfg(&addr, &data_dir, cstr(pair_code), fps, kbps, tls) {
        Ok(cfg) => cfg,
        Err(rc) => return rc,
    };
    // 编码是"连之前就定好"的偏好：Java 侧在建会话后、connect 之前调 orm_set_codec。
    cfg.codec = match CodecId::from_u8(sess.shared.codec.load(Ordering::Relaxed) as u8) {
        Some(c) => c,
        None => CodecId::H264AnnexB,
    };
    spawn_session(sess, cfg);
    0
}

/// 用连接码连接：地址与对端指纹都从码里来，握手后核对指纹。
///
/// 第一个字符串是连接码原文；addr_hint 是入口页挑出来的候选地址（可 NULL），只是拨号顺序上的偏好，真正连哪台仍由码里的候选 + 指纹核对决定。
/// 码里不带传输方式，先按 TCP 试（被控端默认监听 TCP），整轮失败再换 QUIC 重试一轮。返回 0 已开始；-1/-2/-3 同 orm_connect；-4 连接码本身的格式/有效期就不对。
///
/// # Safety
/// 同 orm_connect：三个字符串都要在调用返回前有效且以 NUL 结尾。
#[no_mangle]
pub unsafe extern "C" fn orm_connect_code(
    sess: *mut OrSession,
    text: *const c_char,
    addr_hint: *const c_char,
    data_dir: *const c_char,
    pair_code: *const c_char,
    fps: c_int,
    kbps: c_int,
    tls: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_mut() }) else {
        return -1;
    };
    let (Some(text), Some(data_dir)) = (cstr(text), cstr(data_dir)) else {
        return -2;
    };
    // 先解一次：码本身坏（过期/抄错）就没必要起会话线程再去失败。
    if if text.starts_with("ORP1-") {
        parse_offline_offer(&text).is_err()
    } else {
        hrafnspan_linkcode::parse(&text).is_err()
    } {
        return -4;
    }
    // addr_hint：入口页按本机网段挑出来的地址，作为第一个拨号目标（码里的候选顺序
    // 可能把本机 TUN 地址排在前面）。可以为 NULL 或空串。
    let hint = cstr(addr_hint).unwrap_or_default();
    let mut cfg = match mobile_client_cfg(&hint, &data_dir, cstr(pair_code), fps, kbps, tls) {
        Ok(cfg) => cfg,
        Err(rc) => return rc,
    };
    cfg.codec = match CodecId::from_u8(sess.shared.codec.load(Ordering::Relaxed) as u8) {
        Some(c) => c,
        None => CodecId::H264AnnexB,
    };
    sess.code = Some(text);
    spawn_session(sess, cfg);
    0
}

/// 组装手机端连接参数：身份文件、TLS 模式、传输前缀、能力位都在这里定，
/// orm_connect 与 orm_connect_code 共用，避免两份慢慢漂移。
fn mobile_client_cfg(
    addr: &str,
    data_dir: &str,
    pair_code: Option<String>,
    fps: c_int,
    kbps: c_int,
    tls: c_int,
) -> Result<ClientConfig, c_int> {
    let dir = PathBuf::from(data_dir);
    if std::fs::create_dir_all(&dir).is_err() {
        return Err(-3);
    }
    let identity = dir.join("identity.json");
    let pins = dir.join("tls-pins");
    let session_broker = addr
        .trim()
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("session://"));
    let tls_mode = if session_broker {
        TlsMode::Require
    } else {
        match tls {
            0 => TlsMode::Off,
            2 => TlsMode::Require,
            _ => TlsMode::Auto,
        }
    };
    // 地址可带传输前缀：手机走 QUIC 时换网才能做连接迁移，不带前缀仍是原来的 TCP。
    let (connect, mut transport) = split_transport(addr);
    if PUNCH_ONLY.load(Ordering::Relaxed) {
        transport = Transport::Tcp;
    }
    // 中继模式与 QUIC 直连互斥：中继只承载 TCP + TLS。
    // 地址带了 quic: 前缀时忽略中继设置，否则两侧协议会互相矛盾。
    let (relay, punch) = match transport {
        Transport::Quic => (None, None),
        Transport::Tcp => relay_setting(),
    };
    let cfg = ClientConfig {
        session_broker,
        session_selector: None,
        connect,
        codec: CodecId::H264AnnexB,
        fps: fps.clamp(1, 120) as u8,
        max_kbps: kbps.max(0) as u32,
        client_name: "hrafnspan-android".into(),
        pair_code,
        identity_path: Some(identity),
        // 声明 CAP_CLIPBOARD（同时带上图片能力位）：手机端目前只消费文本，
        // 图片事件在事件循环里显式忽略，避免把大块 BGRA 塞进 UI 线程。
        clipboard: true,
        // 声明 CAP_VOICE：能力位常开、实际只在麦克风打开时发 VoiceFrame，才不会出现「点了麦克风才发现对端不支持」（被控端没开 --voice-play 时它只是忽略）。
        voice: true,
        tls: tls_mode,
        pin_dir: Some(pins),
        trusted_peer: None,
        transport,
        prefer_quic: false,
        // 中继/打洞是进程级开关（见 RELAY_SETTING）：手机与电脑常常不在同一网段，直连打不通时必须能经中继配对、再靠打洞把媒体改走直连。默认不开启，由 Java 层按设置传入。
        relay,
        relay_fallback: None,
        punch,
        // 打洞 dev：App 私有目录里的安装级稳定标识（Kotlin 侧的 SettingsStore 也把持久化数据放在同一个 filesDir 下）。
        // 同一台平板开两条会话必须同 dev，否则中继把这两条连接配到一起也认不出来，在局域网里假打通。
        punch_dev: hrafnspan_common::load_or_create_install_id_at(&dir.join("install-id")),
        punch_only: PUNCH_ONLY.load(Ordering::Relaxed),
        simulate_datagram_loss: 0,
        // 收到被控端推送/拉取的文件落在 App 私有目录下的 recv/；
        // 同时这也让 Hello 里声明文件能力，对端才会主动推。
        recv_dir: Some(dir.join("recv")),
        crash_reports: false,
        cc: hrafnspan_quic::Congestion::Bbr,
        // 手机端解码走 MediaCodec（硬解），Rust 侧只是透传，所以后端固定 Auto 即可。
        decoder: hrafnspan_codec::DecoderBackend::Auto,
        // 阶段回调在这里是空的：Shared 是每个会话自己的，进不来这个纯参数构造函数。
        // 真正的 hook 在 spawn_session 里挂上（见 session_stage_hook）。
        state_hook: None,
    };
    Ok(cfg)
}

/// 取一帧码流。返回帧长（>0）、0 表示超时、负数表示错误。
///
/// out_flags 见 [FLAG_KEYFRAME] / [FLAG_RAW] / [FLAG_RESET]：关键帧、裸 BGRA、以及「解码器已重建」通告（那时返回长度是 8，内容是宽高）。
///
/// # Safety
///
/// `sess` 必须是 `orm_new` 返回、且尚未被 `orm_free` 释放的指针，且不与 `orm_free` 并发；`out` 必须可写至少 `cap` 字节，`out_flags` 必须可写 4 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_poll_frame(
    sess: *mut OrSession,
    out: *mut u8,
    cap: c_int,
    timeout_ms: c_int,
    out_flags: *mut c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 0 {
        return -2;
    }
    let timeout = Duration::from_millis(timeout_ms.max(0) as u64);
    let Some(frame) = sess.shared.queue.pop(timeout) else {
        return 0;
    };
    // 解码器重建通告：不是码流，是 8 字节「宽、高」小端 + bit2 标志。
    // 不记帧数/字节数、也不推进帧间隔——否则状态行会把一条通告算成一帧。
    if frame.reset {
        if frame.data.len() > cap as usize {
            return 0;
        }
        // SAFETY: 调用方按 cap 分配了可写缓冲区，长度已校验。
        unsafe {
            std::ptr::copy_nonoverlapping(frame.data.as_ptr(), out, frame.data.len());
            if !out_flags.is_null() {
                *out_flags = FLAG_RESET;
            }
        }
        return frame.data.len() as c_int;
    }
    if frame.data.len() > cap as usize {
        sess.shared
            .set_error(format!("帧过大: {} > {cap}", frame.data.len()));
        return -3;
    }
    // SAFETY: 调用方按 cap 分配了可写缓冲区，帧长已校验不超过 cap。
    unsafe {
        std::ptr::copy_nonoverlapping(frame.data.as_ptr(), out, frame.data.len());
        if !out_flags.is_null() {
            // bit0 关键帧（H.264 要从 IDR 开始喂）、bit1 该帧是裸 BGRA。
            let mut f = 0;
            if frame.keyframe {
                f |= FLAG_KEYFRAME;
            }
            if frame.raw {
                f |= FLAG_RAW;
            }
            *out_flags = f;
        }
    }
    sess.shared.frames.fetch_add(1, Ordering::Relaxed);
    sess.shared
        .bytes
        .fetch_add(frame.data.len() as u64, Ordering::Relaxed);
    sess.shared.note_frame();
    frame.data.len() as c_int
}

/// 触摸/按键回传。kind：0 移动 / 1 按下 / 2 抬起 / 3 滚轮 / 4 按键按下 / 5 按键抬起 / 6 相对移动（a=dx, b=dy，桌面像素，触控板与指针捕获用）。
///
/// # Safety
///
/// `sess` 必须是 `orm_new` 返回、且尚未被 `orm_free` 释放的指针，且不与 `orm_free` 并发（Java 侧只在 UI 线程用）。
#[no_mangle]
pub unsafe extern "C" fn orm_send_input(
    sess: *mut OrSession,
    kind: c_int,
    a: c_int,
    b: c_int,
    c: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let ev = match kind {
        0 => InputEvent::MouseMove { x: a, y: b },
        1 => InputEvent::MouseButtonDown {
            button: a as u8,
            x: b,
            y: c,
        },
        2 => InputEvent::MouseButtonUp {
            button: a as u8,
            x: b,
            y: c,
        },
        3 => InputEvent::Wheel {
            delta: a as i16,
            x: b,
            y: c,
        },
        4 => InputEvent::KeyDown {
            vk: a as u16,
            scan: b as u16,
            extended: c != 0,
        },
        5 => InputEvent::KeyUp {
            vk: a as u16,
            scan: b as u16,
            extended: c != 0,
        },
        6 => InputEvent::MouseMoveRelative { dx: a, dy: b },
        _ => return -2,
    };
    match sess.shared.cmd_tx.send(Cmd::Input(ev)) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 一个触点在 FFI 缓冲里的定长字节数。
///
/// 布局（小端）：id u8 + 3 字节保留 + x i32 + y i32 + radius_x u32 + radius_y u32；保留 3 字节是为了让后面的 i32 自然对齐（接收端只跳过、不校验）。
/// 定长而不用「先计数再逐点」：点数就是 len / 20，少一层解析状态机，也就少一处越界可能。
pub const TOUCH_POINT_BYTES: usize = 20;

/// 压感满量程：与协议 Pen.pressure 的 0..=1024 一致（Windows 的 PT_PEN 也是这个量程）。
pub const MAX_PEN_PRESSURE: u16 = 1024;

/// 倾斜角上限（度）：0 表示笔杆垂直于屏幕，±90 表示放平。
pub const MAX_PEN_TILT: i16 = 90;

/// 认得的笔 flags；其余位一律抹掉，避免把本地常量误当成线上语义。
const PEN_FLAG_MASK: u8 = PEN_FLAG_ERASER | PEN_FLAG_BARREL | PEN_FLAG_INVERTED;

/// 专用返回码：对端没有协商这个能力（与参数非法的 -2 区分开）。
///
/// 两者排障时的处置完全不同：前者要改对端或退回鼠标路径，后者是本地调用写错了；单独一个码也避免「静默丢弃」。
pub const RC_INPUT_UNSUPPORTED: c_int = 1;

/// 解析 Java 侧传下来的定长触点数组。
///
/// 超过 MAX_TOUCH_POINTS 的部分直接截断：多出来的触点只可能来自异常输入，让整批失败反而会丢掉用户当前这根手指。
fn parse_touch_points(buf: &[u8]) -> Result<Vec<TouchPoint>, c_int> {
    if !buf.len().is_multiple_of(TOUCH_POINT_BYTES) {
        return Err(-2);
    }
    let chunks = buf.as_chunks::<TOUCH_POINT_BYTES>().0;
    let count = chunks.len().min(MAX_TOUCH_POINTS);
    let mut points = Vec::with_capacity(count);
    for chunk in chunks.iter().take(count) {
        points.push(TouchPoint {
            id: chunk[0],
            x: i32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
            y: i32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
            radius_x: u32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]),
            radius_y: u32::from_le_bytes([chunk[16], chunk[17], chunk[18], chunk[19]]),
        });
    }
    Ok(points)
}

/// FFI 的阶段字节 → 协议阶段。
///
/// 数值由 Kotlin 侧 TouchPhase.wire 固定（0=Start / 1=Move / 2=End / 3=Cancel），两边必须同时改；不认识的值回 None，让调用方回 -2。
fn touch_phase_from_byte(v: u8) -> Option<TouchPhase> {
    match v {
        0 => Some(TouchPhase::Start),
        1 => Some(TouchPhase::Move),
        2 => Some(TouchPhase::End),
        3 => Some(TouchPhase::Cancel),
        _ => None,
    }
}

/// 笔阶段字节 → 协议阶段（0=Down / 1=Move / 2=Up / 3=Cancel）。
fn pen_phase_from_byte(v: u8) -> Option<PenPhase> {
    match v {
        0 => Some(PenPhase::Down),
        1 => Some(PenPhase::Move),
        2 => Some(PenPhase::Up),
        3 => Some(PenPhase::Cancel),
        _ => None,
    }
}

/// 把笔的原始数值收进协议区间。
///
/// 不「非法就拒绝」：压感/倾斜是连续量，设备偶尔报出 1.02 的压力或 95° 的倾斜只是采样噪声，夹到边界比丢掉整笔更符合用户预期。
fn normalize_pen(
    pressure: u16,
    tilt_x: i16,
    tilt_y: i16,
    rotation: u16,
    flags: u8,
) -> (u16, i16, i16, u16, u8) {
    (
        pressure.min(MAX_PEN_PRESSURE),
        tilt_x.clamp(-MAX_PEN_TILT, MAX_PEN_TILT),
        tilt_y.clamp(-MAX_PEN_TILT, MAX_PEN_TILT),
        // 旋转是圆周量：400° 与 40° 是同一朝向，按取模归一而不是夹到 359。
        rotation % 360,
        flags & PEN_FLAG_MASK,
    )
}

/// 原始触摸回传：多指触点，用于被控端 Windows 原生触摸注入。
///
/// phase 见 touch_phase_from_byte；points 是 len / TOUCH_POINT_BYTES 个定长触点，len 为 0 合法（End/Cancel 允许空触点，表示整组结束）。
///
/// 返回：0 已入队 / 1 对端未协商 CAP_TOUCH（未启用）/ -1 空会话 / -2 参数非法（阶段、长度、空指针）/ -3 命令通道已关闭。
///
/// # Safety
///
/// sess 必须是活着、未释放的会话指针且不与 orm_free 并发；points 在 len > 0 时必须可读至少 len 字节并在调用返回前保持有效。
#[no_mangle]
pub unsafe extern "C" fn orm_send_touch(
    sess: *mut OrSession,
    phase: u8,
    points: *const u8,
    len: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(phase) = touch_phase_from_byte(phase) else {
        return -2;
    };
    if len < 0 || !(len as usize).is_multiple_of(TOUCH_POINT_BYTES) {
        return -2;
    }
    let len = len as usize;
    if len > 0 && points.is_null() {
        return -2;
    }
    if sess.shared.peer_caps.load(Ordering::Relaxed) & CAP_TOUCH == 0 {
        return RC_INPUT_UNSUPPORTED;
    }
    // SAFETY: 上面校验了非空与字节数，调用方保证这段内存在返回前可读。
    let buf: &[u8] = if len == 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(points, len) }
    };
    let points = match parse_touch_points(buf) {
        Ok(p) => p,
        Err(rc) => return rc,
    };
    match sess
        .shared
        .cmd_tx
        .send(Cmd::Input(InputEvent::Touch { phase, points }))
    {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 手写笔回传：Windows Ink（PT_PEN）用。字段与 InputEvent::Pen 一一对应，数值在 normalize_pen 里收敛，传超范围的值也不会破坏协议。
///
/// 返回码与 orm_send_touch 相同，只是闸门换成 CAP_PEN。
///
/// # Safety
/// sess 与 orm_send_touch 的要求相同：必须是活着的会话指针，且不并发释放。
#[allow(clippy::too_many_arguments)]
#[no_mangle]
pub unsafe extern "C" fn orm_send_pen(
    sess: *mut OrSession,
    phase: u8,
    x: i32,
    y: i32,
    pressure: u16,
    tilt_x: i16,
    tilt_y: i16,
    rotation: u16,
    flags: u8,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(phase) = pen_phase_from_byte(phase) else {
        return -2;
    };
    if sess.shared.peer_caps.load(Ordering::Relaxed) & CAP_PEN == 0 {
        return RC_INPUT_UNSUPPORTED;
    }
    let (pressure, tilt_x, tilt_y, rotation, flags) =
        normalize_pen(pressure, tilt_x, tilt_y, rotation, flags);
    let ev = InputEvent::Pen {
        phase,
        x,
        y,
        pressure,
        tilt_x,
        tilt_y,
        rotation,
        flags,
    };
    match sess.shared.cmd_tx.send(Cmd::Input(ev)) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 输入法提交的文本。跨 FFI 只用 UTF-8 字符串，不在这里做任何键码换算。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针且不与 `orm_free` 并发（Java 侧只在 UI 线程用）；`text` 必须是 NUL 结尾的有效 UTF-8 C 字符串。
#[no_mangle]
pub unsafe extern "C" fn orm_send_text(sess: *mut OrSession, text: *const c_char) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if text.is_null() {
        return -2;
    }
    let text = unsafe { CStr::from_ptr(text) };
    let Ok(text) = text.to_str() else {
        return -2;
    };
    if text.is_empty() {
        return 0;
    }
    match sess.shared.cmd_tx.send(Cmd::Text(text.to_owned())) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 主动要一个关键帧（手机从后台回到前台、或解码器刚重建时用）。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针且不与 `orm_free` 并发（Java 侧只在 UI 线程用）。
///
/// 上传一个本地文件到被控端。`dir` 可为 NULL（用对端默认目录）。
///
/// 立刻返回：传输在后台会话线程里推进（每轮发一小批，视频不中断），Java 侧用 `orm_transfer_state` 轮询进度。
///
/// # Safety
///
/// `sess` 同上；`path` 必须是 NUL 结尾的本地文件路径，`dir` 可为 NULL。
#[no_mangle]
pub unsafe extern "C" fn orm_send_file(
    sess: *mut OrSession,
    path: *const c_char,
    dir: *const c_char,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(path) = cstr(path) else {
        return -2;
    };
    if !Path::new(&path).is_file() {
        return -4;
    }
    let dir = cstr(dir).unwrap_or_default();
    match sess.shared.cmd_tx.send(Cmd::Upload { path, dir }) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 上传目录树里的一层文件：`dir` 是该文件相对树根的父目录（可用空串表示树根）。
///
/// 与 `orm_send_file` 的唯一区别是强制走 FileStartTree，接收端据此还原目录结构并记进接收清单（中断后可续传）；返回值语义与 `orm_send_file` 一致。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针；`path` 必须是 NUL 结尾的本地文件路径，`dir` 必须是 NUL 结尾的 UTF-8（可为空串）。
#[no_mangle]
pub unsafe extern "C" fn orm_send_file_tree(
    sess: *mut OrSession,
    path: *const c_char,
    dir: *const c_char,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(path) = cstr(path) else {
        return -2;
    };
    if !Path::new(&path).is_file() {
        return -4;
    }
    let dir = cstr(dir).unwrap_or_default();
    match sess.shared.cmd_tx.send(Cmd::UploadTree { path, dir }) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 写入一块麦克风 PCM（48 kHz 单声道、交错 i16）交给会话线程编码上行。
///
/// 立刻返回：编码与发送在会话线程里做，Java 的录音线程不该被网络阻塞。队列有界（约 1 秒），满了丢最旧的——语音丢一小段不刺眼，但延迟积起来人立刻听得出来。
///
/// # Safety
///
/// `sess` 同上；`pcm` 必须可读至少 `samples` 个 i16。
#[no_mangle]
pub unsafe extern "C" fn orm_mic_write(
    sess: *mut OrSession,
    pcm: *const i16,
    samples: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if pcm.is_null() || samples <= 0 {
        return -2;
    }
    // 一帧最多 0.5 秒；再多说明调用方参数错了（比如把字节数当采样数传进来）。
    if samples > 24_000 {
        return -4;
    }
    let slice = unsafe { std::slice::from_raw_parts(pcm, samples as usize) };
    match sess.shared.cmd_tx.send(Cmd::Voice(slice.to_vec())) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 读上行语音统计：out[0] = 已发送块数，out[1] = 因队列满丢弃的块数。返回 1 成功、-1 空会话、-2 空指针。
///
/// # Safety
///
/// `sess` 同上；`out` 必须可写至少 2 个 i32。
#[no_mangle]
pub unsafe extern "C" fn orm_mic_stats(sess: *mut OrSession, out: *mut c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() {
        return -2;
    }
    let blocks = sess.shared.mic_blocks.load(Ordering::Relaxed) as c_int;
    let dropped = sess.shared.mic_dropped.load(Ordering::Relaxed) as c_int;
    unsafe {
        *out = blocks;
        *out.add(1) = dropped;
    }
    1
}

/// 请求被控端把某个路径的文件推过来。落盘目录是 `orm_connect` 里的 `data_dir/recv`。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针；`path` 必须是 NUL 结尾的 UTF-8。
#[no_mangle]
pub unsafe extern "C" fn orm_request_pull(sess: *mut OrSession, path: *const c_char) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(path) = cstr(path) else {
        return -2;
    };
    match sess.shared.cmd_tx.send(Cmd::Pull { path }) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 读一行传输状态：`active|ok|name|sent|total|err|resume_from`（UTF-8，不带换行）。返回写入的字节数（不含结尾 NUL），负数表示参数错误。
///
/// 第七段 `resume_from` 是本次续传跳过的字节数（0 = 从头传）：状态条据此显示「继续传输 N%」；老代码只读前六段。
///
/// # Safety
///
/// `sess` 同上；`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_transfer_state(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let text = sess.shared.transfer_text();
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: 调用方保证 out 可写 cap 字节，n 已经夹在 cap-1 以内。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 读一行拉取状态：active|name|written|total|last_ok|last_path（UTF-8，不带换行）。返回写入的字节数（不含结尾 NUL），负数表示参数错误。
///
/// 与 orm_transfer_state 分开而不是塞进同一行：混在一起老解析代码就会把拉取的进度当成上传的进度。
///
/// # Safety
///
/// `sess` 同上；`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_recv_state(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let text = sess.shared.recv_text();
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: 调用方保证 out 可写 cap 字节，n 已经夹在 cap-1 以内。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 请求被控端立刻发一个关键帧（解码器重建后调用）。返回 0 已排队、-1 会话为空、-2 通道已关闭。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_request_keyframe(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    match sess.shared.cmd_tx.send(Cmd::Keyframe) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 会话中请求改目标码率（kbps）。返回 0 已入队，-1 空会话，-2 通道已关，-3 参数非法。
///
/// 只是把意图交给会话线程：真正生效要看被控端编码器接受与否（硬件 MFT 可能拒绝），以及随后几秒的实际帧字节数。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_send_bitrate(sess: *mut OrSession, kbps: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if kbps <= 0 {
        return -3;
    }
    let kbps = (kbps as u32).clamp(64, 200_000);
    match sess.shared.cmd_tx.send(Cmd::Bitrate(kbps)) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 会话中请求改采集帧率。返回 0 已入队，-1 空会话，-2 通道已关，-3 参数非法。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_send_fps(sess: *mut OrSession, fps: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if !(i32::from(hrafnspan_proto::MIN_FPS)..=i32::from(hrafnspan_proto::MAX_FPS)).contains(&fps) {
        return -3;
    }
    match sess.shared.cmd_tx.send(Cmd::Fps(fps as u8)) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 编码能力位图，给界面决定哪些档位可点：bit0 = H.264、bit1 = 裸 BGRA、bit2 = H.265。
///
/// H.264 与裸 BGRA 是客户端自带的两条通路（PassthroughDecoder / RawPassthroughDecoder），与对端无关；H.265 必须对端在 HelloAck 里声明 CAP_CODEC_HEVC（位定义见 crates/hrafnspan-proto/src/message.rs:184）才置位。
///
/// 被控端编不出来时界面置灰，而不是让用户选完再被 StartStream 回落。
pub const CODEC_CAP_H264: c_int = 1;
pub const CODEC_CAP_RAW: c_int = 1 << 1;
pub const CODEC_CAP_HEVC: c_int = 1 << 2;

/// 对端具备的编码能力位图（见 CODEC_CAP_*）。返回 -1 表示空会话。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_codec_caps(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let mut caps = CODEC_CAP_H264 | CODEC_CAP_RAW;
    // 原子量在握手成功后写入 HelloAck 的 caps；连之前是 0，于是 H.265 自然不可选。
    if sess.shared.peer_caps.load(Ordering::Relaxed) & CAP_CODEC_HEVC != 0 {
        caps |= CODEC_CAP_HEVC;
    }
    caps
}

/// 对端是否声明了「能改显示模式」（`CAP_DISPLAY_MODE`）：1 = 能、0 = 不能、-1 = 空会话。
///
/// 必须单独问一次，不能看模式表空不空：物理屏被控端照样会枚举出几十档 DXGI 模式（模式表与能力位无关），
/// 「表非空」推不出「能改」，用户点一档只会本地打日志、被控端什么都收不到；界面拿到 0 时应整块禁用并说明原因。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_can_set_display_mode(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if sess.shared.peer_caps.load(Ordering::Relaxed) & CAP_DISPLAY_MODE == 0 {
        0
    } else {
        1
    }
}

/// 切换编码：0 = 裸 BGRA（RawBgra），1 = H.264，2 = H.265（握手后需对端声明 CAP_CODEC_HEVC）。返回 0 已接受、-1 空会话、-2 编码不支持。
///
/// **未握手时不按能力位拒绝**：Java 侧在 connect() 之前就调本函数，那时 caps 为 0；此时拒绝 HEVC 会把用户的偏好静默吞掉。回落交给 client。
/// 连上之前调用只记偏好；会话中调用会结束本段会话并按新编码重连——被控端只在 StartStream 里读一次 codec。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_set_codec(sess: *mut OrSession, codec: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(codec) = CodecId::from_u8(codec as u8) else {
        return -2;
    };
    // H.265 只有**握手之后**才能按能力位拒绝：还没握手时 caps 是 0，而 Java 侧是在 connect() 之前调 setCodec 的，
    // 那时按 caps 拒绝会把用户的 HEVC 偏好直接吞掉，于是首连永远发 H.264。未握手时先记下偏好；
    // 真正的兜底在 client 里（codec_fallback：按 ack.caps 回落 H264 并打日志），不会把 StartStream 发坏。
    let caps = sess.shared.peer_caps.load(Ordering::Relaxed);
    if codec == CodecId::H265AnnexB && caps != 0 && caps & CAP_CODEC_HEVC == 0 {
        return -2;
    }
    sess.shared
        .codec
        .store(codec.as_u8() as u32, Ordering::Relaxed);
    // 线程还没起（连之前）或已退出时这里会失败：偏好已经记下，下次握手照样生效。
    let _ = sess.shared.cmd_tx.send(Cmd::Codec(codec));
    0
}

/// 读当前编码（0 raw / 1 h264）。返回 -1 表示空会话。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_get_codec(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    sess.shared.codec.load(Ordering::Relaxed) as c_int
}

/// 把显示器列表拼成「序号\t单行描述\n」的多行文本。
///
/// 单独抽出来是为了能在主机上单测（`orm_outputs` 需要真实会话，跑不了）。
fn format_outputs(list: &[(u32, String)]) -> String {
    let mut text = String::new();
    for (index, desc) in list {
        text.push_str(&format!("{index}\t{desc}\n"));
    }
    text
}

/// 把模式表拼成人机都好读的多行文本：每行「屏号\t宽\t高\t刷新率\t是否当前」。
///
/// 一块屏可以有几百个模式，调用方要给够缓冲；超了按缓冲截断（宁可少几条，也不能写出界）。
fn format_modes(list: &[ModeEntry]) -> String {
    let mut text = String::new();
    for (index, current, modes) in list {
        if modes.is_empty() {
            // 少数虚拟屏没有模式表：至少把当前模式报上去，界面才算有东西可选。
            text.push_str(&format!(
                "{index}\t{}\t{}\t{}\t1\n",
                current.0, current.1, current.2
            ));
            continue;
        }
        for (w, h, hz) in modes {
            let is_current = (*w, *h, *hz) == *current;
            text.push_str(&format!(
                "{index}\t{w}\t{h}\t{hz}\t{}\n",
                if is_current { 1 } else { 0 }
            ));
        }
    }
    text
}

/// 被控端显示器列表，写成「序号\t单行描述\n」的多行文本。返回写入的字节数（不含结尾 NUL）；-1 空会话，-2 缓冲为空或太小，-3 列表还没到。
///
/// 用文本而不是结构体数组：Java 侧只需要给「换一块屏」的菜单填几行，文本一行一条，直接 split 就能用。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针；`out` 必须可写 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_outputs(sess: *mut OrSession, out: *mut c_char, cap: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let list = sess
        .shared
        .outputs
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if list.is_empty() {
        return -3;
    }
    let text = format_outputs(&list);
    let bytes = text.as_bytes();
    let want = bytes.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, want);
        *out.add(want) = 0;
    }
    want as c_int
}

/// 显示器模式表，每行「屏号\t宽\t高\t刷新率\t是否当前」。
///
/// 返回写入字节数；-1 空会话，-2 缓冲为空或太小，-3 模式表还没到（先调 `orm_request_modes` 或切一次显示器）。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针；`out` 必须可写 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_display_modes(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let list = sess
        .shared
        .modes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if list.is_empty() {
        return -3;
    }
    let text = format_modes(&list);
    let bytes = text.as_bytes();
    let want = bytes.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, want);
        *out.add(want) = 0;
    }
    want as c_int
}

/// Queue a typed operation. percent=0 queries scale; positive sets scale;
/// output=-1 revokes only this authenticated controller's pairing.
/// # Safety
/// sess must be a live orm_new handle.
#[no_mangle]
pub unsafe extern "C" fn orm_manage(
    sess: *mut OrSession,
    id: u32,
    output: c_int,
    percent: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let action = if output == -1 {
        hrafnspan_proto::ManagementAction::RevokePairing
    } else {
        if output < 0 || percent < 0 {
            return -3;
        }
        hrafnspan_proto::ManagementAction::DisplayScale {
            output: output as u32,
            percent: (percent > 0).then_some(percent as u32),
        }
    };
    let request = hrafnspan_proto::ManagementRequest { id, action };
    if hrafnspan_proto::Management::Request(request.clone())
        .validate()
        .is_err()
    {
        return -3;
    }
    match sess.shared.cmd_tx.send(Cmd::Management(request)) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// Revoke a saved, pinned device on a cancellable worker without starting video.
/// # Safety
/// sess is an unused live orm_new handle; strings are NUL terminated.
#[no_mangle]
pub unsafe extern "C" fn orm_revoke_saved_pairing(
    sess: *mut OrSession,
    addr: *const c_char,
    data_dir: *const c_char,
    trust: *const c_char,
    id: u32,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_mut() }) else {
        return -1;
    };
    if sess.handle.is_some() || sess.cmd_rx.is_none() {
        return -3;
    }
    let (Some(addr), Some(data_dir), Some(trust)) = (cstr(addr), cstr(data_dir), cstr(trust))
    else {
        return -2;
    };
    let Some(presence) = presence::Presence::new(String::new(), &trust) else {
        return -2;
    };
    let Ok(mut cfg) = mobile_client_cfg(&addr, &data_dir, None, 30, 8000, 2) else {
        return -2;
    };
    presence.pin(&mut cfg);
    let mut commands = sess.cmd_rx.take().unwrap();
    let shared = sess.shared.clone();
    shared
        .state
        .store(STATE_CONNECTING as u32, Ordering::Relaxed);
    let thread=std::thread::Builder::new().name("orm-revoke".into()).spawn(move || {
        let runtime=match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime)=>runtime,
            Err(error)=>{shared.set_error(format!("无法创建撤销任务: {error}"));return;}
        };
        let result=runtime.block_on(async {
            tokio::select! {
                result=Client::revoke_saved_pairing(&cfg)=>Some(result),
                _=async {while let Some(command)=commands.recv().await {if matches!(command,Cmd::Stop){break;}}}=>None,
            }
        });
        match result {
            Some(Ok(()))=>{
                let reply=hrafnspan_proto::Management::Reply {id,result:hrafnspan_proto::ManagementResult::PairingRevoked};
                *shared.management_reply.lock().unwrap_or_else(|e|e.into_inner())=serde_json::to_string(&reply).unwrap();
                shared.state.store(STATE_CLOSED as u32,Ordering::Relaxed);
            }
            Some(Err(error))=>{shared.set_error(error.to_string());shared.state.store(STATE_ERROR as u32,Ordering::Relaxed);}
            None=>{shared.state.store(STATE_CLOSED as u32,Ordering::Relaxed);}
        }
        runtime.shutdown_background();
    });
    match thread {
        Ok(thread) => {
            sess.handle = Some(thread);
            0
        }
        Err(error) => {
            sess.shared.set_error(error.to_string());
            -4
        }
    }
}

/// Read and consume the latest management reply, capped below 8 KiB.
/// # Safety
/// out must be writable for cap bytes; sess must be a live handle.
#[no_mangle]
pub unsafe extern "C" fn orm_management_reply(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap < 8192 {
        return -2;
    }
    let text = std::mem::take(
        &mut *sess
            .shared
            .management_reply
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    );
    let bytes = text.as_bytes();
    let len = bytes.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), len);
        *out.add(len) = 0;
    }
    len as c_int
}

/// 请求一份最新的显示器模式表（结果异步到达，读 `orm_display_modes`）。返回 0 已入队；-1 空会话，-2 通道已关。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_request_modes(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    match sess.shared.cmd_tx.send(Cmd::RequestModes) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 按显示器序号切换显示模式。
///
/// 返回 0 已入队、-1 空会话、-2 通道已关、-3 参数非法、-5 对端没声明 `CAP_DISPLAY_MODE`。
///
/// 缺能力位时不入队：物理屏被控端不声明这个位，发过去只是让协议里多一个谁也看不懂的包。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_set_display_mode(
    sess: *mut OrSession,
    output: c_int,
    width: c_int,
    height: c_int,
    refresh: c_int,
) -> c_int {
    unsafe { queue_display_mode(sess, output, width, height, refresh, false) }
}

unsafe fn queue_display_mode(
    sess: *mut OrSession,
    output: c_int,
    width: c_int,
    height: c_int,
    refresh: c_int,
    follow_controller: bool,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if output < 0
        || !(64..=16_384).contains(&width)
        || !(64..=16_384).contains(&height)
        || !(0..=1_000).contains(&refresh)
    {
        return -3;
    }
    if sess.shared.peer_caps.load(Ordering::Relaxed) & CAP_DISPLAY_MODE == 0 {
        // 没这个能力位：被控端采的是物理屏，改模式它既不认也不会回话，如实拒绝。
        return -5;
    }
    let cmd = Cmd::SetOutputMode {
        follow_controller,
        output: output as u32,
        width: width as u32,
        height: height as u32,
        refresh: refresh as u32,
    };
    match sess.shared.cmd_tx.send(cmd) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 请求跟随控制端本机模式，允许被控端按需启用虚拟屏。
/// 入队即返回，不等结果——真正的成败看 `event="display_mode_ok"/"display_mode_fail"` 与模式表刷新。
///
/// 返回：0 已入队 / -1 空会话 / -2 通道已关 / -3 参数非法 / -5 对端没开显示模式能力（也就谈不上虚拟屏）。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_request_display_mode(
    sess: *mut OrSession,
    output: c_int,
    width: c_int,
    height: c_int,
    refresh: c_int,
) -> c_int {
    unsafe { queue_display_mode(sess, output, width, height, refresh, true) }
}

/// 开始把收到的画面录到 `path`（安卓侧传应用私有目录里的 `.h264`）。
///
/// 默认同时旁路对端的 Opus 音频；停录时若能封装就出带音轨的 MP4，失败回退无声视频。
///
/// 返回 0 已入队，-1 空会话，-2 通道已关，-3 路径为空或过长。
/// 真正的成败要看 `orm_record_state` 里的 `active` 与 `err`：会话线程才有录制器。
///
/// # Safety
///
/// `sess` 必须是 `orm_new` 返回、且尚未被 `orm_free` 释放的指针；
/// `path` 必须指向以 NUL 结尾的可见字符串。
#[no_mangle]
pub unsafe extern "C" fn orm_start_record(sess: *mut OrSession, path: *const c_char) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(path) = cstr(path) else {
        return -3;
    };
    if path.trim().is_empty() || path.len() > 1024 {
        return -3;
    }
    match sess.shared.cmd_tx.send(Cmd::RecordStart { path }) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 停止录制并收尾（写索引、导出 MP4）。返回 0 已入队，-1 空会话，-2 通道已关。
///
/// # Safety
///
/// `sess` 必须是 `orm_new` 返回、且尚未被 `orm_free` 释放的指针。
#[no_mangle]
pub unsafe extern "C" fn orm_stop_record(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    match sess.shared.cmd_tx.send(Cmd::RecordStop) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 录制状态：`active|path|bytes|err|audio_enabled|audio_packets|audio_bytes|audio_note`。
///
/// 前四段是与老版本 Java 的契约，后四段是带声音后追加的音频信息（`audio_enabled` 为 1/0）。
///
/// 返回写入字节数；-1 空会话，-2 缓冲为空或太小。
///
/// # Safety
///
/// `sess` 必须是 `orm_new` 返回、且尚未被 `orm_free` 释放的指针；
/// `out` 必须可写 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_record_state(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let state = sess
        .shared
        .rec
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let text = format_record_state(&state);
    let bytes = text.as_bytes();
    let want = bytes.len().min(cap as usize - 1);
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, want);
        *out.add(want) = 0;
    }
    want as c_int
}

/// 请求被控端切换采集的显示器。返回 0 已入队，-1 空会话，-2 通道已关，-3 序号非法。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_set_output(sess: *mut OrSession, index: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if index < 0 {
        return -3;
    }
    match sess.shared.cmd_tx.send(Cmd::SetOutput(index as u32)) {
        Ok(()) => 0,
        Err(_) => -2,
    }
}

/// 读统计。返回 0 表示成功。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针，且不与 `orm_free` 并发（Java 侧只在 UI 线程用）；`out` 必须可写 `sizeof(OrStats)` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_stats(sess: *mut OrSession, out: *mut OrStats) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() {
        return -2;
    }
    let (w, h) = (
        sess.shared.dims.0.load(Ordering::Relaxed),
        sess.shared.dims.1.load(Ordering::Relaxed),
    );
    let stats = OrStats {
        state: sess.shared.state.load(Ordering::Relaxed) as i32,
        width: w as i32,
        height: h as i32,
        fps_x10: sess.shared.fps_x10.load(Ordering::Relaxed) as i32,
        frames: sess.shared.frames.load(Ordering::Relaxed) as i64,
        bytes: sess.shared.bytes.load(Ordering::Relaxed) as i64,
        dropped: sess.shared.queue.dropped.load(Ordering::Relaxed) as i64,
        queued: sess.shared.queue.len() as i32,
        // 复用 _pad 报"当前实际编码"（0 raw / 1 h264）。老 Java 侧不读这个字段，
        // 读它的是新界面的编码状态行——不能只信用户的选择，还要看实际在跑的。
        _pad: sess.shared.codec.load(Ordering::Relaxed) as i32,
    };
    // SAFETY: out 已判非空，布局由 repr(C) 保证与 Java 侧 48 字节一致。
    unsafe { std::ptr::write(out, stats) };
    0
}

/// 最近一次往返时延（毫秒）。返回 0 表示还没测到（刚连上的一两秒），-1 表示空会话。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_rtt_ms(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    sess.shared.rtt_ms.load(Ordering::Relaxed) as c_int
}

/// 读最近一次错误的文本。返回写入的字节数（0 表示没有错误）。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针，且不与 `orm_free` 并发；`out` 必须可写至少 `cap` 字节（`cap` 至少为 1），写入内容以 NUL 结尾。
#[no_mangle]
pub unsafe extern "C" fn orm_last_error(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let text = match sess.shared.last_error.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: out 已判非空且 cap > 1；n 已限制在缓冲区容量内，末尾补 NUL。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 读对端设备公钥指纹（SHA-256 前 8 字节，16 位小写十六进制）。
///
/// 返回写入的字节数；0 表示还没握手完成或对端没给公钥，-1 空会话，-2 缓冲区无效；空串按「不可校验」处理。
///
/// # Safety
/// 同 orm_last_error：`sess` 必须是活着、未释放的会话指针；`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_peer_fingerprint(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let text = match sess.shared.peer_fp.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: out 已判非空且 cap > 1；n 已限制在缓冲区容量内，末尾补 NUL。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 读当前会话阶段，写成 `code|stage|detail|elapsed_ms|route|frame_ms|loss_pct|fec`
/// （例如 `4|start_stream|正在启动画面|1830|punch|16|0.0|0`）。
///
/// 后四段给「连接质量」面板：route 说明现在是不是在绕中继，frame_ms 是相邻两帧的到达间隔（**本机实测**，不是端到端延迟——跨机时钟不同源），loss_pct/fec 来自 StatsBrief；缺值时给空串/0，不编数。
///
/// 用文本而不是又一个 struct：阶段表会随客户端演进增删，多一个需要两侧同时改的二进制布局不划算。
///
/// 返回写入的字节数；-1 空会话，-2 缓冲区无效。
///
/// # Safety
/// 同 orm_peer_fingerprint：`sess` 必须是活着、未释放的会话指针；`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_session_stage(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let code = sess.shared.stage_code.load(Ordering::Relaxed) as u8;
    // 未知 code 一律按第一个阶段报：宁可在界面上显示「正在解析地址」，
    // 也不要因为一个越界值整条状态查询失败。
    let stage = SessionStage::from_code(code).unwrap_or(SessionStage::Resolving);
    let elapsed = sess.shared.stage_elapsed_ms.load(Ordering::Relaxed);
    let route = sess
        .shared
        .route
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let frame_ms = sess.shared.frame_ms.load(Ordering::Relaxed);
    // 状态栏的丢包/FEC 两段：读一秒前的快照，不碰 stats() 的窗口。
    let brief = sess.shared.brief.lock().map(|g| *g).unwrap_or_default();
    // 换编码时补上目标格式：同样一句「正在切换编码」，用户至少知道在切 AVC 还是 HEVC。
    // 换腿时 client 会给出自己的说明（"正在切换到中继"/"正在重连"），优先用它。
    let note = sess
        .shared
        .stage_note
        .lock()
        .map(|g| *g)
        .unwrap_or_default();
    let detail = if !note.is_empty() {
        note
    } else if matches!(stage, SessionStage::Restarting) {
        match CodecId::from_u8(sess.shared.codec.load(Ordering::Relaxed) as u8) {
            Some(CodecId::H265AnnexB) => "正在切换编码 · HEVC",
            Some(CodecId::RawBgra) => "正在切换编码 · 原始帧",
            _ => "正在切换编码 · AVC",
        }
    } else {
        stage.detail()
    };
    let text = format!(
        "{}|{}|{}|{}|{}|{}|{:.1}|{}",
        stage.code(),
        stage.as_str(),
        detail,
        elapsed,
        route,
        frame_ms,
        brief.loss_pct(),
        brief.fec_recovered
    );
    let bytes = text.as_bytes();
    let mut n = bytes.len().min(cap as usize - 1);
    // 截断只落在字符边界上：detail 是中文，切半个 UTF-8 序列会让 Java 侧拿到乱码。
    while n > 0 && !text.is_char_boundary(n) {
        n -= 1;
    }
    // SAFETY: out 已判非空且 cap > 1；n 已限制在缓冲区容量内，末尾补 NUL。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 一行状态栏统计：丢包率 / FEC 救回 / 稳态缺帧 / 码率 / 抖动。
///
/// 单独一个入口：状态栏每秒刷新，不该为了五个数字去解析 session_stage 那串用竖线拼起来的阶段文本（语义不同）。
///
/// 返回写入的字节数；-1 空会话，-2 缓冲区无效。
///
/// # Safety
/// 同 orm_session_stage：`sess` 必须是活着、未释放的会话指针；`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_stats_text(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let brief = sess.shared.brief.lock().map(|g| *g).unwrap_or_default();
    let mut text = brief.line();
    if sess.shared.capture_waiting.load(Ordering::Relaxed) {
        text.push_str(" capture_wait=1");
    }
    if let Ok(host) = sess.shared.peer_host.lock() {
        text.push_str(" peer_host=");
        text.push_str(if host.is_empty() { "-" } else { &host });
    }
    let bytes = text.as_bytes();
    let n = complete_stats_prefix(&text, cap as usize - 1);
    // SAFETY: out 已判非空且 cap > 1；n 已限制在缓冲区容量内，末尾补 NUL。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// Older ABI callers may still provide a short buffer: omit whole optional
/// tokens instead of returning a plausible but truncated numeric setting.
fn complete_stats_prefix(text: &str, limit: usize) -> usize {
    if text.len() <= limit {
        text.len()
    } else {
        text.as_bytes()[..limit]
            .iter()
            .rposition(|b| *b == b' ')
            .unwrap_or(0)
    }
}

/// 读对端自报的设备友好名（HelloAck.device_name，例如「张三的笔记本」）。
///
/// 返回写入的字节数；0 表示还没握手完成或对端没给名字（旧版/未配置），-1 空会话，-2 缓冲区无效；名字按 UTF-8 原样写出，不截断字符（调用方给足缓冲）。
///
/// # Safety
/// 同 orm_peer_fingerprint：`sess` 必须是活着、未释放的会话指针；`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_peer_device_name(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let text = match sess.shared.peer_name.lock() {
        Ok(g) => g.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    };
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: out 已判非空且 cap > 1；n 已限制在缓冲区容量内，末尾补 NUL。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 发送本机剪贴板文本（控制端 → 被控端）。
///
/// 返回 0 已排队；-1 会话为空；-2 文本为空指针或超长（协议上限 1 MiB）；-3 会话已关闭（命令通道断了）。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针；`text` 必须是以 NUL 结尾的有效 C 字符串，调用返回前保持有效。
#[no_mangle]
pub unsafe extern "C" fn orm_send_clipboard(sess: *mut OrSession, text: *const c_char) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let Some(text) = cstr(text) else {
        return -2;
    };
    if text.len() > 1024 * 1024 {
        return -2;
    }
    match sess.shared.cmd_tx.send(Cmd::Clipboard(text)) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 取走对端推来的剪贴板文本。返回字节数（0 表示没有新内容），-1 会话为空，-2 缓冲区无效。
///
/// 取走即清空：同一条文本不会被重复设置到系统剪贴板（否则会和本地轮询互相触发）；返回长度可能小于原文（按 cap - 1 截断）。
///
/// # Safety
/// 同 orm_last_error：`out` 必须可写至少 `cap` 字节。
#[no_mangle]
pub unsafe extern "C" fn orm_take_clipboard(
    sess: *mut OrSession,
    out: *mut c_char,
    cap: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 1 {
        return -2;
    }
    let text = match sess.shared.clipboard_in.lock() {
        Ok(mut g) => match g.take() {
            Some(t) => t,
            None => return 0,
        },
        Err(poisoned) => match poisoned.into_inner().take() {
            Some(t) => t,
            None => return 0,
        },
    };
    let bytes = text.as_bytes();
    let n = bytes.len().min(cap as usize - 1);
    // SAFETY: out 已判非空且 cap > 1；n 已限制在缓冲区容量内，末尾补 NUL。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out as *mut u8, n);
        *out.add(n) = 0;
    }
    n as c_int
}

/// 发送本机剪贴板图片（控制端 → 被控端），自上而下 32bpp BGRA。
///
/// 返回 0 已排队；-1 会话为空；-2 参数非法（空指针、尺寸为 0、字节数对不上）；-3 会话已关闭；-4 超过手机侧上限（见 [MAX_CLIP_IMAGE_BYTES]）。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针；`bgra` 必须可读至少 `len` 字节，调用返回前保持有效。
#[no_mangle]
pub unsafe extern "C" fn orm_send_clipboard_image(
    sess: *mut OrSession,
    width: c_int,
    height: c_int,
    bgra: *const u8,
    len: c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if bgra.is_null() || width <= 0 || height <= 0 || len <= 0 {
        return -2;
    }
    // 尺寸与字节数必须严丝合缝：多一个字节都可能让对端按 stride 越界读。
    let expect = width as i64 * height as i64 * 4;
    if expect != len as i64 {
        return -2;
    }
    if len as usize > MAX_CLIP_IMAGE_BYTES {
        return -4;
    }
    // SAFETY: 调用方保证 bgra 可读 len 字节，且上面已校验 len 与尺寸一致。
    let bytes = unsafe { std::slice::from_raw_parts(bgra, len as usize) }.to_vec();
    match sess.shared.cmd_tx.send(Cmd::ClipboardImage {
        width: width as u32,
        height: height as u32,
        bgra: bytes,
    }) {
        Ok(()) => 0,
        Err(_) => -3,
    }
}

/// 待处理的剪贴板图片有多少字节（0 表示没有）。
///
/// 单独给一个查询：Java 侧要先知道该分配多大直接缓冲区，而 [orm_take_clipboard_image] 在缓冲不够时只能放回去、报 -2。
///
/// # Safety
/// `sess` 必须是活着、未释放的会话指针。
#[no_mangle]
pub unsafe extern "C" fn orm_clipboard_image_size(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    let g = match sess.shared.clip_img_in.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    match g.as_ref() {
        Some((_, _, bytes)) => bytes.len() as c_int,
        None => 0,
    }
}
/// 取走对端推来的剪贴板图片。
///
/// 返回写入的字节数（0 表示没有新图片），-1 会话为空，-2 缓冲无效或太小，-3 参数指针为空；`out_dims[0]` / `out_dims[1]` 写入宽高（取到图片时才写）。
/// 取走即清空：同一张图不会被反复写进相册。
///
/// # Safety
/// `out` 必须可写至少 `cap` 字节；`out_dims` 必须可写至少 2 个 int32。
#[no_mangle]
pub unsafe extern "C" fn orm_take_clipboard_image(
    sess: *mut OrSession,
    out: *mut u8,
    cap: c_int,
    out_dims: *mut c_int,
) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || out_dims.is_null() || cap <= 0 {
        return -3;
    }
    let image = match sess.shared.clip_img_in.lock() {
        Ok(mut g) => g.take(),
        Err(poisoned) => poisoned.into_inner().take(),
    };
    let Some((w, h, bytes)) = image else {
        return 0;
    };
    if bytes.len() > cap as usize {
        // 缓冲不够就把图放回去：调用方可以按 4 倍面积重试，而不是把图丢了。
        if let Ok(mut g) = sess.shared.clip_img_in.lock() {
            *g = Some((w, h, bytes));
        }
        return -2;
    }
    // SAFETY: out 可写 cap 字节，bytes.len() <= cap 已判，两段不重叠。
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out_dims = w as c_int;
        *out_dims.add(1) = h as c_int;
    }
    bytes.len() as c_int
}

/// 读被控端音频参数：out[0]=采样率，out[1]=声道数。返回 1 已知、0 还没收到、-1 会话为空。
///
/// # Safety
/// `out` 必须可写至少 2 个 int32。
#[no_mangle]
pub unsafe extern "C" fn orm_audio_format(sess: *mut OrSession, out: *mut c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() {
        return -1;
    }
    let fmt = sess.audio_fmt_now();
    match fmt {
        Some((rate, channels)) => {
            // SAFETY: 调用方保证 out 可写 2 个 int32。
            unsafe {
                *out = rate as c_int;
                *out.add(1) = channels as c_int;
            }
            1
        }
        None => 0,
    }
}

/// 取一块待播放的 PCM（48 kHz 立体声交错 i16，Opus 已经在 Rust 里解好）。
///
/// `cap` 是**采样数**而不是字节数；返回写入的采样数（>0）、0 表示暂时没有、-1 会话为空、-2 缓冲区太小或为空。
///
/// # Safety
/// `out` 必须可写至少 `cap` 个 i16。
#[no_mangle]
pub unsafe extern "C" fn orm_audio_poll(sess: *mut OrSession, out: *mut i16, cap: c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() || cap <= 0 {
        return -2;
    }
    let mut q = match sess.shared.audio_pcm.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    // 先看大小再取走：缓冲区太小是调用方的错，不该顺手吞掉这一块。
    let Some(len) = q.front().map(|p| p.len()) else {
        return 0;
    };
    if len > cap as usize {
        return -2;
    }
    let Some(chunk) = q.pop_front() else {
        return 0;
    };
    sess.shared.audio_pops.fetch_add(1, Ordering::Relaxed);
    // SAFETY: out 已判非空；chunk.len() <= cap。
    unsafe {
        std::ptr::copy_nonoverlapping(chunk.as_ptr(), out, chunk.len());
    }
    chunk.len() as c_int
}

/// 读音频队列统计：out[0]=队列块数、out[1]=因深而丢的块数、out[2]=PLC 补出的块数。
///
/// 返回 1 成功、-1 会话为空、-2 指针/容量不对。
///
/// # Safety
/// `out` 必须可写至少 3 个 int32。
#[no_mangle]
pub unsafe extern "C" fn orm_audio_stats(sess: *mut OrSession, out: *mut c_int) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    if out.is_null() {
        return -2;
    }
    let queued = match sess.shared.audio_pcm.lock() {
        Ok(q) => q.len(),
        Err(poisoned) => poisoned.into_inner().len(),
    };
    // SAFETY: out 已判非空，调用方保证至少 3 个 int32。
    unsafe {
        *out = queued as c_int;
        *out.add(1) = sess.shared.audio_dropped.load(Ordering::Relaxed) as c_int;
        *out.add(2) = sess.shared.audio_plc.load(Ordering::Relaxed) as c_int;
    }
    1
}

/// 请求停止（可重复调用）。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针，且不与 `orm_free` 并发（Java 侧只在 UI 线程用）。
#[no_mangle]
pub unsafe extern "C" fn orm_stop(sess: *mut OrSession) -> c_int {
    let Some(sess) = (unsafe { sess.as_ref() }) else {
        return -1;
    };
    sess.shared.closed.store(true, Ordering::Relaxed);
    sess.shared.session_selection.cancel();
    sess.shared.stop_notify.notify_one();
    let _ = sess.shared.cmd_tx.send(Cmd::Stop);
    sess.shared.queue.close();
    0
}

/// 释放会话对象。内部先 orm_stop，但不等线程退出：在 UI 线程上等会 ANR。
///
/// # Safety
///
/// `sess` 必须是活着、未释放的会话指针，且不与 `orm_free` 并发；同一个指针只能传进来一次，释放后再用就是 use-after-free，本层不做任何防护。
#[no_mangle]
pub unsafe extern "C" fn orm_free(sess: *mut OrSession) {
    if sess.is_null() {
        return;
    }
    let _ = unsafe { orm_stop(sess) };
    // SAFETY: 指针由 orm_session_new 的 Box::into_raw 产生，且只在这里被收回一次。
    let mut boxed = unsafe { Box::from_raw(sess) };
    if let Some(handle) = boxed.handle.take() {
        // 线程内只持有自己的 Arc，这里放掉句柄即可；进程退出时由 OS 回收。
        drop(handle);
    }
    info!("会话对象已释放");
}

#[cfg(test)]
mod tests {
    #[test]
    fn retry_preference_and_cancellation_control_the_native_worker() {
        use std::net::TcpListener;
        for enabled in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let target = listener.local_addr().unwrap().to_string();
            drop(listener);
            let mut session = Box::new(OrSession::new());
            let raw = &mut *session as *mut OrSession;
            assert_eq!(
                unsafe { orm_set_auto_reconnect(raw, i32::from(enabled)) },
                0
            );
            spawn_session(
                &mut session,
                ClientConfig {
                    connect: target,
                    tls: TlsMode::Off,
                    ..Default::default()
                },
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while session.shared.state.load(Ordering::Relaxed) != STATE_ERROR as u32 {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(10));
            }
            if enabled {
                assert_eq!(
                    unsafe { orm_session_active(raw) },
                    1,
                    "native worker must own backoff"
                );
            } else {
                while unsafe { orm_session_active(raw) } == 1 {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(
                    session.shared.state.load(Ordering::Relaxed),
                    STATE_ERROR as u32
                );
            }
            let stopped = Instant::now();
            unsafe {
                orm_stop(raw);
            }
            session.handle.take().unwrap().join().unwrap();
            assert!(
                stopped.elapsed() < Duration::from_millis(500),
                "stop must interrupt retry sleep"
            );
        }
    }

    #[test]
    fn legacy_stats_buffers_never_turn_a_truncated_setting_into_another_number() {
        let text = "target=8000 requested=20000 applied=20000 requested_fps=30 applied_fps=30 capture_wait=1 peer_host=2001:db8::1";
        for limit in 0..=text.len() + 1 {
            let n = complete_stats_prefix(text, limit);
            assert!(n <= limit);
            assert!(text[..n]
                .split_whitespace()
                .all(|token| text.split_whitespace().any(|full| full == token)));
        }
        assert_eq!(complete_stats_prefix(text, 1023), text.len());
    }
    use super::*;
    use std::ffi::CString;
    static PUNCH_CONFIG_TEST: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn windows_session_ffi_never_truncates_a_catalog_or_accepts_a_frontend_only_grant() {
        let mut session = Box::new(OrSession::new());
        let raw = &mut *session as *mut OrSession;
        let snapshot = "{\"request\":7,\"sessions\":[]}";
        *session.shared.session_choices.lock().unwrap() = snapshot.into();
        let mut small = [b'X' as c_char; 8];
        assert_eq!(
            unsafe { orm_windows_sessions(raw, small.as_mut_ptr(), small.len() as i32) },
            -2
        );
        assert!(small.iter().all(|byte| *byte == b'X' as c_char));
        let mut complete = [0 as c_char; 128];
        let n = unsafe { orm_windows_sessions(raw, complete.as_mut_ptr(), complete.len() as i32) };
        assert_eq!(n, snapshot.len() as i32);
        let target =
            CString::new(r#"{"id":1,"owner":"S-1-5-21-100","logon_time":"134409988123456789"}"#)
                .unwrap();
        assert_eq!(
            unsafe { orm_select_windows_session(raw, 7, target.as_ptr()) },
            -3,
            "only the actual pending authenticated catalog can authorize a pick"
        );
        assert_eq!(
            unsafe { orm_select_windows_session(raw, 7, std::ptr::null()) },
            -2
        );
        assert_eq!(
            unsafe { orm_windows_sessions(std::ptr::null_mut(), complete.as_mut_ptr(), 128) },
            -1
        );
    }

    #[test]
    fn a_saved_windows_session_endpoint_keeps_its_role_and_requires_tls() {
        let _serial = PUNCH_CONFIG_TEST.lock().unwrap();
        let root = std::env::temp_dir().join(format!("hrafnspan-role-cfg-{}", std::process::id()));
        let cfg = mobile_client_cfg(
            "SESSION://127.0.0.1:19639",
            &root.to_string_lossy(),
            None,
            30,
            8000,
            0,
        )
        .unwrap();
        assert_eq!(cfg.connect, "127.0.0.1:19639");
        assert_eq!(cfg.transport, Transport::Tcp);
        assert!(cfg.session_broker);
        assert_eq!(cfg.tls, TlsMode::Require);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bitrate_policy_tracks_the_selected_frame_rate_and_recovers_to_its_cap() {
        assert!(abr_controller(0, 60).is_none());
        let mut ctl = abr_controller(20_000, 60).unwrap();
        assert_eq!(ctl.policy().frame_budget_us, 16_666);
        let mut gaps = 0;
        for _ in 0..8 {
            gaps += 20;
            ctl.update(gaps, 0, 60, 20_000, 1000);
        }
        assert!(ctl.current_kbps() < 20_000);
        for _ in 0..240 {
            ctl.update(gaps, 0, 60, 20_000, 1000);
        }
        assert_eq!(ctl.current_kbps(), 20_000);
    }

    /// 地址前缀决定传输：QUIC 才能做换网迁移，TCP 不能；前缀不能漏进 host:port。
    #[test]
    fn transport_prefix_selects_quic_and_strips_scheme() {
        assert_eq!(
            split_transport("192.168.1.9:9700"),
            ("192.168.1.9:9700".to_string(), Transport::Tcp),
            "没有前缀仍是 TCP（与已经跑通的默认路径一致）"
        );
        assert_eq!(
            split_transport("quic://192.168.1.9:9700"),
            ("192.168.1.9:9700".to_string(), Transport::Quic)
        );
        assert_eq!(
            split_transport("  UDP://10.0.0.2:9701 "),
            ("10.0.0.2:9701".to_string(), Transport::Quic),
            "前缀大小写与首尾空白都不该影响结果"
        );
        assert_eq!(
            split_transport("tcp://host:9700"),
            ("host:9700".to_string(), Transport::Tcp),
            "显式 tcp:// 只是去掉前缀"
        );
    }

    #[test]
    fn keyframe_detection_finds_idr() {
        let h264 = CodecId::H264AnnexB.as_u8();
        let au = [0u8, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x65, 0x88, 0x84];
        assert!(is_keyframe(&au, h264));
        let p_frame = [0u8, 0, 0, 1, 0x41, 0x9a, 0x02];
        assert!(!is_keyframe(&p_frame, h264));
        // 同一段字节按 H.265 判也不该误判：取法是 (b>>1)&0x3f，0x65 只算出 50。
        assert!(!is_keyframe(&au, CodecId::H265AnnexB.as_u8()));
    }

    /// H.265 的关键帧是 IRAP（16..21）；固定按 H.264 的 IDR 判会把 H.265 帧永远标成非关键帧，Java 侧等不到起点就一直黑屏。
    #[test]
    fn keyframe_detection_understands_hevc_irap() {
        let h265 = CodecId::H265AnnexB.as_u8();
        // 0x26 = (19 << 1) | 0 → IRAP/IDR_W_RADL；后面跟一个 SPS(33) 与 P 帧(1)。
        let idr = [0u8, 0, 0, 1, 0x26, 0x01, 0xaf, 0x08, 0x4a];
        assert!(is_keyframe(&idr, h265));
        let cra = [0u8, 0, 0, 1, 0x2a, 0x01, 0x88]; // 21 = CRA
        assert!(is_keyframe(&cra, h265));
        let p_slice = [0u8, 0, 0, 1, 0x02, 0x01, 0xd0]; // 1 = TRAIL_R
        assert!(!is_keyframe(&p_slice, h265));
    }

    /// 传输状态行必须带上续传起点：界面靠第七段判断「这是续传」并显示「继续传输 N%」。
    /// 名字里的竖线/换行会被压掉，否则 Java 侧按竖线拆列会错位。
    #[test]
    fn transfer_text_keeps_resume_offset_in_seventh_field() {
        let t = Transfer {
            active: true,
            ok: false,
            name: "a|b\nc.bin".into(),
            sent: 4200,
            total: 10000,
            err: String::new(),
            resume_from: 4200,
        };
        assert_eq!(format_transfer(&t), "1|0|a_b_c.bin|4200|10000||4200");

        // 全新传输（没续传）第七段是 0，前端据此不显示续传提示。
        let fresh = Transfer {
            active: true,
            sent: 0,
            total: 10000,
            resume_from: 0,
            ..Transfer::default()
        };
        assert_eq!(format_transfer(&fresh), "1|0||0|10000||0");
    }

    /// 拉取状态六段：active|name|written|total|last_ok|last_path。
    ///
    /// Java 侧按竖线拆六段，段数或顺序变了会让「上次没下完」的下载记录永远清不掉。
    #[test]
    fn recv_text_has_six_fields_and_escapes_separators() {
        let r = RecvState {
            active: true,
            name: "a|b\nc.bin".into(),
            written: 4096,
            total: 8192,
            last_ok: false,
            last_path: String::new(),
        };
        assert_eq!(format_recv(&r), "1|a_b_c.bin|4096|8192|0|");

        // 空闲且从没收到过：六段仍然在，前端按「不在收、无结果」处理。
        assert_eq!(format_recv(&RecvState::default()), "0||0|0|0|");
    }

    #[test]
    fn queue_drops_oldest_when_full() {
        let q = FrameQueue::new();
        for i in 0..(MAX_QUEUED_FRAMES + 4) {
            q.push_raw(&[i as u8, 0, 0, 1, 0x41]);
        }
        assert_eq!(q.len(), MAX_QUEUED_FRAMES);
        assert_eq!(q.dropped.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn compressed_queue_overflow_preserves_reset_and_rejects_delta() {
        let q = FrameQueue::new();
        q.push_reset(2560, 1600);
        let idr = [0, 0, 0, 1, 0x65, 0x88, 0x84];
        let delta = [0, 0, 0, 1, 0x41, 0x9a, 0x10];
        assert!(q.push(&idr));
        for _ in 2..MAX_QUEUED_FRAMES {
            assert!(q.push(&delta));
        }
        assert!(!q.push(&delta));
        assert_eq!(q.len(), 1);
        assert_eq!(q.dropped(), MAX_QUEUED_FRAMES as u64);
        assert!(q.push(&idr));
        assert!(q.pop(Duration::ZERO).unwrap().reset);
        assert!(q.pop(Duration::ZERO).unwrap().keyframe);
    }

    /// 发现结果必须是「一行一台」，Java 侧按换行拆、按制表符分列。
    #[test]
    fn discovered_text_is_tab_separated_lines() {
        let list = vec![
            (
                "书房".to_string(),
                "192.168.1.7:9500".to_string(),
                Some("6c1cc5c211223344".to_string()),
            ),
            ("lab".to_string(), "10.0.0.3:9600".to_string(), None),
        ];
        assert_eq!(
            format_discovered(&list),
            "书房\t192.168.1.7:9500\t6c1cc5c211223344\nlab\t10.0.0.3:9600\t\n"
        );
    }

    /// 老 agent 不发指纹：第三列留空，Java 侧解析成空串（不是缺列），
    /// 这样「有没有第三列」永远不会因为版本不同而变成两种解析分支。
    #[test]
    fn discovered_text_keeps_empty_fingerprint_column() {
        let list = vec![("pc".to_string(), "192.168.1.9:9500".to_string(), None)];
        assert_eq!(format_discovered(&list), "pc\t192.168.1.9:9500\t\n");
    }

    /// 指纹列是 16 位小写十六进制，且不含冒号——它是文本协议的一列。
    #[test]
    fn fingerprint_is_16_lowercase_hex() {
        let fp = [0x00, 0x0f, 0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xff];
        assert_eq!(fingerprint_hex(&fp), "000fa1b2c3d4e5ff");
    }

    /// 广播里的名字来自网络：制表符/换行必须被压成空格，否则一行会被拆成两行两列。
    #[test]
    fn discovered_text_sanitizes_name_breaks() {
        let list = vec![("a\tb\nc".to_string(), "1.2.3.4:9500".to_string(), None)];
        assert_eq!(format_discovered(&list), "a b c\t1.2.3.4:9500\t\n");
    }

    #[test]
    fn discovered_text_is_empty_without_devices() {
        assert_eq!(format_discovered(&[]), "");
    }

    fn code_with(fp: u8, ip: [u8; 4], port: u16, ttl: u32) -> String {
        use hrafnspan_proto::linkcode::LinkEndpoint;
        hrafnspan_linkcode::generate_with_endpoints(
            &[fp; 32],
            vec![LinkEndpoint::V4(ip, port)],
            ttl,
        )
        .expect("generate")
        .text
    }

    #[test]
    fn linkcode_json_roundtrip_reports_endpoints_and_fingerprint() {
        let text = code_with(
            7,
            [10, 87, 82, 205],
            9711,
            hrafnspan_linkcode::DEFAULT_TTL_SECS,
        );
        let json = linkcode_json(&text);
        assert!(json.contains("\"ok\":true"), "{json}");
        assert!(json.contains("10.87.82.205:9711"), "{json}");
        assert!(json.contains("\"fingerprint\":\""), "{json}");
        // 原始 8 字节指纹是 16 位小写十六进制，短指纹必须是它的前 4 字节大写形态（AB12-CD34）。
        let fp8 = json
            .split("\"fingerprint8\":\"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .unwrap_or_default();
        assert_eq!(16, fp8.len(), "{json}");
        assert!(
            fp8.chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "{json}"
        );
        let expect_short = format!("{}-{}", &fp8[0..4], &fp8[4..8]).to_ascii_uppercase();
        assert!(
            json.contains(&format!("\"fingerprint\":\"{expect_short}\"")),
            "{json}"
        );
        // 剩余秒数必须是正数且不超过 TTL：界面上的倒计时直接用它；expiresAt 是绝对秒。
        assert!(json.contains("\"expiresIn\":"), "{json}");
        assert!(json.contains("\"expiresAt\":"), "{json}");
    }

    #[test]
    fn offline_qr_metadata_is_signed_bounded_and_keeps_quic_transport() {
        let host = hrafnspan_auth::DeviceIdentity::generate();
        let offer = hrafnspan_linkcode::offline::Exchange::offer(
            host.public_key(),
            vec!["10.87.82.205:9800".parse().unwrap()],
            hrafnspan_proto::linkcode::now_unix() + 120,
            [9; 16],
            Some("12345678".into()),
            |message| host.sign(message),
        )
        .unwrap();
        let json = linkcode_json(&offer.encode());
        assert!(json.contains("\"ok\":true"), "{json}");
        assert!(json.contains("quic://10.87.82.205:9800"), "{json}");
        assert!(!json.contains("12345678"));
        let fp = hrafnspan_linkcode::fingerprint_of(&host.public_key());
        assert!(json.contains(&hrafnspan_linkcode::fingerprint_hex(&fp)));
        let mut broken = offer.encode();
        let last = broken.pop().unwrap();
        broken.push(if last == 'A' { 'B' } else { 'A' });
        assert!(linkcode_json(&broken).contains("\"ok\":false"));
        assert_eq!(
            split_transport("quic://10.87.82.205:9800"),
            ("10.87.82.205:9800".into(), Transport::Quic)
        );
    }

    #[test]
    fn linkcode_json_rejects_tampered_text() {
        let text = code_with(8, [10, 0, 0, 2], 9711, hrafnspan_linkcode::DEFAULT_TTL_SECS);
        // 改掉中间一个字符：CRC 必须当场发现（手抄错字是最常见的输入错误）。
        let mut chars: Vec<char> = text.chars().collect();
        let idx = chars.len() / 2;
        chars[idx] = if chars[idx] == 'A' { 'B' } else { 'A' };
        let broken: String = chars.into_iter().collect();
        let json = linkcode_json(&broken);
        assert!(json.contains("\"ok\":false"), "{json}");
        assert!(json.contains("校验失败"), "{json}");
    }

    #[test]
    fn linkcode_json_rejects_replayed_code() {
        let text = code_with(9, [10, 0, 0, 3], 9711, hrafnspan_linkcode::DEFAULT_TTL_SECS);
        assert!(linkcode_json(&text).contains("\"ok\":true"));
        let second = linkcode_json(&text);
        assert!(second.contains("\"ok\":false"), "{second}");
        assert!(second.contains("刚用过"), "{second}");
    }

    #[test]
    fn linkcode_json_rejects_expired_code() {
        use hrafnspan_proto::linkcode::{now_unix, LinkCode, LinkEndpoint};
        let code = LinkCode::new(
            [11u8; 8],
            vec![LinkEndpoint::V4([10, 0, 0, 4], 9711)],
            now_unix().saturating_sub(1),
            [3u8; 6],
        )
        .expect("new");
        let json = linkcode_json(&code.encode());
        assert!(json.contains("\"ok\":false"), "{json}");
        assert!(json.contains("已过期"), "{json}");
    }

    #[test]
    fn ordered_candidates_puts_picked_address_first() {
        let code = vec!["198.18.0.0:9714".to_string(), "10.0.0.5:9714".to_string()];
        let out = ordered_candidates("10.0.0.5:9714", code);
        // 选路结果提到最前，码里重复的那条不再出现。
        assert_eq!(out, vec!["10.0.0.5:9714"]);
    }

    #[test]
    fn ordered_candidates_without_pick_keeps_code_order() {
        let code = vec!["a:1".to_string(), "b:2".to_string()];
        assert_eq!(ordered_candidates("  ", code.clone()), code);
    }

    #[test]
    fn connect_code_rejects_garbage_before_starting_session() {
        // 坏码不该起会话线程：FFI 直接返回 -4，Java 侧立刻能提示。
        let dir = std::env::temp_dir().join("orm-connect-code-test");
        let _ = std::fs::create_dir_all(&dir);
        let sess = orm_session_new();
        assert!(!sess.is_null());
        let text = std::ffi::CString::new("OR1-NOT-A-REAL-CODE").unwrap();
        let d = std::ffi::CString::new(dir.to_string_lossy().to_string()).unwrap();
        let rc = unsafe {
            orm_connect_code(
                sess,
                text.as_ptr(),
                std::ptr::null(),
                d.as_ptr(),
                std::ptr::null(),
                30,
                0,
                0,
            )
        };
        assert_eq!(rc, -4);
        unsafe { orm_free(sess) };
    }

    #[test]
    fn connect_code_rejects_expired_code_before_starting_session() {
        use hrafnspan_proto::linkcode::{now_unix, LinkCode, LinkEndpoint};
        let dir = std::env::temp_dir().join("orm-connect-code-test");
        let _ = std::fs::create_dir_all(&dir);
        let sess = orm_session_new();
        let code = LinkCode::new(
            [9u8; 8],
            vec![LinkEndpoint::V4([10, 0, 0, 5], 9711)],
            now_unix().saturating_sub(5),
            [4u8; 6],
        )
        .expect("new");
        let text = std::ffi::CString::new(code.encode()).unwrap();
        let d = std::ffi::CString::new(dir.to_string_lossy().to_string()).unwrap();
        let rc = unsafe {
            orm_connect_code(
                sess,
                text.as_ptr(),
                std::ptr::null(),
                d.as_ptr(),
                std::ptr::null(),
                30,
                0,
                0,
            )
        };
        assert_eq!(rc, -4);
        unsafe { orm_free(sess) };
    }

    #[test]
    fn queue_pop_times_out_without_frame() {
        let q = FrameQueue::new();
        let start = Instant::now();
        assert!(q.pop(Duration::from_millis(30)).is_none());
        assert!(start.elapsed() >= Duration::from_millis(25));
    }

    #[test]
    fn queue_close_wakes_waiter() {
        let q = Arc::new(FrameQueue::new());
        let q2 = q.clone();
        let t = std::thread::spawn(move || q2.pop(Duration::from_secs(5)).is_none());
        std::thread::sleep(Duration::from_millis(50));
        q.close();
        assert!(t.join().unwrap());
    }

    /// 换分辨率时 client 会重建解码器；重建必须同时（a）更新 stats 里的尺寸、（b）给 Java 压一条重建通告。
    /// 少了 (b)，Java 的 MediaCodec 还按旧尺寸，新码流喂进去就是绿/蓝块花屏；少了 (a)，状态行停在旧分辨率。
    #[test]
    fn decoder_rebuild_updates_stats_and_announces_reset() {
        let q = FrameQueue::new();
        let dims = (AtomicU32::new(1920), AtomicU32::new(1088));
        // 旧尺寸的一帧还压在队列里。
        q.push(&[0, 0, 0, 1, 0x65, 0x88]);
        assert_eq!(q.len(), 1);

        let cfg = DecoderConfig {
            width: 2560,
            height: 1600,
            fps: 30,
            bitrate_kbps: 4000,
        };
        prepare_decoder(&q, &dims, &cfg);

        assert_eq!(
            (
                dims.0.load(Ordering::Relaxed),
                dims.1.load(Ordering::Relaxed)
            ),
            (2560, 1600),
            "stats 里的尺寸必须换成新分辨率，状态行才不会再显示旧值"
        );
        assert_eq!(q.len(), 1, "旧尺寸的帧必须被清掉，只留一条通告");
        let marker = q
            .pop(Duration::from_millis(30))
            .expect("必须压一条重建通告");
        assert!(marker.reset, "通告要能被 Java 认出来");
        assert_eq!(
            u32::from_le_bytes(marker.data[0..4].try_into().unwrap()),
            2560
        );
        assert_eq!(
            u32::from_le_bytes(marker.data[4..8].try_into().unwrap()),
            1600
        );
        assert!(q.pop(Duration::from_millis(10)).is_none());
    }

    /// 尺寸未知（对端报了 0）时也要压通告：Java 侧至少能从新关键帧的 SPS 里拿到尺寸，
    /// 而继续用旧解码器只会花屏。
    #[test]
    fn decoder_rebuild_without_size_still_announces() {
        let q = FrameQueue::new();
        let dims = (AtomicU32::new(1280), AtomicU32::new(720));
        let cfg = DecoderConfig {
            width: 0,
            height: 0,
            fps: 30,
            bitrate_kbps: 4000,
        };
        prepare_decoder(&q, &dims, &cfg);
        assert_eq!(
            (
                dims.0.load(Ordering::Relaxed),
                dims.1.load(Ordering::Relaxed)
            ),
            (1280, 720),
            "没有新尺寸时不能把 stats 清零"
        );
        let marker = q.pop(Duration::from_millis(30)).expect("通告");
        assert!(marker.reset);
        assert_eq!(marker.data.len(), 8);
    }

    /// FFI 这一层：通告要以 8 字节 + FLAG_RESET 交给 Java，而且不能算成一帧
    /// （算进去会让状态行的 fps/累计帧数虚高）。
    #[test]
    fn poll_frame_reports_reset_flag_without_counting_a_frame() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let mut flags = 0i32;
        let mut buf = vec![0u8; 64];
        unsafe {
            let shared = &(*sess).shared;
            shared.queue.push_reset(2560, 1600);
            let n = orm_poll_frame(sess, buf.as_mut_ptr(), 64, 50, &mut flags);
            assert_eq!(n, 8, "通告长度固定 8 字节（宽、高）");
            assert_eq!(flags, FLAG_RESET);
            assert_eq!(u32::from_le_bytes(buf[0..4].try_into().unwrap()), 2560);
            assert_eq!(u32::from_le_bytes(buf[4..8].try_into().unwrap()), 1600);
            assert_eq!(shared.frames.load(Ordering::Relaxed), 0, "通告不是帧");
            assert_eq!(shared.bytes.load(Ordering::Relaxed), 0);
            // 通告只吐一次：再取就是超时 0。
            assert_eq!(
                orm_poll_frame(sess, buf.as_mut_ptr(), 64, 20, &mut flags),
                0
            );
            orm_free(sess);
        }
    }

    /// 普通帧仍然按 bit0/bit1 报，别被 FLAG_RESET 抢了位。
    #[test]
    fn poll_frame_keeps_keyframe_and_raw_flags() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let mut flags = 0i32;
        let mut buf = vec![0u8; 64];
        unsafe {
            let shared = &(*sess).shared;
            let idr = [0u8, 0, 0, 1, 0x65, 0x88, 0x84];
            shared.queue.push(&idr);
            let n = orm_poll_frame(sess, buf.as_mut_ptr(), 64, 50, &mut flags);
            assert_eq!(n, idr.len() as i32);
            assert_eq!(flags & FLAG_RESET, 0, "普通帧不能带重建位");
            assert_eq!(flags & FLAG_KEYFRAME, FLAG_KEYFRAME, "IDR 要标成关键帧");
            assert_eq!(shared.frames.load(Ordering::Relaxed), 1);
            orm_free(sess);
        }
    }

    #[test]
    fn oversized_frame_is_rejected() {
        let q = FrameQueue::new();
        q.push(&vec![0u8; MAX_FRAME_BYTES + 1]);
        assert_eq!(q.len(), 0);
        assert_eq!(q.dropped.load(Ordering::Relaxed), 1);
    }

    /// 麦克风上行必须把单声道 960 采样上混成 1920 交错采样，否则 Opus 编码器会以「PCM 长度不是一帧」拒绝每一块，语音链路静默失效。
    #[test]
    fn mic_mono_upmixes_to_stereo_frame() {
        let mono: Vec<i16> = (0..960).map(|i| i as i16).collect();
        let stereo = upmix_mono(&mono);
        assert_eq!(stereo.len(), hrafnspan_audio::FRAME_INTERLEAVED);
        assert_eq!(stereo[0], mono[0]);
        assert_eq!(stereo[1], mono[0]);
        assert_eq!(stereo[1918], mono[959]);
        assert_eq!(stereo[1919], mono[959]);
    }

    /// 已经是立体声的数据不能被再上混一次（否则帧长翻倍、编码器又会拒绝）。
    #[test]
    fn mic_stereo_frame_passes_through() {
        let stereo = vec![7i16; hrafnspan_audio::FRAME_INTERLEAVED];
        assert_eq!(upmix_mono(&stereo), stereo);
    }

    /// 显示器列表的线上文本格式：一行一块屏，序号与描述之间一个 Tab，行尾换行。
    #[test]
    fn outputs_text_is_tab_separated_lines() {
        let list = vec![
            (0u32, "1 · 1920x1080 主屏".to_string()),
            (1u32, "2 · 2560x1440".to_string()),
        ];
        assert_eq!(
            format_outputs(&list),
            "0\t1 · 1920x1080 主屏\n1\t2 · 2560x1440\n"
        );
        assert_eq!(format_outputs(&[]), "");
    }

    /// 模式表文本：每行「屏号 宽 高 刷新率 是否当前」，当前模式那行标记 1。
    #[test]
    fn modes_text_marks_current_mode() {
        let list = vec![(
            0u32,
            (1920u32, 1080u32, 60u32),
            vec![(1280u32, 720u32, 60u32), (1920u32, 1080u32, 60u32)],
        )];
        assert_eq!(
            format_modes(&list),
            "0\t1280\t720\t60\t0\n0\t1920\t1080\t60\t1\n"
        );
    }

    /// 没有模式表的虚拟屏：至少把当前模式报一行，界面才不会空着。
    #[test]
    fn modes_text_falls_back_to_current() {
        let list = vec![(1u32, (2560u32, 1600u32, 0u32), Vec::new())];
        assert_eq!(format_modes(&list), "1\t2560\t1600\t0\t1\n");
    }

    /// 录制状态行的字段顺序是 Java 侧 split 的契约，改动必须同步两端。
    ///
    /// 前四段是老契约，后四段是带声音后追加的；老解析代码读 p[0..3] 仍然成立。
    #[test]
    fn record_state_line_has_eight_fields() {
        let state = RecordState {
            active: true,
            path: "/data/user/0/com.hrafnspan.mobile/files/rec/a.h264".into(),
            bytes: 1234,
            err: String::new(),
            ..RecordState::default()
        };
        assert_eq!(
            format_record_state(&state),
            "1|/data/user/0/com.hrafnspan.mobile/files/rec/a.h264|1234||0|0|0|"
        );
    }

    /// 失败原因里可能带冒号、括号甚至中文，只要不含 `|` 就不会把字段撑开。
    #[test]
    fn record_state_keeps_error_text() {
        let state = RecordState {
            active: false,
            path: "a.mp4".into(),
            bytes: 0,
            err: "无法开始录制: 只有 h264 支持录制（当前 raw）".into(),
            ..RecordState::default()
        };
        assert_eq!(
            format_record_state(&state),
            "0|a.mp4|0|无法开始录制: 只有 h264 支持录制（当前 raw）|0|0|0|"
        );
    }

    /// 音频字段要能原样出现在状态行里：Java 靠 audio_enabled 决定显示「含声音」。
    #[test]
    fn record_state_exposes_audio_fields() {
        let state = RecordState {
            active: false,
            path: "a.mp4".into(),
            bytes: 4096,
            err: String::new(),
            audio_enabled: true,
            audio_packets: 12,
            audio_bytes: 345,
            audio_note: "音频丢包 2 包，未补静音（时间轴可能偏移）".into(),
        };
        assert_eq!(
            format_record_state(&state),
            "0|a.mp4|4096||1|12|345|音频丢包 2 包，未补静音（时间轴可能偏移）"
        );
    }

    /// 空包不进缓冲，也不该被算成一次缺口。
    #[test]
    fn record_audio_skips_empty_packets() {
        let mut audio = RecordAudio::new();
        assert_eq!(audio.push(1, 0, Vec::new()), AudioPush::Skipped);
        assert_eq!(audio.push(2, 0, vec![1, 2, 3]), AudioPush::Saved);
        assert_eq!(audio.packets.len(), 1);
        assert_eq!(audio.bytes, 3);
    }

    /// 缺口按序号算：10 -> 13 缺 11、12 两包。
    #[test]
    fn record_audio_counts_gaps() {
        let mut audio = RecordAudio::new();
        assert_eq!(audio.push(10, 0, vec![1]), AudioPush::Saved);
        assert_eq!(audio.push(13, 0, vec![2]), AudioPush::Saved);
        assert_eq!(audio.gaps, 2);
        assert!(audio.note().contains("丢包 2 包"));
        assert_eq!(audio.packets.len(), 2);
    }

    /// 撞上限只发生一次，之后跳过；note 说明「视频继续」。
    #[test]
    fn record_audio_stops_at_cap() {
        let mut audio = RecordAudio::new();
        audio.bytes = REC_AUDIO_MAX_BYTES - 1;
        assert_eq!(audio.push(1, 0, vec![1, 2, 3]), AudioPush::Capped);
        assert!(audio.capped);
        assert!(audio.note().contains("超过 200 MB"));
        assert_eq!(audio.push(2, 0, vec![4]), AudioPush::Skipped);
        assert!(audio.packets.is_empty());
    }

    /// 没有收到音频包时明确提示「无声」，而不是让 UI 猜。
    #[test]
    fn record_audio_note_for_empty_track() {
        let audio = RecordAudio::new();
        assert!(audio.note().contains("没有收到音频包"));
    }

    fn test_stream(dir: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
        std::fs::create_dir_all(dir).unwrap();
        let raw = dir.join("clip.h264");
        let mut rec = hrafnspan_record::H264Recorder::create(&raw, 640, 360).unwrap();
        let nal = |kind: u8, payload: &[u8]| {
            let mut out = vec![0, 0, 0, 1, kind];
            out.extend_from_slice(payload);
            out
        };
        let mut first = nal(7, &[0x42, 0xc0, 0x1e, 0x80]);
        first.extend_from_slice(&nal(8, &[0xce, 0x3c, 0x80]));
        first.extend_from_slice(&nal(5, &[0x88, 0x84, 0x00, 0x33]));
        rec.write_frame(0, 0, true, &first).unwrap();
        let mut ts = 0u64;
        for i in 1..=4u32 {
            ts += 33_333;
            let payload = nal(1, &[0x9a, i as u8, 0x11]);
            rec.write_frame(i, ts, false, &payload).unwrap();
        }
        let summary = rec.finish().unwrap();
        (summary.path, summary.index_path)
    }

    /// 没有音频包时只写一条视频轨（这是音频失败后的兜底路径）。
    #[test]
    fn export_recorded_without_audio_is_video_only() {
        let dir =
            std::env::temp_dir().join(format!("orm-record-video-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (raw, index) = test_stream(&dir);
        let summary = export_recorded(&raw, &index, &[]).expect("export");
        assert_eq!(summary.audio_samples, 0);
        let mp4 = raw.with_extension("mp4");
        let tracks = hrafnspan_record::mp4_tracks(&mp4).expect("tracks");
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].handler_str(), "vide");
        assert!(hrafnspan_record::mp4_audio_sample_count(&mp4).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 有 Opus 包时写第二条轨：48000 刻度、每包 960 采样。
    #[test]
    fn export_recorded_with_audio_writes_opus_track() {
        let dir =
            std::env::temp_dir().join(format!("orm-record-with-audio-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (raw, index) = test_stream(&dir);
        let packets = vec![vec![0x78, 0x01, 0x02], vec![0x78, 0x03, 0x04]];
        let summary = export_recorded(&raw, &index, &packets).expect("export");
        assert_eq!(summary.audio_samples, 2);
        let mp4 = raw.with_extension("mp4");
        let tracks = hrafnspan_record::mp4_tracks(&mp4).expect("tracks");
        assert_eq!(tracks.len(), 2);
        let audio = &tracks[1];
        assert_eq!(audio.handler_str(), "soun");
        assert_eq!(audio.coding_str(), "Opus");
        assert_eq!(audio.timescale, hrafnspan_record::OPUS_TIMESCALE);
        assert_eq!(audio.sample_count, 2);
        assert_eq!(audio.stts_total, 2 * hrafnspan_record::OPUS_FRAME_SAMPLES);
        assert_eq!(hrafnspan_record::mp4_audio_sample_count(&mp4).unwrap(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// 我们自己的 MFT 编码器为 640x360 画面产出的 SPS（High profile，无裁剪）。
    /// 这条单测锁住的是「解析不会崩、也不会把 MB 数算错」。
    const SPS_640X360: [u8; 26] = [
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0xa0, 0x2f, 0xf9, 0x70,
        0x11, 0x00, 0x00, 0x03, 0x03, 0xe9, 0x00, 0x00, 0xea, 0x60, 0x0f,
    ];

    #[test]
    fn sps_dimensions_are_parsed() {
        let dims = sps_dimensions(&SPS_640X360);
        assert_eq!(dims, Some((640, 360)), "解析结果应该就是 640x360");
    }

    #[test]
    fn sps_without_nal_prefix_yields_nothing() {
        // 没有开始码的裸载荷不该被当成 SPS——否则误判会把尺寸写死成垃圾值。
        assert_eq!(sps_dimensions(&[0x67, 0x64, 0x00]), None);
    } // ---- 剪贴板 FFI ----

    /// 剪贴板这两个函数是 Java 侧唯一跨线程的「拉模型」接口：会话线程写、UI 线程每 500ms 取。
    /// 这里锁住三件事：参数校验、按 cap-1 截断、取走即清空。
    #[test]
    fn take_clipboard_truncates_and_clears() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let mut buf = [0u8; 8];
        let out = buf.as_mut_ptr() as *mut c_char;
        unsafe {
            assert_eq!(orm_take_clipboard(std::ptr::null_mut(), out, 8), -1);
            assert_eq!(orm_take_clipboard(sess, std::ptr::null_mut(), 8), -2);
            // cap <= 1 连一个字符都放不下（还要留 NUL）。
            assert_eq!(orm_take_clipboard(sess, out, 1), -2);
            // 空槽位返回 0，不写缓冲区。
            assert_eq!(orm_take_clipboard(sess, out, 8), 0);

            let shared = &(*sess).shared;
            *shared.clipboard_in.lock().unwrap() = Some("hello-clip".into());
            let n = orm_take_clipboard(sess, out, 8);
            assert_eq!(n, 7, "按 cap-1 截断");
            assert_eq!(&buf[..7], b"hello-c");
            assert_eq!(buf[7], 0, "末尾必须补 NUL");
            // 取走即清空：再取一次没有内容，避免同一段文本反复写系统剪贴板。
            assert_eq!(orm_take_clipboard(sess, out, 8), 0);
            orm_free(sess);
        }
    }

    // ---- 剪贴板图片 FFI ----

    #[test]
    fn clip_image_send_rejects_bad_args() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let px = [0u8; 4 * 4 * 4];
        unsafe {
            assert_eq!(
                orm_send_clipboard_image(
                    std::ptr::null_mut(),
                    4,
                    4,
                    px.as_ptr(),
                    px.len() as c_int
                ),
                -1
            );
            assert_eq!(
                orm_send_clipboard_image(sess, 4, 4, std::ptr::null(), px.len() as c_int),
                -2
            );
            // 尺寸为 0。
            assert_eq!(
                orm_send_clipboard_image(sess, 0, 4, px.as_ptr(), px.len() as c_int),
                -2
            );
            // 宽高与字节数对不上：4*4*4 = 64，这里只给 16。
            assert_eq!(orm_send_clipboard_image(sess, 4, 4, px.as_ptr(), 16), -2);
            orm_free(sess);
        }
    }

    #[test]
    fn clip_image_take_copies_dims_and_clears() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let mut buf = vec![0u8; 64];
        let mut dims = [0i32; 2];
        unsafe {
            assert_eq!(
                orm_take_clipboard_image(
                    std::ptr::null_mut(),
                    buf.as_mut_ptr(),
                    64,
                    dims.as_mut_ptr()
                ),
                -1
            );
            assert_eq!(
                orm_take_clipboard_image(sess, std::ptr::null_mut(), 64, dims.as_mut_ptr()),
                -3
            );
            // 没有图片时返回 0，缓冲区不动。
            assert_eq!(
                orm_take_clipboard_image(sess, buf.as_mut_ptr(), 64, dims.as_mut_ptr()),
                0
            );

            let shared = &(*sess).shared;
            *shared.clip_img_in.lock().unwrap() = Some((2, 2, vec![7u8; 16]));
            // 缓冲不够：放回去而不是丢掉，返回 -2。
            assert_eq!(
                orm_take_clipboard_image(sess, buf.as_mut_ptr(), 8, dims.as_mut_ptr()),
                -2
            );
            let n = orm_take_clipboard_image(sess, buf.as_mut_ptr(), 64, dims.as_mut_ptr());
            assert_eq!(n, 16);
            assert_eq!(dims, [2, 2]);
            assert_eq!(&buf[..16], &[7u8; 16]);
            // 取走即清空。
            assert_eq!(
                orm_take_clipboard_image(sess, buf.as_mut_ptr(), 64, dims.as_mut_ptr()),
                0
            );
            orm_free(sess);
        }
    }

    // ---- 音频 FFI ----

    #[test]
    fn audio_format_unknown_until_peer_announces() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let mut out = [0i32; 2];
        unsafe {
            assert_eq!(orm_audio_format(std::ptr::null_mut(), out.as_mut_ptr()), -1);
            assert_eq!(orm_audio_format(sess, std::ptr::null_mut()), -1);
            // 还没收到 AudioFormat：返回 0，且不写 out。
            assert_eq!(orm_audio_format(sess, out.as_mut_ptr()), 0);

            let shared = &(*sess).shared;
            *shared.audio_fmt.lock().unwrap() = Some((48_000, 2));
            assert_eq!(orm_audio_format(sess, out.as_mut_ptr()), 1);
            assert_eq!(out, [48_000, 2]);
            orm_free(sess);
        }
    }

    #[test]
    fn audio_poll_pops_in_order_and_rejects_small_buffer() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let mut buf = [0i16; 16];
        unsafe {
            assert_eq!(
                orm_audio_poll(std::ptr::null_mut(), buf.as_mut_ptr(), 16),
                -1
            );
            assert_eq!(orm_audio_poll(sess, std::ptr::null_mut(), 16), -2);
            assert_eq!(orm_audio_poll(sess, buf.as_mut_ptr(), 0), -2);
            // 空队列返回 0，而不是负值——0 是「暂时没有」，不是错误。
            assert_eq!(orm_audio_poll(sess, buf.as_mut_ptr(), 16), 0);

            let shared = &(*sess).shared;
            let mut q = shared.audio_pcm.lock().unwrap();
            q.push_back(vec![1, 2, 3]);
            q.push_back(vec![4, 5]);
            drop(q);
            let n = orm_audio_poll(sess, buf.as_mut_ptr(), 16);
            assert_eq!(n, 3);
            assert_eq!(&buf[..3], &[1, 2, 3]);
            // 缓冲区不够时拒绝，且不丢包（这一包还在队首）。
            assert_eq!(orm_audio_poll(sess, buf.as_mut_ptr(), 1), -2);
            assert_eq!(q_len(shared), 1);
            orm_free(sess);
        }
    }

    #[test]
    fn audio_queue_drops_oldest_when_full() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let shared = unsafe { &(*sess).shared };
        {
            let mut q = shared.audio_pcm.lock().unwrap();
            for i in 0..(MAX_QUEUED_AUDIO_PACKETS + 3) {
                if q.len() >= MAX_QUEUED_AUDIO_PACKETS {
                    q.pop_front();
                    shared.audio_dropped.fetch_add(1, Ordering::Relaxed);
                }
                q.push_back(vec![i as i16]);
            }
        }
        assert_eq!(q_len(shared), MAX_QUEUED_AUDIO_PACKETS);
        assert_eq!(shared.audio_dropped.load(Ordering::Relaxed), 3);
        unsafe { orm_free(sess) };
    }

    #[test]
    fn audio_queue_keeps_target_depth_and_counts_drops() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let shared = unsafe { &(*sess).shared };
        // 开播预热：播放线程还没取走任何一块时，允许积到 AUDIO_WARMUP_DEPTH，不丢。
        for _ in 0..AUDIO_WARMUP_DEPTH {
            push_audio_block(shared, vec![7i16; 4]);
        }
        assert_eq!(q_len(shared), AUDIO_WARMUP_DEPTH);
        assert_eq!(shared.audio_dropped.load(Ordering::Relaxed), 0);
        // 模拟播放线程取走一块：之后回到 200 ms 的目标深度，多出来的立刻裁掉。
        shared.audio_pops.fetch_add(1, Ordering::Relaxed);
        push_audio_block(shared, vec![7i16; 4]);
        assert_eq!(q_len(shared), AUDIO_TARGET_DEPTH);
        assert_eq!(
            shared.audio_dropped.load(Ordering::Relaxed),
            (AUDIO_WARMUP_DEPTH + 1 - AUDIO_TARGET_DEPTH) as u64
        );
        // 正常节奏：每来一块顶掉最旧的一块，深度保持不变。
        let before = shared.audio_dropped.load(Ordering::Relaxed);
        for _ in 0..4 {
            push_audio_block(shared, vec![7i16; 4]);
        }
        assert_eq!(q_len(shared), AUDIO_TARGET_DEPTH);
        assert_eq!(shared.audio_dropped.load(Ordering::Relaxed), before + 4);
        // 统计接口：队列长度与丢块数都读得到。
        let mut st = [0i32; 3];
        unsafe {
            assert_eq!(orm_audio_stats(std::ptr::null_mut(), st.as_mut_ptr()), -1);
            assert_eq!(orm_audio_stats(sess, std::ptr::null_mut()), -2);
            assert_eq!(orm_audio_stats(sess, st.as_mut_ptr()), 1);
            orm_free(sess);
        }
        assert_eq!(st[0] as usize, AUDIO_TARGET_DEPTH);
        assert_eq!(st[1], before as i32 + 4);
        assert_eq!(st[2], 0);
    }

    fn q_len(shared: &Shared) -> usize {
        shared.audio_pcm.lock().unwrap().len()
    }

    #[test]
    fn rtt_ms_reports_zero_before_first_ping() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        unsafe {
            // 刚建会话还没握手：不是「未知错误」，而是明确的「还没测到」。
            assert_eq!(orm_rtt_ms(std::ptr::null_mut()), -1);
            assert_eq!(orm_rtt_ms(sess), 0);
            orm_free(sess);
        }
    }

    #[test]
    fn send_clipboard_rejects_bad_args() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        unsafe {
            assert_eq!(orm_send_clipboard(std::ptr::null_mut(), c"x".as_ptr()), -1);
            assert_eq!(orm_send_clipboard(sess, std::ptr::null()), -2);
            orm_free(sess);
        }
    }

    // ---- 原始触摸 / 手写笔 FFI ----

    /// 按 Kotlin TouchPacket 的布局打包一个触点（小端，1+3 保留+4+4+4+4）。
    fn pack_point(id: u8, x: i32, y: i32, rx: u32, ry: u32) -> [u8; TOUCH_POINT_BYTES] {
        let mut b = [0u8; TOUCH_POINT_BYTES];
        b[0] = id;
        b[4..8].copy_from_slice(&x.to_le_bytes());
        b[8..12].copy_from_slice(&y.to_le_bytes());
        b[12..16].copy_from_slice(&rx.to_le_bytes());
        b[16..20].copy_from_slice(&ry.to_le_bytes());
        b
    }

    /// 定长记录与 Kotlin 侧必须一致：20 字节，且字段按小端落在固定偏移上。
    #[test]
    fn touch_point_record_is_twenty_bytes_and_roundtrips() {
        assert_eq!(TOUCH_POINT_BYTES, 20);
        assert_eq!(pack_point(3, -12, 34, 5, 6).len(), TOUCH_POINT_BYTES);
        let mut buf = Vec::new();
        buf.extend_from_slice(&pack_point(3, -12, 34, 5, 6));
        buf.extend_from_slice(&pack_point(7, i32::MIN, i32::MAX, u32::MAX, 0));
        let points = parse_touch_points(&buf).expect("两个完整触点应当解析成功");
        assert_eq!(points.len(), 2);
        assert_eq!((points[0].id, points[0].x, points[0].y), (3, -12, 34));
        assert_eq!((points[0].radius_x, points[0].radius_y), (5, 6));
        // 极值不丢符号/不溢出：i32 与 u32 都是整段搬运。
        assert_eq!(points[1].x, i32::MIN);
        assert_eq!(points[1].y, i32::MAX);
        assert_eq!(points[1].radius_x, u32::MAX);
        // 3 字节保留区不参与解析：填脏数据也不影响结果。
        let mut dirty = pack_point(1, 1, 2, 0, 0);
        dirty[1..4].copy_from_slice(&[0xAA, 0xBB, 0xCC]);
        let one = parse_touch_points(&dirty).expect("保留字节应当被跳过");
        assert_eq!((one[0].id, one[0].x, one[0].y), (1, 1, 2));
    }

    /// 不足一条记录就是参数错（-2）：宁可整批拒绝，也不解析半条记录。
    #[test]
    fn parse_touch_points_rejects_partial_record() {
        for len in [1usize, 19, 21, 25] {
            let buf = vec![0u8; len];
            assert_eq!(
                parse_touch_points(&buf).err(),
                Some(-2),
                "长度 {len} 不是 20 的整数倍，必须回 -2"
            );
        }
    }

    /// 超过 10 个触点按上限截断：异常输入不该把当前这一批也丢掉。
    #[test]
    fn parse_touch_points_truncates_to_max_points() {
        let mut buf = Vec::new();
        for id in 0..(MAX_TOUCH_POINTS as u8 + 2) {
            buf.extend_from_slice(&pack_point(id, id as i32, 0, 0, 0));
        }
        assert_eq!(buf.len(), (MAX_TOUCH_POINTS + 2) * TOUCH_POINT_BYTES);
        let points = parse_touch_points(&buf).expect("超长输入应当被截断而不是报错");
        assert_eq!(points.len(), MAX_TOUCH_POINTS);
        // 截断保留前 10 个（顺序不能反，Windows 侧靠 id 跟手指）。
        for (i, p) in points.iter().enumerate() {
            assert_eq!(p.id, i as u8);
        }
    }

    /// 阶段字节与 Kotlin 的 wire 值一一对应；认不出的值必须拒绝，不能猜。
    #[test]
    fn phase_bytes_map_to_protocol_and_reject_unknown() {
        assert_eq!(touch_phase_from_byte(0), Some(TouchPhase::Start));
        assert_eq!(touch_phase_from_byte(1), Some(TouchPhase::Move));
        assert_eq!(touch_phase_from_byte(2), Some(TouchPhase::End));
        assert_eq!(touch_phase_from_byte(3), Some(TouchPhase::Cancel));
        assert_eq!(touch_phase_from_byte(4), None);
        assert_eq!(pen_phase_from_byte(0), Some(PenPhase::Down));
        assert_eq!(pen_phase_from_byte(1), Some(PenPhase::Move));
        assert_eq!(pen_phase_from_byte(2), Some(PenPhase::Up));
        assert_eq!(pen_phase_from_byte(3), Some(PenPhase::Cancel));
        assert_eq!(pen_phase_from_byte(0xFF), None);
    }

    /// 笔的数值收敛：压力夹到 1024、倾斜夹到 ±90、旋转取模、flags 抹掉不认识的位。
    #[test]
    fn normalize_pen_clamps_every_field() {
        assert_eq!(normalize_pen(0, 0, 0, 0, 0), (0, 0, 0, 0, 0));
        assert_eq!(
            normalize_pen(512, 30, -30, 180, PEN_FLAG_BARREL),
            (512, 30, -30, 180, PEN_FLAG_BARREL)
        );
        // 超量程：不报错，夹到边界（采样噪声不该让整笔画不出来）。
        assert_eq!(
            normalize_pen(2000, 200, -200, 400, 0xFF),
            (1024, 90, -90, 40, 0x07)
        );
        assert_eq!(
            normalize_pen(1024, 90, -90, 359, PEN_FLAG_ERASER | PEN_FLAG_INVERTED),
            (1024, 90, -90, 359, 5)
        );
        assert_eq!(normalize_pen(1025, 91, -91, 360, 0), (1024, 90, -90, 0, 0));
    }

    /// 没协商到能力位时 FFI 必须回 1（未启用），协商后回 0；
    /// 参数错误优先于能力闸门，回 -2 —— 现场排障靠这两个码区分。
    #[test]
    fn send_touch_gates_on_negotiated_capability() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        let one = pack_point(0, 10, 20, 0, 0);
        unsafe {
            assert_eq!(
                orm_send_touch(std::ptr::null_mut(), 0, one.as_ptr(), 20),
                -1
            );
            // 参数错先报 -2，不管能力位。
            assert_eq!(orm_send_touch(sess, 9, one.as_ptr(), 20), -2);
            assert_eq!(orm_send_touch(sess, 0, one.as_ptr(), 19), -2);
            assert_eq!(orm_send_touch(sess, 0, std::ptr::null(), 20), -2);
            // 还没协商 CAP_TOUCH：如实回 1，不静默吞掉。
            assert_eq!(
                orm_send_touch(sess, 0, one.as_ptr(), 20),
                RC_INPUT_UNSUPPORTED
            );
            assert_eq!(RC_INPUT_UNSUPPORTED, 1);
            let shared = &(*sess).shared;
            shared.peer_caps.store(CAP_TOUCH, Ordering::Relaxed);
            assert_eq!(orm_send_touch(sess, 0, one.as_ptr(), 20), 0);
            // End 允许空触点：len=0 时 points 可以是空指针（整组结束）。
            assert_eq!(orm_send_touch(sess, 2, std::ptr::null(), 0), 0);
            // 笔是另一个能力位：只有 CAP_TOUCH 时笔仍回 1。
            assert_eq!(
                orm_send_pen(sess, 0, 1, 2, 0, 0, 0, 0, 0),
                RC_INPUT_UNSUPPORTED
            );
            shared
                .peer_caps
                .store(CAP_TOUCH | CAP_PEN, Ordering::Relaxed);
            assert_eq!(orm_send_pen(sess, 3, 1, 2, 5000, 120, -120, 400, 0xFF), 0);
            assert_eq!(orm_send_pen(sess, 4, 1, 2, 0, 0, 0, 0, 0), -2);
            orm_free(sess);
        }
    }

    /// 每条手填项可以自带 NAT 标注；标注必须原样进到 PunchConfig，别被清洗掉。
    #[test]
    fn punch_extra_keeps_nat_tags() {
        let _serial = PUNCH_CONFIG_TEST.lock().unwrap();
        let csv = CString::new("203.0.113.5#nat4,203.0.113.6#2,203.0.113.7").unwrap();
        assert_eq!(unsafe { orm_set_punch_extra(csv.as_ptr()) }, 0);
        let got = punch_extra();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].nat, hrafnspan_punch::NatKind::Symmetric);
        assert_eq!(got[1].nat, hrafnspan_punch::NatKind::AddrRestricted);
        assert_eq!(got[2].nat, hrafnspan_punch::NatKind::Auto);
        assert_eq!(got[0].encode(), "203.0.113.5#nat4");
        assert_eq!(got[2].encode(), "203.0.113.7");
        assert_eq!(unsafe { orm_set_punch_extra(std::ptr::null()) }, 0);
    }

    /// 手填候选必须真的进到连接用的 PunchConfig 里。
    ///
    /// 这条链路有三段（Java → JNI → 静态表 → relay_setting），任何一段断了都不会报错，只会「填了没反应」——所以必须端到端断言。
    #[test]
    fn punch_extra_parses_and_reaches_punch_config() {
        let _serial = PUNCH_CONFIG_TEST.lock().unwrap();
        let csv = CString::new("203.0.113.5, 203.0.113.6").unwrap();
        assert_eq!(unsafe { orm_set_punch_extra(csv.as_ptr()) }, 0);
        assert_eq!(punch_extra().len(), 2, "去空白后应当解析出两条");

        let addr = CString::new("relay.example.com:9802").unwrap();
        let room = CString::new("room-extra").unwrap();
        let stun = CString::new("stun.example.com:3478").unwrap();
        assert_eq!(
            unsafe {
                orm_set_relay(
                    addr.as_ptr(),
                    room.as_ptr(),
                    stun.as_ptr(),
                    std::ptr::null(),
                )
            },
            0
        );
        let (endpoint, punch) = relay_setting();
        assert!(endpoint.is_some());
        let punch = punch.expect("配了 STUN 就该有打洞配置");
        assert_eq!(punch.extra.len(), 2, "手填候选没进 PunchConfig");

        // 清空后不能污染下一次连接。
        assert_eq!(unsafe { orm_set_punch_extra(std::ptr::null()) }, 0);
        let (_, punch) = relay_setting();
        assert!(
            punch.expect("配置仍在").extra.is_empty(),
            "清空后不该残留旧地址"
        );
        unsafe {
            orm_set_relay(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
    }

    /// 账号会话的短期 token 必须真的进 RelayEndpoint；没有中继时不能假装接受。
    #[test]
    fn relay_token_reaches_endpoint_and_clears() {
        let _serial = PUNCH_CONFIG_TEST.lock().unwrap();
        let addr = CString::new("relay.example.com:9802").unwrap();
        let room = CString::new("room-token").unwrap();
        assert_eq!(
            unsafe {
                orm_set_relay(
                    addr.as_ptr(),
                    room.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            },
            0
        );
        let (before, _) = relay_setting();
        assert_eq!(before.unwrap().token, None, "换中继后旧 token 不能留下");

        let token = CString::new("a".repeat(64)).unwrap();
        assert_eq!(unsafe { orm_set_relay_token(token.as_ptr()) }, 0);
        let (with_token, _) = relay_setting();
        assert_eq!(
            with_token.unwrap().token.as_deref(),
            Some("a".repeat(64).as_str())
        );

        assert_eq!(unsafe { orm_set_relay_token(std::ptr::null()) }, 0);
        let (cleared, _) = relay_setting();
        assert_eq!(cleared.unwrap().token, None);

        // 没有中继时单独给 token 是配置错误，不能静默存下来。
        unsafe {
            orm_set_relay(
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        assert_eq!(unsafe { orm_set_relay_token(token.as_ptr()) }, -1);
    }

    /// 非法与超限必须在入口就挡掉：候选行超限会让对端直接拒整行。
    #[test]
    fn punch_extra_rejects_bad_and_oversized() {
        let _serial = PUNCH_CONFIG_TEST.lock().unwrap();
        let with_port = CString::new("1.2.3.4:40000").unwrap();
        assert_eq!(
            unsafe { orm_set_punch_extra(with_port.as_ptr()) },
            -1,
            "带端口的写法必须拒绝（端口由 STUN 观测决定，不该由用户猜）"
        );
        let garbage = CString::new("not-an-ip").unwrap();
        assert_eq!(unsafe { orm_set_punch_extra(garbage.as_ptr()) }, -1);
        let too_many =
            CString::new("1.1.1.1,1.1.1.2,1.1.1.3,1.1.1.4,1.1.1.5,1.1.1.6,1.1.1.7").unwrap();
        assert_eq!(
            unsafe { orm_set_punch_extra(too_many.as_ptr()) },
            -1,
            "超过 6 条必须拒绝，否则整行会被对端拒掉"
        );
    }

    #[test]
    fn stats_brief_loss_handles_three_cases() {
        // 一帧没有：显示 0，不显示 100。
        let zero = StatsBrief::default();
        assert_eq!(zero.loss_pct(), 0.0);
        assert_eq!(
            zero.line(),
            "loss=0.0 fec=0 gap=0 mbps=0.0 jitter=0 target=0 queue=0"
        );

        // 全丢：100%。
        let all_lost = StatsBrief {
            frames: 100,
            gaps_steady: 100,
            fec_recovered: 7,
            mbps: 0.0,
            jitter_us: 0,
            ..StatsBrief::default()
        };
        assert_eq!(all_lost.loss_pct(), 100.0);
        assert!(
            all_lost.line().contains("loss=100.0 fec=7 gap=100"),
            "{}",
            all_lost.line()
        );

        // 5%：一位小数，且分母是总帧数、分子只用稳态缺帧。
        let five = StatsBrief {
            frames: 200,
            gaps_steady: 10,
            fec_recovered: 3,
            mbps: 12.5,
            jitter_us: 4200,
            ..StatsBrief::default()
        };
        assert_eq!(five.loss_pct(), 5.0);
        assert_eq!(
            five.line(),
            "loss=5.0 fec=3 gap=10 mbps=12.5 jitter=4200 target=0 queue=0"
        );
    }

    /// 面板/状态行要的两项会话级数字：ABR 目标与接收队列。
    ///
    /// 盯住 from_stats 的零值语义（0 = 没有 ABR / 还没样本，不是「4 Mbps」）与 with_session 的逐字段搬运：
    /// ABR 压到 1000 时面板不能还写「目标 4 Mbps」，有接收积压时队列也不能恒为 0。
    #[test]
    fn stats_brief_carries_abr_target_and_queue() {
        let snap = hrafnspan_client::StatsSnapshot {
            frames: 90,
            gaps_steady: 0,
            window_mbps: 1.05,
            jitter_us: 7889,
            ..hrafnspan_client::StatsSnapshot::default()
        };
        // 没跑 ABR / 老路径：target=0 是「不知道」，界面据此退回只显示实测码率。
        let plain = StatsBrief::from_stats(&snap);
        assert_eq!(plain.target_kbps, 0);
        assert_eq!(plain.queue, 0);
        assert!(
            plain.line().ends_with("target=0 queue=0"),
            "{}",
            plain.line()
        );

        // 会话线程补齐目标与队列；丢包为 0 时 loss_pct 仍是 0（界面据此不显示 0%）。
        let brief = StatsBrief::from_stats(&snap).with_session(1088, 3);
        assert_eq!(brief.loss_pct(), 0.0, "没缺帧就是 0，不是 NaN");
        assert_eq!(brief.target_kbps, 1088);
        assert_eq!(brief.queue, 3);
        assert_eq!(
            brief.line(),
            "loss=0.0 fec=0 gap=0 mbps=1.1 jitter=7889 target=1088 queue=3"
        );

        // 非 0 丢包：一位小数；分母是总帧数（200），分子只用稳态缺帧（9）。
        let lossy = StatsBrief {
            frames: 200,
            gaps_steady: 9,
            ..StatsBrief::default()
        };
        assert_eq!(lossy.loss_pct(), 4.5);
        assert!(lossy.line().starts_with("loss=4.5 "), "{}", lossy.line());
    }

    /// 状态栏的 mbps 必须来自「真的收过帧」的那个窗口：同一拍里取了两次 stats()，第二次的窗口刚被第一次清空，window_mbps 就是 0。
    #[test]
    fn frame_interval_is_smoothed_against_bursts() {
        // 首样本直接用：还没有历史时不该凭空造一个平均值。
        assert_eq!(smooth_frame_ms(0, 4), 4);
        // 30fps 稳态下被一次突发（4ms）拉低，但只掉到 29ms 左右，不会显示成 250fps。
        assert_eq!(smooth_frame_ms(33, 4), 29);
        // 持续同一帧率会收敛到该值（不残留历史）。
        let mut avg = 4;
        for _ in 0..40 {
            avg = smooth_frame_ms(avg, 40);
        }
        // 整数除法在差值 ≤3 ms 时会停住：收敛到 37–40 就够显示用了。
        assert!((37..=40).contains(&avg), "avg={avg}");
    }

    /// 这个测试盯两件事：from_stats 逐字段搬运；连取两次快照时第二次窗口为空。
    #[test]
    fn stats_brief_keeps_window_mbps_from_single_snapshot() {
        let snap = hrafnspan_client::StatsSnapshot {
            frames: 100,
            gaps_steady: 2,
            fec_recovered: 1,
            window_mbps: 3.1,
            jitter_us: 4200,
            ..hrafnspan_client::StatsSnapshot::default()
        };
        let brief = StatsBrief::from_stats(&snap);
        assert_eq!(brief.mbps, 3.1, "window_mbps 必须原样进状态栏");
        assert_eq!(brief.jitter_us, 4200);
        assert_eq!(brief.loss_pct(), 2.0);
        assert_eq!(
            brief.line(),
            "loss=2.0 fec=1 gap=2 mbps=3.1 jitter=4200 target=0 queue=0"
        );

        // 同一拍连取两次：第二次的窗口是空的，mbps 归零——这就是不能取两次的原因。
        let mut cs = hrafnspan_client::ClientStats::new();
        let first = cs.snapshot();
        let second = cs.snapshot();
        assert_eq!(first.window_mbps, 0.0, "新统计窗口内还没帧");
        assert_eq!(second.window_mbps, 0.0, "刚被清空的窗口不能拿来显示码率");
    }

    #[test]
    fn stats_text_and_stage_expose_loss_and_fec() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        unsafe {
            let mut buf = [0 as std::os::raw::c_char; 128];
            assert_eq!(
                orm_stats_text(std::ptr::null_mut(), buf.as_mut_ptr(), 128),
                -1
            );
            assert_eq!(orm_stats_text(sess, std::ptr::null_mut(), 128), -2);
            let n = orm_stats_text(sess, buf.as_mut_ptr(), buf.len() as i32);
            assert!(n > 0, "空会话也应能写出零值行");
            let text = std::ffi::CStr::from_ptr(buf.as_ptr()).to_str().unwrap();
            assert_eq!(
                text,
                "loss=0.0 fec=0 gap=0 mbps=0.0 jitter=0 target=0 queue=0 peer_host=-"
            );

            // 阶段串：原先 6 段，末尾追加第 7 段丢包、第 8 段 FEC 数。
            let mut sbuf = [0 as std::os::raw::c_char; 512];
            let sn = orm_session_stage(sess, sbuf.as_mut_ptr(), sbuf.len() as i32);
            assert!(sn > 0);
            let stage = std::ffi::CStr::from_ptr(sbuf.as_ptr()).to_str().unwrap();
            let parts: Vec<&str> = stage.split('|').collect();
            assert_eq!(parts.len(), 8, "阶段串应有 8 段：{stage}");
            assert_eq!(parts[6], "0.0", "第 7 段是丢包率：{stage}");
            assert_eq!(parts[7], "0", "第 8 段是 FEC 救回数：{stage}");
            orm_free(sess);
        }
    }
    /// 改分辨率必须按能力位双边收敛：查询回 0/1，改模式在缺能力位时回 -5 且真的不入队。
    ///
    /// 物理屏被控端不声明 CAP_DISPLAY_MODE，但模式表照样几十档：所以「表非空」不能当判据，只能问这一位；
    /// 而 FFI 也得真拦住，不能只靠界面自觉。
    #[test]
    fn display_mode_capability_gates_the_request() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        unsafe {
            // 空会话：查询 -1，改模式 -1。
            assert_eq!(orm_can_set_display_mode(std::ptr::null_mut()), -1);
            assert_eq!(
                orm_set_display_mode(std::ptr::null_mut(), 0, 2560, 1600, 60),
                -1
            );

            // 还没握手：cap 为 0，如实说不能，而不是假装入队。
            assert_eq!(orm_can_set_display_mode(sess), 0);
            assert_eq!(orm_set_display_mode(sess, 0, 2560, 1600, 60), -5);
            // 参数校验优先于能力闸门（排障靠码区分是"参数错"还是"不支持"）。
            assert_eq!(orm_set_display_mode(sess, -1, 2560, 1600, 60), -3);
            assert_eq!(orm_set_display_mode(sess, 0, 1, 1600, 60), -3);

            // 握手声明了 CAP_DISPLAY_MODE：查询回 1，两条改模式通道都放行并入队。
            let shared_ref = &(*sess).shared;
            shared_ref
                .peer_caps
                .store(CAP_DISPLAY_MODE, Ordering::Relaxed);
            assert_eq!(orm_can_set_display_mode(sess), 1);
            assert_eq!(orm_set_display_mode(sess, 0, 2560, 1600, 60), 0);
            assert_eq!(orm_request_display_mode(sess, 0, 2560, 1600, 60), 0);

            // 对端换了（或重连到物理屏被控端）：能力位收掉后必须又拦住。
            let shared_ref = &(*sess).shared;
            shared_ref.peer_caps.store(0, Ordering::Relaxed);
            assert_eq!(orm_can_set_display_mode(sess), 0);
            assert_eq!(orm_set_display_mode(sess, 0, 2560, 1600, 60), -5);
            assert_eq!(orm_request_display_mode(sess, 0, 2560, 1600, 60), -5);
        }
        unsafe { orm_free(sess) };
    }

    #[test]
    fn set_codec_accepts_hevc_before_handshake() {
        let sess = crate::orm_session_new();
        assert!(!sess.is_null());
        unsafe {
            // 未握手（caps == 0）：Java 侧在 connect() 之前调用，必须记下偏好而不是拒绝，否则首连永远发 H.264。
            let rc = orm_set_codec(sess, CodecId::H265AnnexB.as_u8() as i32);
            assert_eq!(rc, 0, "未握手时不应按能力位拒绝 HEVC");
            let shared = &(*sess).shared;
            assert_eq!(
                shared.codec.load(Ordering::Relaxed),
                CodecId::H265AnnexB.as_u8() as u32,
                "偏好必须写进 shared.codec，连接线程才看得到"
            );

            // 握手完成且对端没声明 HEVC：这时才拒绝（老/弱 agent 发过去也只会回落）。
            shared.peer_caps.store(CAP_TOUCH, Ordering::Relaxed);
            assert_eq!(orm_set_codec(sess, CodecId::H265AnnexB.as_u8() as i32), -2);

            // 对端声明了 HEVC：放行。
            shared.peer_caps.store(CAP_CODEC_HEVC, Ordering::Relaxed);
            assert_eq!(orm_set_codec(sess, CodecId::H265AnnexB.as_u8() as i32), 0);
            orm_free(sess);
        }
    }
}
