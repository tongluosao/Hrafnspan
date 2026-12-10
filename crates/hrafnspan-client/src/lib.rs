//! 控制端核心：平台无关的「连接 → 握手 → 收帧 → 解码 → 统计」。
//!
//! 边界：不创建窗口、不碰 GPU、不做输入重定向；解码器经 DecoderFactory 注入（移动端可换 MediaCodec），
//! 网络操作全异步、解码同步由调用方决定线程。

#![forbid(unsafe_code)]

mod auth;
mod bmp;
mod stats;

pub use bmp::write_bmp;
pub mod bitrate;

/// 连接路线编排：局域网 → 上次地址 → 账号信令 → 连接码。
pub mod rendezvous;

/// 连接码候选的并发竞速（Happy-Eyeballs / 全并行 / 串行回退）。
pub mod race;

/// 上次成功的公网 IPv6 + /64 前缀缓存。
pub mod ipv6_cache;

/// 拥塞控制算法（控制端在这里转手一次，上层就不必直接依赖 quic crate）。
pub use hrafnspan_quic::Congestion;
pub mod offline;
pub mod session_selection;
pub mod windows_sessions;
pub use session_selection::{SessionSelectionHub, SessionSelectionUpdate};
pub use windows_sessions::SessionSelectionHook;
pub mod fec;

pub use bitrate::{BitrateController, BitratePolicy};
pub use fec::{FecController, FecPolicy};

/// 控制端身份的 Ed25519 公钥（32 字节），不存在时按与连接相同的规则生成并落盘。
///
/// Android 账号模式注册设备只收公钥，读取/生成规则必须与真正连接时完全一致，否则注册的是另一把钥匙。
pub fn client_identity_public_key(identity_path: &Path) -> Result<[u8; 32], ClientError> {
    Ok(auth::load_or_create_identity(identity_path)?.public_key())
}
pub use stats::{
    ClientStats, LatencySnapshot, PresentSink, PresentationToken, Spread, StatsSnapshot,
};

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tokio::io::ReadHalf;

use hrafnspan_auth::ClientIdentity;
use hrafnspan_codec::{
    create_decoder_with, DecodedFrame, DecoderBackend, DecoderConfig, VideoDecoder,
};
use hrafnspan_files::{FileError, FileSender};
use hrafnspan_proto::{
    coalesce_input_events, AudioFormat, AudioFrame, ClipboardFiles, ClipboardImage,
    ClipboardUpdate, CodecId, DisplayModeResult, DisplayModes, FileAccept, FileCancel, FileChunk,
    FileFinish, FileResult, FileStart, FileStartTree, FileVerify, FileWritten, Hello, HelloAck,
    InputEvent, InputText, Message, Notice, PullPlan, PullRequest, Reassembler, RetransmitRequest,
    SetBitrate, SetDisplayMode, SetFec, SetFps, SetOutput, SetOutputMode, StartStream, StatsReport,
    CAP_AUDIO, CAP_BITRATE_CONTROL, CAP_CLIPBOARD, CAP_CLIPBOARD_FILES, CAP_CLIPBOARD_IMAGE,
    CAP_CODEC_HEVC, CAP_CRASH_REPORT, CAP_CURSOR_ANIM, CAP_DISPLAY_MODE, CAP_DISPLAY_MODES,
    CAP_ENCODER_STATS, CAP_FEC_CONTROL, CAP_FILE_TRANSFER, CAP_FILE_TREE, CAP_FILE_WRITTEN,
    CAP_FPS_CONTROL, CAP_INPUT_TEXT, CAP_KEYFRAME_REQUEST, CAP_KICK, CAP_NO_AUTH, CAP_OUTPUT_LIST,
    CAP_OUTPUT_SELECT, CAP_PEN, CAP_PULL, CAP_RETRANSMIT, CAP_TOUCH, CAP_VOICE, MAX_RETRANSMIT_IDS,
    PROTOCOL_VERSION,
};
use hrafnspan_tls::{fingerprint_short, TlsError};
use hrafnspan_transport::{BoxedStream, Connection, PriorityWriter, Reader, TransportError};
use tracing::warn;

/// 客户端错误。
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("传输错误: {0}")]
    Transport(#[from] TransportError),
    #[error("协议错误: {0}")]
    Proto(#[from] hrafnspan_proto::ProtoError),
    #[error("解码器错误: {0}")]
    Codec(#[from] hrafnspan_codec::CodecError),
    #[error("对端行为不符合协议: {0}")]
    Protocol(String),
    /// 候选地址全都连不上（对端没起、端口不对、网络暂时不通）：这是一个**可重试**的结论。
    ///
    /// 必须与 `Protocol`（对端真的说了不该说的话）分开，否则被控端还没起来时控制端会直接退出而不是按退避重试。
    #[error("{0}")]
    NoRoute(String),
    #[error("连接已结束")]
    Closed,
    #[error("鉴权失败: {0}")]
    Auth(String),
    #[error("被控端要求配对码，请用 --pair-code 提供")]
    PairCodeRequired,
    #[error("鉴权失败: {0}")]
    PairCodeRejected(String),
    #[error("TLS 错误: {0}")]
    Tls(String),
    #[error("QUIC 错误: {0}")]
    Quic(String),
    #[error("文件传输失败: {0}")]
    File(String),
    #[error("中继连接失败: {0}")]
    Relay(String),
    #[error("录制失败: {0}")]
    Record(String),
    #[error("注入的故障: {0}")]
    Injected(String),
    #[error("连接码不可用: {0}")]
    LinkCode(String),
    #[error("请选择 Windows 会话")]
    SessionSelectionRequired(Vec<hrafnspan_proto::WindowsSession>),
}

impl ClientError {
    pub fn is_auth_error(&self) -> bool {
        matches!(
            self,
            Self::Auth(_) | Self::PairCodeRequired | Self::PairCodeRejected(_)
        )
    }
}

impl From<FileError> for ClientError {
    fn from(e: FileError) -> Self {
        Self::File(e.to_string())
    }
}

impl From<hrafnspan_record::RecordError> for ClientError {
    fn from(err: hrafnspan_record::RecordError) -> Self {
        Self::Record(err.to_string())
    }
}

impl From<TlsError> for ClientError {
    fn from(e: TlsError) -> Self {
        ClientError::Tls(e.to_string())
    }
}

/// 这个错误算不算「这条腿坏了」（值得换腿，而不是立刻结束会话）。
///
/// 刻意不含 `Closed`/`Protocol`/`Auth`：它们跟链路质量无关，换一条腿也只会在几秒后再错一次。
fn is_leg_failure(e: &ClientError) -> bool {
    matches!(
        e,
        ClientError::Transport(_) | ClientError::Quic(_) | ClientError::Relay(_)
    )
}

/// 打洞失败后的退避档位（毫秒）：前几轮密、之后稀，末档 64 s。
///
/// **不放弃**是刻意的：对称 NAT 的映射会随时间变化，一次失败只说明「现在打不通」；完全停止重试等于把中继永久钉死。
const PUNCH_BACKOFF_MS: [u64; 9] = [
    1_000, 1_000, 2_000, 4_000, 4_000, 8_000, 8_000, 16_000, 64_000,
];

/// 连续打洞失败次数。进程级：同一台机器上的重连都该共享这个节奏，
/// 否则每次重连都立刻打一轮，对端 NAT 看到的就是一秒钟一发。
static PUNCH_FAILS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 下一次允许打洞的时刻；None = 还没失败过。用 std Mutex：临界区只有一次读写，不需要 async。
static PUNCH_NOT_BEFORE: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// 第 fails 次失败之后该等多久（fails 从 1 起，超出表长就停在末档）。
fn punch_backoff_delay(fails: u32) -> std::time::Duration {
    let idx = (fails.saturating_sub(1) as usize).min(PUNCH_BACKOFF_MS.len() - 1);
    std::time::Duration::from_millis(PUNCH_BACKOFF_MS[idx])
}

// ---------------------------------------------------------------------------
// 会话中换腿（P2P ↔ 中继）：健康判定与节流参数
//
// 算法与判定都在客户端，被控端完全不知道（不改协议）。换腿 = 用另一条腿重建会话，
// 首帧要等一个新的 IDR（通常 100~300 ms），不是无损迁移。
// ---------------------------------------------------------------------------

/// 健康检查的节拍：100 ms 足够在 800 ms 判死之前抓到两三个采样点，
/// 又不会让空转的会话多出可观的唤醒次数。
const HEALTH_TICK: std::time::Duration = std::time::Duration::from_millis(100);

/// 多久没有新帧就认定这条腿死了（800 ms ≈ 30 fps 下 24 帧；超过它用户会以为死机）。
const FRAME_STALL_MS: u64 = 800;

/// RTT 超过这个值（毫秒）才算"差"。
const RTT_BAD_MS: u32 = 800;

/// RTT 差要**持续**这么久才换腿：单次 RTT 飙升多半是排队/重传造成的瞬时值，
/// 立刻切会把一次抖动放大成一次断流。
const RTT_BAD_FOR: std::time::Duration = std::time::Duration::from_secs(2);

/// 丢包率超过这个百分比才算"差"（按窗口内 gaps/(frames+gaps) 估）。
const LOSS_BAD_PCT: f32 = 15.0;

/// 同一个会话里换腿的节流窗口与上限：60 秒内最多 3 次。
///
/// 上限不是省资源，而是防止两条腿都很差时来回弹跳——每切一次都要等新 IDR，画面会变成规律抽动。
const LEG_SWITCH_WINDOW: std::time::Duration = std::time::Duration::from_secs(60);
const LEG_SWITCH_MAX: usize = 3;

/// 中继稳定这么久之后，才允许试探一次回切直连。
const RELAY_STABLE_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// 回切失败（或回切后 5 秒内又不健康）之后，隔这么久再试。
const RELAY_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(120);

/// 回切直连后要观察这么久才认账：期内再次触发就退回中继。
const DIRECT_CONFIRM_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// 一次健康采样的输入（纯数据，方便单测直接构造）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LegHealthSample {
    /// 距上一帧到达的毫秒数（没有帧时给 u64::MAX）。
    pub since_frame_ms: u64,
    /// 平滑后的 RTT（毫秒）。
    pub rtt_ms: u32,
    /// RTT 已经连续超过 [`RTT_BAD_MS`] 多久（毫秒，0 = 当前不差）。
    pub rtt_bad_for_ms: u64,
    /// 窗口内丢包率（百分比，按 gaps/(frames+gaps) 估）。
    pub loss_pct: f32,
    /// 传输层刚刚报错过（连接/读取失败）。
    pub transport_error: bool,
}

/// 为什么要换腿。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LegSwitchReason {
    /// 一条新帧都收不到：对端 NAT 映射失效、Wi-Fi 掉线、播放端崩了都长这样。
    P2pLost,
    /// RTT 长时间高：链路还在，但已经不适合承载实时画面。
    HighRtt,
    /// 丢包长期偏高：FEC/重传都救不回来时，换一条腿比继续丢帧强。
    HighLoss,
    /// 传输层直接报错（连接重置、端点失效）。
    TransportFailed,
}

impl LegSwitchReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::P2pLost => "p2p_lost",
            Self::HighRtt => "high_rtt",
            Self::HighLoss => "high_loss",
            Self::TransportFailed => "transport_failed",
        }
    }
}

/// 健康判定：**纯函数**，只回答「现在该不该换腿、为什么」。
///
/// 判定顺序有讲究：先看有没有帧（最硬的事实），再看传输错误，最后才是 RTT/丢包——
/// RTT 高但画面仍流畅时切腿更糟，所以它必须持续够久才成立。
pub fn leg_switch_reason(s: &LegHealthSample) -> Option<LegSwitchReason> {
    if s.since_frame_ms > FRAME_STALL_MS {
        return Some(LegSwitchReason::P2pLost);
    }
    if s.transport_error {
        return Some(LegSwitchReason::TransportFailed);
    }
    if s.rtt_ms > RTT_BAD_MS && s.rtt_bad_for_ms >= RTT_BAD_FOR.as_millis() as u64 {
        return Some(LegSwitchReason::HighRtt);
    }
    if s.loss_pct > LOSS_BAD_PCT {
        return Some(LegSwitchReason::HighLoss);
    }
    None
}

/// 后台回切试探的总预算：20 秒。
///
/// 试探在后台任务里跑，不打断当前中继腿的读帧，可以比「3 秒内必须出结果」宽；但必须有上限，否则下一次回切永远排不上。
/// 超时按失败处理：继续走中继，120 秒后再试。
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// 换腿前跟旧对端道别的等待上限（300 ms）：旧腿本就不健康，死等会把换腿拖成断流；发不出去就继续走。
const RELEASE_BYE_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(300);

/// 换腿节流：窗口（LEG_SWITCH_WINDOW）内最多 LEG_SWITCH_MAX 次。
///
/// 「额度何时占、何时清」是最容易写错的地方：窗口内按时刻滚动清理，不需要显式清零；
/// 而**回切失败不算换腿**，不能调用 record()。
#[derive(Debug, Default)]
struct LegSwitchThrottle {
    /// 每次**真的换了腿**的时刻（只保留窗口内的，故是滚动队列）。
    at: std::collections::VecDeque<std::time::Instant>,
}

impl LegSwitchThrottle {
    /// 丢掉窗口外的记录。60 秒没有新记录时自然归零，这就是"计数清零"。
    fn prune(&mut self, now: std::time::Instant) {
        while self
            .at
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > LEG_SWITCH_WINDOW)
        {
            self.at.pop_front();
        }
    }

    /// 现在还能不能再换一次（顺带清理过期记录）。
    fn allow(&mut self, now: std::time::Instant) -> bool {
        self.prune(now);
        self.at.len() < LEG_SWITCH_MAX
    }

    /// 记一次真的发生了的换腿。
    fn record(&mut self, now: std::time::Instant) {
        self.at.push_back(now);
    }

    /// 窗口内已经换了几次（顺带清理过期记录）。
    fn len(&mut self, now: std::time::Instant) -> usize {
        self.prune(now);
        self.at.len()
    }
}

/// 试探回切直连的结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeOutcome {
    /// 真的换到了非中继的路线（direct / punch）。
    Switched,
    /// 重新连上了，但路线仍是中继：这次"回切"没有发生。
    StillRelay,
}

/// 只看**换完之后**的路线判断回切成没成（纯函数）。
///
/// Client::relink 在「中继可用、直连不可用」时也返回 Ok，只看 Ok 会把没发生的回切记成成功（还白吃一次额度）；判据只能是路线本身。
fn classify_probe(route_after: &str) -> ProbeOutcome {
    if route_after == "relay" {
        ProbeOutcome::StillRelay
    } else {
        ProbeOutcome::Switched
    }
}

/// 中继→直连试探该不该发起（纯函数：时间与采样都由调用方给，便于单测）。
///
/// 四个条件缺一不可：1) 配置里**有直连的可能**（punch），否则只会再连一次中继；2) 中继已稳定 RELAY_STABLE_FOR；
/// 3) 上一次失败的退避已过（RELAY_RETRY_BACKOFF）；4) 中继当前健康。
fn relay_probe_due(
    now: std::time::Instant,
    relay_since: Option<std::time::Instant>,
    probe_after: Option<std::time::Instant>,
    sample: &LegHealthSample,
    has_direct_path: bool,
) -> bool {
    if !has_direct_path {
        return false;
    }
    let stable = relay_since.is_some_and(|t| now.saturating_duration_since(t) >= RELAY_STABLE_FOR);
    let backoff_over = probe_after.is_none_or(|t| now >= t);
    stable && backoff_over && leg_switch_reason(sample).is_none()
}

/// 关键帧请求的最小间隔（500 ms ≈ 一次典型网络抖动从发生到恢复的量级）。
///
/// 更密的请求只会让被控端不停产出大 IDR 帧，把本来就拥塞的链路挤得更死。
pub const KEYFRAME_REQUEST_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);
const FIRST_RECOVERY_REQUEST_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// 产品支持的最高码率（kbps）：100 Mbps。
///
/// 协议层允许到 1 Gbps（见 proto 的 MAX_BITRATE_KBPS），但 UI 滑块、编码器与时延预算都按 100 Mbps 设计；上层都该用这个值做上限。
pub const MAX_KBPS_SUPPORTED: u32 = 100_000;

/// 参数校验：把调用方给的码率夹进协议认可的区间。
///
/// 0 表示「不限」，原样保留（被控端会用自己的 --max-kbps 兜底）；其余值夹到 [MIN_BITRATE_KBPS, MAX_KBPS_SUPPORTED]——
/// 不夹的话一个手滑的超大值会让 StartStream 校验失败、会话当场断开，用户看到的是「连不上」。
pub fn sanitize_kbps(kbps: u32) -> u32 {
    if kbps == 0 {
        return 0;
    }
    kbps.clamp(hrafnspan_proto::MIN_BITRATE_KBPS, MAX_KBPS_SUPPORTED)
}

/// 连续解出多少帧才算「进入稳态」（session_state: streaming）：首帧是 IDR，从第二帧起才验证参考帧链路真的通了。
pub const STREAMING_AFTER_FRAMES: u64 = 3;

/// 重传请求的最小间隔（40 ms ≈ 30 fps 下的一帧多）：比关键帧请求密得多，够一个往返又不至于刷屏。
pub const RETRANSMIT_REQUEST_INTERVAL: std::time::Duration = std::time::Duration::from_millis(40);

/// 本地待补帧号的上限：被控端的历史本来就只留几十帧，记更多也只是记一串注定补不到的老帧号。
pub const MAX_PENDING_RETRANSMIT: usize = 64;

/// 发过重传请求后，这段时间内不叠加关键帧请求（补发通常一个往返就回来，再要 IDR 只会让链路更堵）。
/// 超时还在缺帧说明补不回来了，那时再退回关键帧。
pub const RETRANSMIT_HOLD: std::time::Duration = std::time::Duration::from_millis(250);

/// 缺帧时最多等多久就放弃并跳过（50 ms ≈ 1.5 帧 @30 fps，一次同城往返的量级）。
/// 它决定补发有没有机会插进队，以及丢包时画面停滞多久。
pub const REORDER_HOLD: std::time::Duration = std::time::Duration::from_millis(50);

const MAX_REFERENCE_WAIT_US: u64 = 60_000;

fn reference_wait(rtt_us: u64, can_retransmit: bool) -> std::time::Duration {
    let wait_us = if !can_retransmit || rtt_us >= MAX_REFERENCE_WAIT_US {
        16_000
    } else if rtt_us == 0 {
        30_000
    } else {
        rtt_us
            .saturating_add(8_000)
            .clamp(16_000, MAX_REFERENCE_WAIT_US)
    };
    std::time::Duration::from_micros(wait_us)
}

/// 传输加密模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsMode {
    /// 不加密（仅限本机调试；跨网会明文暴露画面）。
    Off,
    /// 先试 TLS；对端不支持且从未固定过指纹时退回明文（带告警）。
    Auto,
    /// 必须 TLS。握手失败或指纹不符直接报错，绝不降级。
    Require,
}

impl TlsMode {
    /// 解析命令行取值，顺便把常见写法都收进来。
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "off" | "none" | "plain" => Ok(Self::Off),
            "auto" => Ok(Self::Auto),
            "on" | "require" | "tls" => Ok(Self::Require),
            other => Err(format!("未知 TLS 模式: {other}（可选 off / auto / on）")),
        }
    }
}

/// 数据面传输方式。
///
/// TCP 走「长度前缀 + 分片」的可靠流；QUIC 控制面仍是可靠流，但视频改走 datagram：丢了就丢，不为了一帧画面堵死发送队列。
/// QUIC 自带 TLS 1.3，不需要 TlsMode 开关——不加密就没有 QUIC。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// TCP（可叠加 TLS）。局域网/本机默认。
    Tcp,
    /// QUIC over UDP，强制加密，视频走 datagram。
    Quic,
}

impl Transport {
    /// 解析命令行取值。
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "tcp" | "tls" => Ok(Self::Tcp),
            "quic" | "udp" => Ok(Self::Quic),
            other => Err(format!("未知传输方式: {other}（可选 tcp / quic）")),
        }
    }
}

/// 32 字节指纹转 64 位十六进制小写字符串。
fn hex32(bytes: &[u8; 32]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(64);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 解析 64 位十六进制字符串；长度或字符不对就返回 None（当作没有固定过指纹）。
fn parse_hex32(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    let bytes = text.as_bytes();
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char).to_digit(16)?;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)?;
        *slot = ((hi << 4) | lo) as u8;
    }
    Some(out)
}

/// 解码器工厂：让上层决定用哪个后端（桌面 MFT / 移动 MediaCodec / 软解）。
pub type DecoderFactory = Arc<
    dyn Fn(DecoderConfig) -> Result<Box<dyn VideoDecoder>, hrafnspan_codec::CodecError>
        + Send
        + Sync,
>;

/// 上一段会话留下的解码器。
///
/// H.264 解码器带状态，但只要新会话从 IDR 开始，旧实例就能接着用：尺寸与编码没变时没必要重新初始化。
pub struct CarriedDecoder {
    codec: hrafnspan_proto::CodecId,
    cfg: DecoderConfig,
    name: &'static str,
    decoder: Box<dyn VideoDecoder>,
}

/// 解码器接续插槽：网络抖一下重连时，别把解码器砸了重建。
///
/// 会话结束时由 [`Client::park_decoder`] 交还，下次 [`Client::connect_with_decoder`] 取走复用。
#[derive(Clone, Default)]
pub struct DecoderSlot(std::sync::Arc<std::sync::Mutex<Option<CarriedDecoder>>>);

impl DecoderSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前是否存着一个待复用的解码器。
    pub fn is_empty(&self) -> bool {
        self.0.lock().map(|s| s.is_none()).unwrap_or(true)
    }

    /// 取回能复用的解码器；编码或尺寸对不上就丢弃（尺寸变了旧实例本来也用不了）。
    fn take_match(
        &self,
        codec: hrafnspan_proto::CodecId,
        cfg: DecoderConfig,
    ) -> Option<CarriedDecoder> {
        let mut slot = self.0.lock().ok()?;
        let carried = slot.take()?;
        if carried.codec == codec
            && carried.cfg.width == cfg.width
            && carried.cfg.height == cfg.height
        {
            Some(carried)
        } else {
            tracing::debug!(
                event = "decoder_slot_miss",
                was_width = carried.cfg.width,
                was_height = carried.cfg.height,
                width = cfg.width,
                height = cfg.height,
                "接续的解码器尺寸对不上，丢弃后重建"
            );
            None
        }
    }

    fn put(&self, carried: CarriedDecoder) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(carried);
        }
    }
}

/// 中继入口：两端都主动连出，由中继配对并转发字节。
///
/// 中继只搬字节，端到端 TLS 仍跑在它上面，所以它看不到画面与输入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelayEndpoint {
    /// 中继地址，形如 host:port。
    pub addr: String,
    /// 房间名（两端必须一致）。
    pub room: String,
    /// 中继 token。配置后 hello 会带 HMAC 证明；None 走旧的 v1 hello。
    pub token: Option<String>,
}

/// 连接参数。
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// Explicit opt-in: ordinary per-user agent connections continue using v5.
    pub session_broker: bool,
    pub session_selector: Option<SessionSelectionHook>,
    /// 形如 host:port。
    pub connect: String,
    pub codec: CodecId,
    pub fps: u8,
    /// 期望码率上限（kbps），0 表示不限。
    pub max_kbps: u32,
    pub client_name: String,
    /// 首次配对用的一次性配对码。None 表示只用已保存的身份做免码登录。
    pub pair_code: Option<String>,
    /// 控制端身份文件路径。None 表示使用内存里的临时身份（每次连接都会重新配对）。
    pub identity_path: Option<PathBuf>,
    /// 是否参与剪贴板文本同步（需被控端也声明 CAP_CLIPBOARD）。
    pub clipboard: bool,
    /// 是否上行发送语音（需被控端也声明 CAP_VOICE）。默认关闭：麦克风有隐私含义，
    /// 必须由用户显式打开。
    pub voice: bool,
    /// 传输加密模式。
    pub tls: TlsMode,
    /// 固定对端证书指纹的存放目录。None 表示只在内存里记住本次观察（不持久化）。
    pub pin_dir: Option<PathBuf>,
    /// 已配对设备换地址时，仍然使用原设备的身份和证书。
    pub trusted_peer: Option<TrustedPeer>,
    /// 数据面传输方式。QUIC 下 tls 字段被忽略（QUIC 永远加密）。
    pub transport: Transport,
    /// Prefer QUIC for direct encrypted connections, with bounded TCP fallback.
    pub prefer_quic: bool,
    /// 通过中继连接。设置后 `connect` 只用于日志与指纹文件名，不再用于拨号。
    /// 中继只承载 TCP + TLS，因此与 `transport = Quic` 互斥。
    pub relay: Option<RelayEndpoint>,
    /// 服务端下发的中继回退：首次连接仍然直连，串流中直连坏掉时才由换腿逻辑使用。
    /// 与 relay 分开是为了保住「直连优先」：relay 一设就会跳过直连。
    pub relay_fallback: Option<RelayEndpoint>,
    /// 设了它就在经中继配对之后先试一次 UDP 打洞，打通则媒体改走 QUIC 直连。
    /// 只在中继模式下有意义；打洞失败会自动回退中继，不影响可用性。
    pub punch: Option<hrafnspan_relay::PunchConfig>,
    /// 打洞用的安装级稳定标识（16 位十六进制）。
    ///
    /// 必须由调用方传入并**持久化**：它是「中继是不是把本端两条连接配到一起」的判据，每次现生成会让同一设备的两条会话互相配对、在局域网里假打通。
    /// None 时退化为进程级稳定值（同进程内一致）。
    pub punch_dev: Option<String>,
    /// 调试时强制公网打洞，失败即返回错误。
    pub punch_only: bool,
    /// 诊断用：每 N 个 datagram 丢弃 1 个（0 = 不丢）。存在是为了验证前向纠错真能救回丢包，生产路径保持 0。
    pub simulate_datagram_loss: u32,
    /// 设了就接收被控端主动推送的文件（落在该目录），并在 Hello 里声明文件能力。
    ///
    /// None 表示只发不收：对端推文件会被明确拒绝（回 FileResult ok=false），而不是静默丢弃让对方一直等。
    pub recv_dir: Option<PathBuf>,
    /// 是否接收被控端推来的崩溃报告（默认收）。关闭后 Hello 里不声明 CAP_CRASH_REPORT，被控端就不会发。
    pub crash_reports: bool,
    /// QUIC 拥塞控制算法。视频是自己做码率控制的，Cubic「丢包即拥塞」在这里过于保守，
    /// 默认用 BBR；TCP 模式下这个字段被忽略（拥塞控制在内核里）。
    pub cc: hrafnspan_quic::Congestion,
    /// 会话阶段回调（可选）：连接/握手/起流/首帧每一步都会调一次。
    ///
    /// 连接过程在 Client 建好之前就发生了，没有它界面只能等 connect() 返回才拿到结果（弱网下可能是十几秒空白）。
    pub state_hook: Option<SessionStateHook>,
    /// 解码后端偏好：默认硬件优先、失败回退软解。桌面用 --decoder hw|sw 覆盖；移动端走 MediaCodec，不使用这个字段。
    pub decoder: hrafnspan_codec::DecoderBackend,
}

#[derive(Clone, Debug)]
pub struct TrustedPeer {
    pub device_id: [u8; 16],
    pub certificate: [u8; 32],
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            session_broker: false,
            session_selector: None,
            connect: "127.0.0.1:9500".into(),
            codec: CodecId::RawBgra,
            fps: 30,
            max_kbps: 8000,
            client_name: "hrafnspan-client".into(),
            pair_code: None,
            identity_path: None,
            clipboard: true,
            voice: false,
            tls: TlsMode::Auto,
            pin_dir: None,
            trusted_peer: None,
            transport: Transport::Tcp,
            prefer_quic: false,
            relay: None,
            relay_fallback: None,
            punch: None,
            punch_dev: None,
            punch_only: false,
            simulate_datagram_loss: 0,
            recv_dir: None,
            crash_reports: true,
            cc: hrafnspan_quic::Congestion::default(),
            state_hook: None,
            decoder: hrafnspan_codec::DecoderBackend::Auto,
        }
    }
}

/// 对端是否就在本机（只有回环才是同一个时钟源）。
///
/// 跨机时 capture_ts 与本机会话时钟没有共同起点，「网络+排队」只能按最小延迟对齐后当参考值，必须在日志里标注。
fn is_loopback_addr(addr: &str) -> bool {
    // 支持 host:port 与 [::1]:port。
    let host = match addr.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => match addr.rsplit_once(':') {
            Some((h, _)) => h,
            None => addr,
        },
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// 一次会话事件。
#[derive(Debug)]
pub enum ClientEvent {
    CursorChanged,
    /// 解出的一帧。
    Frame(DecodedFrame),
    /// 被控端上报的采集/编码统计。
    AgentStats(StatsReport),
    /// 心跳，需要回 Pong。
    Ping(u64),
    /// 被控端主动通告（例如会话已锁定、采集暂停）。不是错误，连接仍然有效。
    Notice(Notice),
    /// 被控端登录会话状态变化（锁屏 / 解锁，需 CAP_SESSION_NOTICE）。
    SessionNotice(hrafnspan_proto::SessionNotice),
    /// 被控端把本次会话踢掉了（本机面板点了"断开"）。收到后不应立刻重连。
    Kicked(hrafnspan_proto::Kicked),
    /// 对端的剪贴板文本（已声明 CAP_CLIPBOARD 才会收到）。
    Clipboard(ClipboardUpdate),
    /// 对端的剪贴板图片（已声明 CAP_CLIPBOARD_IMAGE 才会收到）。
    ClipboardImage(ClipboardImage),
    /// 显示模式修改结果（请求之后才会有，成功与失败都回）。
    DisplayModeResult(DisplayModeResult),
    /// 被控端的文件落盘路径（本次传输的真实名字，可能被改名）。
    FileWritten(FileWritten),
    /// 目录拉取的展开结果（需 CAP_PULL）：被控端要依次推 files 个文件。
    PullPlan(PullPlan),
    /// 对端剪贴板里的文件列表（需 CAP_CLIPBOARD_FILES）。
    ClipboardFiles(ClipboardFiles),
    /// 文件传输的最终结果（本次 send_file 的答复）。
    FileResult(FileResult),
    /// 对端中止了传输。
    FileCancel(FileCancel),
    /// 对端已决定从第几字节开始收（断点续传）。
    FileAccept(FileAccept),
    /// 被控端主动推过来的文件已经处理完（需 `--recv-dir`）。
    FileReceived {
        /// 对端分配的那次传输编号。拉取时对端从 1 开始编号，控制端预知不了，
        /// 只能靠事件里的编号去和 FileResult 对照排查。
        transfer_id: u32,
        /// 落盘路径（失败时为空）。
        path: String,
        written: u64,
        ok: bool,
        error: String,
    },
    /// 被控端推来的一份崩溃报告（需双方协商 CAP_CRASH_REPORT）。
    CrashReport(hrafnspan_proto::CrashReport),
    /// 音频参数（每个会话一次，在第一个音频包之前到达）。
    AudioFormat(AudioFormat),
    /// 一个音频包（Opus）。包已经过校验，可以直接交给解码器。
    Audio(AudioFrame),
    /// 被控端推来的可采集显示器列表（需 CAP_OUTPUT_LIST）。
    OutputList(hrafnspan_proto::OutputList),
    /// 每块显示器的真实模式表（需 CAP_DISPLAY_MODES）。
    DisplayModes(DisplayModes),
    Management {
        id: u32,
        result: hrafnspan_proto::ManagementResult,
    },
    // 注意：会话阶段**不走事件流**。阶段变化发生在帧交付的同一拍里，
    // 塞进 next_event 会让「第 N 个事件是帧」这条既有约定失效（集成测试与
    // 上层循环都按它写）。阶段一律经 ClientConfig::state_hook 推送，
    // 消费方要读当前值用 Client::session_stage()。
    /// 会话正常结束。
    Closed,
}

/// 会话阶段：从拨号到首帧，UI 用它说明现在卡在哪一步。
///
/// 换编码（停流 → 换编码 → StartStream）与断线重连都会重新走一遍这个序列，外壳、手机、日志三方必须说同一套词。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStage {
    /// 解析地址 / 选路（连接码候选、中继配对）。
    Resolving,
    /// TCP 连接（或 QUIC 建连）。
    Tcp,
    /// TLS 握手（QUIC 内部完成，QUIC 模式下与 Tcp 合并上报）。
    Tls,
    /// 协议握手（Hello / 鉴权 / HelloAck）。
    Handshake,
    /// 已发 StartStream，等被控端起编码器。
    StartStream,
    /// 等到首个关键帧并解出来了：这一刻起画面才是可信的。
    FirstFrame,
    /// 连续收帧：会话进入稳态。
    Streaming,
    /// 在跑的用户主动换编码：停流 → 换解码器 → 重新 StartStream。
    ///
    /// 与重连分开：重连是「链路没了」，换编码是「链路还在、只是换了格式」，界面文案要能区分。
    Restarting,
}

impl SessionStage {
    /// 稳定标识：日志、状态 JSON、JNI 共用同一套字符串。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolving => "resolving",
            Self::Tcp => "tcp",
            Self::Tls => "tls",
            Self::Handshake => "handshake",
            Self::StartStream => "start_stream",
            Self::FirstFrame => "first_frame",
            Self::Streaming => "streaming",
            Self::Restarting => "restarting",
        }
    }

    /// 给人看的一句话。外壳与手机直接显示它，避免两端各写一套文案再走样。
    pub fn detail(self) -> &'static str {
        match self {
            Self::Resolving => "正在解析地址",
            Self::Tcp => "正在建立连接",
            Self::Tls => "正在建立加密通道",
            Self::Handshake => "正在握手",
            Self::StartStream => "正在启动画面",
            Self::FirstFrame => "正在等待首个关键帧",
            Self::Streaming => "画面已同步",
            Self::Restarting => "正在切换编码",
        }
    }

    /// 数值编码：JNI 一次只回一个 int 时用它（与 as_str 一一对应，不随版本变）。
    pub fn code(self) -> u8 {
        match self {
            Self::Resolving => 0,
            Self::Tcp => 1,
            Self::Tls => 2,
            Self::Handshake => 3,
            Self::StartStream => 4,
            Self::FirstFrame => 5,
            Self::Streaming => 6,
            // 7 不参与"建连进度条"（0..=6 是那条线），客户端只按字符串/直接枚举用。
            Self::Restarting => 7,
        }
    }

    /// 从数值编码还原（JNI / 状态 JSON 回读时用）。
    pub fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            0 => Self::Resolving,
            1 => Self::Tcp,
            2 => Self::Tls,
            3 => Self::Handshake,
            4 => Self::StartStream,
            5 => Self::FirstFrame,
            6 => Self::Streaming,
            7 => Self::Restarting,
            _ => return None,
        })
    }
}

/// 一次阶段变化：阶段本身 + 距本次连接开始的毫秒数（界面据此显示已等待多久）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionState {
    pub stage: SessionStage,
    /// 距会话开始（本端 connect 调用）的毫秒数。
    pub elapsed_ms: u64,
    /// 阶段补充说明，空串表示「沿用 [`SessionStage::detail`]」。
    ///
    /// 换腿时阶段仍是 `Restarting`，要靠它说清「正在切换到中继」还是「正在重连」；用 &'static str 是为让 SessionState 保持 Copy。
    pub note: &'static str,
}

impl SessionState {
    pub fn new(stage: SessionStage, elapsed_ms: u64) -> Self {
        Self {
            stage,
            elapsed_ms,
            note: "",
        }
    }

    /// 给阶段补一句人读说明（换腿用）。
    pub fn with_note(mut self, note: &'static str) -> Self {
        self.note = note;
        self
    }

    /// 最终展示文案：有 note 用 note，否则用阶段自带的说明。
    pub fn detail(&self) -> &'static str {
        if self.note.is_empty() {
            self.stage.detail()
        } else {
            self.note
        }
    }
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            stage: SessionStage::Resolving,
            elapsed_ms: 0,
            note: "",
        }
    }
}

/// 阶段回调：连接过程发生在 Client 建好之前，只能靠它把进度推出去。
///
/// 用 Arc<dyn Fn> 而不是 channel：外壳要转 IPC JSON、手机要写原子变量给 Java 轮询，都是就地处理。
#[derive(Clone)]
pub struct SessionStateHook(Arc<dyn Fn(SessionState) + Send + Sync>);

impl SessionStateHook {
    pub fn new(f: impl Fn(SessionState) + Send + Sync + 'static) -> Self {
        Self(Arc::new(f))
    }

    pub fn call(&self, state: SessionState) {
        (self.0)(state)
    }
}

impl std::fmt::Debug for SessionStateHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionStateHook")
    }
}

/// 上传（控制端 → 被控端）的进度状态。
///
/// 控制面只有一条通道：send_file 期间若一直占着 self 不放，视频帧只能堆在 socket 里，画面会整段停住。
/// 把发送进度存进这个结构后，next_event 每轮发一小批块，帧照常收。
struct PendingUpload(tokio::task::JoinHandle<Result<(), TransportError>>);
impl Drop for PendingUpload {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Upload {
    transfer_id: u32,
    sender: hrafnspan_files::FileSender,
    /// 已经发完全部块、也发过 FileVerify/FileFinish，只等结果。
    waiting_result: bool,
    pending: Option<PendingUpload>,
}

/// 上传进度快照：文件名、已发出字节、总字节（外壳要按名字显示「正在发送 xxx」）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadProgress {
    /// 文件名（不含目录）。
    pub name: String,
    /// 已发出的字节数。
    pub sent: u64,
    /// 文件总字节数。
    pub total: u64,
}

impl UploadProgress {
    /// 百分比（0..=100）。total 为 0 时返回 100（空文件发完就是完成）。
    pub fn percent(&self) -> u32 {
        if self.total == 0 {
            return 100;
        }
        ((self.sent.saturating_mul(100) / self.total).min(100)) as u32
    }
}

/// 主动测往返的间隔（1 s）：足够跟上 bufferbloat 的变化，一次往返只有 13 字节，不会给控制面添堵。
const PING_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// 一个 Ping 最多等多久的回应。超时就当它丢了，下一个间隔再发。
/// 2 秒足够覆盖一次明显的排队，又不至于把走廊式抖动当成永久断线。
const PING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 会话语义上的暖机期：这段时间内不发 Ping。
///
/// 握手、首个 IDR、被控端编码器的第一波输出全挤在这几秒里，Pong 只能排在它们后面。
/// 实测第一次往返 585 ms（本机只忙了 152 µs）与 514 ms（本机 166 µs）：延迟既不在
/// 链路上，也不在解码里，纯粹是"Pong 排在首批 IDR 后面"。5 秒之后管线已经是稳态，
/// 那时测到的才是"现在这条路怎么样"。
const PING_WARMUP: std::time::Duration = std::time::Duration::from_secs(1);

// 每轮只允许一个 64 KiB 文件块在途。
// 每次只推进一个块，避免长写阻塞收帧。

/// 上传期间多久醒一次去推进发送。5 ms 远小于一帧间隔，块不会因此变慢，
/// 但足以保证「画面静止时文件也照常往前走」。
const UPLOAD_TICK: std::time::Duration = std::time::Duration::from_millis(5);

/// 重排队列里的帧：编码数据 + 帧头声明的显示尺寸。
///
/// 尺寸必须跟着帧一起排队：解码器按宏块对齐输出（360 常常变成 368），交付前要按声明尺寸裁剪，否则底部多一条填充、输入坐标也会偏移。
struct PendingFrame {
    payload: Vec<u8>,
    width: u32,
    height: u32,
    /// 采集时间戳（微秒）。录制必须用它，不能用到达时间——否则网络抖动会被烤进文件。
    ts_us: u64,
    /// 整帧重组完成的时刻（本机会话时钟，微秒），是「到达 → 解码完成」的起点。
    ///
    /// 丢了它只能拿解码开始的时刻充数，排队等解码器的那段延迟会被算进解码里，看起来像解码慢。
    arrival_us: u64,
    keyframe: bool,
}

/// 一次正在等回应的 Ping。
#[derive(Debug, Clone, Copy)]
struct PingProbe {
    seq: u64,
    /// 发出时刻（写之前）。总耗时从它开始算，写阻塞也包含在内。
    sent_at: std::time::Instant,
    /// 发出那一刻的本地占用累计值（微秒）。回应到达时取差值，
    /// 就是"这段时间本机在解码/呈现上忙了多久"。
    busy_at_send: u64,
    /// 写发送缓冲被阻塞的时间（微秒）。发送缓冲满时它就有几百毫秒，
    /// 那是本机自己的排队，不是链路。
    tx_wait_us: u64,
}

/// 把解码结果裁剪回帧头声明的尺寸（只裁不补：解码器给的比要的小就直接用）。
/// 两次光标采样之间按时间比例外推位置。
///
/// 只外推一个采样间隔（到了就直接用当前采样），因为再往后就是编造：
/// 用户停下时预测出来的位置会"冲过头再弹回来"，比不动更糟。
fn interpolate_cursor(
    prev: (i32, i32),
    prev_at: std::time::Instant,
    cur: (i32, i32),
    cur_at: std::time::Instant,
) -> (i32, i32) {
    let dt_us = cur_at.saturating_duration_since(prev_at).as_micros();
    let elapsed_us = std::time::Instant::now()
        .saturating_duration_since(cur_at)
        .as_micros();
    interpolate_cursor_us(prev, cur, dt_us, elapsed_us)
}

/// 纯函数版本：分成两半是为了能确定性地测（不依赖真实时钟）。
fn interpolate_cursor_us(
    prev: (i32, i32),
    cur: (i32, i32),
    dt_us: u128,
    elapsed_us: u128,
) -> (i32, i32) {
    if dt_us == 0 || elapsed_us >= dt_us {
        return cur;
    }
    let f = elapsed_us as f64 / dt_us as f64;
    let lerp = |a: i32, b: i32| -> i32 { (b as f64 + (b as f64 - a as f64) * f).round() as i32 };
    (lerp(prev.0, cur.0), lerp(prev.1, cur.1))
}

/// 动画光标状态：一整套帧的 id、每帧时长，以及开始时刻。
struct CursorAnimState {
    ids: Vec<u32>,
    durations_ms: Vec<u16>,
    total_ms: u32,
    started: std::time::Instant,
}

/// 按经过时间挑当前该显示哪一帧（纯函数，便于确定性测试）；循环播放，总时长为 0（坏数据）时固定第 0 帧。
fn pick_anim_frame(
    ids: &[u32],
    durations_ms: &[u16],
    total_ms: u32,
    elapsed_ms: u32,
) -> Option<u32> {
    if ids.is_empty() || ids.len() != durations_ms.len() {
        return None;
    }
    if total_ms == 0 {
        return ids.first().copied();
    }
    let t = elapsed_ms % total_ms;
    let mut acc: u32 = 0;
    for (id, d) in ids.iter().zip(durations_ms.iter()) {
        acc = acc.saturating_add(u32::from(*d));
        if t < acc {
            return Some(*id);
        }
    }
    ids.last().copied()
}

fn crop_decoded(frame: DecodedFrame, want_w: u32, want_h: u32) -> DecodedFrame {
    if want_w == 0 || want_h == 0 || frame.width < want_w || frame.height < want_h {
        return frame;
    }
    if frame.width == want_w && frame.height == want_h {
        return frame;
    }
    let stride = frame.width as usize * 4;
    let row = want_w as usize * 4;
    let mut bgra = Vec::with_capacity(row * want_h as usize);
    for y in 0..want_h as usize {
        let start = y * stride;
        bgra.extend_from_slice(&frame.bgra[start..start + row]);
    }
    // 裁过之后几何与共享纹理不再对应，GPU 表述刻意丢弃（宁可不零拷贝，
    // 也不能让外壳拿一块尺寸对不上的纹理去贴）。
    DecodedFrame::cpu(want_w, want_h, bgra)
}

/// 建好但还没握手的通道：消息通道、QUIC 连接句柄、以及 QUIC 端点。
///
/// 端点必须一路带到会话里：换网迁移（`Client::rebind_local`）只能通过端点做，`quinn::Connection` 不暴露它。
struct OpenedChannel {
    conn: Connection<BoxedStream>,
    peer_ip: Option<std::net::IpAddr>,
    /// 只有 QUIC（含打洞直连）才有：视频以 datagram 从这里到达。
    quic: Option<hrafnspan_quic::quinn::Connection>,
    /// 只有 QUIC 才有：迁移时要在这里 rebind。
    endpoint: Option<hrafnspan_quic::quinn::Endpoint>,
    /// 媒体实际走的路径：`direct`（直连）/ `punch`（打洞直连）/ `relay`（中继回退）。
    /// 给界面显示"现在是不是在绕路"，也是中继↔P2P 切换判断的起点。
    route: &'static str,
}

// The reliable stream is drained independently of synchronous decoder work.
// Bound memory and preserve every encoded reference frame and control message.
struct ReceivePump {
    rx: tokio::sync::mpsc::Receiver<Result<Message, ClientError>>,
    task: tokio::task::JoinHandle<()>,
}
impl ReceivePump {
    fn new(mut reader: Reader<ReadHalf<BoxedStream>>) -> Self {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        let task = tokio::spawn(async move {
            loop {
                let received = reader.recv().await.map_err(ClientError::from);
                let failed = received.is_err();
                if tx.send(received).await.is_err() || failed {
                    break;
                }
            }
        });
        Self { rx, task }
    }
    async fn recv(&mut self) -> Result<Message, ClientError> {
        self.rx.recv().await.unwrap_or(Err(ClientError::Closed))
    }
}
impl Drop for ReceivePump {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// 已握手、已请求推流的控制端会话。
#[derive(Clone)]
pub struct InputSender {
    writer: Arc<std::sync::Mutex<PriorityWriter>>,
    activity: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
}
impl InputSender {
    pub async fn send(&self, events: Vec<InputEvent>) -> Result<(), ClientError> {
        let events = hrafnspan_proto::coalesce_input_events(events);
        if events.is_empty() {
            return Ok(());
        }
        *self.activity.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let messages: Vec<_> = events.into_iter().map(Message::Input).collect();
        writer.send_batch(&messages).await?;
        Ok(())
    }
}

pub struct Client {
    selected_windows_session: Option<hrafnspan_proto::WindowsSession>,
    broker_identity: Option<ClientIdentity>,
    pending_management: std::collections::VecDeque<ClientEvent>,
    peer_ip: Option<std::net::IpAddr>,
    reader: ReceivePump,
    writer: PriorityWriter,
    input_writer: Arc<std::sync::Mutex<PriorityWriter>>,
    /// 解码器。会话结束时可以交还插槽（`park_decoder`），所以是 Option。
    decoder: Option<Box<dyn VideoDecoder>>,
    decoder_factory: Option<DecoderFactory>,
    /// 解码器名字：交还之后仍要能在日志/状态里说明用的是哪个后端。
    decoder_name: &'static str,
    /// 解码器接续插槽（重连复用）。None 表示这段会话不参与复用。
    decoder_slot: Option<DecoderSlot>,
    /// 本会话是否复用了上一段的解码器（日志与自检用）。
    decoder_resumed: bool,
    /// 解码器当前配置。采集尺寸变化时要按新尺寸重建它。
    dec_cfg: DecoderConfig,
    /// 视频编码格式（重建解码器时要用）。
    codec: hrafnspan_proto::CodecId,
    /// 解码后端偏好（重建解码器、切分辨率时都要沿用同一个偏好）。
    decoder_backend: DecoderBackend,
    reassembler: Reassembler,
    /// 诊断用：收到的 datagram 序号（配合 simulate_datagram_loss 制造丢包）。
    datagram_seq: u64,
    /// 诊断用：每这么多个 datagram 丢 1 个（0 = 不丢）。
    drop_datagram_every: u32,
    /// 对端推送文件的接收器（仅在配置了 recv_dir 时存在）。
    recv: Option<hrafnspan_files::FileReceiver>,
    /// 对端推送的文件的整文件摘要（FileVerify 先于 FileFinish 到达）。
    recv_digest: Option<[u8; 32]>,
    /// 会话录制器（`--record` 时存在）。录制是旁路：写失败只停录制，不影响会话。
    recorder: Option<hrafnspan_record::H264Recorder>,
    /// 音频旁路录制器（与视频同时开，索引分开写）。
    audio_recorder: Option<hrafnspan_record::OpusRecorder>,
    /// 光标状态：位置（画面坐标 + 是否可见）与当前形状位图，由 CursorUpdate / CursorShape 维护并合成到交付的每一帧。
    ///
    /// 光标消息按 30 Hz 发、画面按 30/60/120 fps 交付：只画最近一次采样会让指针一顿一顿，两个采样才能按时间比例外推。
    cursor_prev: Option<((i32, i32), std::time::Instant)>,
    /// 最近一次光标采样：位置、是否可见、到达时间。
    cursor_cur: Option<((i32, i32), bool, std::time::Instant)>,
    /// 录制期间顺带记下来的光标轨迹（回放用）。只在录制时存在。
    cursor_recorder: Option<hrafnspan_record::CursorRecorder>,
    /// 轨迹里当前有效的形状编号（传给每条位置采样）。
    cursor_rec_shape: u32,
    /// 上一条已写入轨迹的采样：用来按"位置/可见性变化"降频，避免 120Hz 全落盘。
    cursor_rec_last: Option<((i32, i32), bool, u64)>,
    /// 上一条采样用的形状编号：动画光标换帧时哪怕位置没动也要写一条，
    /// 否则回放里光标永远是第一帧的图案。
    cursor_rec_last_shape: Option<u32>,
    cursor_shape: Option<hrafnspan_proto::CursorShape>,
    /// 最近收到的若干光标形状，按 id 索引（动画光标要一次性拿到整套帧）。
    cursor_shapes: std::collections::HashMap<u32, hrafnspan_proto::CursorShape>,
    /// 动画光标状态（None = 当前不是动画）。
    cursor_anim: Option<CursorAnimState>,
    // 被控端推来的可采集显示器列表：外壳的选择界面据此显示真实分辨率与主屏标记。
    outputs: Vec<hrafnspan_proto::OutputDesc>,
    /// 是否把光标画进画面（`--cursor off` 时关掉：有些人只想看干净桌面）。
    cursor_overlay: bool,
    cursor_events: bool,
    stats: ClientStats,
    /// 被控端在 HelloAck 里声明的能力位。
    peer_caps: u64,
    /// 被控端在 HelloAck 里交出的 Ed25519 公钥（32 字节；旧版对端可能为空）。
    peer_pubkey: Vec<u8>,
    /// 被控端自己声明的设备 ID（连接码与设备列表用它对齐）。
    peer_device_id: Vec<u8>,
    /// 被控端在 HelloAck 里给的**显示用**设备名（可能是中文，例如「张三的笔记本」）。
    /// 只用于界面/日志：它不参与身份校验，要确认对面是谁请用 [`Client::peer_device_id`]。
    peer_device_name: String,
    peer_session_id: u32,
    /// QUIC 模式下保留连接句柄：视频帧从这里以 datagram 到达。
    quic: Option<hrafnspan_quic::quinn::Connection>,
    /// QUIC 端点：换网迁移时用它 rebind 到新的本地套接字。
    endpoint: Option<hrafnspan_quic::quinn::Endpoint>,
    /// 下一次文件传输用编号。从 1 开始，0 留给"未初始化"。
    next_transfer_id: u32,
    /// 编号 → 对端最终落盘路径（FileWritten 回报，可能因重名被改名）。
    written_paths: std::collections::HashMap<u32, String>,
    /// 是否需要向被控端要一个关键帧（丢帧或解码失败时置位）。
    want_keyframe: bool,
    /// 上次请求时刻，用于限频：一次网络抖动会连着丢很多帧，不能每帧求一次。
    last_keyframe_request: Option<std::time::Instant>,
    /// True after the first request for the currently broken reference chain.
    recovery_keyframe_requested: bool,
    /// 下一次允许发 Ping 的时刻，以及正在等回应的那一个（序号 + 发出时刻）。
    last_ping: Option<std::time::Instant>,
    ping_seq: u64,
    ping_sent: Option<PingProbe>,
    last_peer_activity: std::time::Instant,
    direct_relink_enabled: bool,
    /// 已交付的最大帧号，用来算缺了哪几帧。
    last_frame_id: Option<u32>,
    /// 待补的帧号（升序，可能补不到）。
    missing_frames: Vec<u32>,
    /// 上次补发请求时刻，用于限频。
    last_retransmit: Option<std::time::Instant>,
    /// 是否允许发补发请求（NACK）。诊断时关掉它，缺口才会真的留在画面上，
    /// 用来观察码率自适应与前向纠错的真实行为。
    retransmit_enabled: bool,
    /// 补发请求发出后的等待窗口，到期之前不去叠加关键帧请求。
    hold_keyframe_until: Option<std::time::Instant>,
    /// 已重组但还没按序交付的帧（帧号 → 编码数据）。
    ///
    /// 必须先攒后解：H.264 解码是有状态的，漏一帧直接解下一帧会花屏，晚到的帧只有插回原位才有意义。
    order: std::collections::BTreeMap<u32, PendingFrame>,
    /// 下一帧该交付的帧号。
    next_frame: Option<u32>,
    /// 当前这个缺帧等到什么时候；None 表示没有在等。
    hold_until: Option<std::time::Instant>,
    /// 已经进入"跳过后面的连续缺失"状态，避免每个空位都等一次。
    skipping: bool,
    /// 正在进行的上传任务；None 表示没在发文件。
    upload: Option<Upload>,
    /// 诊断用：上传发出这么多字节后主动断链，检验重连续传。发出一次就清空。
    upload_drop_after: Option<u64>,
    /// 上传限速（kbit/s）；None = 不限。单块 64 KiB 的发送节奏由它决定。
    upload_rate_kbps: Option<u32>,
    /// 被控端是否处于锁屏状态（收到 SessionNotice 才更新）。
    remote_locked: bool,
    /// 被控端最近一次「注意」级通告（画面停了、输入被丢弃等）。
    /// 与 remote_locked 分开：锁屏有专门的会话状态消息，这条是给人看的解释文字，
    /// 收到 CaptureResumed 时清空。
    last_notice: Option<Notice>,
    /// 下一块允许发出的时刻（限速用的令牌槽；None 表示从头开始）。
    rate_next_slot: Option<std::time::Instant>,
    /// 被控端最近一次上报的单帧编码耗时（微秒）。0 表示本会话还没收到。
    last_encode_us: u32,
    stream_settings: Option<hrafnspan_proto::StreamSettings>,
    /// 与 last_encode_us 同一次上报里的帧数（0 表示那一秒没有编码样本）。
    last_encode_frames: u32,
    /// 会话阶段回调（可选）：首帧/稳态两个阶段发这里，同时也会走事件流。
    state_hook: Option<SessionStateHook>,
    /// 本段会话开始的时刻：所有阶段耗时都相对它算。
    session_started: std::time::Instant,
    /// 当前阶段（最近一次上报的那个）。
    state: SessionStage,
    /// 是否还在等第一个关键帧。
    ///
    /// 新解码器拿到 P 帧会直接解错或花屏：StartStream 之后到首个 IDR 之间
    /// 到达的帧必须**整帧丢掉**，不能先入队再按帧号最小者开解——那等于拿
    /// 一段没有参考帧的码流去喂解码器（旧实现就是这么做的，换编码后画面
    /// 长时间冻在最后一帧、再恢复时还带着花屏）。
    awaiting_first_idr: bool,
    /// 已经交付给渲染层的帧数（用来判断何时算"稳态"）。
    frames_delivered: u64,
    /// 媒体实际路径：`direct` / `punch` / `relay`（见 OpenedChannel::route）。
    route: &'static str,
    /// 最近一次输入事件的发送时刻：上传任务据此让路（见 pump_upload）。
    last_input_at: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    /// 因为让路而被跳过的上传轮数（统计用，证明确实生效过）。
    upload_yields: u64,
    /// 建立本会话用的配置：换腿时按它重建（hook、身份、中继/打洞参数都要沿用）。
    cfg: ClientConfig,
    /// 最近一次收到帧的时刻（健康判定"多久没有新帧"）。
    last_arrival: Option<std::time::Instant>,
    video_idle: bool,
    /// 换腿节流（只有**真的换了腿**才记一次，60 秒窗口滚动清理）。
    leg_switches: LegSwitchThrottle,
    /// 走中继的起始时刻（稳定 30 秒后允许试探回切）。
    relay_since: Option<std::time::Instant>,
    /// 下一次允许试探回切的最早时刻（回切失败后 120 秒）。
    ///
    /// **发起试探时就先占位**：即使试探被打断，也不会每个健康巡检都重来一次。
    relay_probe_after: Option<std::time::Instant>,
    /// 后台跑着的回切试探（连接部分）。
    ///
    /// 不能内联 await：上层（viewer）用 200 ms 的 timeout 轮询 next_event 取剪贴板，内联的连接会被反复取消、永远等不到结果。
    /// spawn 之后连接在后台自己跑完，本实例每次只做一次 is_finished 检查，取消安全。
    probe_task: Option<tokio::task::JoinHandle<Result<Client, ClientError>>>,
    /// RTT 连续超标从什么时候开始（用于"持续 2 秒"这一条）。
    rtt_bad_since: Option<std::time::Instant>,
    /// 回切直连后的观察截止时刻：期内再次触发就退回中继。
    direct_confirm_until: Option<std::time::Instant>,
    /// 丢包率的滚动窗口：起点时刻与该点之前的累计计数。
    loss_win: Option<(std::time::Instant, u64, u64)>,
}

impl Client {
    /// 按配置建立连接：先按传输方式建通道，必要时做 TLS 握手，再包装成消息通道。
    ///
    /// 返回（消息通道, QUIC 连接句柄）。QUIC 模式下视频走 datagram，
    /// 句柄要留在 Client 里，否则收不到画面。
    ///
    /// 退回明文只发生在 Tcp + TlsMode::Auto 且**从未固定过指纹**的时候——
    /// 一旦固定过指纹，指纹不符或不支持 TLS 都视为错误（防降级攻击）。
    async fn open_channel(
        cfg: &ClientConfig,
        // `+ Sync` 不是为了多线程调用，而是为了让整个连接 future 是 Send：
        // 回切试探要在后台 spawn 里跑（不能被上层 200 ms 的轮询取消），
        // 而 `dyn Fn` 不实现 Sync 会把 future 一起拖成 !Send。
        report: &(dyn Fn(SessionStage) + Sync),
        force_relay: bool,
    ) -> Result<OpenedChannel, ClientError> {
        if cfg.punch_only {
            if force_relay
                || cfg.transport != Transport::Tcp
                || cfg.relay.is_none()
                || cfg.punch.is_none()
            {
                return Err(ClientError::NoRoute(
                    "强制公网打洞需要中继、STUN 和 TCP 连接模式".into(),
                ));
            }
            tracing::info!(event = "punch_only", "调试模式：只尝试公网打洞");
        }
        if cfg.transport == Transport::Quic {
            return Self::open_quic(cfg, report).await;
        }
        if cfg.prefer_quic
            && cfg.relay.is_none()
            && !cfg.session_broker
            && !force_relay
            && cfg.tls == TlsMode::Require
        {
            match tokio::time::timeout(
                std::time::Duration::from_millis(750),
                Self::open_quic(cfg, report),
            )
            .await
            {
                Ok(Ok(channel)) => {
                    tracing::info!(
                        event = "transport_selected",
                        transport = "quic",
                        "QUIC direct connection ready"
                    );
                    return Ok(channel);
                }
                Ok(Err(error)) => {
                    tracing::info!(event="quic_tcp_fallback", %error, "QUIC unavailable; trying encrypted TCP")
                }
                Err(_) => tracing::info!(
                    event = "quic_tcp_fallback",
                    "QUIC probe timed out; trying encrypted TCP"
                ),
            }
        }
        // 走了中继、又给了打洞配置：先试直连。
        // 成功就用同一个 UDP 套接字直接建 QUIC，媒体不再经过中继；
        // 失败只 warn 一句然后照常重连中继——打洞是优化，不是前提。
        if !force_relay {
            if let (Some(relay), Some(punch)) = (&cfg.relay, &cfg.punch) {
                // dev 用调用方注入的安装级稳定标识：同一设备的两条会话必须同 dev，否则拦不住「中继把自己和自己配到一起」（两个会话伪直连）。
                let opts = hrafnspan_relay::SymPunchOptions {
                    dev: cfg.punch_dev.clone(),
                    public_only: cfg.punch_only,
                    ..Default::default()
                };
                // 退避闸：上次失败还没到点就**先连中继**，别让每一轮重连都朝对端
                // NAT 打一发。跳过打洞只影响「能不能走直连」，不影响连得上。
                let now = std::time::Instant::now();
                let wait = PUNCH_NOT_BEFORE
                    .lock()
                    .ok()
                    .and_then(|g| *g)
                    .map(|at| at.saturating_duration_since(now))
                    .filter(|d| !d.is_zero());
                if let Some(wait) = wait {
                    if cfg.punch_only {
                        return Err(ClientError::NoRoute(format!(
                            "公网打洞退避中，约 {} 秒后重试",
                            wait.as_secs().max(1)
                        )));
                    }
                    tracing::info!(
                        event = "punch_backoff_skip",
                        wait_ms = wait.as_millis() as u64,
                        fails = PUNCH_FAILS.load(std::sync::atomic::Ordering::Relaxed),
                        "打洞仍在退避窗口内：本次先走中继"
                    );
                } else {
                    // 打洞本身就是"建立连接"这一步：成功就换到 QUIC 直连，失败回中继。
                    report(SessionStage::Tcp);
                    match punch
                        .attempt_sym(
                            &relay.addr,
                            hrafnspan_relay::Role::Client,
                            &relay.room,
                            &opts,
                        )
                        .await
                    {
                        Ok(punched) => {
                            // 成功即清零：下次断线该立刻再试，而不是继承旧的退避。
                            PUNCH_FAILS.store(0, std::sync::atomic::Ordering::Relaxed);
                            if let Ok(mut g) = PUNCH_NOT_BEFORE.lock() {
                                *g = None;
                            }
                            tracing::info!(
                                event = "punch_ok",
                                peer = %punched.peer,
                                relay = %relay.addr,
                                "打洞成功：媒体改走 QUIC 直连，中继仅用于引导"
                            );
                            let endpoint = hrafnspan_quic::client_endpoint_on(punched.socket)
                                .map_err(|e| ClientError::Quic(e.to_string()))?;
                            return Self::quic_session(
                                cfg,
                                endpoint,
                                punched.peer,
                                "punch",
                                None,
                                report,
                            )
                            .await;
                        }
                        Err(e) => {
                            let fails = PUNCH_FAILS
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                .saturating_add(1);
                            let delay = punch_backoff_delay(fails);
                            if let Ok(mut g) = PUNCH_NOT_BEFORE.lock() {
                                *g = Some(std::time::Instant::now() + delay);
                            }
                            if cfg.punch_only {
                                return Err(ClientError::NoRoute(format!("公网打洞失败：{e}")));
                            }
                            tracing::warn!(
                                event = "punch_failed",
                                error = %e,
                                attempt = fails,
                                retry_in_ms = delay.as_millis() as u64,
                                "打洞失败，回退中继；按指数退避稍后再试（不放弃直连）"
                            );
                        }
                    }
                }
            }
        } else if cfg.relay.is_some() {
            tracing::info!(
                event = "force_relay",
                "换腿：本次强制走中继，跳过打洞（直连留到会话稳定后再试）"
            );
        }
        let (conn, peer_ip) = Self::open_tcp(cfg, report).await?;
        Ok(OpenedChannel {
            conn,
            peer_ip,
            quic: None,
            endpoint: None,
            // 有中继配置还走到这里，说明这次是绕中继；没有中继就是直连 TCP。
            route: if cfg.relay.is_some() {
                "relay"
            } else {
                "direct"
            },
        })
    }

    /// QUIC 通道：握手在 QUIC 内部完成，随后开一条双向流承载控制消息。
    ///
    /// 与 TCP 版本共用同一套指纹文件格式与 TOFU 语义；区别是 QUIC 没有明文回退——必须协商 TLS 1.3。
    async fn open_quic(
        cfg: &ClientConfig,
        report: &(dyn Fn(SessionStage) + Sync),
    ) -> Result<OpenedChannel, ClientError> {
        report(SessionStage::Resolving);
        let addr = Self::resolve(&cfg.connect).await?;
        let endpoint =
            hrafnspan_quic::client_endpoint().map_err(|e| ClientError::Quic(e.to_string()))?;
        Self::quic_session(cfg, endpoint, addr, "direct", None, report).await
    }

    /// 在给定端点上完成 QUIC 握手、指纹固定与控制流开启；直连与打洞共用，区别只在端点来源和目标地址。
    async fn quic_session(
        cfg: &ClientConfig,
        endpoint: hrafnspan_quic::quinn::Endpoint,
        addr: std::net::SocketAddr,
        route: &'static str,
        certificate: Option<[u8; 32]>,
        report: &(dyn Fn(SessionStage) + Sync),
    ) -> Result<OpenedChannel, ClientError> {
        // QUIC 的 TLS 1.3 握手在 quinn::connect 内部完成，报不出更细的粒度，
        // 所以 tcp 与 tls 合并成一步：界面显示"正在建立连接"即可。
        report(SessionStage::Tcp);
        let pin_path = Self::pin_path(cfg);
        let pinned = certificate
            .or_else(|| cfg.trusted_peer.as_ref().map(|peer| peer.certificate))
            .or_else(|| pin_path.as_deref().and_then(Self::load_pin));
        let (qcfg, recorder) = hrafnspan_quic::client_config_with(pinned, cfg.cc)
            .map_err(|e| ClientError::Quic(e.to_string()))?;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            hrafnspan_quic::connect(&endpoint, &qcfg, addr, hrafnspan_tls::SERVER_NAME),
        )
        .await;
        let conn = match outcome {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                let mut reason = e.to_string();
                // 与 TCP 路径保持同样的排障体验：把本端记着的指纹打出来。
                if let Some(fp) = pinned {
                    reason.push_str(&format!("（本端固定指纹 pin={}）", fingerprint_short(&fp)));
                }
                return Err(ClientError::Quic(reason));
            }
            Err(_) => return Err(ClientError::Quic("QUIC 握手超时".to_string())),
        };

        if pinned.is_none() {
            if let (Some(fp), Some(path)) = (recorder.observed(), pin_path.as_deref()) {
                match Self::save_pin(path, &fp) {
                    Ok(()) => tracing::info!(
                        fingerprint = %fingerprint_short(&fp),
                        transport = "quic",
                        "首次信任：已固定被控端 QUIC 证书指纹"
                    ),
                    Err(e) => tracing::warn!(error = %e, "指纹落盘失败，下次连接仍需重新确认"),
                }
            }
        }

        let ctrl = hrafnspan_quic::open_control(&conn)
            .await
            .map_err(|e| ClientError::Quic(e.to_string()))?;
        // 端点句柄要留到会话里：换网时只有它能 rebind 到新套接字（连接本身不暴露端点）。
        Ok(OpenedChannel {
            conn: ctrl,
            peer_ip: Some(conn.remote_address().ip()),
            quic: Some(conn),
            endpoint: Some(endpoint),
            route,
        })
    }

    /// 把 host:port 解析成 SocketAddr。QUIC 的 connect 只吃解析后的地址。
    async fn resolve(addr: &str) -> Result<std::net::SocketAddr, ClientError> {
        if let Ok(a) = addr.parse() {
            return Ok(a);
        }
        tokio::net::lookup_host(addr)
            .await
            .map_err(|e| ClientError::Quic(e.to_string()))?
            .next()
            .ok_or_else(|| ClientError::Quic(format!("地址无法解析: {addr}")))
    }

    /// TCP 通道（可叠加 TLS）。
    ///
    /// 有中继时先连中继、发 hello 进入字节管道，后面与直连完全一样：中继不解密，指纹固定这条防线在两条路径上等价。
    async fn open_tcp(
        cfg: &ClientConfig,
        report: &(dyn Fn(SessionStage) + Sync),
    ) -> Result<(Connection<BoxedStream>, Option<std::net::IpAddr>), ClientError> {
        report(SessionStage::Tcp);
        let tcp = match &cfg.relay {
            Some(relay) => hrafnspan_relay::connect_with_token(
                &relay.addr,
                hrafnspan_relay::Role::Client,
                &relay.room,
                relay.token.as_deref().map(str::as_bytes),
            )
            .await
            .map_err(|e| ClientError::Relay(e.to_string()))?,
            None => hrafnspan_transport::connect_tcp(&cfg.connect).await?,
        };
        // A relay's address must never be presented as the controlled device's IP.
        let peer_ip = if cfg.relay.is_none() {
            tcp.peer_addr().ok().map(|a| a.ip())
        } else {
            None
        };
        if cfg.tls == TlsMode::Off {
            return Ok((
                Connection::from_stream(Box::new(tcp) as BoxedStream),
                peer_ip,
            ));
        }

        report(SessionStage::Tls);
        let pin_path = Self::pin_path(cfg);
        let pinned = cfg
            .trusted_peer
            .as_ref()
            .map(|peer| peer.certificate)
            .or_else(|| pin_path.as_deref().and_then(Self::load_pin));
        let (tls_cfg, recorder) = hrafnspan_tls::client_config(pinned)?;
        let outcome = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            hrafnspan_tls::connect(tcp, tls_cfg),
        )
        .await;

        match outcome {
            Ok(Ok(stream)) => {
                if pinned.is_none() {
                    if let (Some(fp), Some(path)) = (recorder.observed(), pin_path.as_deref()) {
                        match Self::save_pin(path, &fp) {
                            Ok(()) => tracing::info!(
                                fingerprint = %fingerprint_short(&fp),
                                "首次信任：已固定被控端 TLS 证书指纹"
                            ),
                            Err(e) => {
                                tracing::warn!(error = %e, "指纹落盘失败，下次连接仍需重新确认")
                            }
                        }
                    }
                }
                Ok((
                    Connection::from_stream(Box::new(stream) as BoxedStream),
                    peer_ip,
                ))
            }
            other => {
                let mut reason = match other {
                    Ok(Err(e)) => e.to_string(),
                    _ => "TLS 握手超时".to_string(),
                };
                // 指纹不符是最常见的"证书换了"场景，把本端记着的指纹打出来，
                // 用户才能判断是重装了对端、还是地址换了机器（而不是只看到一句握手失败）。
                if let Some(fp) = pinned {
                    reason.push_str(&format!("（本端固定指纹 pin={}）", fingerprint_short(&fp)));
                }
                if cfg.tls == TlsMode::Require || pinned.is_some() || cfg.relay.is_some() {
                    return Err(ClientError::Tls(reason));
                }
                tracing::warn!(
                    error = %reason,
                    "TLS 握手失败，退回明文（尚未固定指纹；跨网使用请改用 --tls on）"
                );
                let tcp = hrafnspan_transport::connect_tcp(&cfg.connect).await?;
                let peer_ip = tcp.peer_addr().ok().map(|a| a.ip());
                Ok((
                    Connection::from_stream(Box::new(tcp) as BoxedStream),
                    peer_ip,
                ))
            }
        }
    }

    /// 指纹文件名：把地址里的非法字符换成下划线，避免路径穿越。
    ///
    /// 走中继时要把房间名也编进去：同一中继上不同房间是不同主机，只按中继地址存会让 A 房的证书被用来校验 B 房。
    fn pin_path(cfg: &ClientConfig) -> Option<PathBuf> {
        let dir = cfg.pin_dir.as_ref()?;
        let source = match &cfg.relay {
            Some(relay) => format!("relay-{}-{}", relay.addr, relay.room),
            None => cfg
                .connect
                .strip_prefix("session://")
                .unwrap_or(&cfg.connect)
                .to_string(),
        };
        let key: String = source
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        Some(dir.join(format!("{key}.pin")))
    }

    fn load_pin(path: &Path) -> Option<[u8; 32]> {
        let text = std::fs::read_to_string(path).ok()?;
        parse_hex32(text.trim())
    }

    /// 取出上次访问原地址时已固定的证书，供同一设备换地址后使用。
    pub fn saved_certificate(cfg: &ClientConfig) -> Option<[u8; 32]> {
        Self::pin_path(cfg).as_deref().and_then(Self::load_pin)
    }

    fn save_pin(path: &Path, fp: &[u8; 32]) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, hex32(fp))
    }

    /// 建立连接并完成握手 + 请求推流（使用默认解码器）。
    pub async fn connect(cfg: &ClientConfig) -> Result<Self, ClientError> {
        Self::connect_full(cfg, None, None, false).await
    }

    /// Revoke an existing pinned pairing without starting media or choosing a
    /// Windows user session. Never creates an identity or performs first pairing.
    pub async fn revoke_saved_pairing(cfg: &ClientConfig) -> Result<(), ClientError> {
        windows_sessions::revoke_saved(cfg).await
    }

    /// 建立连接，允许注入解码器工厂。
    pub async fn connect_with(
        cfg: &ClientConfig,
        factory: Option<DecoderFactory>,
    ) -> Result<Self, ClientError> {
        Self::connect_full(cfg, factory, None, false).await
    }

    /// 建立连接，并尝试接上上一段会话留下的解码器。
    ///
    /// 只对「同一台被控端、同样尺寸、同样编码」的断线重连有意义：省一次解码器初始化与那几百毫秒黑屏。
    pub async fn connect_with_decoder(
        cfg: &ClientConfig,
        slot: &DecoderSlot,
    ) -> Result<Self, ClientError> {
        Self::connect_full(cfg, None, Some(slot.clone()), false).await
    }

    pub async fn connect_account_udp(
        cfg: &ClientConfig,
        socket: std::net::UdpSocket,
        peer: std::net::SocketAddr,
        certificate: [u8; 32],
        expected_key: [u8; 32],
        slot: Option<&DecoderSlot>,
        factory: Option<DecoderFactory>,
    ) -> Result<Self, ClientError> {
        let mut cfg = cfg.clone();
        cfg.connect = peer.to_string();
        cfg.transport = Transport::Quic;
        cfg.relay = None;
        cfg.punch = None;
        cfg.punch_only = false;
        cfg.pin_dir = None;
        let socket = hrafnspan_punch::handoff_socket(socket)
            .map_err(|error| ClientError::Quic(error.to_string()))?;
        let endpoint = hrafnspan_quic::client_endpoint_on(socket)
            .map_err(|error| ClientError::Quic(error.to_string()))?;
        let mut client = Self::connect_full_on(
            &cfg,
            factory,
            slot.cloned(),
            false,
            Some((endpoint, peer, Some(certificate))),
            Some(expected_key),
        )
        .await?;
        client.set_direct_relink_enabled(false);
        Ok(client)
    }

    pub async fn connect_account_tcp(
        cfg: &ClientConfig,
        expected_key: [u8; 32],
        factory: DecoderFactory,
    ) -> Result<Self, ClientError> {
        let mut cfg = cfg.clone();
        cfg.transport = Transport::Tcp;
        cfg.tls = TlsMode::Require;
        cfg.relay = None;
        cfg.punch = None;
        Self::connect_full_on(&cfg, Some(factory), None, false, None, Some(expected_key)).await
    }

    async fn connect_full(
        cfg: &ClientConfig,
        factory: Option<DecoderFactory>,
        decoder_slot: Option<DecoderSlot>,
        // 换腿专用：有中继就只走中继、跳过打洞。换腿要的是"一定连得上"，
        // 这时候再去赌一次打洞只会把 2 秒的中断拖成 10 秒。
        force_relay: bool,
    ) -> Result<Self, ClientError> {
        Self::connect_full_on(cfg, factory, decoder_slot, force_relay, None, None).await
    }

    async fn connect_full_on(
        cfg: &ClientConfig,
        factory: Option<DecoderFactory>,
        decoder_slot: Option<DecoderSlot>,
        force_relay: bool,
        punched: Option<(
            hrafnspan_quic::quinn::Endpoint,
            std::net::SocketAddr,
            Option<[u8; 32]>,
        )>,
        account_key: Option<[u8; 32]>,
    ) -> Result<Self, ClientError> {
        if let Some(address) = cfg.connect.strip_prefix("session://") {
            let mut normalized = cfg.clone();
            normalized.connect = address.to_string();
            normalized.session_broker = true;
            normalized.tls = TlsMode::Require;
            return Box::pin(Self::connect_full_on(
                &normalized,
                factory,
                decoder_slot,
                force_relay,
                punched,
                account_key,
            ))
            .await;
        }
        if cfg.session_broker
            && (cfg.transport != Transport::Tcp
                || cfg.tls != TlsMode::Require
                || cfg.punch.is_some())
        {
            return Err(ClientError::Protocol(
                "Windows 会话代理当前要求 TCP、强制 TLS，且不能开启 UDP 换路".into(),
            ));
        }
        if cfg.trusted_peer.is_some() && cfg.transport == Transport::Tcp && cfg.tls == TlsMode::Off
        {
            return Err(ClientError::Auth(
                "使用已配对设备身份连接时必须启用 TLS".into(),
            ));
        }
        // 阶段上报：连接过程在 Client 建好之前就发生，只能靠回调把进度推出去。
        // 每一步都同时落日志（event = session_state），离线排查时日志就是时间线。
        let session_started = std::time::Instant::now();
        let report = |stage: SessionStage| {
            let state = SessionState::new(stage, session_started.elapsed().as_millis() as u64);
            if let Some(hook) = &cfg.state_hook {
                hook.call(state);
            }
            tracing::info!(
                event = "session_state",
                stage = stage.as_str(),
                detail = stage.detail(),
                elapsed_ms = state.elapsed_ms,
                "会话阶段"
            );
        };
        report(SessionStage::Resolving);
        let OpenedChannel {
            mut conn,
            peer_ip,
            quic: quic_conn,
            endpoint,
            route,
        } = match punched {
            Some((endpoint, peer, certificate)) => {
                Self::quic_session(cfg, endpoint, peer, "punch", certificate, &report).await?
            }
            None => Self::open_channel(cfg, &report, force_relay).await?,
        };
        // 只有回环两端才共用同一个时钟：跨机时 capture_ts 与本机会话时钟没有共同起点，
        // 相减之后剩下的只是"相对最小延迟的排队量"，日志里必须标注为参考值。
        let same_host = cfg.relay.is_none() && is_loopback_addr(&cfg.connect);

        report(SessionStage::Handshake);

        // 身份先准备好：Hello 里要带 client_id 与公钥，被控端据此决定走免码还是配对。
        let identity = match &cfg.identity_path {
            Some(path) => auth::load_or_create_identity(path)?,
            None => ClientIdentity::generate(),
        };
        let hello = Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: cfg.client_name.clone(),
            client_id: identity.client_id().to_vec(),
            client_pubkey: identity.public_key().to_vec(),
            // 剪贴板是可选能力：关闭时不声明，被控端就不会发；关键帧请求总是声明（只解决丢帧花屏，无副作用，不必给开关）。
            caps: (if cfg.clipboard {
                CAP_CLIPBOARD | CAP_CLIPBOARD_IMAGE | CAP_CLIPBOARD_FILES
            } else {
                0
            })
                // 声明"我读得懂最终落盘路径"：被控端据此才会在 FileFinish 之后回报真实名字。
                // 它不影响接收方向，所以与 recv_dir 无关。
                | CAP_FILE_WRITTEN
                // 声明"我会发/看懂拉取请求"。被控端是否真的允许拉取由它自己的开关决定，
                // 所以这里声明本身没有副作用。
                | CAP_PULL
                | CAP_KEYFRAME_REQUEST
                | CAP_BITRATE_CONTROL
                // 编码耗时是纯观测数据：声明了对方才会每秒回一条 EncoderStats。
                | CAP_ENCODER_STATS
                | hrafnspan_proto::CAP_MANAGEMENT
                | hrafnspan_proto::CAP_STREAM_SETTINGS
                // FEC 强度也由控制端决定：只有接收侧数得到真实丢包。
                | CAP_FEC_CONTROL
        | CAP_KICK
                // 动画光标：声明"我能本地按时间循环播放整套帧"。
                // 被控端据此才发 49 号消息；不声明时它只发静态第 0 帧。
                | CAP_CURSOR_ANIM
                // 帧率同样是控制端的旋钮：它知道当前画面在动还是静止。
                | CAP_FPS_CONTROL
                // 语音要用户显式开启（麦克风有隐私含义），关闭时不声明。
                | (if cfg.voice { CAP_VOICE } else { 0 })
                // 重传也总是声明：对端不支持就退化成只靠关键帧，没有副作用。
                | CAP_RETRANSMIT
                // 显示模式：声明"我看得懂结果"，是否真的能改由被控端决定。
                | CAP_DISPLAY_MODE
                // 模式表（每块屏有哪些分辨率）：单独一位是因为老控制端收到不认识的消息会直接断开，
                // 声明了被控端才会主动推；不声明也能靠 DisplayModesRequest 现问，这里只是省一次往返。
                | CAP_DISPLAY_MODES
                // 只收不发的机器也要声明：不然对端根本不会推文件过来。
                // 目录能力跟着一起声明：能收就两种都能收。
                | (if cfg.recv_dir.is_some() {
                    CAP_FILE_TRANSFER | CAP_FILE_TREE
                } else {
                    0
                })
                // 收不收崩溃报告由控制端决定：公共机可以明确拒绝。
                | (if cfg.crash_reports {
                    CAP_CRASH_REPORT
                } else {
                    0
                })
                // 触摸与笔：声明「我能发」而不是「我要发」，被控端也建起注入器（HelloAck 能力位）才会真的用上；不碰屏幕就没有流量。
                | CAP_TOUCH
                | CAP_PEN,
        };
        let (ack, selected_windows_session) = if cfg.session_broker {
            let (ack, selected) =
                windows_sessions::handoff(&mut conn, cfg, &identity, &hello).await?;
            (ack, Some(selected))
        } else {
            conn.send(&Message::Hello(hello)).await?;
            (
                Self::handshake(&mut conn, &identity, cfg.pair_code.as_deref()).await?,
                None,
            )
        };
        if let Some(key) = account_key {
            if ack.device_pubkey.as_slice() != key || ack.caps & CAP_NO_AUTH != 0 {
                return Err(ClientError::Auth("对端公钥与账号记录不一致".into()));
            }
        }
        if let Some(peer) = &cfg.trusted_peer {
            if ack.device_id.as_slice() != peer.device_id || ack.caps & CAP_NO_AUTH != 0 {
                return Err(ClientError::Auth("对端身份与已配对设备不符".into()));
            }
            // Preserve the invitation's verified pin for later address-based
            // reconnects. Commit only after application authentication succeeds.
            if let Some(path) = Self::pin_path(cfg) {
                if let Err(error) = Self::save_pin(&path, &peer.certificate) {
                    warn!(%error, "已验证的证书固定值保存失败");
                }
            }
        }

        // H.265 必须双向确认：能力位由被控端在 HelloAck 里声明；缺位时硬发 2 号会让老被控端 from_u8(2) 返回 None（协议错误），会话当场断。
        // 这里回落 H.264 并留下 codec_fallback 日志，供外壳/脚本对账。
        let codec = if cfg.codec == CodecId::H265AnnexB {
            if ack.caps & CAP_CODEC_HEVC == 0 {
                warn!(
                    event = "codec_fallback",
                    requested = "h265",
                    fallback = "h264",
                    reason = "peer_does_not_advertise_hevc",
                    "被控端不支持 H.265，已回落到 H.264"
                );
                CodecId::H264AnnexB
            } else if factory.is_none() && !hrafnspan_codec::decoder_supported(CodecId::H265AnnexB)
            {
                // 被控端能编 HEVC，但控制端还没有 HEVC 解码器：必须回落，否则 StartStream 后建解码器直接报 Unimplemented。
                warn!(
                    event = "codec_fallback",
                    requested = "h265",
                    fallback = "h264",
                    reason = "local_hevc_decoder_unavailable",
                    "本机还没有 H.265 解码器，已回落到 H.264"
                );
                CodecId::H264AnnexB
            } else {
                cfg.codec
            }
        } else {
            cfg.codec
        };

        // 参数校验集中在出口：任何调用方给的离谱码率都在这里被夹住，
        // 而不是等到 StartStream 被对端判非法、会话直接断掉。
        let max_kbps = sanitize_kbps(cfg.max_kbps);
        if max_kbps != cfg.max_kbps {
            warn!(
                event = "bitrate_clamped",
                requested = cfg.max_kbps,
                applied = max_kbps,
                "请求的码率超出支持范围，已夹到合法区间"
            );
        }
        report(SessionStage::StartStream);
        conn.send(&Message::StartStream(StartStream {
            codec,
            fps: cfg.fps,
            max_kbps,
        }))
        .await?;
        if ack.caps & hrafnspan_proto::CAP_SESSION_NOTICE != 0 {
            conn.send(&Message::Notice(hrafnspan_proto::Notice::new(
                hrafnspan_proto::NoticeLevel::Info,
                hrafnspan_proto::NoticeCode::Generic,
                hrafnspan_proto::VIDEO_IDLE_OPT_IN,
            )))
            .await?;
        }

        let dec_cfg = DecoderConfig {
            width: u32::from(ack.width),
            height: u32::from(ack.height),
            fps: cfg.fps,
            bitrate_kbps: max_kbps,
        };
        // 解码器必须按「实际协商后的 codec」建，而不是按用户请求的 cfg.codec：H.265 已回落成 H.264 时，
        // 按请求值会去建 HEVC 解码器（当前返回 Unimplemented），回落就变成「发对了格式、自己却建不起解码器」。
        let (decoder, decoder_name, resumed) = match decoder_slot
            .as_ref()
            .and_then(|s| s.take_match(codec, dec_cfg))
        {
            Some(carried) => (carried.decoder, carried.name, true),
            None => {
                let dec = match factory.as_ref() {
                    Some(f) => f(dec_cfg)?,
                    None => create_decoder_with(codec, dec_cfg, cfg.decoder)?,
                };
                let name = dec.name();
                (dec, name, false)
            }
        };
        // 关键帧请求必须放在解码器建好**之后**，不能放在 StartStream 后面。
        // 解码器初始化同步阻塞（4K 硬解几百毫秒），这段时间接收循环一次都不会被 poll；请求一发出，被控端马上把 IDR 连同后续 P 帧整段推来，
        // 4K 首帧几十~几百 KB 分片正好在这个空窗里打满 UDP 接收缓冲，丢一片就是丢一整帧。
        // 这与会话中「按缺口触发的 500 ms 限频」无关，仍是会话起点的一次性请求。
        if ack.caps & CAP_KEYFRAME_REQUEST != 0 {
            conn.send(&Message::RequestKeyframe).await?;
            tracing::info!(event = "keyframe_on_connect", "解码器就绪后请求关键帧");
        }

        if resumed {
            tracing::info!(
                event = "decoder_resumed",
                decoder = decoder_name,
                width = ack.width,
                height = ack.height,
                "重连接上上一段会话的解码器，未重新初始化"
            );
        }

        // codec 是**协商后的**编码（H.265 可能因对端能力位缺失或本机建不起解码器
        // 而回落），验收脚本与外壳都按这一行对账，必须打出来。
        tracing::info!(
            server = %ack.server_name,
            device_name = %ack.device_name,
            session = ack.session_id,
            width = ack.width,
            height = ack.height,
            codec = match codec {
                CodecId::RawBgra => "raw",
                CodecId::H264AnnexB => "h264",
                CodecId::H265AnnexB => "h265",
            },
            decoder = decoder_name,
            route,
            // leg 是给验收脚本 grep 的字段（route 是内部叫法，含义相同）：
            // 会话建立这一行必须能直接读出"现在走的是不是中继"。
            leg = route,
            "会话已建立"
        );

        let (reader, writer) = conn.split();
        let writer = PriorityWriter::new(writer);
        let input_writer = Arc::new(std::sync::Mutex::new(writer.clone()));
        Ok(Self {
            selected_windows_session,
            broker_identity: cfg.session_broker.then_some(identity),
            pending_management: std::collections::VecDeque::new(),
            reader: ReceivePump::new(reader),
            writer,
            input_writer,
            decoder: Some(decoder),
            decoder_factory: factory,
            decoder_name,
            decoder_slot,
            decoder_resumed: resumed,
            dec_cfg,
            codec, // Retain the negotiated codec for resize, recovery and decoder reuse.
            decoder_backend: cfg.decoder,
            reassembler: Reassembler::new(),
            datagram_seq: 0,
            drop_datagram_every: cfg.simulate_datagram_loss,
            // 回环才共用同一个时钟，跨机时延迟分段的"网络"一段只能当参考值。
            stats: {
                let mut st = ClientStats::new();
                st.set_same_host(same_host);
                st
            },
            peer_caps: ack.caps,
            peer_pubkey: ack.device_pubkey.clone(),
            peer_device_id: ack.device_id.clone(),
            peer_device_name: ack.device_name.clone(),
            peer_session_id: ack.session_id,
            peer_ip,
            quic: quic_conn,
            endpoint,
            recv: cfg.recv_dir.clone().map(hrafnspan_files::FileReceiver::new),
            recv_digest: None,
            recorder: None,
            audio_recorder: None,
            cursor_prev: None,
            cursor_cur: None,
            cursor_recorder: None,
            cursor_rec_shape: 0,
            cursor_rec_last: None,
            cursor_rec_last_shape: None,
            cursor_shape: None,
            cursor_shapes: std::collections::HashMap::new(),
            cursor_anim: None,
            outputs: Vec::new(),
            cursor_overlay: true,
            cursor_events: false,
            next_transfer_id: 1,
            written_paths: std::collections::HashMap::new(),
            want_keyframe: false,
            recovery_keyframe_requested: false,
            last_keyframe_request: None,
            // 第一次 Ping 推迟一个间隔：刚连上时的往返里混着握手与首个 IDR 的排队，那个数（可能到 200 ms）会把码率决策带偏。
            last_ping: Some(std::time::Instant::now()),
            ping_seq: 0,
            ping_sent: None,
            last_peer_activity: std::time::Instant::now(),
            direct_relink_enabled: true,
            last_frame_id: None,
            missing_frames: Vec::new(),
            last_retransmit: None,
            retransmit_enabled: true,
            hold_keyframe_until: None,
            order: std::collections::BTreeMap::new(),
            next_frame: None,
            hold_until: None,
            skipping: false,
            upload: None,
            upload_drop_after: None,
            upload_rate_kbps: None,
            remote_locked: false,
            last_notice: None,
            rate_next_slot: None,
            last_encode_us: 0,
            stream_settings: None,
            last_encode_frames: 0,
            state_hook: cfg.state_hook.clone(),
            session_started,
            state: SessionStage::StartStream,
            // 只有 Annex-B 码流有关键帧的概念。原始 BGRA 每帧都是完整的，
            // 按关键帧过滤会把整个 raw 会话饿死（一帧都进不来）。
            awaiting_first_idr: matches!(codec, CodecId::H264AnnexB | CodecId::H265AnnexB),
            frames_delivered: 0,
            route,
            last_input_at: Arc::new(std::sync::Mutex::new(None)),
            upload_yields: 0,
            cfg: cfg.clone(),
            last_arrival: Some(std::time::Instant::now()),
            video_idle: false,
            leg_switches: LegSwitchThrottle::default(),
            relay_since: if route == "relay" {
                Some(std::time::Instant::now())
            } else {
                None
            },
            relay_probe_after: None,
            probe_task: None,
            rtt_bad_since: None,
            direct_confirm_until: None,
            loss_win: Some((std::time::Instant::now(), 0, 0)),
        })
    }

    /// 握手：处理鉴权挑战与版本校验，返回 HelloAck。
    ///
    /// 循环而不是单次读取：被控端可能先发挑战、再发结果，最后才是 HelloAck。
    async fn handshake(
        conn: &mut Connection<BoxedStream>,
        identity: &ClientIdentity,
        pair_code: Option<&str>,
    ) -> Result<HelloAck, ClientError> {
        Self::handshake_version(conn, identity, pair_code, PROTOCOL_VERSION).await
    }

    async fn handshake_version(
        conn: &mut Connection<BoxedStream>,
        identity: &ClientIdentity,
        pair_code: Option<&str>,
        version: u16,
    ) -> Result<HelloAck, ClientError> {
        let mut pairing = false;
        loop {
            match conn.recv().await? {
                Message::AuthChallenge(challenge) => {
                    let response = auth::build_response(identity, &challenge, pair_code)?;
                    pairing = challenge.salt.is_some();
                    conn.send(&Message::AuthResponse(response)).await?;
                }
                Message::AuthResult(result) => {
                    if !result.ok {
                        let reason = if result.reason.is_empty() {
                            "被控端拒绝了本次连接".to_string()
                        } else {
                            result.reason
                        };
                        return Err(if pairing {
                            ClientError::PairCodeRejected(reason)
                        } else {
                            ClientError::Auth(reason)
                        });
                    }
                }
                Message::HelloAck(ack) => {
                    if ack.protocol_version != version {
                        return Err(ClientError::Protocol(format!(
                            "协议版本不匹配：本端 {version}，对端 {}",
                            ack.protocol_version
                        )));
                    }
                    if ack.caps & CAP_NO_AUTH != 0 {
                        tracing::warn!("被控端未启用鉴权（--no-auth），本次连接没有任何身份校验");
                    }
                    return Ok(ack);
                }
                Message::Bye => return Err(ClientError::Closed),
                other => {
                    return Err(ClientError::Protocol(format!(
                        "握手阶段收到意外消息：{other:?}"
                    )))
                }
            }
        }
    }

    /// 更新会话阶段并推给回调（同一阶段重复上报会被吞掉）。
    ///
    /// 只走回调、不进事件流：帧交付与阶段变化可能在同一拍发生，混进同一条队列会打乱「还没画帧」与「可以开始画」的先后。
    fn report_stage(&mut self, stage: SessionStage) {
        self.report_stage_note(stage, "");
    }

    /// 上报阶段，并允许补一句说明（换腿时"正在切换到中继"/"正在重连"）。
    fn report_stage_note(&mut self, stage: SessionStage, note: &'static str) {
        // 同阶段且没有新说明时才吞掉：换腿失败要能重复上报同一个 Restarting。
        if self.state == stage && note.is_empty() {
            return;
        }
        let state = SessionState::new(stage, self.session_started.elapsed().as_millis() as u64)
            .with_note(note);
        self.state = stage;
        if let Some(hook) = &self.state_hook {
            hook.call(state);
        }
        tracing::info!(
            event = "session_state",
            stage = stage.as_str(),
            detail = state.detail(),
            elapsed_ms = state.elapsed_ms,
            "会话阶段"
        );
    }

    /// 当前会话阶段（外壳/手机随时可读，不必等事件）。
    pub fn session_stage(&self) -> SessionStage {
        self.state
    }

    /// 媒体实际路径：`direct` / `punch`（打洞直连）/ `relay`（中继回退）；界面据此告诉用户「在绕路」，中继↔P2P 切换也以它为初值。
    pub fn route(&self) -> &'static str {
        self.route
    }

    /// Actual direct media peer. A relay cannot reveal the host's public IP.
    pub fn peer_ip(&self) -> Option<std::net::IpAddr> {
        if self.route == "relay" {
            return None;
        }
        self.quic
            .as_ref()
            .map(|connection| connection.remote_address().ip())
            .or(self.peer_ip)
    }

    pub fn connected_target(&self) -> String {
        self.quic
            .as_ref()
            .map(|connection| connection.remote_address().to_string())
            .unwrap_or_else(|| self.cfg.connect.clone())
    }

    /// 取下一个事件；连接结束时返回 ClientEvent::Closed。
    ///
    /// 传输层报错时先试换腿（中继↔直连），换腿成功就把这次错误吞掉继续取事件——用户看到的是一小段冻帧，而不是「会话已断开」。
    pub async fn next_event(&mut self) -> Result<ClientEvent, ClientError> {
        if let Some(event) = self.pending_management.pop_front() {
            return Ok(event);
        }
        match self.next_event_inner().await {
            Err(e) if is_leg_failure(&e) && self.can_relink() => {
                tracing::warn!(
                    event = "transport_error",
                    error = %e,
                    route = self.route,
                    "传输层报错，先试换腿再决定要不要放弃会话"
                );
                match self.failover(LegSwitchReason::TransportFailed).await {
                    Ok(()) => self.next_event_inner().await,
                    Err(e2) => Err(e2),
                }
            }
            other => other,
        }
    }

    /// 由会合层负责直连重试时，把中断交给调用方重新选择地址。
    pub fn set_direct_relink_enabled(&mut self, enabled: bool) {
        self.direct_relink_enabled = enabled;
    }

    /// 会话建好后再设置换腿用的中继：短期 token 只有拿到 session.id 后才能签发，
    /// 所以在首次连接前拿不到它。
    pub fn set_relay_fallback(&mut self, endpoint: Option<RelayEndpoint>) {
        self.cfg.relay_fallback = endpoint;
    }

    fn can_relink(&self) -> bool {
        if self.upload.is_some()
            || self
                .recv
                .as_ref()
                .is_some_and(|rx| rx.active_progress().is_some())
        {
            return false;
        }

        !self.cfg.punch_only
            && (self.direct_relink_enabled
                || self.cfg.relay.is_some()
                || self.cfg.relay_fallback.is_some())
    }

    /// 距上次收到对端数据的时间，包括静止画面期间的心跳应答。
    pub fn peer_idle_for(&self) -> std::time::Duration {
        self.last_peer_activity.elapsed()
    }

    /// 真正的事件循环（健康检查与换腿也在这里醒来）。
    ///
    /// QUIC 下视频帧走 datagram、控制消息走可靠流，两条路径 select 合并，交给上层的事件序列与 TCP 模式完全一致。
    async fn next_event_inner(&mut self) -> Result<ClientEvent, ClientError> {
        loop {
            // 重排队列里可能已经有能交付的帧（比如补发刚到），先交付再等新数据。
            if let Some(ev) = self.deliver_ready() {
                return Ok(ev);
            }
            // 先试补发：补几帧的代价远小于要一个 IDR，补不到再退回关键帧。
            self.flush_retransmit().await;
            self.flush_keyframe_request().await;
            self.flush_ping().await;
            // 缺帧等待期间不能死等网络：到点就要醒过来跳过，否则画面会一直停。
            let hold = self
                .hold_until
                .map(|t| t.saturating_duration_since(std::time::Instant::now()))
                .filter(|d| !d.is_zero());

            // 先把两条来源统一成 Incoming，再在循环体外处理：
            // select! 的分支里同时借用 reader 与 self 会过不了借用检查。
            enum Incoming {
                Datagram(Vec<u8>),
                Message(Message),
            }
            // 上传进行中：除了等网络，还要定期醒来推进发送。
            // 没有这条分支时，画面静止（没有新帧到达）文件就发不动了。
            let upload_tick = self.upload.is_some();
            let incoming = match (self.quic.clone(), hold) {
                (Some(qc), Some(h)) => tokio::select! {
                    dg = hrafnspan_quic::recv_datagram(&qc) => {
                        Incoming::Datagram(dg.map_err(|e| ClientError::Quic(e.to_string()))?)
                    }
                    msg = self.reader.recv() => Incoming::Message(msg?),
                    _ = tokio::time::sleep(h) => continue,
                    _ = tokio::time::sleep(HEALTH_TICK) => {
                        self.service_health().await;
                        continue;
                    }
                    _ = tokio::time::sleep(UPLOAD_TICK), if upload_tick => {
                        self.pump_upload().await?;
                        continue;
                    }
                },
                (Some(qc), None) => tokio::select! {
                    dg = hrafnspan_quic::recv_datagram(&qc) => {
                        Incoming::Datagram(dg.map_err(|e| ClientError::Quic(e.to_string()))?)
                    }
                    msg = self.reader.recv() => Incoming::Message(msg?),
                    _ = tokio::time::sleep(HEALTH_TICK) => {
                        self.service_health().await;
                        continue;
                    }
                    _ = tokio::time::sleep(UPLOAD_TICK), if upload_tick => {
                        self.pump_upload().await?;
                        continue;
                    }
                },
                (None, Some(h)) => tokio::select! {
                    msg = self.reader.recv() => Incoming::Message(msg?),
                    _ = tokio::time::sleep(h) => continue,
                    _ = tokio::time::sleep(HEALTH_TICK) => {
                        self.service_health().await;
                        continue;
                    }
                    _ = tokio::time::sleep(UPLOAD_TICK), if upload_tick => {
                        self.pump_upload().await?;
                        continue;
                    }
                },
                (None, None) => {
                    if upload_tick {
                        tokio::select! {
                            msg = self.reader.recv() => Incoming::Message(msg?),
                            _ = tokio::time::sleep(HEALTH_TICK) => {
                                self.service_health().await;
                                continue;
                            }
                            _ = tokio::time::sleep(UPLOAD_TICK) => {
                                self.pump_upload().await?;
                                continue;
                            }
                        }
                    } else {
                        tokio::select! {
                            msg = self.reader.recv() => Incoming::Message(msg?),
                            _ = tokio::time::sleep(HEALTH_TICK) => {
                                self.service_health().await;
                                continue;
                            }
                        }
                    }
                }
            };

            self.last_peer_activity = std::time::Instant::now();
            let msg = match incoming {
                Incoming::Datagram(bytes) => {
                    if self.drop_datagram_every > 0 {
                        self.datagram_seq += 1;
                        if self
                            .datagram_seq
                            .is_multiple_of(self.drop_datagram_every as u64)
                        {
                            continue;
                        }
                    }
                    if let Some(ev) = self.take_frame(&bytes)? {
                        return Ok(ev);
                    }
                    continue;
                }
                Incoming::Message(m) => m,
            };
            match msg {
                Message::Video(payload) => {
                    if let Some(ev) = self.take_frame(&payload)? {
                        return Ok(ev);
                    }
                    continue;
                }
                Message::Stats(s) => return Ok(ClientEvent::AgentStats(s)),
                Message::Notice(n) => {
                    use hrafnspan_proto::NoticeCode;
                    match n.code {
                        NoticeCode::VideoIdle => {
                            self.video_idle = self.last_frame_id.is_some();
                            continue;
                        }
                        NoticeCode::VideoActive => {
                            self.video_idle = false;
                            self.last_arrival = Some(std::time::Instant::now());
                            continue;
                        }
                        NoticeCode::CaptureUnavailable => self.video_idle = false,
                        _ => {}
                    }
                    // CaptureResumed 表示画面又动了：把上一条"画面停了"的解释撤掉，
                    // 否则界面会一直挂着一条已经不成立的提示。
                    self.last_notice = if n.code == hrafnspan_proto::NoticeCode::CaptureResumed {
                        None
                    } else {
                        Some(n.clone())
                    };
                    return Ok(ClientEvent::Notice(n));
                }
                Message::Ping(t) => {
                    self.writer.send(&Message::Pong(t)).await.ok();
                    return Ok(ClientEvent::Ping(t));
                }
                // 自己发的 Ping 回来了：序号必须对得上，否则是上一轮的超时回应，
                // 拿它算 RTT 会凭空得到一个很大的值并把码率压下去。
                Message::Pong(t) => {
                    if let Some(probe) = self.ping_sent {
                        if probe.seq == t {
                            let raw_us = probe.sent_at.elapsed().as_micros() as u64;
                            // Pong 与视频同一条有序字节流：晚读到往往是因为我们正在解码。
                            // 扣掉这段时间本机自己忙的部分，剩下的才是链路往返。
                            let busy_us = self.stats.busy_since(probe.busy_at_send);
                            let (rtt_us, local_us) = stats::split_rtt(busy_us, raw_us);
                            self.stats
                                .on_rtt_measured(rtt_us, raw_us, local_us, probe.tx_wait_us);
                            self.ping_sent = None;
                            tracing::debug!(
                                event = "rtt",
                                rtt_us,
                                raw_us,
                                local_us,
                                tx_wait_us = probe.tx_wait_us,
                                "往返时延（已扣除本地解码/呈现占用）"
                            );
                        }
                    }
                    continue;
                }
                // 被控端的编码耗时统计：纯观测数据，存起来给码率决策用，不产生事件。
                Message::CrashReport(r) => return Ok(ClientEvent::CrashReport(r)),
                Message::EncoderStats(s) => {
                    self.last_encode_us = s.encode_us_avg;
                    self.last_encode_frames = s.frames;
                    tracing::debug!(
                        frames = s.frames,
                        encode_us = s.encode_us_avg,
                        capture_us = s.capture_us_avg,
                        "编码耗时上报"
                    );
                    continue;
                }
                Message::Management(hrafnspan_proto::Management::Reply { id, result }) => {
                    return Ok(ClientEvent::Management { id, result });
                }
                Message::StreamSettings(report) => {
                    self.stream_settings = Some(report);
                    continue;
                }
                // 会话锁屏/解锁：记下来（外壳与状态行都要用），同时作为事件给上层。
                Message::SessionNotice(n) => {
                    self.remote_locked = n.locked;
                    if n.locked {
                        tracing::info!(
                            event = "remote_locked",
                            detail = %n.detail,
                            "被控端已锁屏，画面会冻结（采集无法读取安全桌面）"
                        );
                    } else {
                        tracing::info!(event = "remote_unlocked", "被控端已解锁");
                    }
                    return Ok(ClientEvent::SessionNotice(n));
                }
                // 被控端主动踢人：这是最终态，不是网络故障，交给上层决定不再重连。
                Message::Kicked(k) => {
                    tracing::info!(
                        retry_after_sec = k.retry_after_sec,
                        event = "kicked",
                        "被控端结束了本次会话（本机面板要求断开）"
                    );
                    return Ok(ClientEvent::Kicked(k));
                }
                // 光标位置/形状：只更新本地状态，不产生事件（每帧都要用，不该进事件流）。
                Message::CursorUpdate(c) => {
                    let now = std::time::Instant::now();
                    // 只在位置真的动了时才把当前采样降级为"前一采样"：
                    // 静止时反复刷新会让 dt 变得很小，外推系数被放大成抖动。
                    if let Some(((px, py), _, _)) = self.cursor_cur {
                        if (px, py) != (c.x, c.y) {
                            self.cursor_prev = self.cursor_cur.map(|(p, _, at)| (p, at));
                        }
                    }
                    let changed = self.cursor_cur.is_none_or(|(position, visible, _)| {
                        position != (c.x, c.y) || visible != c.visible
                    });
                    self.cursor_cur = Some(((c.x, c.y), c.visible, now));
                    self.record_cursor_sample(c.x, c.y, c.visible);
                    self.stats.on_cursor_update();
                    if self.cursor_events && changed {
                        return Ok(ClientEvent::CursorChanged);
                    }
                    continue;
                }
                Message::CursorShape(s) => {
                    tracing::debug!(
                        id = s.id,
                        width = s.width,
                        height = s.height,
                        "收到光标形状"
                    );
                    // 缓存一份：动画光标后面的 CursorAnim 只带 id，要能按 id 取像素。
                    self.cursor_shapes.insert(s.id, s.clone());
                    if self.cursor_shapes.len() > 128 {
                        self.cursor_shapes.clear();
                        self.cursor_shapes.insert(s.id, s.clone());
                    }
                    let belongs = self
                        .cursor_anim
                        .as_ref()
                        .is_some_and(|a| a.ids.contains(&s.id));
                    if !belongs {
                        if self.cursor_anim.is_some() {
                            // 收到不属于动画的静态形状 = 被控端切回了普通光标，停止循环。
                            tracing::debug!(id = s.id, "光标动画结束，切回静态形状");
                            self.cursor_anim = None;
                        }
                        self.cursor_rec_shape = s.id;
                        self.record_cursor_shape(&s);
                        self.cursor_shape = Some(s);
                        if self.cursor_events {
                            return Ok(ClientEvent::CursorChanged);
                        }
                    }
                    continue;
                }
                Message::CursorAnim(a) => {
                    let total_ms = a.total_ms();
                    if total_ms == 0 || a.ids.is_empty() {
                        tracing::debug!("收到空的动画光标，忽略");
                        continue;
                    }
                    // info 而不是 debug：这条事件很稀有（只在光标变成忙碌/工作时），
                    // 而排查"动画光标不转"时它就是第一现场证据。
                    tracing::info!(
                        frames = a.ids.len(),
                        total_ms,
                        "收到动画光标帧序列（本机按时间循环播放）"
                    );
                    let first = a
                        .ids
                        .first()
                        .and_then(|id| self.cursor_shapes.get(id))
                        .cloned();
                    let first_id = a.ids.first().copied();
                    self.cursor_anim = Some(CursorAnimState {
                        ids: a.ids,
                        durations_ms: a.durations_ms,
                        total_ms,
                        started: std::time::Instant::now(),
                    });
                    if let (Some(shape), Some(id)) = (first, first_id) {
                        self.cursor_shape = Some(shape);
                        self.cursor_rec_shape = id;
                    }
                    if self.cursor_events {
                        return Ok(ClientEvent::CursorChanged);
                    }
                    continue;
                }
                // 显示器列表：外壳要显示真实编号与分辨率，所以转成事件交出去
                // （不是 quietly 存下来——界面需要知道"现在可以填菜单了"）。
                Message::OutputList(l) => return Ok(ClientEvent::OutputList(l)),
                // 模式表与显示器列表分开返回：它会随切换输出/模式重复到达，
                // 界面拿它刷新分辨率下拉，而不是把它当"会话初始化完成"的信号。
                Message::DisplayModes(m) => return Ok(ClientEvent::DisplayModes(m)),
                Message::Clipboard(u) => return Ok(ClientEvent::Clipboard(u)),
                Message::ClipboardImage(img) => return Ok(ClientEvent::ClipboardImage(img)),
                Message::DisplayModeResult(r) => return Ok(ClientEvent::DisplayModeResult(r)),
                Message::FileWritten(f) => {
                    // 记下来：上传方要知道真实路径（可能被改名）才好写进对端剪贴板。
                    self.written_paths.insert(f.transfer_id, f.path.clone());
                    return Ok(ClientEvent::FileWritten(f));
                }
                Message::ClipboardFiles(c) => return Ok(ClientEvent::ClipboardFiles(c)),
                // 反向文件推送：被控端 → 控制端。消息格式与正向完全一致，
                // 只是角色互换：这里应答 FileAccept/FileResult，对端发块。
                Message::FileStart(s) => {
                    let reply = match self.recv.as_mut() {
                        Some(rx) => match rx.begin(s.transfer_id, &s.name, s.size, s.sha256) {
                            Ok((path, offset)) => {
                                tracing::info!(
                                    event = "file_recv_begin",
                                    transfer_id = s.transfer_id,
                                    name = %s.name,
                                    size = s.size,
                                    offset,
                                    path = %path.display(),
                                    "开始接收对端推送的文件"
                                );
                                self.writer
                                    .send(&Message::FileAccept(FileAccept::new(
                                        s.transfer_id,
                                        offset,
                                    )))
                                    .await
                                    .ok();
                                None
                            }
                            Err(e) => Some(FileResult {
                                transfer_id: s.transfer_id,
                                ok: false,
                                written: 0,
                                error: e.to_string(),
                            }),
                        },
                        None => Some(FileResult {
                            transfer_id: s.transfer_id,
                            ok: false,
                            written: 0,
                            error: "控制端未启用文件接收（--recv-dir）".into(),
                        }),
                    };
                    if let Some(r) = reply {
                        tracing::warn!(
                            event = "file_recv_rejected",
                            transfer_id = r.transfer_id,
                            error = %r.error,
                            "拒绝对端推送的文件"
                        );
                        self.writer.send(&Message::FileResult(r)).await.ok();
                    }
                    continue;
                }
                Message::FileStartTree(s) => {
                    let reply = match self.recv.as_mut() {
                        Some(rx) => {
                            match rx.begin_tree(s.transfer_id, &s.dir, &s.name, s.size, s.sha256) {
                                Ok((path, offset)) => {
                                    tracing::info!(
                                        event = "file_recv_begin_tree",
                                        transfer_id = s.transfer_id,
                                        dir = %s.dir,
                                        name = %s.name,
                                        offset,
                                        path = %path.display(),
                                        "开始接收对端推送的文件（带目录）"
                                    );
                                    self.writer
                                        .send(&Message::FileAccept(FileAccept::new(
                                            s.transfer_id,
                                            offset,
                                        )))
                                        .await
                                        .ok();
                                    None
                                }
                                Err(e) => Some(FileResult {
                                    transfer_id: s.transfer_id,
                                    ok: false,
                                    written: 0,
                                    error: e.to_string(),
                                }),
                            }
                        }
                        None => Some(FileResult {
                            transfer_id: s.transfer_id,
                            ok: false,
                            written: 0,
                            error: "控制端未启用文件接收（--recv-dir）".into(),
                        }),
                    };
                    if let Some(r) = reply {
                        tracing::warn!(
                            event = "file_recv_rejected",
                            transfer_id = r.transfer_id,
                            error = %r.error,
                            "拒绝对端推送的文件"
                        );
                        self.writer.send(&Message::FileResult(r)).await.ok();
                    }
                    continue;
                }
                Message::FileChunk(c) => {
                    let Some(rx) = self.recv.as_mut() else {
                        continue;
                    };
                    if let Err(e) = rx.write(c.transfer_id, &c.data) {
                        let written = rx.written();
                        rx.cancel(&e.to_string());
                        tracing::warn!(
                            event = "file_recv_write_failed",
                            transfer_id = c.transfer_id,
                            written,
                            error = %e,
                            "写入对端推送的文件失败，已中止"
                        );
                        self.writer
                            .send(&Message::FileResult(FileResult {
                                transfer_id: c.transfer_id,
                                ok: false,
                                written,
                                error: e.to_string(),
                            }))
                            .await
                            .ok();
                    }
                    continue;
                }
                Message::FileVerify(v) => {
                    if let Some(rx) = self.recv.as_ref() {
                        if rx.is_active() {
                            self.recv_digest = Some(v.sha256);
                        }
                    }
                    continue;
                }
                Message::FileFinish(f) => {
                    let Some(rx) = self.recv.as_mut() else {
                        continue;
                    };
                    let digest = self.recv_digest.take();
                    let (result, path) = match rx.finish(f.transfer_id, digest) {
                        Ok((path, written)) => (
                            FileResult {
                                transfer_id: f.transfer_id,
                                ok: true,
                                written,
                                error: String::new(),
                            },
                            path.display().to_string(),
                        ),
                        Err(e) => (
                            FileResult {
                                transfer_id: f.transfer_id,
                                ok: false,
                                written: rx.written(),
                                error: e.to_string(),
                            },
                            String::new(),
                        ),
                    };
                    tracing::info!(
                        event = "file_received",
                        path,
                        written = result.written,
                        ok = result.ok,
                        error = %result.error,
                        "对端推送的文件已处理完"
                    );
                    self.writer
                        .send(&Message::FileResult(result.clone()))
                        .await
                        .ok();
                    return Ok(ClientEvent::FileReceived {
                        transfer_id: result.transfer_id,
                        path,
                        written: result.written,
                        ok: result.ok,
                        error: result.error.clone(),
                    });
                }
                Message::PullPlan(p) => {
                    return Ok(ClientEvent::PullPlan(p));
                }
                Message::FileResult(r) => {
                    // 落盘结果：如果是我们自己的上传，收尾（覆盖成功与失败两种）。
                    if let Some(up) = self.upload.as_ref() {
                        if up.transfer_id == r.transfer_id {
                            self.upload = None;
                            if r.ok {
                                tracing::info!(
                                    event = "file_sent",
                                    transfer_id = r.transfer_id,
                                    written = r.written,
                                    "文件发送完成"
                                );
                            } else {
                                tracing::warn!(
                                    event = "file_send_failed",
                                    transfer_id = r.transfer_id,
                                    written = r.written,
                                    error = %r.error,
                                    "被控端拒绝或落盘失败"
                                );
                            }
                        }
                    }
                    return Ok(ClientEvent::FileResult(r));
                }
                Message::FileCancel(c) => {
                    if let Some(up) = self.upload.as_ref() {
                        if up.transfer_id == c.transfer_id {
                            self.upload = None;
                        }
                    }
                    return Ok(ClientEvent::FileCancel(c));
                }
                // FileAccept 是上传的"开始发块"信号：拿到它才能确定从第几字节起。
                Message::FileAccept(a) => {
                    if let Some(up) = self.upload.as_mut() {
                        if up.transfer_id == a.transfer_id && a.offset > 0 {
                            up.sender.seek_to(a.offset)?;
                            tracing::info!(
                                event = "file_accept",
                                transfer_id = a.transfer_id,
                                offset = a.offset,
                                "对端已接受文件，开始发送块"
                            );
                        }
                    }
                    return Ok(ClientEvent::FileAccept(a));
                }
                Message::AudioFormat(f) => return Ok(ClientEvent::AudioFormat(f)),
                Message::AudioFrame(f) => {
                    if let Some(rec) = self.audio_recorder.as_mut() {
                        // 录制是旁路：写失败只停音频录制，音频照常播放。
                        if rec.write_packet(f.seq, &f.data).is_err() {
                            self.audio_recorder = None;
                        }
                    }
                    return Ok(ClientEvent::Audio(f));
                }
                Message::Bye | Message::StopStream => return Ok(ClientEvent::Closed),
                other => tracing::debug!(?other, "忽略控制消息"),
            }
        }
    }

    /// 限频地发出补发请求。
    ///
    /// 补发只补「还留在被控端历史上」的帧：请求过去后对方可能已挤掉，那种情况不会回任何东西，
    /// 所以调用方必须保留退回关键帧的路径（见 `hold_keyframe_until` 的到期判断）。
    async fn flush_retransmit(&mut self) {
        if self.missing_frames.is_empty() {
            return;
        }
        if !self.retransmit_enabled {
            // 诊断开关：不补发，缺口就留在画面上。待补列表必须清掉，否则每轮都会
            // 攒着越来越多的帧号，真打开时一次性炸出一大串请求。
            self.missing_frames.clear();
            return;
        }
        if self.peer_caps & CAP_RETRANSMIT == 0 {
            // 对端不支持：清空待补列表，免得每轮都白试一次。
            self.missing_frames.clear();
            return;
        }
        let rtt_us = self.stats.latest_rtt_us();
        if self.codec != CodecId::RawBgra && rtt_us >= MAX_REFERENCE_WAIT_US {
            // A round trip already exceeds the presentation deadline.
            self.missing_frames.clear();
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.last_retransmit {
            let interval = RETRANSMIT_REQUEST_INTERVAL
                .max(std::time::Duration::from_micros((rtt_us / 2).min(250_000)));
            if now.duration_since(last) < interval {
                return;
            }
        }
        let take = self.missing_frames.len().min(MAX_RETRANSMIT_IDS);
        let ids: Vec<u32> = self.missing_frames.drain(0..take).collect();
        let requested = ids.len();
        self.last_retransmit = Some(now);
        // This is one recovery deadline, not a sliding window. Repeated loss
        // must not postpone a fresh keyframe forever.
        let deadline = if self.codec == CodecId::RawBgra {
            now + RETRANSMIT_HOLD
        } else {
            self.hold_until
                .unwrap_or_else(|| now + reference_wait(rtt_us, true))
        };
        self.hold_keyframe_until.get_or_insert(deadline);
        match self
            .writer
            .send(&Message::RetransmitRequest(RetransmitRequest::new(ids)))
            .await
        {
            Ok(()) => tracing::info!(
                event = "retransmit_request",
                frames = requested,
                "已请求补发缺帧"
            ),
            Err(e) => tracing::debug!(error = %e, "补发请求发送失败"),
        }
    }

    /// 限频地发出一条关键帧请求。
    ///
    /// 限频是必需：一段 200 ms 抖动会连续丢十几帧，逐帧求一次只会让被控端产出一串大 IDR，把带宽挤得更死。
    async fn flush_keyframe_request(&mut self) {
        if !self.want_keyframe {
            return;
        }
        // 刚发过补发请求：等它回来。补发窗口内再要 IDR 只会两头堵。
        if let Some(until) = self.hold_keyframe_until {
            if std::time::Instant::now() < until {
                return;
            }
        }
        if self.peer_caps & CAP_KEYFRAME_REQUEST == 0 {
            // 对端没声明能力：清掉标志，避免每轮都白试一次。
            self.want_keyframe = false;
            return;
        }
        let now = std::time::Instant::now();
        if let Some(last) = self.last_keyframe_request {
            let interval = if self.awaiting_first_idr && !self.recovery_keyframe_requested {
                FIRST_RECOVERY_REQUEST_INTERVAL
            } else {
                KEYFRAME_REQUEST_INTERVAL
            };
            if now.duration_since(last) < interval {
                return;
            }
        }
        // A request reaching the host does not mean a complete IDR reached us.
        // Keep retrying at the existing interval until the reference chain is restored.
        self.want_keyframe = self.awaiting_first_idr;
        self.recovery_keyframe_requested = self.awaiting_first_idr;
        self.last_keyframe_request = Some(now);
        match self.writer.send(&Message::RequestKeyframe).await {
            Ok(()) => tracing::info!(event = "keyframe_request", "已请求关键帧"),
            Err(e) => tracing::debug!(error = %e, "关键帧请求发送失败"),
        }
    }

    /// 每秒发一次 Ping 测这条路的往返时延；只在没有未回应的 Ping 时发新的，否则会混淆「路慢」与「自己排队」。
    async fn flush_ping(&mut self) {
        // 暖机期不发 Ping：握手与首个 IDR 的排队都混在最初几百毫秒里，测出来不是网络时延。
        if self.stats.now_us() < PING_WARMUP.as_micros() as u64 {
            return;
        }
        // 回应超时就重发：丢一个 Pong 不该让往返测量永久停摆。
        if let Some(probe) = self.ping_sent {
            if probe.sent_at.elapsed() < PING_TIMEOUT {
                return;
            }
            tracing::debug!(event = "ping_timeout", "Ping 超时，重发一个");
            self.ping_sent = None;
        }
        let now = std::time::Instant::now();
        // 还没测到过往返时用短间隔连测几次：否则界面上的「延迟」要空等好几秒，
        // 用户第一眼看到的就是「—」，很像坏了。测到一次之后回到 1 秒一拍。
        let interval = if !self.stats.has_rtt() {
            std::time::Duration::from_millis(250)
        } else {
            PING_INTERVAL
        };
        if let Some(last) = self.last_ping {
            if now.duration_since(last) < interval {
                return;
            }
        }
        self.last_ping = Some(now);
        self.ping_seq = self.ping_seq.wrapping_add(1);
        let seq = self.ping_seq;
        // 先取本地占用的快照，再写：写阻塞本身也要算进本地占用（发送缓冲满时它很长）。
        let busy_at_send = self.stats.busy_us();
        let t_tx = std::time::Instant::now();
        match self.writer.send(&Message::Ping(seq)).await {
            Ok(()) => {
                let tx_wait_us = t_tx.elapsed().as_micros() as u64;
                self.stats.note_busy(tx_wait_us);
                self.ping_sent = Some(PingProbe {
                    seq,
                    sent_at: now,
                    busy_at_send,
                    tx_wait_us,
                });
            }
            Err(e) => tracing::debug!(error = %e, "Ping 发送失败"),
        }
    }

    /// 送一片视频数据（KIND_Video 载荷或一个 QUIC datagram）进重组器。
    ///
    /// 凑齐一整帧后**不立刻解码**，先放进重排队列：H.264 解码有状态，漏一帧就直接解后续帧会花屏。
    /// 返回 Some(帧事件) 只表示「这一片让某一帧可以按序交付并被解出来了」。
    fn take_frame(&mut self, payload: &[u8]) -> Result<Option<ClientEvent>, ClientError> {
        // 健康判定看的是"数据还在不在到"，所以一有 datagram 就算活着——
        // 哪怕这一帧还没凑齐（缺片时链路其实通着，不该判死）。
        self.last_arrival = Some(std::time::Instant::now());
        let pushed = match self.reassembler.push(payload) {
            Ok(frame) => frame,
            Err(error) if self.codec != CodecId::RawBgra => {
                tracing::warn!(%error, "视频帧组装失败，等待关键帧");
                self.start_video_recovery();
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        // 校验片救回的分片数只有重组器知道，每次送片后同步一次（它是权威计数，直接覆盖）。
        self.stats.set_fec_recovered(self.reassembler.recovered());
        let Some(frame) = pushed else {
            return Ok(None);
        };
        let frame_id = frame.header.frame_id;

        // 先拦掉重传/迟到帧，再处理关键帧与分辨率：旧 IDR 绝不能因为最后到达就把解码时间线往回拨，或替换更新的显示模式。
        if self.next_frame.is_some_and(|next| frame_id < next) {
            self.stats.on_reorder_drop(1);
            tracing::debug!(frame_id, next = ?self.next_frame, "丢弃已经交付或跳过的旧帧");
            return Ok(None);
        }

        let arrival_us =
            self.stats
                .on_frame_arrival(frame_id, frame.payload.len(), frame.header.capture_ts_us);
        if self.discard_stale_video(self.stats.last_video_backlog_us()) {
            return Ok(None);
        }

        // 分辨率变化：被控端改了采集尺寸（显示器改分辨率、插拔屏幕），H.264 的 SPS 也跟着变了，
        // 旧解码器按旧尺寸初始化，继续用只会一路解错，必须重建。
        let (fw, fh) = (
            u32::from(frame.header.width),
            u32::from(frame.header.height),
        );
        if self.awaiting_first_idr && !frame.header.is_keyframe() {
            self.stats.on_reorder_drop(1);
            return Ok(None);
        }
        if fw != 0 && fh != 0 && (fw != self.dec_cfg.width || fh != self.dec_cfg.height) {
            if self.codec != CodecId::RawBgra && !frame.header.is_keyframe() {
                // A new-mode delta may overtake its IDR on QUIC. Keep the old
                // decoder and surface until a complete new-mode IDR arrives.
                self.want_keyframe = true;
                return Ok(None);
            }
            let new_cfg = DecoderConfig {
                width: fw,
                height: fh,
                ..self.dec_cfg
            };
            let rebuilt = match self.decoder_factory.as_ref() {
                Some(factory) => factory(new_cfg),
                None => create_decoder_with(self.codec, new_cfg, self.decoder_backend),
            };
            match rebuilt {
                Ok(dec) => {
                    self.decoder_name = dec.name();
                    self.decoder = Some(dec);
                    self.dec_cfg = new_cfg;
                    // 新解码器没有任何参考帧：必须从下一个关键帧重新开始，
                    // 否则会把用旧尺寸编的 P 帧喂进去（花屏且不自知）。
                    self.awaiting_first_idr = self.codec != CodecId::RawBgra;
                    // 录制索引里的尺寸跟着更新：文件本身不用改（H.264 的 SPS 自带尺寸），
                    // 但 sidecar 若还写着旧分辨率，回放工具会按错误的比例出画。
                    if let Some(rec) = self.recorder.as_mut() {
                        rec.set_size(fw, fh);
                    }
                    tracing::info!(
                        event = "resolution_change",
                        width = fw,
                        height = fh,
                        decoder = self.decoder_name,
                        "画面分辨率变化，已重建解码器"
                    );
                }
                Err(e) => {
                    tracing::warn!(error = %e, "重建解码器失败，保留上一张画面");
                    if self.codec != CodecId::RawBgra {
                        self.start_video_recovery();
                        return Ok(None);
                    }
                }
            }
        }

        // 等待首个关键帧：这段窗口里的 P 帧没有参考帧，喂给新解码器只会解错或花屏；整帧丢弃是唯一安全做法，
        // 首帧计时与丢帧统计都从关键帧重新开始。
        if frame.header.is_keyframe() && self.awaiting_first_idr {
            self.awaiting_first_idr = false;
            self.recovery_keyframe_requested = false;
            tracing::info!(
                event = "first_idr",
                frame_id,
                bytes = frame.payload.len(),
                "收到首个关键帧，开始解码"
            );
        }

        // 这一帧已经到了（可能是补发回来的）：从「待补列表」里摘掉，否则它的帧号每 40 ms 被重新请求一次，
        // 补发风暴会把控制面与 datagram 队列一起挤爆。
        if !self.missing_frames.is_empty() {
            self.missing_frames.retain(|id| *id != frame_id);
        }

        // 记下"按帧号看缺了哪几帧"，供补发请求使用。
        if let Some(prev) = self.last_frame_id {
            if frame_id > prev + 1 {
                // 只记最近的一段：被控端的历史本来就不长，更早的帧补也补不回来。
                let from = (prev + 1).max(frame_id.saturating_sub(MAX_PENDING_RETRANSMIT as u32));
                for id in from..frame_id {
                    if !self.missing_frames.contains(&id) {
                        self.missing_frames.push(id);
                    }
                }
                if self.missing_frames.len() > MAX_PENDING_RETRANSMIT {
                    let excess = self.missing_frames.len() - MAX_PENDING_RETRANSMIT;
                    self.missing_frames.drain(0..excess);
                }
            }
            if frame_id > prev {
                self.last_frame_id = Some(frame_id);
            }
        } else {
            self.last_frame_id = Some(frame_id);
        }

        if frame.header.is_keyframe() {
            // 关键帧是干净的起点：之前攒的帧全用不上，直接从这里重新排；被丢掉的帧必须计数，
            // 「收到 179 帧却只画出 120 帧」正是解码/呈现跟不上的最直接证据。
            let dropped = self.order.len() as u64;
            if dropped > 0 {
                self.stats.on_reorder_drop(dropped);
                tracing::debug!(dropped, "关键帧重排，丢弃已排队但还没解码的帧");
            }
            self.order.clear();
            self.missing_frames.clear();
            self.hold_keyframe_until = None;
            self.want_keyframe = false;
            self.next_frame = Some(frame_id);
            self.hold_until = None;
            self.skipping = false;
        }
        // 已经跳过去的帧号不该再入队（补发回来的老帧、FEC 救回的老帧都会撞上）：它们永远等不到交付，
        // 却让「队列非空」恒成立，deliver_ready 会一边推 next_frame 一边发现还有帧，变成忙等。
        self.order.insert(
            frame_id,
            PendingFrame {
                payload: frame.payload,
                width: fw,
                height: fh,
                ts_us: frame.header.capture_ts_us,
                arrival_us,
                keyframe: frame.header.is_keyframe(),
            },
        );
        Ok(self.deliver_ready())
    }

    fn discard_stale_video(&mut self, backlog_us: u64) -> bool {
        // Drain stale compressed data without decoding it. A fresh IDR must
        // restore the reference chain before any further delta is decoded.
        if backlog_us <= 150_000
            || self.codec == CodecId::RawBgra
            || self.peer_caps & CAP_KEYFRAME_REQUEST == 0
        {
            return false;
        }
        if !self.awaiting_first_idr {
            tracing::warn!(
                event = "video_catch_up",
                backlog_us,
                "视频积压过大，跳过旧画面并请求新关键帧"
            );
        }
        self.start_video_recovery();
        self.stats.on_reorder_drop(1);
        true
    }

    fn start_video_recovery(&mut self) {
        self.awaiting_first_idr = true;
        self.want_keyframe = true;
        self.stats.on_reorder_drop(self.order.len() as u64);
        self.order.clear();
        self.missing_frames.clear();
        self.hold_until = None;
        self.hold_keyframe_until = None;
    }

    /// 按帧号顺序交付已重组的帧，必要时等一会儿补发。
    ///
    /// 只有「后到的帧在排队」时才为缺失的帧号等待：没有后续帧就没必要推进，等它自己到达即可（这时不产生延迟）。
    fn deliver_ready(&mut self) -> Option<ClientEvent> {
        loop {
            let next = match self.next_frame {
                Some(n) => n,
                None => {
                    // 还没有起点：从队列里最小的一帧开始
                    let first = self.order.keys().next().copied()?;
                    self.next_frame = Some(first);
                    first
                }
            };
            match self.order.remove(&next) {
                Some(pending) => {
                    self.next_frame = Some(next.wrapping_add(1));
                    self.hold_until = None;
                    self.skipping = false;
                    // 录制在解码之前：录的是原始码流，画质不受解码/裁剪影响。
                    if let Some(rec) = self.recorder.as_mut() {
                        if let Err(err) =
                            rec.write_frame(next, pending.ts_us, pending.keyframe, &pending.payload)
                        {
                            // 磁盘满等写入错误：停掉录制，会话继续。
                            tracing::warn!(error = %err, "录制中断");
                            self.recorder = None;
                        }
                    }
                    if let Some(ev) = self.decode_payload(
                        &pending.payload,
                        pending.width,
                        pending.height,
                        pending.arrival_us,
                        pending.keyframe,
                    ) {
                        return Some(ev);
                    }
                    // Buffered decoding may produce no output. An actual decode
                    // error clears the reference chain in decode_payload.
                }
                None => {
                    // 兜底：把比 next_frame 小的残留帧一次剔掉（正常情况下入队时就不该进来）。
                    if let Some(next) = self.next_frame {
                        if self
                            .order
                            .first_key_value()
                            .is_some_and(|(id, _)| *id < next)
                        {
                            self.order = self.order.split_off(&next);
                        }
                    }
                    if self.order.is_empty() {
                        // 后面还没帧到，不急着判丢
                        self.hold_until = None;
                        return None;
                    }
                    if !self.skipping {
                        let now = std::time::Instant::now();
                        let wait = if self.codec == CodecId::RawBgra {
                            REORDER_HOLD
                        } else {
                            reference_wait(
                                self.stats.latest_rtt_us(),
                                self.retransmit_enabled && self.supports_retransmit(),
                            )
                        };
                        let deadline = *self.hold_until.get_or_insert(now + wait);
                        if now < deadline {
                            // 给补发留一个来回的机会
                            return None;
                        }
                        if self.codec != CodecId::RawBgra {
                            let lost = self.order.keys().next().map_or(1, |id| id - next);
                            self.stats.on_lost(u64::from(lost));
                            tracing::debug!(frame_id = next, lost, "参考帧补发超时，等待关键帧");
                            self.start_video_recovery();
                            return None;
                        }
                        // 等不到：跳过这个帧号
                        self.skipping = true;
                    }
                    tracing::debug!(frame_id = next, "缺帧等不到，跳过");
                    self.stats.on_lost(1);
                    // 已经跳过，别再为它请求补发了
                    self.missing_frames.retain(|id| *id != next);
                    // 参考帧确实缺了：补发没成，只能靠新关键帧恢复画面
                    self.want_keyframe = true;
                    self.next_frame = Some(next.wrapping_add(1));
                    self.hold_until = None;
                }
            }
        }
    }

    /// 解码一帧编码数据。
    fn decode_payload(
        &mut self,
        payload: &[u8],
        want_w: u32,
        want_h: u32,
        arrival_us: u64,
        keyframe: bool,
    ) -> Option<ClientEvent> {
        let Some(decoder) = self.decoder.as_mut() else {
            // 解码器已交还插槽（会话收尾阶段）：不该再有帧进来，来了也没人解。
            tracing::debug!("解码器已交还，忽略到达的帧");
            return None;
        };
        let t_decode = std::time::Instant::now();
        let decoded = decoder.decode(payload);
        self.stats
            .on_decode_time(t_decode.elapsed().as_micros() as u64);
        match decoded {
            Ok(mut frames) => {
                self.stats.on_decoded(frames.len());
                if !frames.is_empty() {
                    self.frames_delivered = self.frames_delivered.saturating_add(1);
                    // 首个关键帧解出来了：这一刻起画面才是可信的，界面可以撤遮罩。
                    if keyframe && self.state == SessionStage::StartStream {
                        self.report_stage(SessionStage::FirstFrame);
                    } else if self.frames_delivered >= STREAMING_AFTER_FRAMES
                        && self.state == SessionStage::FirstFrame
                    {
                        // 连续几帧都解出来了才算稳态：只解出一帧就宣布 streaming 的话，
                        // 弱网下紧接着的一次花屏会让状态栏刚亮起来就骗人。
                        self.report_stage(SessionStage::Streaming);
                    }
                }
                let skipped = frames.len().saturating_sub(1);
                let latest = frames.pop();
                if skipped > 0 {
                    tracing::warn!(skipped, "单次输入解出多帧，跳过旧帧仅交付最新帧");
                }
                // 解码到此结束：从"到达"到"解码完成"这一段现在可以定价了。
                self.stats.on_frame_decoded(arrival_us);
                latest.map(|f| {
                    let mut frame = crop_decoded(f, want_w, want_h);
                    // 先按时间推进动画光标，再画：否则画的一直是上一帧的图案。
                    self.advance_cursor_animation();
                    self.draw_cursor(&mut frame);
                    ClientEvent::Frame(frame)
                })
            }
            Err(e) => {
                self.stats.on_decode_error();
                tracing::warn!(error = %e, "解码失败，丢弃该帧");
                // 解码失败通常是参考帧缺失或码流损坏，同样只能靠新关键帧恢复。
                if self.codec == CodecId::RawBgra {
                    self.want_keyframe = true;
                } else {
                    self.start_video_recovery();
                }
                None
            }
        }
    }

    /// 发送输入事件（阶段 2 起被控端会真正注入）。
    ///
    /// 视频是被控端 → 控制端的 datagram，输入是控制端 → 被控端的可靠流，所以视频挤不住输入；
    /// 真正会挤的是同一条上行流上的文件上传。这里记下发送时刻，pump_upload 见到最近有输入就主动让路，并把排队时长打成日志。
    pub fn input_sender(&self) -> InputSender {
        InputSender {
            writer: Arc::clone(&self.input_writer),
            activity: Arc::clone(&self.last_input_at),
        }
    }

    pub async fn send_input(&mut self, ev: InputEvent) -> Result<(), ClientError> {
        let started = std::time::Instant::now();
        self.writer.send(&Message::Input(ev)).await?;
        let waited_us = started.elapsed().as_micros() as u64;
        *self.last_input_at.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(std::time::Instant::now());
        if waited_us > 30_000 {
            tracing::warn!(
                event = "input_slow",
                wait_us = waited_us,
                "输入事件在上行队列里等了超过 30 ms（同时有文件上传？）"
            );
        }
        Ok(())
    }

    /// Coalesce a batch of queued input events while preserving semantics and
    /// send them in a single stream write for minimal latency.
    pub async fn send_inputs(&mut self, events: Vec<InputEvent>) -> Result<(), ClientError> {
        let coalesced = coalesce_input_events(events);
        if coalesced.is_empty() {
            return Ok(());
        }
        let msgs: Vec<Message> = coalesced.into_iter().map(Message::Input).collect();
        let started = std::time::Instant::now();
        self.writer.send_batch(&msgs).await?;
        let waited_us = started.elapsed().as_micros() as u64;
        *self.last_input_at.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(std::time::Instant::now());
        if waited_us > 30_000 {
            tracing::warn!(
                event = "input_slow",
                wait_us = waited_us,
                batch = msgs.len(),
                "输入事件在上行队列里等了超过 30 ms（同时有文件上传？）"
            );
        }
        Ok(())
    }

    /// 因输入优先而让路的上传轮数（0 表示从没发生过争用）。
    pub fn upload_yields(&self) -> u64 {
        self.upload_yields
    }

    /// 注入一段文本（IME 上屏、emoji、任意 Unicode）。
    ///
    /// 与 send_input 分开：文本走 UNICODE 码点注入，不经过键盘布局与输入法；只有对端声明了 CAP_INPUT_TEXT 才该调用。
    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<(), ClientError> {
        let m = InputText::new(text);
        m.validate().map_err(ClientError::Proto)?;
        self.writer.send(&Message::InputText(m)).await?;
        Ok(())
    }

    /// 对端是否支持文本注入。
    pub fn supports_text_input(&self) -> bool {
        self.peer_caps & CAP_INPUT_TEXT != 0
    }

    /// 立刻请求一个关键帧（用户点「刷新画面」这类动作）：与内部自动请求共用同一条消息，但不走 500 ms 限频——每次点击都该有回应。
    pub async fn request_keyframe(&mut self) -> Result<(), ClientError> {
        self.writer.send(&Message::RequestKeyframe).await?;
        Ok(())
    }

    /// 发送本地剪贴板文本。只有对端声明了 CAP_CLIPBOARD 才应该调用。
    pub async fn send_clipboard(&mut self, text: String) -> Result<(), ClientError> {
        self.writer
            .send(&Message::Clipboard(ClipboardUpdate::new(text)))
            .await?;
        Ok(())
    }

    /// 对端公钥（HelloAck.device_pubkey）。空表示对端没有声明身份。
    pub fn peer_pubkey(&self) -> &[u8] {
        &self.peer_pubkey
    }

    pub fn transport(&self) -> Transport {
        if self.quic.is_some() {
            Transport::Quic
        } else {
            Transport::Tcp
        }
    }

    /// The authenticated endpoint's session number; never an authorization key.
    pub fn peer_session_id(&self) -> u32 {
        self.peer_session_id
    }

    pub fn selected_windows_session(&self) -> Option<&hrafnspan_proto::WindowsSession> {
        self.selected_windows_session.as_ref()
    }

    pub fn uses_session_broker(&self) -> bool {
        self.cfg.session_broker
    }

    /// 对端设备 ID（HelloAck.device_id）。
    pub fn peer_device_id(&self) -> &[u8] {
        &self.peer_device_id
    }

    /// 对端**显示用**设备名（HelloAck.device_name），例如「张三的笔记本」；可能为空（旧版被控端不填），也可能重名。
    ///
    /// 只是给人看的标签：身份判定只认 [`Client::peer_device_id`] / [`Client::peer_pubkey`]，不要拿它做任何等值判断。
    pub fn peer_device_name(&self) -> &str {
        &self.peer_device_name
    }

    /// 对端设备指纹 = SHA-256(公钥) 前 8 字节，与连接码里的指纹同一算法。
    ///
    /// 对端没交出合法公钥时返回 None：这时「对面是谁」无法验证，只能当成「旧版对端」，不能当成「已验证」。
    pub fn peer_fingerprint(&self) -> Option<[u8; 8]> {
        let key: [u8; 32] = self.peer_pubkey.as_slice().try_into().ok()?;
        Some(hrafnspan_linkcode::fingerprint_of(&key))
    }

    /// 按连接码连接：并行竞速候选地址，连上后核对对端指纹。
    ///
    /// 连接码把「地址 + 对端公钥指纹 + 有效期」绑在一起，连上后的核对是它唯一的安全价值：指纹不符直接断开报错，绝不降级继续用。
    /// attempt_timeout 是单个候选的尝试上限（建议 2~3 秒：局域网握手足够，又不至于被一个静默丢包的地址拖到十几秒）。
    /// 并发形态见 crate::race::RacePolicy：默认 Happy-Eyeballs（首个立即、每 250ms 追加一个）；HRAFNSPAN_CONNECT_RACE=serial 可回退串行。
    pub async fn connect_code(
        cfg: &ClientConfig,
        text: &str,
        attempt_timeout: std::time::Duration,
    ) -> Result<(Self, hrafnspan_proto::linkcode::LinkCode, String), ClientError> {
        let policy = crate::race::RacePolicy::from_env();
        Self::connect_code_with_policy(cfg, text, attempt_timeout, &policy).await
    }

    /// 实际生效的竞速策略：配置了打洞就退化成串行，其他情况原样返回。
    ///
    /// 单独抽出来是为能被单测直接钉住——真机上「打洞 + 竞速」同时放开的后果是自己跟自己配对，靠人工回归很难稳定复现。
    pub fn effective_race_policy(
        cfg: &ClientConfig,
        policy: &crate::race::RacePolicy,
    ) -> crate::race::RacePolicy {
        if cfg.session_broker {
            return crate::race::RacePolicy::SERIAL;
        }
        if cfg.punch.is_some() && cfg.relay.is_some() {
            tracing::info!(
                event = "punch_forces_serial_race",
                was = policy.mode.as_str(),
                was_max = policy.max_parallel,
                "配置了打洞：竞速退化为串行，避免多条尝试同时去中继抢配对"
            );
            return crate::race::RacePolicy::SERIAL;
        }
        policy.clone()
    }

    /// 与 Self::connect_code 相同，但由调用方给定竞速策略（CLI 优先于环境变量）。
    pub async fn connect_code_with_policy(
        cfg: &ClientConfig,
        text: &str,
        attempt_timeout: std::time::Duration,
        policy: &crate::race::RacePolicy,
    ) -> Result<(Self, hrafnspan_proto::linkcode::LinkCode, String), ClientError> {
        let invitation = hrafnspan_linkcode::parse_invitation(text)
            .map_err(|e| ClientError::LinkCode(e.to_string()))?;
        let code = invitation.code;
        let mut invitation_cfg = cfg.clone();
        invitation_cfg.session_broker |= invitation.session_broker;
        if invitation.pair_code.is_some() {
            invitation_cfg.pair_code = invitation.pair_code;
        }
        if let Some(tls) = invitation.tls {
            invitation_cfg.trusted_peer = Some(TrustedPeer {
                device_id: tls.device_id,
                certificate: tls.certificate,
            });
            invitation_cfg.tls = TlsMode::Require;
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
        let now = hrafnspan_proto::linkcode::now_unix();
        if code.is_expired(now) {
            return Err(ClientError::LinkCode(format!(
                "连接码已过期 {} 秒，请让对方重新生成",
                now.saturating_sub(code.expires_at())
            )));
        }
        // 打洞与竞速不能同时放开：竞速会错峰并发发起最多 3 条尝试，每条都各自走 relay + punch。
        // 而打洞会话在中继里按 (房间, Role::Punch) 配对，同设备的多条尝试会互相配到一起——在局域网里假打通，真正该配的那条落空后超时。
        // 所以只要配置了打洞，竞速一律退化成串行：一次只试一个地址，胜出即结束整轮。
        let policy = Self::effective_race_policy(cfg, policy);
        let policy = &policy;
        let mut candidates = hrafnspan_linkcode::candidates(&code);
        if candidates.is_empty() {
            return Err(ClientError::LinkCode("连接码里没有可用地址".to_string()));
        }
        // 上次成功的公网 IPv6 排在连接码候选之前；连上后仍要核对指纹，
        // 所以缓存过期最多白等一轮，不会连到别的机器。失败再走连接码。
        let port = candidates
            .iter()
            .find_map(|c| c.parse::<std::net::SocketAddr>().ok().map(|a| a.port()))
            .unwrap_or(9500);
        if let Some(cache) = crate::ipv6_cache::Ipv6CandidateCache::open_default() {
            let added =
                crate::ipv6_cache::prepend_cached_candidates(&mut candidates, &cache, port, false);
            if added > 0 {
                tracing::info!(
                    event = "ipv6_cached_candidate",
                    added,
                    "先把上次成功的 IPv6 候选排进连接码"
                );
            }
        }
        let attempt_timeout = if cfg.session_broker {
            attempt_timeout.max(std::time::Duration::from_secs(180))
        } else if cfg.punch_only {
            candidates.truncate(1);
            std::time::Duration::from_secs(60)
        } else {
            attempt_timeout
        };
        tracing::info!(
            event = "linkcode_connect",
            candidates = candidates.len(),
            fingerprint = %hrafnspan_linkcode::short_fingerprint(code.fingerprint()),
            race = policy.mode.as_str(),
            "按连接码尝试候选地址"
        );
        let expect = *code.fingerprint();
        // 胜者判定 = 完整握手 + 指纹核对都通过：竞速期间不做二次判定，
        // 谁先「真的连上且确实是这台设备」谁赢。
        let auth_error = std::sync::Mutex::new(None);
        let outcome = crate::race::race_candidates(policy, &candidates, attempt_timeout, |addr| {
            let mut attempt = cfg.clone();
            attempt.connect = addr;
            let auth_error = &auth_error;
            async move {
                match Self::connect(&attempt).await {
                    Ok(client) => match client.peer_fingerprint() {
                        Some(actual) if actual == expect => Ok(client),
                        Some(actual) => Err(crate::race::AttemptError::Fatal(format!(
                            "对端身份不符：连接码是 {}，实际是 {}（可能连到了别的机器）",
                            hrafnspan_linkcode::short_fingerprint(&expect),
                            hrafnspan_linkcode::short_fingerprint(&actual)
                        ))),
                        None => Err(crate::race::AttemptError::Fatal(
                            "对端没有在握手里交出公钥（旧版被控端），无法核对身份".to_string(),
                        )),
                    },
                    Err(err) => {
                        let reason = err.to_string();
                        if err.is_auth_error() {
                            auth_error
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get_or_insert(err);
                        }
                        Err(crate::race::AttemptError::Failed(reason))
                    }
                }
            }
        })
        .await;

        if let Some((client, addr)) = outcome.winner {
            tracing::info!(
                event = "linkcode_connected",
                addr = %addr,
                fingerprint = %hrafnspan_linkcode::short_fingerprint(&expect),
                elapsed_ms = outcome.elapsed_ms,
                "连接码连上且对端指纹一致"
            );
            crate::ipv6_cache::remember_connected(&addr);
            let target = if client.uses_session_broker() {
                format!("session://{addr}")
            } else {
                addr
            };
            return Ok((client, code, target));
        }
        if let Some(msg) = outcome.fatal {
            return Err(ClientError::LinkCode(msg));
        }
        if let Some(error) = auth_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
            return Err(error);
        }
        Err(ClientError::NoRoute(format!(
            "所有候选地址都没连上（{} 个候选，耗时 {}ms：{}）",
            candidates.len(),
            outcome.elapsed_ms,
            outcome.describe_failures()
        )))
    }

    /// 对端能力位（HelloAck.caps）。
    pub fn peer_caps(&self) -> u64 {
        self.peer_caps
    }

    /// 对端是否支持剪贴板同步。
    pub fn supports_audio(&self) -> bool {
        self.peer_caps & CAP_AUDIO != 0
    }

    /// 发送一张剪贴板图片（自上而下 32bpp BGRA）。超过协议上限的图片直接拒绝：与其让对方按尺寸越界读，不如本端就报错。
    pub async fn send_clipboard_image(
        &mut self,
        width: u32,
        height: u32,
        bgra: Vec<u8>,
    ) -> Result<(), ClientError> {
        let image = ClipboardImage::new(width, height, bgra);
        image.validate()?;
        self.writer.send(&Message::ClipboardImage(image)).await?;
        Ok(())
    }

    /// 对端是否支持剪贴板图片（老实现只认文本）。
    pub fn supports_clipboard_image(&self) -> bool {
        self.peer_caps & CAP_CLIPBOARD_IMAGE != 0
    }

    /// 请求被控端把显示模式改成指定分辨率/刷新率（`refresh` = 0 表示沿用当前）。
    ///
    /// 只是发请求，结果走 [`ClientEvent::DisplayModeResult`]；改的是被控端物理屏幕，故默认关闭，调用前先看 [`Self::supports_display_mode`]。
    pub async fn send_display_mode(
        &mut self,
        width: u32,
        height: u32,
        refresh: u32,
    ) -> Result<(), ClientError> {
        let req = SetDisplayMode::new(width, height, refresh);
        req.validate()?;
        self.writer.send(&Message::SetDisplayMode(req)).await?;
        Ok(())
    }

    /// 对端是否允许修改显示模式。
    pub fn supports_display_mode(&self) -> bool {
        self.peer_caps & CAP_DISPLAY_MODE != 0
    }
    /// 对端是否会推/收模式表（读模式表与按序号切换共用这一位）。
    pub fn supports_display_modes(&self) -> bool {
        self.peer_caps & CAP_DISPLAY_MODES != 0
    }

    /// 请求每块显示器的真实模式表（结果走 [`ClientEvent::DisplayModes`]）。
    ///
    /// 要显式请求而非只靠会话开始时那一次：用户切了显示器或刚切完模式，当前模式就变了，旧表会一直显示上一个分辨率。
    pub async fn manage(
        &mut self,
        request: hrafnspan_proto::ManagementRequest,
    ) -> Result<(), ClientError> {
        if self.cfg.session_broker
            && matches!(
                request.action,
                hrafnspan_proto::ManagementAction::RevokePairing
            )
        {
            let identity = self
                .broker_identity
                .as_ref()
                .ok_or_else(|| ClientError::Auth("缺少设备会话身份".into()))?;
            let result = windows_sessions::revoke(
                &self.cfg,
                identity,
                &self.peer_device_id,
                &self.peer_pubkey,
                request.id,
            )
            .await?;
            self.direct_relink_enabled = false;
            self.pending_management.push_back(ClientEvent::Management {
                id: request.id,
                result,
            });
            return Ok(());
        }
        if self.peer_caps & hrafnspan_proto::CAP_MANAGEMENT == 0 {
            return Err(ClientError::Protocol(
                "被控端需要更新后才能使用此功能".into(),
            ));
        }
        self.writer
            .send(&Message::Management(hrafnspan_proto::Management::Request(
                request,
            )))
            .await?;
        Ok(())
    }

    pub async fn request_display_modes(&mut self) -> Result<(), ClientError> {
        self.writer.send(&Message::DisplayModesRequest).await?;
        Ok(())
    }

    /// 按显示器序号切换显示模式（`refresh` = 0 表示沿用当前刷新率）。
    ///
    /// 与 [`Self::send_display_mode`] 只差寻址：多屏时那边只能改正在采集的那块，这边带序号，由被控端确认与当前采集屏一致。
    pub async fn send_output_mode(
        &mut self,
        output: u32,
        width: u32,
        height: u32,
        refresh: u32,
    ) -> Result<(), ClientError> {
        let req = validate_output_mode(output, width, height, refresh)?;
        self.writer.send(&Message::SetOutputMode(req)).await?;
        Ok(())
    }

    pub async fn follow_controller(
        &mut self,
        output: u32,
        width: u32,
        height: u32,
        refresh: u32,
    ) -> Result<(), ClientError> {
        let req = validate_output_mode(output, width, height, refresh)?;
        self.writer.send(&Message::FollowController(req)).await?;
        Ok(())
    }

    /// 把一组本机路径写进对端剪贴板（CF_HDROP）。
    ///
    /// 只发路径、不发内容：调用方应先把文件传过去，再用 ClientEvent::FileWritten 里的**对端路径**——本机路径在对端根本不存在。
    pub async fn send_clipboard_files(&mut self, paths: Vec<String>) -> Result<(), ClientError> {
        let msg = ClipboardFiles::new(paths);
        msg.validate()?;
        self.writer.send(&Message::ClipboardFiles(msg)).await?;
        Ok(())
    }

    /// 对端是否支持剪贴板文件列表。
    pub fn supports_clipboard_files(&self) -> bool {
        self.peer_caps & CAP_CLIPBOARD_FILES != 0
    }

    /// 对端是否允许点名拉取文件（被控端要显式 --allow-pull on 才会声明）。
    pub fn supports_pull(&self) -> bool {
        self.peer_caps & CAP_PULL != 0
    }

    /// 请求对端把这几个文件推过来。
    ///
    /// 只是发请求：文件经反向推送到达，需要 recv_dir 才能落盘；被拒绝时对端回 FileResult { transfer_id: 0, ok: false, error }（0 表示「这不是一次传输的答复」）。
    pub async fn request_pull(&mut self, paths: Vec<String>) -> Result<(), ClientError> {
        for path in paths {
            let req = PullRequest::new(path);
            req.validate()?;
            self.writer.send(&Message::PullRequest(req)).await?;
        }
        Ok(())
    }

    /// 对端是否会回报文件最终落盘路径。
    pub fn supports_file_written(&self) -> bool {
        self.peer_caps & CAP_FILE_WRITTEN != 0
    }

    /// 某次传输在对端的最终落盘路径（还没收到就是 None）。
    pub fn written_path(&self, transfer_id: u32) -> Option<&str> {
        self.written_paths.get(&transfer_id).map(String::as_str)
    }

    pub fn supports_clipboard(&self) -> bool {
        self.peer_caps & CAP_CLIPBOARD != 0
    }

    /// 请求被控端把目标码率改成 `kbps`。只是把意图发过去：编码器是否接受由被控端决定，效果要看后续帧字节数。
    pub async fn send_bitrate(&mut self, kbps: u32) -> Result<(), ClientError> {
        self.writer
            .send(&Message::SetBitrate(SetBitrate::new(kbps)))
            .await?;
        Ok(())
    }

    /// User intent is retained for relinking; adaptive samples must keep using `send_bitrate`.
    pub async fn set_bitrate_limit(&mut self, kbps: u32) -> Result<(), ClientError> {
        let kbps = kbps.clamp(
            hrafnspan_proto::MIN_BITRATE_KBPS,
            hrafnspan_proto::MAX_BITRATE_KBPS,
        );
        self.cfg.max_kbps = kbps;
        self.send_bitrate(kbps).await
    }

    /// 对端是否支持运行时改码率。
    pub fn supports_bitrate_control(&self) -> bool {
        self.peer_caps & CAP_BITRATE_CONTROL != 0
    }

    /// 对端是否声明能编 H.265（CAP_CODEC_HEVC）。请求 H.265 之前必须查它：缺位时 start() 会自行回落 H.264 并打 codec_fallback 日志。
    pub fn supports_codec_hevc(&self) -> bool {
        self.peer_caps & CAP_CODEC_HEVC != 0
    }

    /// 要求被控端把 FEC 强度改成「每 group 片一组」；0 表示关闭。真正生效要等被控端在当前会话里声明过 CAP_FEC_CONTROL。
    pub async fn send_fec(&mut self, group: u8) -> Result<(), ClientError> {
        self.writer
            .send(&Message::SetFec(SetFec::new(group)))
            .await?;
        Ok(())
    }

    /// 对端是否支持运行时调整 FEC 强度（只有 QUIC 会话才有意义）。
    pub fn supports_fec_control(&self) -> bool {
        self.peer_caps & CAP_FEC_CONTROL != 0
    }

    /// 要求被控端把采集帧率改成 fps：静态画面下降帧率几乎不损失画质，却按比例省带宽与编码开销，被控端只重排下一帧的截止时间。
    pub async fn send_fps(&mut self, fps: u8) -> Result<(), ClientError> {
        self.writer.send(&Message::SetFps(SetFps::new(fps))).await?;
        self.cfg.fps = fps;
        Ok(())
    }

    /// 对端是否支持运行时调整帧率。
    pub fn supports_fps_control(&self) -> bool {
        self.peer_caps & CAP_FPS_CONTROL != 0
    }

    /// 对端是否会上报编码耗时。
    pub fn supports_encoder_stats(&self) -> bool {
        self.peer_caps & CAP_ENCODER_STATS != 0
    }

    /// 最近一次上报的单帧编码耗时（微秒）；None 表示本会话还没收到有效样本（0 微秒好得不可能，混进决策会让策略误判）。
    pub fn encoder_stats(&self) -> Option<(u32, u32)> {
        if self.last_encode_frames == 0 || self.last_encode_us == 0 {
            None
        } else {
            Some((self.last_encode_frames, self.last_encode_us))
        }
    }

    /// 对端是否能播放我们上行发送的语音（CAP_VOICE，与被控端下行放音分开协商）。
    pub fn supports_voice(&self) -> bool {
        self.peer_caps & CAP_VOICE != 0
    }

    /// 告诉被控端语音流的参数（采样率与声道数），只需在开始发送前发一次。
    pub async fn send_voice_format(&mut self, format: AudioFormat) -> Result<(), ClientError> {
        self.writer.send(&Message::VoiceFormat(format)).await?;
        Ok(())
    }

    /// 发一个已编码的语音包（Opus）。调用方负责按 20 ms 节奏切帧。
    pub async fn send_voice_frame(&mut self, frame: AudioFrame) -> Result<(), ClientError> {
        self.writer.send(&Message::VoiceFrame(frame)).await?;
        Ok(())
    }

    /// 请求被控端切换采集的显示器（0 起，顺序以被控端枚举结果为准）。
    ///
    /// 切换会让分辨率整体变掉，控制端靠帧头里的新尺寸重建解码器即可，不需要额外的「切换完成」确认消息。
    pub async fn send_output(&mut self, index: u32) -> Result<(), ClientError> {
        self.writer
            .send(&Message::SetOutput(SetOutput::new(index)))
            .await?;
        Ok(())
    }

    /// 等接收方的 FileAccept（断点续传起点）。
    ///
    /// 期间到达的帧/统计一律丢弃；10 秒没有回应按协议错误处理——正常实现收到 FileStart 会立刻回这条消息。
    async fn wait_file_accept(&mut self, transfer_id: u32) -> Result<u64, ClientError> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(ClientError::File(
                    "对端没有回应文件接收起点（FileAccept 超时）".into(),
                ));
            }
            match tokio::time::timeout(left, self.next_event()).await {
                Err(_) => {
                    return Err(ClientError::File(
                        "对端没有回应文件接收起点（FileAccept 超时）".into(),
                    ))
                }
                Ok(Err(e)) => return Err(e),
                Ok(Ok(ClientEvent::FileAccept(a))) => {
                    if a.transfer_id == transfer_id {
                        return Ok(a.offset);
                    }
                }
                Ok(Ok(ClientEvent::FileCancel(c))) if c.transfer_id == transfer_id => {
                    return Err(ClientError::File(format!("对端拒绝接收：{}", c.reason)));
                }
                Ok(Ok(ClientEvent::Closed)) => return Err(ClientError::Closed),
                Ok(Ok(_)) => {}
            }
        }
    }

    /// 是否把远端光标画进画面（默认画）。
    pub fn set_cursor_overlay(&mut self, on: bool) {
        self.cursor_overlay = on;
    }

    /// A frontend draws the cursor separately from the video surface.
    pub fn enable_cursor_events(&mut self) {
        self.cursor_events = true;
        self.cursor_overlay = false;
    }

    pub fn cursor_snapshot(
        &self,
    ) -> Option<(i32, i32, bool, Option<&hrafnspan_proto::CursorShape>)> {
        let ((x, y), visible, _) = self.cursor_cur?;
        let shape = self
            .cursor_anim
            .as_ref()
            .and_then(|anim| {
                let elapsed = anim.started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
                let id = pick_anim_frame(&anim.ids, &anim.durations_ms, anim.total_ms, elapsed)?;
                self.cursor_shapes.get(&id)
            })
            .or(self.cursor_shape.as_ref());
        Some((x, y, visible, shape))
    }

    pub fn cursor_animating(&self) -> bool {
        self.cursor_anim.is_some()
    }

    /// 动画光标按时间推进：只有换帧时才更新当前形状。位置消息 30 Hz、动画可能 20 Hz，按真实时间取帧才让忙碌圈匀速转。
    fn advance_cursor_animation(&mut self) {
        let Some(anim) = self.cursor_anim.as_ref() else {
            return;
        };
        let elapsed = anim.started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
        let Some(id) = pick_anim_frame(&anim.ids, &anim.durations_ms, anim.total_ms, elapsed)
        else {
            return;
        };
        if self.cursor_shape.as_ref().map(|s| s.id) == Some(id) {
            return;
        }
        let Some(shape) = self.cursor_shapes.get(&id).cloned() else {
            // 帧位图还没到（分片乱序或丢包）：这一帧先跳过，下一帧再说。
            return;
        };
        self.cursor_shape = Some(shape);
        self.cursor_rec_shape = id;
        // 录制旁路：动画的每一帧都要落一条采样，否则回放里的光标是静止的。
        if self.cursor_recorder.is_some() {
            if let Some(((x, y), visible, _)) = self.cursor_cur {
                self.record_cursor_sample(x, y, visible);
            }
        }
    }

    /// 把当前光标叠加到一帧上（就地修改 BGRA）。用 alpha 混合而非直接覆盖：光标边缘是半透明抗锯齿像素，覆盖会留下毛刺。
    fn draw_cursor(&self, frame: &mut hrafnspan_codec::DecodedFrame) {
        if !self.cursor_overlay {
            return;
        }
        let Some(((cx, cy), true, cur_at)) = self.cursor_cur else {
            return;
        };
        // 帧间外推：两次采样之间按时间比例补位置，最多外推一个采样间隔。
        let (px, py) = match self.cursor_prev {
            Some((prev, prev_at)) => interpolate_cursor(prev, prev_at, (cx, cy), cur_at),
            None => (cx, cy),
        };
        let Some(shape) = self.cursor_shape.as_ref() else {
            return;
        };
        // 合成算法放在 codec：实时会话与录像回放必须画出同一个光标。
        hrafnspan_codec::blend_cursor(frame, shape, px, py);
    }

    /// 把一条光标位置写进录制轨迹（没在录制时什么也不做）。
    ///
    /// 降频两条规则：位置/可见性没变不写；同一位置最多每 8 ms 一条——光标静止时按 120 Hz 全写会让轨迹比录像还大。
    fn record_cursor_sample(&mut self, x: i32, y: i32, visible: bool) {
        let Some(rec) = self.cursor_recorder.as_mut() else {
            return;
        };
        let Some(recorder) = self.recorder.as_ref() else {
            return;
        };
        let ts_us = recorder.cursor_timestamp_us();
        if ts_us == 0 {
            // 首帧还没到，没有画面能对齐这条采样。
            return;
        }
        let shape = self.cursor_rec_shape;
        if let Some(((px, py), pvisible, pts)) = self.cursor_rec_last {
            let shape_changed = self.cursor_rec_last_shape != Some(shape);
            // 位置、可见性、形状都没变才算重复；形状变了是动画换帧，必须落一条。
            if (px, py) == (x, y) && pvisible == visible && !shape_changed {
                return;
            }
            if !shape_changed && ts_us.saturating_sub(pts) < 8_000 {
                return;
            }
        }
        if let Err(e) = rec.sample(ts_us, x, y, visible, shape) {
            tracing::warn!(error = %e, "光标轨迹写入失败（录制继续）");
            self.cursor_recorder = None;
            return;
        }
        self.cursor_rec_last = Some(((x, y), visible, ts_us));
        self.cursor_rec_last_shape = Some(shape);
    }

    /// 形状变化时补写一次形状位图（同内容只写一次）。
    fn record_cursor_shape(&mut self, shape: &hrafnspan_proto::CursorShape) {
        let Some(rec) = self.cursor_recorder.as_mut() else {
            return;
        };
        let hash = hrafnspan_codec::cursor_shape_hash(shape);
        if let Err(e) = rec.shape(hash, shape) {
            tracing::warn!(error = %e, "光标形状写入失败（录制继续）");
            self.cursor_recorder = None;
        }
    }

    /// 对端是否支持切换采集显示器（只有 DXGI 后端会声明）。
    /// 被控端推来的显示器列表（空表示还没收到或对端不支持）。
    pub fn outputs(&self) -> &[hrafnspan_proto::OutputDesc] {
        &self.outputs
    }

    /// 对端是否会推显示器列表。
    pub fn supports_output_list(&self) -> bool {
        self.peer_caps & CAP_OUTPUT_LIST != 0
    }

    pub fn supports_output_select(&self) -> bool {
        self.peer_caps & CAP_OUTPUT_SELECT != 0
    }

    /// 开始把收到的视频码流录制到文件（只支持 H.264：BGRA 直接落盘一小时就是几百 GB）。
    ///
    /// 返回错误时调用方应提示并继续会话——录制是旁路功能，不该影响主流程。
    pub fn start_recording(&mut self, path: &std::path::Path) -> Result<(), ClientError> {
        if self.codec != hrafnspan_proto::CodecId::H264AnnexB {
            return Err(ClientError::Record(format!(
                "只有 h264 支持录制（当前 {}）",
                self.codec_name()
            )));
        }
        let rec =
            hrafnspan_record::H264Recorder::create(path, self.dec_cfg.width, self.dec_cfg.height)
                .map_err(|e| ClientError::Record(e.to_string()))?;
        self.recorder = Some(rec);
        // 光标轨迹是旁路：建不出来只记一条 warn，录像照常。
        let track = hrafnspan_record::cursor_path(path);
        match hrafnspan_record::CursorRecorder::create(
            &track,
            self.dec_cfg.width,
            self.dec_cfg.height,
        ) {
            Ok(rec) => {
                self.cursor_rec_shape = self.cursor_shape.as_ref().map(|s| s.id).unwrap_or(0);
                self.cursor_rec_last = None;
                self.cursor_recorder = Some(rec);
                tracing::info!(path = %track.display(), "光标轨迹旁路已开启（回放时再合成）");
            }
            Err(e) => {
                tracing::warn!(error = %e, "光标轨迹创建失败，回放里将没有光标");
                self.cursor_recorder = None;
            }
        }
        Ok(())
    }

    /// 取走录制器（会话结束时收尾用）。取走后不再录制。
    /// 开始录制音频旁路（裸 Opus + 索引）。
    ///
    /// 与视频录制独立：没有音频、或对端没开音频时，这个文件根本不会被创建。
    pub fn start_audio_recording(&mut self, path: &std::path::Path) -> Result<(), ClientError> {
        self.audio_recorder = Some(hrafnspan_record::OpusRecorder::create(path)?);
        Ok(())
    }

    /// 取出音频录制器（会话结束时收尾用）。
    pub fn take_audio_recording(&mut self) -> Option<hrafnspan_record::OpusRecorder> {
        self.audio_recorder.take()
    }

    /// 当前是否在录音频。
    pub fn recording_audio(&self) -> bool {
        self.audio_recorder.is_some()
    }

    pub fn take_recording(&mut self) -> Option<hrafnspan_record::H264Recorder> {
        // 录制结束时把光标轨迹刷到磁盘：回放要靠它画光标，丢尾巴就是丢最后几秒的光标。
        if let Some(mut rec) = self.cursor_recorder.take() {
            let (shapes, samples) = rec.counts();
            if let Err(e) = rec.flush() {
                tracing::warn!(error = %e, "光标轨迹收尾失败");
            }
            tracing::info!(shapes, samples, "光标轨迹已收尾");
        }
        self.recorder.take()
    }
    /// 把上一段会话的录制器接回来，继续往同一个文件里写。
    ///
    /// 断线重连时用：一次网络抖动不该被切成两个录像文件（音频旁路同理，否则回放要手动拼）。
    pub fn adopt_recording(&mut self, rec: hrafnspan_record::H264Recorder) {
        self.recorder = Some(rec);
    }

    /// 把上一段会话的音频录制器接回来。
    pub fn adopt_audio_recording(&mut self, rec: hrafnspan_record::OpusRecorder) {
        self.audio_recorder = Some(rec);
    }

    /// 当前是否在录制。
    pub fn recording(&self) -> bool {
        self.recorder.is_some()
    }

    /// 本段录制已经写了多少字节（没在录制时是 None）。
    ///
    /// 分段靠它判断「该换文件了」：写入是带缓冲的，文件长度会滞后一到几帧，不能用文件系统 metadata。
    pub fn recording_bytes(&self) -> Option<u64> {
        self.recorder.as_ref().map(|r| r.bytes())
    }

    /// 编码格式的可读名字（日志与报错用）。
    fn codec_name(&self) -> &'static str {
        match self.codec {
            hrafnspan_proto::CodecId::RawBgra => "raw",
            hrafnspan_proto::CodecId::H264AnnexB => "h264",
            hrafnspan_proto::CodecId::H265AnnexB => "h265",
        }
    }

    /// 对端是否能按帧号补发（保留了近期编码帧）。
    pub fn supports_retransmit(&self) -> bool {
        self.peer_caps & CAP_RETRANSMIT != 0
    }

    /// 打开/关闭补发请求（诊断用）。
    ///
    /// 关掉后缺口不会被补回来，画面上会真的缺帧——这正是验证码率自适应与前向纠错需要的场景；
    /// 正常补发会把人为丢的帧全部救回（gaps=0），自适应于是永远不触发。
    pub fn set_retransmit_enabled(&mut self, enabled: bool) {
        self.retransmit_enabled = enabled;
        if !enabled {
            self.missing_frames.clear();
        }
    }
    /// 把本地文件发给被控端，等对方落盘结果。
    ///
    /// 传输期间画面仍在到达：帧事件被丢弃，但心跳照常应答，长传输不会把会话拖死。
    /// 本函数不设内置超时（文件可能很大，合理的时限只能由上层决定）。返回 FileResult：ok=false 时写入字节数一并带回。
    pub async fn send_file(&mut self, path: &Path) -> Result<FileResult, ClientError> {
        self.send_file_at(path, "").await
    }

    /// 开始一次上传：发 FileStart，等对端 FileAccept，然后把进度存进会话状态。
    ///
    /// `next_event` 调度独立发送任务，每次最多一个块在途（见 `pump_upload`）；调用方照常收帧并处理进度。
    /// 结果通过 `ClientEvent::FileResult` 回来。
    pub async fn begin_upload(&mut self, path: &Path, dir: &str) -> Result<u32, ClientError> {
        self.begin_upload_inner(path, dir, false).await
    }

    /// 目录树里的一层：即使相对目录是空串（树根文件），也走带目录的消息。
    ///
    /// begin_upload 见到空 dir 会发 FileStart，接收端就分不清「单文件」与「目录树的根层文件」，后者记不进接收清单，下次只能整份重传。
    pub async fn begin_upload_tree(&mut self, path: &Path, dir: &str) -> Result<u32, ClientError> {
        self.begin_upload_inner(path, dir, true).await
    }

    async fn begin_upload_inner(
        &mut self,
        path: &Path,
        dir: &str,
        force_tree: bool,
    ) -> Result<u32, ClientError> {
        if self.upload.is_some() {
            return Err(ClientError::File("已有一个文件正在发送".into()));
        }
        let mut sender = FileSender::open(path)?;
        let transfer_id = self.next_transfer_id;
        self.next_transfer_id = self.next_transfer_id.wrapping_add(1).max(1);
        let total = sender.size();

        let dir = dir.trim();
        let as_tree = force_tree || !dir.is_empty();
        if !as_tree {
            self.writer
                .send(&Message::FileStart(FileStart {
                    transfer_id,
                    name: sender.name().to_string(),
                    size: total,
                    sha256: sender.digest(),
                }))
                .await?;
        } else if self.supports_file_tree() {
            self.writer
                .send(&Message::FileStartTree(FileStartTree {
                    transfer_id,
                    dir: dir.to_string(),
                    name: sender.name().to_string(),
                    size: total,
                    sha256: sender.digest(),
                }))
                .await?;
        } else {
            tracing::warn!(
                event = "file_tree_unsupported",
                dir,
                force_tree,
                "对端不支持目录结构，退化为平铺到接收目录"
            );
            self.writer
                .send(&Message::FileStart(FileStart {
                    transfer_id,
                    name: sender.name().to_string(),
                    size: total,
                    sha256: sender.digest(),
                }))
                .await?;
        }

        // 等接收方说"从第几字节开始"：被控端可能已经有了这份文件的前半截。
        // 这一步只等一个来回（通常是毫秒级），不影响画面流畅度。
        let offset = self.wait_file_accept(transfer_id).await?;
        if offset > 0 {
            sender.seek_to(offset)?;
            tracing::info!(
                event = "file_resume",
                transfer_id,
                offset,
                size = total,
                "对端已有部分内容，从该偏移续发"
            );
        }
        tracing::info!(
            event = "file_send_begin",
            transfer_id,
            name = sender.name(),
            size = total,
            offset,
            "开始发送文件"
        );

        self.upload = Some(Upload {
            transfer_id,
            sender,
            waiting_result: false,
            pending: None,
        });
        Ok(transfer_id)
    }

    /// 是否还有文件在发送（外壳据此显示进度、上层据此决定要不要再发起一个）。
    /// 诊断开关：下一次上传发到这么多字节时主动断链（只触发一次）。
    ///
    /// 验证脚本用它造出「传输到一半连接没了」这个场景：真实网络抖动没法复现，
    /// 而半路断链正是续传唯一需要证明的那件事。
    pub fn set_upload_drop_after(&mut self, bytes: Option<u64>) {
        self.upload_drop_after = bytes;
    }

    /// 给文件上传限速（kbit/s，None 或 0 = 不限）。
    ///
    /// 文件和画面走同一条连接，一个 4 GiB 的包不限速就能把视频挤成幻灯片；限速不改协议，只是让本地发送节奏慢下来。
    pub fn set_upload_rate(&mut self, kbps: Option<u32>) {
        self.upload_rate_kbps = kbps.filter(|v| *v > 0);
        self.rate_next_slot = None;
    }

    /// 一块数据在给定速率下该占多长时间（微秒）。纯函数，方便单测。
    ///
    /// 用「令牌槽」而不是「每秒窗口」：窗口法在每个窗口开头都允许一次性突发，平均速率会偏；令牌槽累加到同一时间轴，长期平均即设定值。
    fn pace_us(len: u64, bytes_per_sec: f64) -> u64 {
        if bytes_per_sec <= 0.0 {
            return 0;
        }
        (len as f64 / bytes_per_sec * 1_000_000.0) as u64
    }

    /// 按限速把这一块的发送时刻排到时间轴上，返回需要等待的时长（自由函数，单测不必先建一个真连接）。
    fn pace_slot(
        slot: &mut Option<std::time::Instant>,
        len: u64,
        bytes_per_sec: f64,
    ) -> Option<std::time::Duration> {
        let dur = std::time::Duration::from_micros(Self::pace_us(len, bytes_per_sec));
        let now = std::time::Instant::now();
        let base = match *slot {
            Some(prev) if prev > now => prev,
            _ => now,
        };
        let next = base + dur;
        *slot = Some(next);
        next.checked_duration_since(now).filter(|d| !d.is_zero())
    }

    /// 是否还有文件在发送（外壳据此显示进度、上层据此决定要不要再发起一个）。
    pub fn upload_active(&self) -> bool {
        self.upload.is_some()
    }

    /// 当前上传进度（发送中才有值）。
    ///
    /// 进度按**已发出的字节**算，不是已确认的字节：协议没有逐块确认，逐块等确认会把 64 KiB 的块拖成一次往返。
    /// 等 FileResult 才有最终结论，在那之前进度条只表示「本地发出去了多少」。
    pub fn upload_progress(&self) -> Option<UploadProgress> {
        let up = self.upload.as_ref()?;
        Some(UploadProgress {
            name: up.sender.name().to_owned(),
            sent: up.sender.sent(),
            total: up.sender.size(),
        })
    }

    /// 反向推送（拉取）的接收进度：（对端声明的文件名、已收字节、总字节）。
    ///
    /// 没有正在接收的文件时返回 None。先有 FileStart 才有名字与总大小，刚发出 pull 请求的那一小段时间这里还是 None。
    pub fn recv_progress(&self) -> Option<(String, u64, u64)> {
        self.recv.as_ref().and_then(|rx| rx.active_progress())
    }

    /// 推进有界异步上传，保留跨输入唤醒的发送状态。
    ///
    /// 最多保留一个在途块；限速只调整下一块的可发送时间，不在接收循环里等待写出或睡眠。
    async fn pump_upload(&mut self) -> Result<(), ClientError> {
        let Some(up) = self.upload.as_mut() else {
            return Ok(());
        };
        if let Some(pending) = &mut up.pending {
            if !pending.0.is_finished() {
                return Ok(());
            }
            let result = (&mut pending.0)
                .await
                .map_err(|e| ClientError::File(e.to_string()))?;
            up.pending = None;
            result?;
        }
        if up.waiting_result {
            return Ok(());
        }
        if let Some(limit) = self.upload_drop_after {
            let sent = up.sender.sent();
            if sent >= limit {
                self.upload_drop_after = None;
                return Err(ClientError::Injected(format!(
                    "diagnostic upload drop after {sent} bytes"
                )));
            }
        }
        let input_age = self
            .last_input_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|at| at.elapsed());
        if input_age.is_some_and(|age| age < std::time::Duration::from_millis(20)) {
            self.upload_yields += 1;
            return Ok(());
        }
        // Limit rates by eligibility time, never sleep inside the receive loop.
        if self
            .rate_next_slot
            .is_some_and(|at| at > std::time::Instant::now())
        {
            return Ok(());
        }
        let transfer_id = up.transfer_id;
        let writer = self.writer.clone();
        // Keep rate-limited bursts near 4 ms, not a whole 64 KiB/50 ms at
        // 10 Mbps. Kernel-buffered bytes cannot be preempted by later input.
        let rate_budget = self
            .upload_rate_kbps
            .map_or(64 * 1024, |kbps| (kbps as usize / 2).clamp(1024, 64 * 1024));
        let interactive_budget =
            if input_age.is_some_and(|age| age < std::time::Duration::from_millis(250)) {
                8 * 1024
            } else {
                64 * 1024
            };
        let chunk_budget = writer
            .packet_budget()
            .min(rate_budget)
            .min(interactive_budget);
        let job = if let Some(chunk) = up.sender.next_chunk_sized(chunk_budget)? {
            if let Some(kbps) = self.upload_rate_kbps {
                Self::pace_slot(
                    &mut self.rate_next_slot,
                    chunk.len() as u64,
                    f64::from(kbps) * 125.0,
                );
            }
            tokio::spawn(async move {
                writer
                    .send(&Message::FileChunk(FileChunk {
                        transfer_id,
                        data: chunk,
                    }))
                    .await
            })
        } else {
            let sha256 = up.sender.digest();
            up.waiting_result = true;
            // This job owns BOTH final messages: input wakeups cannot cancel
            // the gap between digest and finish and strand the upload.
            tokio::spawn(async move {
                writer
                    .send(&Message::FileVerify(FileVerify {
                        transfer_id,
                        sha256,
                    }))
                    .await?;
                writer
                    .send(&Message::FileFinish(FileFinish { transfer_id }))
                    .await
            })
        };
        up.pending = Some(PendingUpload(job));
        Ok(())
    }

    /// 把本地文件发给被控端，等对方落盘结果（一次性版本）。
    ///
    /// 内部就是 begin_upload + 在自己事件循环里等 FileResult；需要画面继续更新的调用方不要用它，应 begin_upload 后继续走自己的 next_event。
    pub async fn send_file_at(
        &mut self,
        path: &Path,
        dir: &str,
    ) -> Result<FileResult, ClientError> {
        let transfer_id = self.begin_upload(path, dir).await?;
        self.wait_file_result(transfer_id).await
    }

    /// 同 send_file_at，但强制走带目录的消息（目录树的树根文件用）。
    pub async fn send_file_tree_at(
        &mut self,
        path: &Path,
        dir: &str,
    ) -> Result<FileResult, ClientError> {
        let transfer_id = self.begin_upload_tree(path, dir).await?;
        self.wait_file_result(transfer_id).await
    }

    async fn wait_file_result(&mut self, transfer_id: u32) -> Result<FileResult, ClientError> {
        loop {
            match self.next_event().await? {
                ClientEvent::FileResult(r) if r.transfer_id == transfer_id => return Ok(r),
                ClientEvent::FileCancel(c) if c.transfer_id == transfer_id => {
                    return Err(ClientError::File(format!("对端取消传输：{}", c.reason)));
                }
                ClientEvent::Closed => return Err(ClientError::Closed),
                _ => {}
            }
        }
    }

    /// 被控端当前是否锁屏（只反映最近一次通告；未收到通告时为 false）。
    pub fn remote_locked(&self) -> bool {
        self.remote_locked
    }

    /// 被控端最近一条需要向用户解释的通告（已收到 CaptureResumed 时返回 None）。
    pub fn last_notice(&self) -> Option<&Notice> {
        self.last_notice.as_ref()
    }

    /// 对端是否支持文件传输。
    pub fn supports_file_transfer(&self) -> bool {
        self.peer_caps & CAP_FILE_TRANSFER != 0
    }

    /// 对端是否能把相对目录还原出来。
    pub fn supports_file_tree(&self) -> bool {
        self.peer_caps & CAP_FILE_TREE != 0
    }

    /// 主动挂断。
    pub async fn shutdown(&mut self) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(200),
            self.writer.send(&Message::Bye),
        )
        .await;
        if let Some(connection) = &self.quic {
            connection.close(0u32.into(), b"session ended");
            // The IO driver needs a live runtime to transmit the close. Mobile
            // tears its per-session runtime down immediately after this call.
            if let Some(endpoint) = &self.endpoint {
                let _ = tokio::time::timeout(
                    std::time::Duration::from_millis(200),
                    endpoint.wait_idle(),
                )
                .await;
            }
        }
    }

    pub fn stats(&mut self) -> StatsSnapshot {
        let mut snapshot = self.stats.snapshot();
        snapshot.stream_settings = self.stream_settings;
        snapshot
    }

    /// 呈现完一帧后回填计时（窗口 BitBlt 或共享内存发布都算）。
    ///
    /// 返回（解码完成 → 呈现, 到达 → 呈现）微秒；不调用它的话端到端总时长会缺最后一段，「呈现慢」就看不出来。
    pub fn take_presentation(&mut self) -> Option<PresentationToken> {
        self.stats.take_presentation()
    }
    pub fn finish_presentation(&mut self, token: PresentationToken, elapsed_us: u64) -> u64 {
        self.stats.finish_presentation(token, elapsed_us)
    }

    pub fn on_frame_presented(&mut self, sink: PresentSink) -> Option<(u64, u64)> {
        self.stats.on_frame_presented(sink)
    }

    /// 两端是否同一台机器（只有回环的延迟数字能直接当真）。
    pub fn same_host(&self) -> bool {
        self.stats.same_host()
    }

    pub fn decoder_name(&self) -> &'static str {
        self.decoder_name
    }

    /// 这段会话是否直接复用了上一段留下的解码器（没有重新初始化）。
    pub fn decoder_resumed(&self) -> bool {
        self.decoder_resumed
    }

    /// 把解码器交还给插槽，留给下一次重连复用。
    ///
    /// 调用后本会话不再具备解码能力，只应在收尾阶段调用；不能等 Drop——Drop 时机由上层作用域决定，赶不上下一次 connect。
    pub fn park_decoder(&mut self) {
        let Some(slot) = self.decoder_slot.as_ref() else {
            return;
        };
        let Some(decoder) = self.decoder.take() else {
            return;
        };
        slot.put(CarriedDecoder {
            codec: self.codec,
            cfg: self.dec_cfg,
            name: self.decoder_name,
            decoder,
        });
        tracing::info!(
            event = "decoder_parked",
            decoder = self.decoder_name,
            width = self.dec_cfg.width,
            height = self.dec_cfg.height,
            "会话收尾，解码器留给重连复用"
        );
    }

    // -----------------------------------------------------------------------
    // 会话中换腿（P2P ↔ 中继）
    // -----------------------------------------------------------------------

    /// 当前这条腿健康吗？该不该换、为什么换。
    ///
    /// 采样口径在这里写死，避免调用方各自解读：`since_frame_ms` = 距上一帧**到达**的时间（解码抖动不算链路问题）；
    /// `rtt_ms` = 最近的平滑 RTT；`loss_pct` = 最近一个 2 秒窗口内 gaps/(frames+gaps)。
    fn health_sample(&mut self) -> LegHealthSample {
        let now = std::time::Instant::now();
        let since_frame_ms = self
            .last_arrival
            .map(|t| now.duration_since(t).as_millis() as u64)
            .unwrap_or(u64::MAX);
        let since_frame_ms = if self.video_idle && (self.quic.is_none() || since_frame_ms <= 8_000)
        {
            0
        } else {
            since_frame_ms
        };
        let snap = self.stats.snapshot();
        let rtt_ms = (snap.rtt_us / 1000) as u32;
        if rtt_ms > RTT_BAD_MS {
            self.rtt_bad_since.get_or_insert(now);
        } else {
            self.rtt_bad_since = None;
        }
        let rtt_bad_for_ms = self
            .rtt_bad_since
            .map(|t| now.duration_since(t).as_millis() as u64)
            .unwrap_or(0);
        // 丢包率用滑动窗口而不是整场会话：整场平均会把"刚才这 5 秒全军覆没"稀释掉。
        let (frames, gaps) = (snap.frames, snap.gaps);
        let loss_pct = match self.loss_win {
            Some((at, f0, g0)) if now.duration_since(at) >= std::time::Duration::from_secs(2) => {
                let df = frames.saturating_sub(f0);
                let dg = gaps.saturating_sub(g0);
                self.loss_win = Some((now, frames, gaps));
                if df + dg == 0 {
                    0.0
                } else {
                    dg as f32 * 100.0 / (df + dg) as f32
                }
            }
            // 窗口还没满：用整场累计做一个保守估计（会话刚开始时样本少，别急着判死）。
            _ => {
                let total = frames + gaps;
                if total == 0 {
                    0.0
                } else {
                    gaps as f32 * 100.0 / total as f32
                }
            }
        };
        LegHealthSample {
            since_frame_ms,
            rtt_ms,
            rtt_bad_for_ms,
            loss_pct,
            transport_error: false,
        }
    }

    /// 换腿是否还在节流窗口内（60 秒最多 3 次）。
    fn leg_switch_allowed(&mut self, now: std::time::Instant) -> bool {
        self.leg_switches.allow(now)
    }

    /// 健康巡检：每个 [`HEALTH_TICK`] 调一次。
    ///
    /// 直连/打洞：命中任一条件就换到中继（有中继配置时）；中继：稳定 30 秒后允许**试探一次**回切直连，失败退避 120 秒，绝不把用户踢回「重连」界面。
    async fn service_health(&mut self) {
        // 只在**进入稳态之后**才参与判定：首帧之前本来就没有帧，按「800 ms 没帧」换腿会把每一次正常建连都打断。
        // 换腿要救的是「已经看得到画面、突然不动了」，不是「还没看到画面」。
        if self.state != SessionStage::Streaming || !self.can_relink() {
            return;
        }
        let sample = self.health_sample();
        let now = std::time::Instant::now();

        if self.route != "relay" {
            let Some(reason) = leg_switch_reason(&sample) else {
                return;
            };
            // 回切后的观察期内又触发：说明直连并没真的恢复，退回中继并退避。
            let direct_unproven = self.direct_confirm_until.is_some_and(|t| now < t);
            if direct_unproven {
                tracing::warn!(
                    event = "leg_probe_reverted",
                    reason = reason.as_str(),
                    "回切直连后又出现异常，退回中继并推迟下一次试探"
                );
                self.relay_probe_after = Some(now + RELAY_RETRY_BACKOFF);
            }
            if let Err(e) = self.failover(reason).await {
                tracing::warn!(event = "leg_switch_failed", error = %e, "换腿失败，交给上层按退避重连");
            }
            return;
        }

        // ---- 已经在走中继 ----
        //
        // 判据是 relay_probe_due（纯函数，有单测）：没有打洞参数时干脆不试探——relink(false) 只会再连一次中继。
        // 上一次后台试探可能已经跑完：先收尾（成功/失败都在这里落日志）。
        self.poll_relay_probe().await;
        if self.probe_task.is_some() {
            return;
        }
        if !relay_probe_due(
            now,
            self.relay_since,
            self.relay_probe_after,
            &sample,
            self.cfg.punch.is_some(),
        ) {
            return;
        }
        tracing::info!(
            event = "leg_probe_direct",
            reason = "relay_stable",
            "中继已稳定，试探回切直连"
        );
        // 立刻占位：本次试探即使被打断/中途失败，也要等满退避才再试一次。
        // 这是"超时不收敛"的防线——不占位时上层每 200 ms 取消一次 next_event，
        // 试探就会变成每 200 ms 重开一次，永远等不到结果。
        self.relay_probe_after = Some(now + RELAY_RETRY_BACKOFF);
        // 连接放到后台跑：上层用 200 ms 的 timeout 轮询 next_event（取剪贴板），
        // 内联 await 的连接会被反复取消。spawn 之后中继腿照常读帧，试探自己跑完。
        if self.decoder_slot.is_none() {
            self.decoder_slot = Some(DecoderSlot::new());
        }
        let cfg = self.cfg.clone();
        let slot = self.decoder_slot.clone();
        let factory = self.decoder_factory.clone();
        self.probe_task = Some(tokio::spawn(async move {
            match tokio::time::timeout(
                PROBE_TIMEOUT,
                Self::connect_full(&cfg, factory, slot, false),
            )
            .await
            {
                Ok(result) => result,
                // 后台试探也要有上限：打洞预算 + TLS 握手都算在里面，超了就放弃。
                Err(_) => Err(ClientError::NoRoute("回切试探超时".to_string())),
            }
        }));
    }

    /// 收尾后台跑着的回切试探（非阻塞：还没跑完就直接返回）。
    ///
    /// 拆成"后台连接 + 这里收尾"两步是为了取消安全：连接在后台任务里跑，
    /// 上层取消 next_event 不会把它掐断，也不会留下"解码器停在插槽里"的半截状态。
    async fn poll_relay_probe(&mut self) {
        let Some(handle) = self.probe_task.as_ref() else {
            return;
        };
        if !handle.is_finished() {
            return;
        }
        let Some(handle) = self.probe_task.take() else {
            return;
        };
        let now = std::time::Instant::now();
        match handle.await {
            Ok(Ok(fresh)) => {
                self.adopt_transport(fresh);
                match classify_probe(self.route) {
                    ProbeOutcome::Switched => {
                        self.leg_switches.record(now);
                        self.relay_since = None;
                        self.relay_probe_after = None;
                        self.direct_confirm_until = Some(now + DIRECT_CONFIRM_FOR);
                        tracing::info!(
                            event = "leg_switch",
                            from = "relay",
                            to = self.route,
                            leg = self.route,
                            reason = "probe_direct",
                            gap_ms = 0,
                            "回切直连成功（观察期内若再异常会退回中继）"
                        );
                    }
                    ProbeOutcome::StillRelay => {
                        // 保留 relay_since（中继的稳定起点不能重置）、退避 120 秒、
                        // 不记换腿额度：这条会话还在中继上好好跑着，等下次再试。
                        self.relay_probe_after = Some(now + RELAY_RETRY_BACKOFF);
                        tracing::warn!(
                            event = "leg_probe_failed",
                            leg = self.route,
                            reason = "still_relay",
                            retry_in_ms = RELAY_RETRY_BACKOFF.as_millis() as u64,
                            "回切直连没生效（重新连上的还是中继），继续走中继"
                        );
                    }
                }
            }
            Ok(Err(e)) => {
                // 关键：这里**不**把错误抛给上层。旧的中继会话还在，继续用就好。
                self.relay_probe_after = Some(now + RELAY_RETRY_BACKOFF);
                tracing::warn!(
                    event = "leg_probe_failed",
                    error = %e,
                    retry_in_ms = RELAY_RETRY_BACKOFF.as_millis() as u64,
                    "回切直连失败，继续走中继"
                );
            }
            Err(e) => {
                self.relay_probe_after = Some(now + RELAY_RETRY_BACKOFF);
                tracing::warn!(
                    event = "leg_probe_failed",
                    reason = "probe_aborted",
                    error = %e,
                    retry_in_ms = RELAY_RETRY_BACKOFF.as_millis() as u64,
                    "回切试探被中断，继续走中继"
                );
            }
        }
    }

    /// 放弃旧腿之前尽力告诉对端「这段会话结束了」。
    ///
    /// 被控端是**单会话**的：只有收到 Bye（或自己读到断链）才会结束当前会话回到 accept 循环。
    /// 换腿时旧腿往往只是「没有帧」而连接还活着，不打招呼对端就一直占着会话，新腿连不上。
    /// 只发给旧腿且最多等 RELEASE_BYE_TIMEOUT；**只有换腿（真的放弃旧腿）才调用**，回切试探不能调。
    async fn release_peer(&mut self, reason: LegSwitchReason) {
        match tokio::time::timeout(RELEASE_BYE_TIMEOUT, self.writer.send(&Message::Bye)).await {
            Ok(Ok(())) => tracing::info!(
                event = "leg_release",
                leg = self.route,
                reason = reason.as_str(),
                "已通知对端结束旧会话"
            ),
            Ok(Err(e)) => tracing::debug!(
                event = "leg_release_failed",
                leg = self.route,
                error = %e,
                "旧腿发不出 Bye（多半已经断了），继续换腿"
            ),
            Err(_) => tracing::debug!(
                event = "leg_release_timeout",
                leg = self.route,
                "旧腿发 Bye 超时，继续换腿"
            ),
        }
    }

    /// 换腿：按配置重建连接（有中继就强制先走中继），成功后把新传输换进本实例。
    ///
    /// 全程不发「会话断开」事件：画面停在最后一帧，阶段走 `Restarting`，新会话首帧由既有的首帧门控接管。
    async fn failover(&mut self, reason: LegSwitchReason) -> Result<(), ClientError> {
        let now = std::time::Instant::now();
        if !self.leg_switch_allowed(now) {
            tracing::warn!(
                event = "leg_switch_blocked",
                reason = reason.as_str(),
                switches = self.leg_switches.len(now),
                "60 秒内换腿次数已达上限，先稳住不再折腾"
            );
            return Ok(());
        }
        let from = self.route;
        let relay_ready = self.cfg.relay.is_some() || self.cfg.relay_fallback.is_some();
        let to = if relay_ready { "relay" } else { "direct" };
        let gap_ms = self
            .last_arrival
            .map(|t| t.elapsed().as_millis() as u64)
            .unwrap_or(u64::MAX);
        let note = if relay_ready {
            "正在切换到中继"
        } else {
            "正在重连"
        };
        self.report_stage_note(SessionStage::Restarting, note);
        // 放弃旧腿之前先跟对端道别（尽力而为，细节见 release_peer）。
        // 这条是「换腿能不能成」的关键：被控端同一时刻只服务一个会话，收不到结束信号就一直待在旧会话里，
        // 新腿（尤其经中继的那条）连上去只会干等配对 + TLS 超时。
        self.release_peer(reason).await;
        match self.relink(relay_ready).await {
            Ok(()) => {
                // 换腿时刻取「连完之后」：中继等配对可能要好几秒，
                // 用发起时刻会让节流窗口与 relay_since 都偏早。
                let done = std::time::Instant::now();
                self.leg_switches.record(done);
                let now_relay = self.route == "relay";
                self.relay_since = if now_relay { Some(done) } else { None };
                self.direct_confirm_until = None;
                tracing::info!(
                    event = "leg_switch",
                    from,
                    to = self.route,
                    leg = self.route,
                    reason = reason.as_str(),
                    gap_ms,
                    "已换腿，等待新会话首个关键帧"
                );
                Ok(())
            }
            Err(e) => {
                tracing::warn!(
                    event = "leg_switch_failed",
                    from,
                    to,
                    reason = reason.as_str(),
                    error = %e,
                    "换腿失败"
                );
                Err(e)
            }
        }
    }

    /// 重建连接但**保留本实例**：解码器、回调、统计与上传队列都留在原地。
    ///
    /// 与「上层重新 connect」的唯一关键区别是解码器不被重建：换编码后冻结的根因就是重建后又拿 P 帧开解，这里复用同一个 DecoderSlot。
    pub async fn relink(&mut self, force_relay: bool) -> Result<(), ClientError> {
        // 没有复用一个可用的插槽时先建一个：保证本次换腿不会重建解码器。
        if self.decoder_slot.is_none() {
            self.decoder_slot = Some(DecoderSlot::new());
        }
        let had_decoder = self.decoder.is_some();
        if had_decoder {
            self.park_decoder();
        }
        let slot = self.decoder_slot.clone();
        let mut cfg = self.cfg.clone();
        if force_relay && cfg.relay.is_none() {
            // 服务端目录里的中继只在换腿时启用：首次建连仍按直连计划走。
            cfg.relay = cfg.relay_fallback.clone();
        }
        match Self::connect_full(&cfg, self.decoder_factory.clone(), slot, force_relay).await {
            Ok(fresh) => {
                self.adopt_transport(fresh);
                Ok(())
            }
            Err(e) => {
                // 旧腿的传输还在（上层可能继续用）：把解码器取回来自救。
                if had_decoder {
                    self.restore_decoder();
                }
                Err(e)
            }
        }
    }

    /// 把停放在插槽里的解码器取回来（换腿失败后的回滚）。
    fn restore_decoder(&mut self) {
        let Some(slot) = self.decoder_slot.clone() else {
            return;
        };
        if let Some(carried) = slot.take_match(self.codec, self.dec_cfg) {
            self.decoder = Some(carried.decoder);
            self.decoder_name = carried.name;
            self.decoder_resumed = true;
        }
    }

    /// 把新会话的传输与对端信息换进本实例，并清空所有「跟帧号绑死」的状态。
    ///
    /// 帧号是**会话级**的：新会话从 0 开始，旧的重排/缺口/等待状态必须全部丢掉，否则旧帧号会变成永久缺口，每帧都等 250 ms 再跳过。
    fn adopt_transport(&mut self, mut fresh: Client) {
        self.reader = fresh.reader;
        self.writer = fresh.writer;
        *self.input_writer.lock().unwrap_or_else(|e| e.into_inner()) = self.writer.clone();
        self.decoder = fresh.decoder.take();
        self.decoder_name = fresh.decoder_name;
        self.decoder_resumed = fresh.decoder_resumed;
        self.dec_cfg = fresh.dec_cfg;
        self.codec = fresh.codec;
        self.quic = fresh.quic.take();
        self.endpoint = fresh.endpoint.take();
        self.route = fresh.route;
        self.peer_ip = fresh.peer_ip;
        // 换腿后脚本/排障需要一行明确的"现在走哪条腿"（与建连时那一行同格式）。
        tracing::info!(
            event = "session_leg",
            leg = self.route,
            "换腿完成，新腿就位"
        );
        self.peer_caps = fresh.peer_caps;
        self.peer_pubkey = std::mem::take(&mut fresh.peer_pubkey);
        self.peer_device_id = std::mem::take(&mut fresh.peer_device_id);
        self.peer_device_name = std::mem::take(&mut fresh.peer_device_name);
        self.peer_session_id = fresh.peer_session_id;
        self.outputs.clear();
        self.cursor_cur = None;
        self.cursor_prev = None;
        self.cursor_shape = None;
        self.cursor_shapes.clear();
        self.cursor_anim = None;

        self.reassembler = Reassembler::new();
        self.order.clear();
        self.next_frame = None;
        self.last_frame_id = None;
        self.missing_frames.clear();
        self.hold_until = None;
        self.skipping = false;
        self.hold_keyframe_until = None;
        self.want_keyframe = true;
        self.frames_delivered = 0;
        self.recovery_keyframe_requested = false;
        self.awaiting_first_idr = matches!(self.codec, CodecId::H264AnnexB | CodecId::H265AnnexB);
        self.last_arrival = Some(std::time::Instant::now());
        self.video_idle = false;
        self.stats.reset_frame_timing();
        self.last_peer_activity = fresh.last_peer_activity;
        self.rtt_bad_since = None;
        {
            let snap = self.stats.snapshot();
            self.loss_win = Some((std::time::Instant::now(), snap.frames, snap.gaps));
        }
        // 新会话刚发了 StartStream 与 RequestKeyframe：等首帧。
        self.state = SessionStage::StartStream;
        // fresh 的剩余字段（stats/upload/recorder…）随作用域丢弃：本实例保留自己那套。
    }

    /// 诊断用：把「最近一次收到帧」的时刻往前拨，人为制造一次帧停顿。
    ///
    /// 健康巡检只看 last_arrival 距今多久，把起点往前拨等价于「已经这么久没帧」；只影响判定，不动帧数据本身。
    pub fn force_frame_stall(&mut self, stalled_for: std::time::Duration) {
        self.last_arrival = Some(std::time::Instant::now() - stalled_for);
    }

    /// 这段会话能不能把 QUIC 连接迁移到新套接字（只有 QUIC/打洞直连才行）。
    pub fn can_migrate(&self) -> bool {
        self.endpoint.is_some() && self.quic.is_some()
    }

    /// 当前 QUIC 端点的本地地址（迁移前后各取一次，日志里看得出端口变没变）。
    pub fn endpoint_local_addr(&self) -> Option<std::net::SocketAddr> {
        self.endpoint.as_ref().and_then(|e| e.local_addr().ok())
    }

    /// 把 QUIC 端点 rebind 到一个新的本地套接字（换网后省掉重握手），返回「旧地址 → 新地址」的人读描述。
    ///
    /// 调用方**必须**自己验证迁移是否成功：rebind 只保证套接字换了，QUIC 路径校验与对端 NAT 是否放行是另一回事。
    /// 验证方式就是「迁移后还能不能收到帧」——收不到就回退完整重连。
    pub fn rebind_local(&mut self) -> Result<String, ClientError> {
        let Some(endpoint) = self.endpoint.as_ref() else {
            return Err(ClientError::Quic("这段会话没有可迁移的 QUIC 端点".into()));
        };
        let before = self
            .endpoint_local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "未知".to_string());
        hrafnspan_quic::rebind_client_endpoint(endpoint)
            .map_err(|e| ClientError::Quic(format!("迁移套接字失败: {e}")))?;
        let after = self
            .endpoint_local_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "未知".to_string());
        Ok(format!("{before} -> {after}"))
    }
}

#[cfg(test)]
mod race_policy_tests {
    use super::*;

    fn auto_transport_identity() -> hrafnspan_tls::TlsIdentity {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-auto-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        hrafnspan_tls::TlsIdentity::load_or_create(&dir).unwrap()
    }

    #[tokio::test]
    async fn auto_prefers_quic_and_exchanges_control_messages() {
        let identity = auto_transport_identity();
        let endpoint = hrafnspan_quic::server_endpoint_with(
            "127.0.0.1:0".parse().unwrap(),
            &identity,
            Congestion::Bbr,
        )
        .unwrap();
        let cfg = ClientConfig {
            connect: endpoint.local_addr().unwrap().to_string(),
            prefer_quic: true,
            tls: TlsMode::Require,
            ..ClientConfig::default()
        };
        let server = tokio::spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            let mut ctrl = hrafnspan_quic::accept_control(&conn).await.unwrap();
            assert_eq!(ctrl.recv().await.unwrap(), Message::Ping(11));
            ctrl.send(&Message::Pong(11)).await.unwrap();
            // Retain the endpoint until the client has received the reply.
            let _ = ctrl.recv().await;
        });
        let mut channel = Client::open_channel(&cfg, &|_| {}, false).await.unwrap();
        assert!(channel.quic.is_some());
        channel.conn.send(&Message::Ping(11)).await.unwrap();
        assert_eq!(channel.conn.recv().await.unwrap(), Message::Pong(11));
        drop(channel);
        server.abort();
    }

    #[tokio::test]
    async fn auto_falls_back_to_encrypted_tcp_when_udp_is_unavailable() {
        let identity = auto_transport_identity();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = ClientConfig {
            connect: listener.local_addr().unwrap().to_string(),
            prefer_quic: true,
            tls: TlsMode::Require,
            ..ClientConfig::default()
        };
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let tls = hrafnspan_tls::accept(tcp, hrafnspan_tls::server_config(&identity).unwrap())
                .await
                .unwrap();
            let mut conn = Connection::from_stream(tls);
            assert_eq!(conn.recv().await.unwrap(), Message::Ping(12));
            conn.send(&Message::Pong(12)).await.unwrap();
        });
        let mut channel = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            Client::open_channel(&cfg, &|_| {}, false),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(channel.quic.is_none());
        channel.conn.send(&Message::Ping(12)).await.unwrap();
        assert_eq!(channel.conn.recv().await.unwrap(), Message::Pong(12));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn punch_only_refuses_direct_quic_and_relay_fallback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut cfg = ClientConfig {
            connect: listener.local_addr().unwrap().to_string(),
            punch_only: true,
            ..ClientConfig::default()
        };
        let report = |_| {};
        assert!(matches!(
            Client::open_channel(&cfg, &report, false).await,
            Err(ClientError::NoRoute(_))
        ));
        cfg.relay = Some(RelayEndpoint {
            addr: cfg.connect.clone(),
            room: "public-only".into(),
            token: None,
        });
        cfg.punch = Some(hrafnspan_relay::PunchConfig::default());
        assert!(matches!(
            Client::open_channel(&cfg, &report, true).await,
            Err(ClientError::NoRoute(_))
        ));
        cfg.transport = Transport::Quic;
        assert!(matches!(
            Client::open_channel(&cfg, &report, false).await,
            Err(ClientError::NoRoute(_))
        ));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(30), listener.accept())
                .await
                .is_err()
        );
    }

    fn cfg_with(relay: bool, punch: bool) -> ClientConfig {
        ClientConfig {
            relay: relay.then(|| RelayEndpoint {
                addr: "127.0.0.1:7000".to_string(),
                room: "room-race".to_string(),
                token: None,
            }),
            punch: punch.then(hrafnspan_relay::PunchConfig::default),
            ..ClientConfig::default()
        }
    }

    /// 退避档位：前几档密、末档 64 s，且超出表长不再增长（停在末档）。
    ///
    /// 「停在末档」是刻意的：无限增长会让恢复变得不可预期，而打洞成功与否跟 NAT 映射刷新时机有关。
    #[test]
    fn punch_backoff_is_exponential_and_capped() {
        use std::time::Duration;
        assert_eq!(punch_backoff_delay(1), Duration::from_millis(1_000));
        assert_eq!(punch_backoff_delay(2), Duration::from_millis(1_000));
        assert_eq!(punch_backoff_delay(3), Duration::from_millis(2_000));
        assert_eq!(punch_backoff_delay(4), Duration::from_millis(4_000));
        assert_eq!(punch_backoff_delay(9), Duration::from_millis(64_000));
        // 越界（第 10 次及以后）必须停在末档，而不是 panic 或回绕。
        assert_eq!(punch_backoff_delay(10), Duration::from_millis(64_000));
        assert_eq!(punch_backoff_delay(u32::MAX), Duration::from_millis(64_000));
    }

    /// 配了打洞就必须串行：否则竞速的三条尝试各自去打洞，同一设备会自己配自己。
    #[test]
    fn punch_forces_the_race_serial() {
        let cfg = cfg_with(true, true);
        let policy = crate::race::RacePolicy::default();
        assert_eq!(policy.max_parallel, 3, "默认档位仍是错峰 3 条");
        let got = Client::effective_race_policy(&cfg, &policy);
        assert_eq!(got.mode, crate::race::RaceMode::Serial);
        assert_eq!(got.effective_parallel(8), 1);
    }

    /// 没有打洞就保持用户选的并发形态（连接竞速本身的收益不能被顺手削掉）。
    #[test]
    fn race_policy_is_untouched_without_punch() {
        let cfg = cfg_with(true, false);
        let policy = crate::race::RacePolicy::default();
        let got = Client::effective_race_policy(&cfg, &policy);
        assert_eq!(got, policy);
    }
}

#[cfg(test)]
mod loopback_tests {
    use super::is_loopback_addr;

    #[test]
    fn detects_loopback_addresses() {
        assert!(is_loopback_addr("127.0.0.1:9704"));
        assert!(is_loopback_addr("localhost:9704"));
        assert!(is_loopback_addr("[::1]:9704"));
        // 不带端口也要能判（别把 rsplit 的成功当成本次调用的前提）。
        assert!(is_loopback_addr("127.0.0.1"));
        assert!(!is_loopback_addr("192.168.1.10:9704"));
        assert!(!is_loopback_addr("viewer.example.com:443"));
        assert!(!is_loopback_addr("[2001:db8::1]:9704"));
    }
}

#[cfg(test)]
mod cursor_anim_tests {
    use super::pick_anim_frame;

    #[test]
    fn picks_frame_by_elapsed_time_and_loops() {
        let ids = [10, 11, 12];
        let durs = [50u16, 50, 100];
        let total = 200;
        assert_eq!(pick_anim_frame(&ids, &durs, total, 0), Some(10));
        assert_eq!(pick_anim_frame(&ids, &durs, total, 49), Some(10));
        assert_eq!(pick_anim_frame(&ids, &durs, total, 50), Some(11));
        assert_eq!(pick_anim_frame(&ids, &durs, total, 99), Some(11));
        assert_eq!(pick_anim_frame(&ids, &durs, total, 100), Some(12));
        assert_eq!(pick_anim_frame(&ids, &durs, total, 199), Some(12));
        // 循环：200 ms 回到第 0 帧，2000 ms 也一样。
        assert_eq!(pick_anim_frame(&ids, &durs, total, 200), Some(10));
        assert_eq!(pick_anim_frame(&ids, &durs, total, 2000), Some(10));
    }

    #[test]
    fn handles_bad_or_empty_sequences() {
        assert_eq!(pick_anim_frame(&[], &[], 0, 0), None);
        // 长度对不上：宁可什么都不画，也不要按错位的时长取帧。
        assert_eq!(pick_anim_frame(&[1, 2], &[50], 50, 0), None);
        // 总时长为 0 时固定第 0 帧（坏数据也要看得见光标）。
        assert_eq!(pick_anim_frame(&[7, 8], &[50, 50], 0, 1234), Some(7));
    }
}

#[cfg(test)]
mod decoder_slot_tests {
    use super::*;

    struct FakeDecoder(&'static str);

    impl VideoDecoder for FakeDecoder {
        fn codec(&self) -> hrafnspan_proto::CodecId {
            hrafnspan_proto::CodecId::RawBgra
        }

        fn name(&self) -> &'static str {
            self.0
        }

        fn decode(
            &mut self,
            _data: &[u8],
        ) -> Result<Vec<DecodedFrame>, hrafnspan_codec::CodecError> {
            Ok(Vec::new())
        }
    }

    #[tokio::test]
    async fn hevc_fallback_is_retained_for_decoder_rebuilds() {
        let listener = hrafnspan_transport::Listener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let cfg = ClientConfig {
            connect: listener.local_addr().unwrap().to_string(),
            codec: CodecId::H265AnnexB,
            tls: TlsMode::Off,
            ..ClientConfig::default()
        };
        let (done, released) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            assert!(matches!(conn.recv().await.unwrap(), Message::Hello(_)));
            conn.send(&Message::HelloAck(HelloAck {
                device_pubkey: vec![],
                device_id: vec![],
                protocol_version: hrafnspan_proto::PROTOCOL_VERSION,
                server_name: "fallback-test".into(),
                device_name: "no-hevc".into(),
                session_id: 1,
                width: 64,
                height: 64,
                caps: 0,
            }))
            .await
            .unwrap();
            assert!(matches!(
                conn.recv().await.unwrap(),
                Message::StartStream(hrafnspan_proto::StartStream {
                    codec: CodecId::H264AnnexB,
                    ..
                })
            ));
            let _ = released.await;
        });
        let mut client = Client::connect_with(
            &cfg,
            Some(Arc::new(|_| Ok(Box::new(FakeDecoder("test-h264"))))),
        )
        .await
        .unwrap();
        assert_eq!(
            client.codec,
            CodecId::H264AnnexB,
            "resize and resume must use the negotiated H.264 codec"
        );
        client.peer_caps |= CAP_KEYFRAME_REQUEST;
        client.awaiting_first_idr = false;
        assert!(!client.discard_stale_video(150_000));
        assert!(client.discard_stale_video(500_000));
        assert!(client.awaiting_first_idr);
        assert!(client.want_keyframe);
        assert!(client.order.is_empty());
        client.codec = CodecId::RawBgra;
        assert!(!client.discard_stale_video(500_000));
        let _ = done.send(());
        server.await.unwrap();
    }

    fn carried(name: &'static str, width: u32, height: u32) -> CarriedDecoder {
        CarriedDecoder {
            codec: hrafnspan_proto::CodecId::RawBgra,
            cfg: DecoderConfig {
                width,
                height,
                fps: 30,
                bitrate_kbps: 0,
            },
            name,
            decoder: Box::new(FakeDecoder(name)),
        }
    }

    fn cfg(width: u32, height: u32) -> DecoderConfig {
        DecoderConfig {
            width,
            height,
            fps: 60,
            bitrate_kbps: 8000,
        }
    }

    #[test]
    fn same_size_decoder_is_handed_back() {
        let slot = DecoderSlot::new();
        slot.put(carried("mft-h264-hw", 1280, 720));
        let got = slot
            .take_match(hrafnspan_proto::CodecId::RawBgra, cfg(1280, 720))
            .expect("尺寸相同应当复用");
        assert_eq!(got.name, "mft-h264-hw");
        // 取走之后就空了：一个解码器只能交给一段会话。
        assert!(slot.is_empty());
    }

    #[test]
    fn size_change_drops_carried_decoder() {
        let slot = DecoderSlot::new();
        slot.put(carried("mft-h264-sw", 640, 360));
        assert!(slot
            .take_match(hrafnspan_proto::CodecId::RawBgra, cfg(1280, 720))
            .is_none());
        assert!(slot.is_empty());
    }

    #[test]
    fn codec_change_drops_carried_decoder() {
        let slot = DecoderSlot::new();
        slot.put(carried("mft-h264-hw", 1280, 720));
        assert!(slot
            .take_match(hrafnspan_proto::CodecId::H264AnnexB, cfg(1280, 720))
            .is_none());
        assert!(slot.is_empty());
    }
}

#[cfg(test)]
mod upload_progress_tests {
    use super::UploadProgress;

    fn progress(sent: u64, total: u64) -> UploadProgress {
        UploadProgress {
            name: "a.bin".into(),
            sent,
            total,
        }
    }

    #[test]
    fn percent_rounds_down_and_clamps() {
        assert_eq!(progress(0, 200).percent(), 0);
        assert_eq!(progress(100, 200).percent(), 50);
        // 99.5% 不能提前显示 100%：那会让人以为已经发完。
        assert_eq!(progress(199, 200).percent(), 99);
        // 进度按已发出算，理论上不会超；真超了也只显示 100%。
        assert_eq!(progress(500, 200).percent(), 100);
    }

    #[test]
    fn empty_file_is_complete() {
        // 0 字节文件发完就是完成态，不能因为除零报错或停在 0%。
        assert_eq!(progress(0, 0).percent(), 100);
    }
}

#[cfg(test)]
mod cursor_smoothing_tests {
    use super::interpolate_cursor_us;

    #[test]
    fn half_interval_extrapolates_half_a_step() {
        // 这里是「外推」而不是「插值」：采样 100→120 用了 10 ms，已过去 5 ms，指针应走到 130（120 + 20/2）。
        // 匀速时下一次采样正好落在 140，接得上；停下时会多走半格，看不出来。
        let got = interpolate_cursor_us((100, 100), (120, 100), 10_000, 5_000);
        assert_eq!(got, (130, 100));
    }

    #[test]
    fn never_extrapolates_further_than_one_interval() {
        // 超过一个间隔就停住：再往前是编造，停下时指针会过冲再弹回。
        let got = interpolate_cursor_us((100, 100), (120, 100), 10_000, 50_000);
        assert_eq!(got, (120, 100));
    }

    #[test]
    fn zero_interval_falls_back_to_current_sample() {
        let got = interpolate_cursor_us((100, 100), (120, 100), 0, 1);
        assert_eq!(got, (120, 100));
    }

    #[test]
    fn stationary_cursor_stays_put() {
        let got = interpolate_cursor_us((64, 32), (64, 32), 10_000, 3_000);
        assert_eq!(got, (64, 32));
    }
}
#[cfg(test)]
mod upload_rate_tests {
    use super::Client;

    #[test]
    fn chunk_duration_follows_the_rate() {
        // 64 KiB @ 500 KB/s（= 4000 kbit/s）就是 131 ms 一块。
        assert_eq!(Client::pace_us(65_536, 500_000.0), 131_072);
    }

    #[test]
    fn unlimited_rate_has_no_duration() {
        assert_eq!(Client::pace_us(65_536, 0.0), 0);
    }

    #[test]
    fn slots_accumulate_so_average_matches_the_rate() {
        // 连发 8 块的等待总量应当接近 8 × 131 ms：这是"平均速率"的定义，
        // 也是窗口法做不到的那件事（窗口会在每秒开头放行一整窗的突发）。
        let mut slot = None;
        let mut total = 0u64;
        for _ in 0..8 {
            total += Client::pace_slot(&mut slot, 65_536, 500_000.0)
                .map(|d| d.as_micros() as u64)
                .unwrap_or(0);
        }
        assert!(
            total >= 8 * 131_072,
            "累积等待 {total} 微秒，短于按速率算出的时长"
        );
    }
}

/// 校验并按请求组装 [`SetOutputMode`]。
///
/// 拆成独立函数是为了能在没有连接的情况下测：非法尺寸必须在碰 socket 之前报错，否则调用方会以为「请求发出去了，只是对端没回」。
fn validate_output_mode(
    output: u32,
    width: u32,
    height: u32,
    refresh: u32,
) -> Result<SetOutputMode, ClientError> {
    let req = SetOutputMode::new(output, width, height, refresh);
    req.validate()?;
    Ok(req)
}

#[cfg(test)]
mod display_mode_tests {
    use super::*;

    #[test]
    fn output_mode_request_rejects_bad_dimensions() {
        assert!(validate_output_mode(0, 1280, 720, 60).is_ok());
        // 奇数边长会被 H.264 裁掉一列，必须在发送前拦住。
        assert!(validate_output_mode(0, 1281, 720, 60).is_err());
        assert!(validate_output_mode(0, 1280, 720, 1000).is_err());
        // 序号越界说明调用方拿错了输出编号，发出去只会换来一条拒绝。
        assert!(validate_output_mode(u32::MAX, 1280, 720, 60).is_err());
    }

    #[test]
    fn display_modes_event_is_not_merged_into_output_list() {
        // 模式表要能被反复刷新，不能被合并进「显示器列表」那种一次性事件里。
        let table = DisplayModes::new(vec![hrafnspan_proto::OutputModes::new(
            1,
            hrafnspan_proto::DisplayModeEntry::new(1280, 720, 60),
            vec![hrafnspan_proto::DisplayModeEntry::new(1280, 720, 60)],
        )]);
        match ClientEvent::DisplayModes(table) {
            ClientEvent::DisplayModes(m) => {
                assert_eq!(m.find(1).map(|o| o.current.height), Some(720));
            }
            _ => panic!("DisplayModes 必须是独立事件"),
        }
    }

    #[test]
    fn display_modes_capability_is_not_the_physical_mode_bit() {
        // 两位混用会让「能读模式表」被当成「能改物理屏」，那正是最危险的误判。
        assert_eq!(CAP_DISPLAY_MODES & CAP_DISPLAY_MODE, 0);
    }
}

/// 换腿健康判定的单测：四个分支都直接构造采样，不依赖任何网络。
#[cfg(test)]
mod leg_switch_tests {
    use super::*;

    fn healthy() -> LegHealthSample {
        LegHealthSample {
            since_frame_ms: 16,
            rtt_ms: 20,
            rtt_bad_for_ms: 0,
            loss_pct: 0.0,
            transport_error: false,
        }
    }

    /// 正常：帧在到、RTT 低、不丢包 —— 什么都不做。
    #[test]
    fn normal_link_does_not_switch() {
        assert_eq!(leg_switch_reason(&healthy()), None);
    }

    /// 800 ms 没帧：判定 P2P 已经死了（这是最硬的事实，优先级最高）。
    #[test]
    fn stalled_frames_trigger_p2p_lost() {
        let s = LegHealthSample {
            since_frame_ms: FRAME_STALL_MS + 1,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&s), Some(LegSwitchReason::P2pLost));
        let edge = LegHealthSample {
            since_frame_ms: FRAME_STALL_MS,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&edge), None);
    }

    /// RTT 高但只高了一下：不换（换了要等新 IDR，反而更差）。持续超过 2 秒才换。
    #[test]
    fn sustained_high_rtt_triggers_after_2s() {
        let brief = LegHealthSample {
            rtt_ms: 1_500,
            rtt_bad_for_ms: 800,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&brief), None);
        let sustained = LegHealthSample {
            rtt_ms: 1_500,
            rtt_bad_for_ms: RTT_BAD_FOR.as_millis() as u64,
            ..healthy()
        };
        assert_eq!(
            leg_switch_reason(&sustained),
            Some(LegSwitchReason::HighRtt)
        );
        let recovered = LegHealthSample {
            rtt_ms: 100,
            rtt_bad_for_ms: RTT_BAD_FOR.as_millis() as u64,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&recovered), None);
    }

    /// 丢包率超过 15%：换腿；正好 15% 不算（边界取下界）。
    #[test]
    fn high_loss_triggers_switch() {
        let bad = LegHealthSample {
            loss_pct: LOSS_BAD_PCT + 0.5,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&bad), Some(LegSwitchReason::HighLoss));
        let edge = LegHealthSample {
            loss_pct: LOSS_BAD_PCT,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&edge), None);
    }

    /// 传输层报错：立刻换腿；同时「没帧」时理由报 p2p_lost（那才是用户看到的现象）。
    #[test]
    fn transport_error_triggers_switch_and_stall_wins() {
        let s = LegHealthSample {
            transport_error: true,
            ..healthy()
        };
        assert_eq!(
            leg_switch_reason(&s),
            Some(LegSwitchReason::TransportFailed)
        );
        let both = LegHealthSample {
            transport_error: true,
            since_frame_ms: FRAME_STALL_MS + 100,
            ..healthy()
        };
        assert_eq!(leg_switch_reason(&both), Some(LegSwitchReason::P2pLost));
    }

    /// 换腿理由的日志字段要稳定：脚本与排障文档按这些字符串 grep。
    #[test]
    fn reason_names_are_stable() {
        assert_eq!(LegSwitchReason::P2pLost.as_str(), "p2p_lost");
        assert_eq!(LegSwitchReason::HighRtt.as_str(), "high_rtt");
        assert_eq!(LegSwitchReason::HighLoss.as_str(), "high_loss");
        assert_eq!(
            LegSwitchReason::TransportFailed.as_str(),
            "transport_failed"
        );
    }

    /// 节流：60 秒内第 4 次被拦住；窗口一过自动归零（不需要谁去手动清零）。
    #[test]
    fn throttle_allows_three_per_window_then_clears_itself() {
        let t0 = std::time::Instant::now();
        let mut th = LegSwitchThrottle::default();
        assert!(th.allow(t0));
        th.record(t0);
        th.record(t0 + std::time::Duration::from_secs(10));
        th.record(t0 + std::time::Duration::from_secs(20));
        // 三次都在窗口内：第 4 次必须被拦住。
        assert!(!th.allow(t0 + std::time::Duration::from_secs(21)));
        assert_eq!(
            th.len(t0 + std::time::Duration::from_secs(21)),
            LEG_SWITCH_MAX
        );
        // 最早那次滑出窗口后只剩两条：这是滚动窗口，不是"三次用完就锁死"，
        // 所以还能再换一次——少清一条或多清一条都会在这里露馅。
        let after_first_expiry = t0 + std::time::Duration::from_secs(61);
        assert_eq!(th.len(after_first_expiry), 2);
        assert!(th.allow(after_first_expiry));
        th.record(after_first_expiry);
        assert!(!th.allow(after_first_expiry + std::time::Duration::from_secs(1)));
        // 全部出窗口：额度自然恢复，不需要任何人清零。
        let all_expired = t0 + std::time::Duration::from_secs(200);
        assert!(th.allow(all_expired));
        assert_eq!(th.len(all_expired), 0);
    }

    /// 回切结果的判定只看换完之后的路线：还是 relay 就是没换成。
    #[test]
    fn probe_outcome_depends_on_route_after() {
        assert_eq!(classify_probe("relay"), ProbeOutcome::StillRelay);
        assert_eq!(classify_probe("direct"), ProbeOutcome::Switched);
        assert_eq!(classify_probe("punch"), ProbeOutcome::Switched);
    }

    /// 没有打洞参数时永远不试探：那时 relink 只会再连一次中继，白折腾。
    #[test]
    fn probe_never_fires_without_a_direct_path() {
        let t0 = std::time::Instant::now();
        let since = Some(t0);
        let now = t0 + RELAY_STABLE_FOR + std::time::Duration::from_secs(1);
        assert!(relay_probe_due(now, since, None, &healthy(), true));
        assert!(!relay_probe_due(now, since, None, &healthy(), false));
    }

    /// 30 秒稳定 + 中继健康才试探；不到 30 秒、或中继自己还在掉帧都不试。
    #[test]
    fn probe_needs_stable_and_healthy_relay() {
        let t0 = std::time::Instant::now();
        let since = Some(t0);
        // 差 1 毫秒都不算稳定（判据是已稳定 >= RELAY_STABLE_FOR）。
        assert!(!relay_probe_due(
            t0 + RELAY_STABLE_FOR - std::time::Duration::from_millis(1),
            since,
            None,
            &healthy(),
            true
        ));
        let later = t0 + RELAY_STABLE_FOR + std::time::Duration::from_secs(1);
        assert!(relay_probe_due(later, since, None, &healthy(), true));
        // 中继本身在掉帧：先把中继救活，别急着回切。
        let stalled = LegHealthSample {
            since_frame_ms: FRAME_STALL_MS + 100,
            ..healthy()
        };
        assert!(!relay_probe_due(later, since, None, &stalled, true));
        // 还没进过中继（relay_since 为空）：没有"稳定"可言。
        assert!(!relay_probe_due(later, None, None, &healthy(), true));
    }

    /// 回切失败后必须真的等满退避才重试（120 秒），而且退避一过就能再试。
    #[test]
    fn probe_backoff_gates_the_retry() {
        let t0 = std::time::Instant::now();
        let since = Some(t0);
        let failed_at = t0 + RELAY_STABLE_FOR;
        let retry_at = failed_at + RELAY_RETRY_BACKOFF;
        let healthy_later = failed_at + std::time::Duration::from_secs(60);
        assert!(!relay_probe_due(
            healthy_later,
            since,
            Some(retry_at),
            &healthy(),
            true
        ));
        assert!(!relay_probe_due(
            retry_at - std::time::Duration::from_millis(1),
            since,
            Some(retry_at),
            &healthy(),
            true
        ));
        assert!(relay_probe_due(
            retry_at,
            since,
            Some(retry_at),
            &healthy(),
            true
        ));
    }
}
