//! 控制面消息定义与编解码。
//! 线上格式：4 字节大端长度 + 1 字节类型 + 载荷（长度只计类型之后的部分）；载荷用 postcard 序列化，媒体帧体见 video 模块。

use serde::{Deserialize, Serialize};

use crate::error::ProtoError;

/// 协议版本，不兼容变更必须自增：握手按版本号精确相等判定，任一端不等就拒绝。
/// 能力位不得复用已有分配（撞位会让闸门恒通过）；枚举新增变体也必须靠版本号挡住老端。
/// postcard 按声明顺序编码，插字段会让老端把后面字节整体解错，因此同样必须自增版本号。
pub const PROTOCOL_VERSION: u16 = 5;
/// Explicitly selected session-broker connections use v6. Ordinary desktops
/// remain v5; their low 32 capability bits retain the same postcard encoding.
pub const SESSION_BROKER_PROTOCOL_VERSION: u16 = 6;
pub const CAP_SESSION_BROKER: u64 = 1 << 32;

fn validate_capability_width(version: u16, caps: u64) -> Result<(), ProtoError> {
    if version < SESSION_BROKER_PROTOCOL_VERSION && caps > u64::from(u32::MAX) {
        Err(ProtoError::InvalidFragment(
            "扩展能力需要会话代理协议版本".into(),
        ))
    } else {
        Ok(())
    }
}
/// 单条消息载荷上限（16 MiB）。超过视为恶意或损坏输入。
pub const MAX_PAYLOAD_LEN: u32 = 16 * 1024 * 1024;
/// 长度前缀的字节数。
pub const LEN_PREFIX: usize = 4;

/// 能力位：被控端未启用鉴权（HelloAck.caps）。控制端必须据此警告用户。
pub const CAP_NO_AUTH: u64 = 1 << 0;
/// 能力位：支持剪贴板文本同步。双方都在 Hello/HelloAck 里声明，只有对端声明了才发。
pub const CAP_CLIPBOARD: u64 = 1 << 1;

/// 单条剪贴板文本上限（字节）。剪贴板可能塞进整个文档，必须设上限，
/// 否则一条消息就能顶掉 16 MiB 的载荷预算。
pub const MAX_CLIPBOARD_TEXT: usize = 1024 * 1024;

/// 文件传输能力位。
pub const CAP_FILE_TRANSFER: u64 = 1 << 2;
/// 支持带目录结构的文件传输（FileStartTree）：对端能把相对子目录还原出来。
/// 独立能力位：老实现收到未知类型号会断连，必须先协商。
pub const CAP_FILE_TREE: u64 = 1 << 9;

/// 单块文件数据上限：足够摊平每块 1 字节类型 + 4 字节长度的开销，又不会让一块消息长时间占住控制面。
pub const MAX_FILE_CHUNK: usize = 64 * 1024;

/// 文件名长度上限（字节）。按 UTF-8 字节数算，Windows 单个组件上限 255。
pub const MAX_FILE_NAME: usize = 255;
/// 相对目录（整条路径）长度上限：单段受 MAX_FILE_NAME 限制，这里防的是超长拼接。
pub const MAX_DIR_PATH: usize = 1024;

/// 关键帧请求能力位；独立成位是因为老实现收到未知类型号会直接断连，必须先协商。
pub const CAP_KEYFRAME_REQUEST: u64 = 1 << 3;

/// 运行时改码率能力位：表示「看得懂并使用 SetBitrate」，不保证编码器真能改（RawEncoder 之类没有码率概念）。
pub const CAP_BITRATE_CONTROL: u64 = 1 << 4;
/// 支持按帧号重传；只有保留了近期编码帧的被控端能满足，所以必须协商。
pub const CAP_RETRANSMIT: u64 = 1 << 5;
/// 对端支持音频（当前只有被控端声明，控制端据此决定要不要准备解码与播放）。
pub const CAP_AUDIO: u64 = 1 << 6;
/// 支持运行时切换采集的显示器；只有 DXGI 后端能换输出，合成源收到请求只会告警，所以必须协商。
pub const CAP_OUTPUT_SELECT: u64 = 1 << 7;
/// 支持双向语音：与 CAP_AUDIO 分开协商，两个方向的生命周期互不相干。
pub const CAP_VOICE: u64 = 1 << 8;
/// 被控端愿意每秒通告采集/编码耗时（EncoderStats）；纯观测信息，不声明就只是没有这项数据。
pub const CAP_ENCODER_STATS: u64 = 1 << 10;
/// 被控端愿意把本地落盘的崩溃报告推给控制端；报告带路径与栈帧，属诊断数据而非画面数据，需单独协商。
pub const CAP_CRASH_REPORT: u64 = 1 << 11;
/// 控制端可以要求被控端调整 FEC 强度：只有接收侧知道这段链路真的丢了多少，未协商时被控端只能固定强度。
pub const CAP_FEC_CONTROL: u64 = 1 << 12;

/// 支持直接注入一段文本（IME 上屏、粘贴式输入）：中文/表情不是按键序列，逐键模拟等于让被控端猜输入法状态。
pub const CAP_INPUT_TEXT: u64 = 1 << 13;

/// 一次最多注入多少字节 UTF-8：4096 够一整段粘贴，再大该走剪贴板（UNICODE 注入每个码点要两次 SendInput）。
pub const MAX_INPUT_TEXT: usize = 4096;

/// 被控端会发送光标位置与形状（控制端负责画到画面上）；老实现收到未知类型号会断连，故必须协商。
pub const CAP_CURSOR_SHAPE: u64 = 1 << 14;
/// 支持运行时调整帧率（控制端 → 被控端）。
pub const CAP_FPS_CONTROL: u64 = 1 << 15;

/// 被控端会把可采集的显示器列表推给控制端（外壳据此显示真实编号与分辨率）。
pub const CAP_OUTPUT_LIST: u64 = 1 << 16;

/// 双方都支持剪贴板图片（CF_DIB 位图）。
pub const CAP_CLIPBOARD_IMAGE: u64 = 1 << 17;

/// 剪贴板图片的最大单边像素。
pub const MAX_CLIPBOARD_IMAGE_DIM: u32 = 8192;

/// 剪贴板图片的最大字节数：故意压到 12 MiB 而不是单条消息的 16 MiB 上限，再大就得引入分块协议。
pub const MAX_CLIPBOARD_IMAGE_BYTES: usize = 12 * 1024 * 1024;

/// 显示器列表的条目上限。超过的枚举结果说明环境异常，而不是有人真的接了 32 块屏。
pub const MAX_OUTPUTS: usize = 16;

/// 单个显示器名字的最大字节数（设备名会进 UI 与日志，限制长度顺便防日志膨胀）。
pub const MAX_OUTPUT_NAME: usize = 64;

/// 支持剪贴板文件列表（CF_HDROP）：只搬运路径不搬内容，内容仍由文件传输负责。
pub const CAP_CLIPBOARD_FILES: u64 = 1 << 19;

/// 控制端可点名让被控端把某个文件推过来（拉取）：这条消息让对端主动读本机文件，权限更强，被控端默认关闭，只有显式 `--allow-pull on` 才声明。
pub const CAP_PULL: u64 = 1 << 21;

/// 拉取路径的最大字节数（与剪贴板路径同源：都会被写进日志与 UI）。
pub const MAX_PULL_PATH: usize = 1024;

/// 一次目录拉取最多展开多少个文件：上限防的是「一条消息让被控端同步扫描整块磁盘」，递归展开会卡住读取任务、拖慢心跳与输入。
pub const MAX_PULL_FILES: usize = 4096;

/// 接收方会在文件落盘后回报最终路径（FileWritten）：接收侧会把重名文件改名，发送方否则不知道真实路径。
pub const CAP_FILE_WRITTEN: u64 = 1 << 20;

/// 一次最多同步多少个文件路径：64 条足够一次多选，再多说明应走目录传输而不是塞进一条控制面消息。
pub const MAX_CLIPBOARD_FILES: usize = 64;

/// 单条文件路径的最大字节数：实用路径远小于 Windows 的 32767 个 UTF-16 单元，1024 字节顺便防日志与消息膨胀。
pub const MAX_CLIPBOARD_PATH: usize = 1024;

/// 控制端可请求改显示器模式：被控端默认关闭——改的是物理屏幕，无人值守时分辨率被改掉而没人能改回来。
pub const CAP_DISPLAY_MODE: u64 = 1 << 18;
/// 被控端会主动报告会话锁定状态（锁屏 / 切换用户），控制端据此暂停画面并提示。
pub const CAP_KICK: u64 = 1 << 23;

/// 被控端能编 H.265 Annex-B：能力位管「我编得出来」，CodecId 管「这次用哪种」，缺一半都不能发（老被控端 from_u8(2) 返回 None）。
pub const CAP_CODEC_HEVC: u64 = 1 << 27;

pub const CAP_SESSION_NOTICE: u64 = 1 << 22;

/// 控制端能播放动画光标：被控端发整套帧 + 每帧时长，控制端按时间循环；需协商。
pub const CAP_CURSOR_ANIM: u64 = 1 << 24;

/// 支持相对鼠标移动：绝对坐标会被屏幕边界钳住，相对模式只传偏移量、由被控端按增量注入；老实现收到未知枚举值会让整条 Input 消息解码失败。
pub const CAP_RELATIVE_MOUSE: u64 = 1 << 25;

/// 单次相对移动允许的最大偏移（像素）：正常快速甩动也就一两百像素，4096 留足余量又防一次算错把光标甩飞。
pub const MAX_RELATIVE_DELTA: i32 = 4096;

/// 控制端能读每块显示器的真实模式表并按序号切换；与 CAP_DISPLAY_MODE 分开协商，老实现收到未知类型号会直接断连。
pub const CAP_DISPLAY_MODES: u64 = 1 << 26;
/// Reports actual encoder settings after initial setup and each runtime change.
pub const CAP_STREAM_SETTINGS: u64 = 1 << 30;
/// Optional typed session management; requests are accepted only after authentication.
pub const CAP_MANAGEMENT: u64 = 1 << 31;

/// 单块显示器最多报告多少条模式：真实显示器通常几十条，上限只防驱动返回无限增长的序列撑爆一条消息。
pub const MAX_DISPLAY_MODES_PER_OUTPUT: usize = 256;

/// 允许请求的显示模式边长下限（再小就连任务栏都放不下）。
pub const MIN_DISPLAY_DIM: u32 = 320;

/// 允许请求的显示模式边长上限（8K 的 2 倍余量，超过一定是有人算错了）。
pub const MAX_DISPLAY_DIM: u32 = 16384;

/// 允许请求的刷新率上限；0 表示沿用当前刷新率。
pub const MAX_DISPLAY_REFRESH: u32 = 480;

/// 显示模式结果里附带说明的最大字节数。
pub const MAX_DISPLAY_MESSAGE: usize = 512;
/// 会话状态说明的最大长度（只是一句给人看的话，不需要更长）。
pub const MAX_KICK_RETRY_SEC: u32 = 3600;

pub const MAX_SESSION_DETAIL: usize = 96;

/// 帧率的合法范围。上限 120 是"显示器刷新率够用"的实用上界，
/// 再高只会让采集线程空转并把每帧的编码延迟压到不可能。
pub const MIN_FPS: u8 = 1;
pub const MAX_FPS: u8 = 120;

/// 光标位图的最大边长（像素）：系统光标 32x32，高 DPI 下 64x64，256 是为多倍缩放留的余量。
pub const MAX_CURSOR_DIM: u16 = 256;

/// 光标位图的最大字节数（256x256 BGRA）。
pub const MAX_CURSOR_BYTES: usize = (MAX_CURSOR_DIM as usize) * (MAX_CURSOR_DIM as usize) * 4;

/// FEC 分组上限（片）：组越大开销越低（1/group），但一组丢两片就整组作废；16 是「开销 6%」与「连续丢两包救不回来」之间的折中上限。
pub const MAX_FEC_GROUP: u8 = 16;

/// 显示器编号上限：协议层只做理智检查，真正的范围由被控端枚举结果决定。
pub const MAX_OUTPUT_INDEX: u32 = 16;
/// 一次重传请求最多点名的帧数：防失控的控制端用一条消息要求被控端重发整段历史。
pub const MAX_RETRANSMIT_IDS: usize = 32;

/// 运行时码率的合法范围（kbps）。下限防止把码率压到画面完全不可用的程度。
pub const MIN_BITRATE_KBPS: u32 = 64;
pub const MAX_BITRATE_KBPS: u32 = 1_000_000;

/// 单文件大小上限（字节）。仅作为协议层的理智检查，防止畸形 u64 触发异常分配。
pub const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024 * 1024;

/// 消息类型。数值是线格式的一部分，不得随意调整。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum MessageKind {
    Hello = 1,
    HelloAck = 2,
    StartStream = 3,
    StopStream = 4,
    Video = 5,
    Input = 6,
    Stats = 7,
    Ping = 8,
    Pong = 9,
    Bye = 10,
    /// 被控端主动通告（会话状态、采集不可用等），不需要控制端回应。
    Notice = 11,
    /// 鉴权挑战（被控端 → 控制端）。
    AuthChallenge = 12,
    /// 鉴权响应（控制端 → 被控端）。
    AuthResponse = 13,
    /// 鉴权结果（被控端 → 控制端）。
    AuthResult = 14,
    /// 剪贴板文本同步（双向，需 CAP_CLIPBOARD）。
    Clipboard = 15,
    /// 文件传输开始（发送方 → 接收方，需 CAP_FILE_TRANSFER）。
    FileStart = 16,
    /// 文件数据块（按顺序，偏移由已接收字节数隐式决定）。
    FileChunk = 17,
    /// 文件发送完毕（发送方 → 接收方）。
    FileFinish = 18,
    /// 文件接收结果（接收方 → 发送方）。
    FileResult = 19,
    /// 取消传输（任一方都可发）。
    FileCancel = 20,
    /// 请求立刻产生一个关键帧（控制端发现丢帧/解码失败时发，需 CAP_KEYFRAME_REQUEST）。
    RequestKeyframe = 21,
    /// 运行时调整视频码率（控制端 → 被控端，需 CAP_BITRATE_CONTROL）。
    SetBitrate = 22,
    /// 文件整体 SHA-256（发送方在发完数据块后、FileFinish 之前发）。
    FileVerify = 23,
    /// 按帧号点名重传（控制端 → 被控端，需 CAP_RETRANSMIT）。
    RetransmitRequest = 24,
    /// 音频流参数（被控端 → 控制端，只发一次，需 CAP_AUDIO）。
    AudioFormat = 25,
    /// 一个音频包（被控端 → 控制端），载荷已经是 Opus。
    AudioFrame = 26,
    /// 切换采集的显示器（控制端 → 被控端，需 CAP_OUTPUT_SELECT）。
    SetOutput = 27,
    /// 文件接收起点（接收方 → 发送方）：告诉它从第几字节开始发（断点续传）。
    FileAccept = 28,
    /// 带相对目录的文件传输开始（需 CAP_FILE_TREE）。
    FileStartTree = 31,
    /// 语音流参数（控制端 → 被控端，只发一次，需 CAP_VOICE）。
    VoiceFormat = 29,
    /// 一个语音包（控制端 → 被控端），载荷已经是 Opus。
    VoiceFrame = 30,
    /// 被控端每秒通告一次采集/编码耗时（需 CAP_ENCODER_STATS）。
    EncoderStats = 32,
    /// 被控端推送一份崩溃报告（需 CAP_CRASH_REPORT）。
    CrashReport = 33,
    /// 调整前向纠错强度（控制端 → 被控端，需 CAP_FEC_CONTROL）。
    SetFec = 34,
    /// 注入一段文本（控制端 → 被控端，需 CAP_INPUT_TEXT）。
    InputText = 35,
    /// 光标位置（被控端 → 控制端，需 CAP_CURSOR_SHAPE）。
    CursorUpdate = 36,
    /// 光标形状位图（被控端 → 控制端，形状变化时才发）。
    CursorShape = 37,
    /// 调整采集帧率（控制端 → 被控端，需 CAP_FPS_CONTROL）。
    SetFps = 38,
    /// 被控端可采集的显示器列表（被控端 → 控制端，需 CAP_OUTPUT_LIST）。
    OutputList = 39,
    /// 剪贴板图片（双向，需 CAP_CLIPBOARD_IMAGE）。
    ClipboardImage = 40,
    /// 请求修改显示器模式（控制端 → 被控端，需 CAP_DISPLAY_MODE）。
    SetDisplayMode = 41,
    /// 显示模式修改结果（被控端 → 控制端）。
    DisplayModeResult = 42,
    /// 剪贴板里的文件列表（双向，需 CAP_CLIPBOARD_FILES）。
    ClipboardFiles = 43,
    /// 文件最终落盘路径（接收方 → 发送方，需 CAP_FILE_WRITTEN）。
    FileWritten = 44,
    /// 请求被控端把某个文件推过来（控制端 → 被控端，需 CAP_PULL）。
    PullRequest = 45,
    /// 目录拉取的展开结果：被控端要按顺序推 files 个文件（控制端据此数收尾）。
    PullPlan = 46,
    /// 会话状态通告（被控端 → 控制端，需 CAP_SESSION_NOTICE）。
    SessionNotice = 47,
    /// 被控端主动踢掉当前会话（本机面板点了"断开"）。带一个建议的等待秒数。
    Kicked = 48,
    /// 动画光标的帧序列（被控端 → 控制端，需 CAP_CURSOR_ANIM）。
    CursorAnim = 49,
    /// 请求每块显示器的模式表（控制端 → 被控端，需 CAP_DISPLAY_MODES）。
    DisplayModesRequest = 50,
    /// 每块显示器的当前模式与可选模式（被控端 → 控制端，需 CAP_DISPLAY_MODES）。
    DisplayModes = 51,
    /// 把指定显示器切到某个模式（控制端 → 被控端，需 CAP_DISPLAY_MODES）。
    SetOutputMode = 52,
    StreamSettings = 53,
    Management = 54,
}

impl MessageKind {
    pub fn from_u8(v: u8) -> Result<Self, ProtoError> {
        Ok(match v {
            1 => Self::Hello,
            2 => Self::HelloAck,
            3 => Self::StartStream,
            4 => Self::StopStream,
            5 => Self::Video,
            6 => Self::Input,
            7 => Self::Stats,
            8 => Self::Ping,
            9 => Self::Pong,
            10 => Self::Bye,
            11 => Self::Notice,
            12 => Self::AuthChallenge,
            13 => Self::AuthResponse,
            14 => Self::AuthResult,
            15 => Self::Clipboard,
            16 => Self::FileStart,
            17 => Self::FileChunk,
            18 => Self::FileFinish,
            19 => Self::FileResult,
            20 => Self::FileCancel,
            21 => Self::RequestKeyframe,
            22 => Self::SetBitrate,
            23 => Self::FileVerify,
            24 => Self::RetransmitRequest,
            25 => Self::AudioFormat,
            26 => Self::AudioFrame,
            27 => Self::SetOutput,
            28 => Self::FileAccept,
            31 => Self::FileStartTree,
            29 => Self::VoiceFormat,
            30 => Self::VoiceFrame,
            32 => Self::EncoderStats,
            33 => Self::CrashReport,
            34 => Self::SetFec,
            35 => Self::InputText,
            36 => Self::CursorUpdate,
            37 => Self::CursorShape,
            38 => Self::SetFps,
            39 => Self::OutputList,
            40 => Self::ClipboardImage,
            41 => Self::SetDisplayMode,
            42 => Self::DisplayModeResult,
            43 => Self::ClipboardFiles,
            44 => Self::FileWritten,
            45 => Self::PullRequest,
            46 => Self::PullPlan,
            47 => Self::SessionNotice,
            48 => Self::Kicked,
            49 => Self::CursorAnim,
            50 => Self::DisplayModesRequest,
            51 => Self::DisplayModes,
            52 => Self::SetOutputMode,
            53 => Self::StreamSettings,
            54 => Self::Management,
            other => return Err(ProtoError::UnknownKind(other)),
        })
    }

    pub fn to_u8(self) -> u8 {
        self as u8
    }
}

/// 像素格式 / 编码标识。数值进入线格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum CodecId {
    /// 裸 BGRA8888，无压缩。仅用于本机回环与对照测试。
    RawBgra = 0,
    /// H.264 Annex-B 码流。
    H264AnnexB = 1,
    /// H.265（HEVC）Annex-B 码流。数值 2 只有在双方都声明 CAP_CODEC_HEVC 时才可用。
    H265AnnexB = 2,
}

impl CodecId {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::RawBgra),
            1 => Some(Self::H264AnnexB),
            2 => Some(Self::H265AnnexB),
            _ => None,
        }
    }
    pub fn as_u8(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub client_name: String,
    /// 位掩码，预留能力协商。
    pub caps: u64,
    /// 控制端标识（16 字节）。首次连接时生成并在配对成功后复用。
    pub client_id: Vec<u8>,
    /// 控制端 Ed25519 公钥（32 字节）。免码登录时被控端用它校验挑战签名。
    pub client_pubkey: Vec<u8>,
}

impl Hello {
    /// 只带显示名的最小 Hello（未启用鉴权的开发模式）。
    pub fn anonymous(client_name: impl Into<String>) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            client_name: client_name.into(),
            caps: 0,
            client_id: Vec::new(),
            client_pubkey: Vec::new(),
        }
    }
}

/// Argon2id 参数的线上表示（与 hrafnspan-auth 的参数解耦，避免协议层依赖密码学库）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Argon2Wire {
    pub m_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

/// 鉴权挑战。salt 为 Some 表示走配对码流程，None 表示免码（挑战签名）流程。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthChallenge {
    pub nonce: Vec<u8>,
    pub device_id: Vec<u8>,
    pub salt: Option<Vec<u8>>,
    pub argon2: Option<Argon2Wire>,
}

/// 鉴权响应。配对流程 proof 是 HMAC；免码流程 proof 是 Ed25519 签名。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResponse {
    pub client_id: Vec<u8>,
    pub proof: Vec<u8>,
}

/// 鉴权结果。失败时 reason 是给用户看的中文原因。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthResult {
    pub ok: bool,
    pub reason: String,
}

impl AuthResult {
    pub fn ok() -> Self {
        Self {
            ok: true,
            reason: String::new(),
        }
    }
    pub fn denied(reason: impl Into<String>) -> Self {
        Self {
            ok: false,
            reason: reason.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloAck {
    pub protocol_version: u16,
    pub server_name: String,
    /// 给人看的设备名，可能是中文，只用于设备列表显示；它不参与 SNI、TLS 校验或任何身份判定（可重复、可随手改），确认对面是谁只认 [`HelloAck::device_pubkey`] 的指纹。
    pub device_name: String,
    /// Endpoint session number. Windows hosts report the process's WTS session,
    /// with zero for unavailable metadata; this is not a device identity.
    pub session_id: u32,
    /// 被控端主显示器尺寸，客户端可据此建窗口。
    pub width: u16,
    pub height: u16,
    /// 能力位，见 [`CAP_NO_AUTH`] 等常量。
    pub caps: u64,
    /// 被控端 Ed25519 公钥：连接码里的指纹是它 SHA-256 的前 8 字节，首次配对后也用它做 TOFU 记录；空表示被控端没有身份（仅测试替身）。
    pub device_pubkey: Vec<u8>,
    /// 被控端设备 id（16 字节）。与公钥同源，设备列表用它稳定标识同一台机器。
    pub device_id: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartStream {
    pub codec: CodecId,
    pub fps: u8,
    /// 期望的码率上限（kbps），0 表示不限制。
    pub max_kbps: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatsReport {
    pub frames_sent: u64,
    pub frames_dropped: u64,
    pub bytes_sent: u64,
    /// 微秒。用整数避免跨序列化格式的浮点差异。
    pub capture_us_avg: u32,
    pub encode_us_avg: u32,
}

/// 通告级别。数值进入线格式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum NoticeLevel {
    Info = 0,
    Warn = 1,
    Error = 2,
}

/// 通告原因。数值进入线格式，前端可据此决定展示方式（例如"会话已锁定"而不是报错弹窗）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum NoticeCode {
    /// 未分类的普通通告。
    Generic = 0,
    /// 采集暂时不可用（锁屏、安全桌面、显示模式切换中）。
    CaptureUnavailable = 1,
    /// 采集已恢复。
    CaptureResumed = 2,
    /// 被控端输入注入未启用，收到的事件被丢弃。
    InputDisabled = 3,
    VideoIdle = 4,
    VideoActive = 5,
}

/// A client sends this generic notice after StartStream. Older hosts ignore it.
pub const VIDEO_IDLE_OPT_IN: &str = "hrafnspan.video-idle.v1";

/// 被控端主动通告。控制端只展示、不应把它当成连接错误。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub level: NoticeLevel,
    pub code: NoticeCode,
    pub text: String,
}

impl Notice {
    pub fn new(level: NoticeLevel, code: NoticeCode, text: impl Into<String>) -> Self {
        Self {
            level,
            code,
            text: text.into(),
        }
    }
}

/// 控制端能发原始触摸，被控端能用 `InjectTouchInput` 注入；两端都声明才走触摸，否则退回鼠标事件。位值 28 不得改（25 已被 CAP_RELATIVE_MOUSE 占用）。
pub const CAP_TOUCH: u64 = 1 << 28;

/// 控制端能发手写笔，被控端能用 `PT_PEN` 注入（Windows Ink）；位值 29 不得改（26 已被 CAP_DISPLAY_MODES 占用，且 agent 无条件声明那一位）。
pub const CAP_PEN: u64 = 1 << 29;

/// 单次 Touch 事件最多几个触点。Windows 触摸注入上限是 256，这里取 10：
/// 十指已经够用，更大的值只会让异常的一帧塞爆接收端。
pub const MAX_TOUCH_POINTS: usize = 10;

/// 笔的 flags 位（与 Touch 分开传，避免「笔当触摸」后压力信息全丢）。
pub const PEN_FLAG_ERASER: u8 = 1 << 0;
pub const PEN_FLAG_BARREL: u8 = 1 << 1;
pub const PEN_FLAG_INVERTED: u8 = 1 << 2;

/// 一个触摸触点。坐标是被控端桌面像素。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TouchPoint {
    /// 触点 id：同一次手势内稳定，用来跟踪是哪根手指。
    pub id: u8,
    pub x: i32,
    pub y: i32,
    /// 接触椭圆半径（像素）。没有这个信息就填 0，注入端按默认半径处理。
    pub radius_x: u32,
    pub radius_y: u32,
}

/// 触摸阶段，语义同 Windows 的 pointer 消息；`End`/`Cancel` 允许 `points` 为空——抬指只需知道这一组触点结束了。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    Start,
    Move,
    End,
    Cancel,
}

/// 手写笔阶段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PenPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// 键鼠 / 触摸 / 笔事件。坐标统一为被控端桌面像素坐标。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    KeyDown {
        vk: u16,
        scan: u16,
        extended: bool,
    },
    KeyUp {
        vk: u16,
        scan: u16,
        extended: bool,
    },
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseButtonDown {
        button: u8,
        x: i32,
        y: i32,
    },
    MouseButtonUp {
        button: u8,
        x: i32,
        y: i32,
    },
    Wheel {
        delta: i16,
        x: i32,
        y: i32,
    },
    /// 相对鼠标移动：传的是偏移量，被控端直接注入相对移动、不经屏幕边界钳制；偏移限制在 ±[`MAX_RELATIVE_DELTA`]。
    MouseMoveRelative {
        dx: i32,
        dy: i32,
    },
    /// 触摸：多指原始触点，用于 Windows 原生触摸注入（`InjectTouchInput`）；与鼠标事件并列而非替代，按能力位选择注入路径。
    Touch {
        phase: TouchPhase,
        points: Vec<TouchPoint>,
    },
    /// 手写笔：Windows Ink（`PT_PEN`）用；压力 0..=1024、倾斜 -90..=90 度（0 表示垂直笔杆）、旋转 0..=359，这些字段没有合理默认值，必须显式传。
    Pen {
        phase: PenPhase,
        x: i32,
        y: i32,
        pressure: u16,
        tilt_x: i16,
        tilt_y: i16,
        rotation: u16,
        /// 见 `PEN_FLAG_*`：橡皮擦 / 笔身按键 / 笔尾朝上。
        flags: u8,
    },
}

/// Append `next` to `out`, coalescing consecutive movable/additive events in place
/// while treating button, key, and phase transitions as strict ordering barriers.
pub fn push_coalesced_input(out: &mut Vec<InputEvent>, next: InputEvent) {
    if let Some(last) = out.last_mut() {
        match (last, &next) {
            (InputEvent::MouseMove { x: px, y: py }, InputEvent::MouseMove { x, y }) => {
                *px = *x;
                *py = *y;
                return;
            }
            (
                InputEvent::MouseMoveRelative { dx: pdx, dy: pdy },
                InputEvent::MouseMoveRelative { dx, dy },
            ) => {
                if let (Some(ndx), Some(ndy)) = (pdx.checked_add(*dx), pdy.checked_add(*dy)) {
                    if (-MAX_RELATIVE_DELTA..=MAX_RELATIVE_DELTA).contains(&ndx)
                        && (-MAX_RELATIVE_DELTA..=MAX_RELATIVE_DELTA).contains(&ndy)
                    {
                        *pdx = ndx;
                        *pdy = ndy;
                        return;
                    }
                }
            }
            (
                InputEvent::Wheel {
                    delta: pd,
                    x: px,
                    y: py,
                },
                InputEvent::Wheel { delta, x, y },
            ) if *px == *x && *py == *y => {
                if let Some(sum) = pd.checked_add(*delta) {
                    if sum != 0 {
                        *pd = sum;
                        return;
                    }
                }
            }
            (
                InputEvent::Touch {
                    phase: TouchPhase::Move,
                    points: pp,
                },
                InputEvent::Touch {
                    phase: TouchPhase::Move,
                    points,
                },
            ) if pp.iter().map(|p| p.id).eq(points.iter().map(|p| p.id)) => {
                *pp = points.clone();
                return;
            }
            (
                InputEvent::Pen {
                    phase: PenPhase::Move,
                    flags: pf,
                    x: px,
                    y: py,
                    pressure: ppr,
                    tilt_x: ptx,
                    tilt_y: pty,
                    rotation: prot,
                },
                InputEvent::Pen {
                    phase: PenPhase::Move,
                    flags,
                    x,
                    y,
                    pressure,
                    tilt_x,
                    tilt_y,
                    rotation,
                },
            ) if *pf == *flags => {
                *px = *x;
                *py = *y;
                *ppr = *pressure;
                *ptx = *tilt_x;
                *pty = *tilt_y;
                *prot = *rotation;
                return;
            }
            _ => {}
        }
    }
    out.push(next);
}

/// Coalesce a sequence of `InputEvent`s while preserving click/drag/key ordering semantics.
pub fn coalesce_input_events(events: impl IntoIterator<Item = InputEvent>) -> Vec<InputEvent> {
    let iter = events.into_iter();
    let (lower, _) = iter.size_hint();
    let mut out = Vec::with_capacity(lower.min(64));
    for ev in iter {
        push_coalesced_input(&mut out, ev);
    }
    out
}

/// 剪贴板文本更新。双向消息，谁本地剪贴板变了谁发。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardUpdate {
    pub text: String,
}
/// 剪贴板图片：自上而下 32bpp BGRA；不直接传 CF_DIB，两端像素格式必须一致才不会被平台细节污染协议。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClipboardImage {
    pub width: u32,
    pub height: u32,
    /// 长度必须是 width * height * 4（BGRA 顺序、自上而下）。
    pub bgra: Vec<u8>,
}

impl ClipboardImage {
    pub fn new(width: u32, height: u32, bgra: Vec<u8>) -> Self {
        Self {
            width,
            height,
            bgra,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.width == 0 || self.height == 0 {
            return Err(ProtoError::InvalidFragment("剪贴板图片尺寸为 0".into()));
        }
        if self.width > MAX_CLIPBOARD_IMAGE_DIM || self.height > MAX_CLIPBOARD_IMAGE_DIM {
            return Err(ProtoError::InvalidFragment(format!(
                "剪贴板图片过大：{}x{}（上限 {MAX_CLIPBOARD_IMAGE_DIM}）",
                self.width, self.height
            )));
        }
        let expected = self.width as usize * self.height as usize * 4;
        if self.bgra.len() != expected {
            return Err(ProtoError::InvalidFragment(format!(
                "剪贴板图片数据长度不符：期望 {expected}，实际 {}",
                self.bgra.len()
            )));
        }
        if self.bgra.len() > MAX_CLIPBOARD_IMAGE_BYTES {
            return Err(ProtoError::InvalidFragment(format!(
                "剪贴板图片超过 {} 字节上限",
                MAX_CLIPBOARD_IMAGE_BYTES
            )));
        }
        Ok(())
    }
}

impl ClipboardUpdate {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    /// 超长文本必须拒绝：静默截断会让对端拿到半个文档。
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.text.len() > MAX_CLIPBOARD_TEXT {
            return Err(ProtoError::InvalidLength(self.text.len() as u32));
        }
        Ok(())
    }
}

/// 文件整体 SHA-256：发送方带上摘要，接收方才能判断是落盘错了还是链路错了；可选，老实现不发则退化为只比长度。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileVerify {
    pub transfer_id: u32,
    /// 文件内容（不是 .part 文件）的 SHA-256。
    pub sha256: [u8; 32],
}

/// 点名重传：控制端发现帧号缺口时请求补发指定帧；一个 IDR 可能几十上百 KB 而丢的往往只是小帧，被控端留不住就退回请求关键帧。
/// 请求带的是帧号而不是分片号：分片怎么切是发送端的事。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetransmitRequest {
    /// 需要补发的帧号，最多 `MAX_RETRANSMIT_IDS` 个。
    pub frame_ids: Vec<u32>,
}

impl RetransmitRequest {
    pub fn new(frame_ids: Vec<u32>) -> Self {
        Self { frame_ids }
    }

    /// 空请求没有意义（只会白跑一趟），超限则直接拒绝。
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.frame_ids.is_empty() {
            return Err(ProtoError::InvalidFragment("重传请求不能为空".into()));
        }
        if self.frame_ids.len() > MAX_RETRANSMIT_IDS {
            return Err(ProtoError::InvalidFragment(format!(
                "一次最多点名 {} 帧，收到 {}",
                MAX_RETRANSMIT_IDS,
                self.frame_ids.len()
            )));
        }
        Ok(())
    }
}

/// 运行时改码率：只带目标值不带理由，为什么降码率（丢帧、解码失败、用户手动）属于本端策略。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetBitrate {
    /// 目标码率（kbps）。
    pub kbps: u32,
}

impl SetBitrate {
    pub fn new(kbps: u32) -> Self {
        Self { kbps }
    }

    /// 范围校验：0 会让编码器退化到极低画质，超大值又可能让 MFT 直接拒绝。
    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(MIN_BITRATE_KBPS..=MAX_BITRATE_KBPS).contains(&self.kbps) {
            return Err(ProtoError::InvalidFragment(format!(
                "码率 {} kbps 超出允许范围 {}..={}",
                self.kbps, MIN_BITRATE_KBPS, MAX_BITRATE_KBPS
            )));
        }
        Ok(())
    }
}

/// 调整前向纠错强度：只带「多少片一组」，被控端用组的倒数算开销；group = 0 关闭 FEC——干净链路上校验片纯浪费，还会把发送缓冲塞满、抬高延迟。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetFec {
    /// 每多少片数据补一个校验片；0 表示关闭，否则必须 >= 2。
    pub group: u8,
}

impl SetFec {
    pub fn new(group: u8) -> Self {
        Self { group }
    }

    /// 允许 0 或 2..=MAX_FEC_GROUP；1 被拒绝——一组一片的异或等于把数据原样再发一遍，接收端也无法区分校验片与数据片。
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.group != 0 && !(2..=MAX_FEC_GROUP).contains(&self.group) {
            return Err(ProtoError::InvalidFragment(format!(
                "FEC 分组 {} 非法：应为 0 或 2..={}",
                self.group, MAX_FEC_GROUP
            )));
        }
        Ok(())
    }
}

/// 剪贴板里的文件列表（CF_HDROP）：只搬运路径不搬内容，内容由文件传输负责；路径是发送方机器上的路径，接收方不能拿它去打开文件——这只是剪贴板状态，不是传输指令。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFiles {
    pub paths: Vec<String>,
}

impl ClipboardFiles {
    pub fn new(paths: Vec<String>) -> Self {
        Self { paths }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.paths.is_empty() {
            return Err(ProtoError::InvalidFragment(
                "剪贴板文件列表不能为空".to_string(),
            ));
        }
        if self.paths.len() > MAX_CLIPBOARD_FILES {
            return Err(ProtoError::InvalidFragment(format!(
                "剪贴板文件列表 {} 条，超过上限 {}",
                self.paths.len(),
                MAX_CLIPBOARD_FILES
            )));
        }
        for path in &self.paths {
            if path.is_empty() {
                return Err(ProtoError::InvalidFragment("文件路径不能为空".to_string()));
            }
            if path.len() > MAX_CLIPBOARD_PATH {
                return Err(ProtoError::InvalidFragment(format!(
                    "文件路径 {} 字节，超过上限 {}",
                    path.len(),
                    MAX_CLIPBOARD_PATH
                )));
            }
            // 路径会进日志、也会被写进对端剪贴板；含 NUL 的路径在 Windows API 里
            // 会被截断（等于悄悄换了个文件），所以直接拒掉。
            if path.contains('\u{0}') {
                return Err(ProtoError::InvalidFragment(
                    "文件路径不能包含 NUL".to_string(),
                ));
            }
        }
        Ok(())
    }
}

/// 请求对端把一个文件推过来；路径是被控端机器上的绝对路径，被控端必须自己校验（存在、是普通文件、大小不超限、未被策略拒绝）并复用 FileStart / FileChunk / FileFinish 回送。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub path: String,
}

impl PullRequest {
    pub fn new(path: String) -> Self {
        Self { path }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.path.is_empty() {
            return Err(ProtoError::InvalidFragment("拉取路径不能为空".to_string()));
        }
        if self.path.len() > MAX_PULL_PATH {
            return Err(ProtoError::InvalidFragment(format!(
                "拉取路径 {} 字节，超过上限 {}",
                self.path.len(),
                MAX_PULL_PATH
            )));
        }
        if self.path.contains('\u{0}') {
            return Err(ProtoError::InvalidFragment(
                "拉取路径不能包含 NUL".to_string(),
            ));
        }
        Ok(())
    }
}

/// 目录拉取的展开结果：文件是一条一条推的，控制端要知道这一批共有几个才能判断收齐。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullPlan {
    /// 被控端上的目录绝对路径（原样回给控制端，便于它显示进度）。
    pub path: String,
    /// 这个目录展开后有多少个文件会依次推过来。
    pub files: u32,
}
/// 会话状态通告：被控端锁屏或切到别的登录会话时采集拿不到画面，DXGI 只报 ACCESS_LOST，与「网络卡了」无法区分。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionNotice {
    /// true = 远端已锁屏/切换到其他会话，false = 已恢复。
    pub locked: bool,
    /// 给人看的原因（例如 Winlogon、登录界面）；不含机器可读语义。
    pub detail: String,
}

impl SessionNotice {
    pub fn new(locked: bool, detail: impl Into<String>) -> Self {
        Self {
            locked,
            detail: detail.into(),
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.detail.len() > MAX_SESSION_DETAIL {
            return Err(ProtoError::InvalidFragment(format!(
                "会话状态说明 {} 字节，超过上限 {}",
                self.detail.len(),
                MAX_SESSION_DETAIL
            )));
        }
        if self.detail.contains(char::from(0u8)) {
            return Err(ProtoError::InvalidFragment("会话状态说明含 NUL".into()));
        }
        Ok(())
    }
}

/// 被控端主动踢掉会话：不能只发 Bye——自动重连的控制端会立刻再连回来；带建议等待秒数让控制端停止重连并明确告知用户。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Kicked {
    /// 建议多少秒之后再试；0 表示随便（控制端仍应立即停止本次重连循环）。
    pub retry_after_sec: u32,
}

impl Kicked {
    pub fn new(retry_after_sec: u32) -> Self {
        Self { retry_after_sec }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.retry_after_sec > MAX_KICK_RETRY_SEC {
            return Err(ProtoError::InvalidFragment(format!(
                "建议等待 {} 秒，超过上限 {}",
                self.retry_after_sec, MAX_KICK_RETRY_SEC
            )));
        }
        Ok(())
    }
}

impl PullPlan {
    pub fn new(path: impl Into<String>, files: u32) -> Self {
        Self {
            path: path.into(),
            files,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.path.is_empty() {
            return Err(ProtoError::InvalidFragment("拉取目录路径不能为空".into()));
        }
        if self.path.len() > MAX_PULL_PATH {
            return Err(ProtoError::InvalidFragment(format!(
                "拉取目录路径过长：{} 字节，上限 {} 字节",
                self.path.len(),
                MAX_PULL_PATH
            )));
        }
        if self.path.contains('\u{0}') {
            return Err(ProtoError::InvalidFragment(
                "拉取目录路径不能包含 NUL".into(),
            ));
        }
        if self.files as usize > MAX_PULL_FILES {
            return Err(ProtoError::InvalidFragment(format!(
                "目录展开出 {} 个文件，上限 {} 个",
                self.files, MAX_PULL_FILES
            )));
        }
        Ok(())
    }
}

/// 文件最终落盘路径（接收方 → 发送方）：接收侧可能因重名改名，发送方必须等这条消息才知道真实路径。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileWritten {
    pub transfer_id: u32,
    pub path: String,
}

impl FileWritten {
    pub fn new(transfer_id: u32, path: String) -> Self {
        Self { transfer_id, path }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.path.is_empty() {
            return Err(ProtoError::InvalidFragment("落盘路径不能为空".to_string()));
        }
        if self.path.len() > MAX_CLIPBOARD_PATH {
            return Err(ProtoError::InvalidFragment(format!(
                "落盘路径 {} 字节，超过上限 {}",
                self.path.len(),
                MAX_CLIPBOARD_PATH
            )));
        }
        if self.path.contains('\u{0}') {
            return Err(ProtoError::InvalidFragment(
                "落盘路径不能包含 NUL".to_string(),
            ));
        }
        Ok(())
    }
}

/// 请求修改被控端的显示器模式：远端采集分辨率等于屏幕分辨率，改的是物理显示模式，故被控端必须显式开启（`--display-mode on`），默认只回一个明确的拒绝理由。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetDisplayMode {
    pub width: u32,
    pub height: u32,
    /// 刷新率；0 表示"沿用当前"。
    pub refresh: u32,
}

impl SetDisplayMode {
    pub fn new(width: u32, height: u32, refresh: u32) -> Self {
        Self {
            width,
            height,
            refresh,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(MIN_DISPLAY_DIM..=MAX_DISPLAY_DIM).contains(&self.width)
            || !(MIN_DISPLAY_DIM..=MAX_DISPLAY_DIM).contains(&self.height)
        {
            return Err(ProtoError::InvalidFragment(format!(
                "显示模式 {}x{} 非法：边长应为 {}..={}",
                self.width, self.height, MIN_DISPLAY_DIM, MAX_DISPLAY_DIM
            )));
        }
        // 宽高必须是偶数：H.264 的 4:2:0 色度按 2x2 采样，奇数尺寸会一路被裁掉一列/一行，
        // 用户看到的是"边缘少了 1 像素"，而排查要翻到编码层才发现。
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(ProtoError::InvalidFragment(format!(
                "显示模式 {}x{} 非法：宽高必须是偶数",
                self.width, self.height
            )));
        }
        if self.refresh > MAX_DISPLAY_REFRESH {
            return Err(ProtoError::InvalidFragment(format!(
                "刷新率 {} 非法：上限 {}",
                self.refresh, MAX_DISPLAY_REFRESH
            )));
        }
        Ok(())
    }
}

/// 显示模式修改结果：成功与被拒都回一条，控制端不该靠「等下一帧尺寸变了」来猜结果。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModeResult {
    pub ok: bool,
    /// 实际生效的尺寸（失败时回当前值，方便控制端把界面改回真实状态）。
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
    /// 失败原因或成功说明（人类可读，控制端会原样显示）。
    pub message: String,
}

impl DisplayModeResult {
    pub fn new(
        ok: bool,
        width: u32,
        height: u32,
        refresh: u32,
        message: impl Into<String>,
    ) -> Self {
        Self {
            ok,
            width,
            height,
            refresh,
            message: message.into(),
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.message.len() > MAX_DISPLAY_MESSAGE {
            return Err(ProtoError::InvalidFragment(format!(
                "显示模式说明过长：{} 字节（上限 {}）",
                self.message.len(),
                MAX_DISPLAY_MESSAGE
            )));
        }
        Ok(())
    }
}

/// 显示器上一条可选模式：这是驱动报出的原始清单，不参与 H.264 的偶数尺寸约束；真正切换时仍走 [`SetOutputMode`] 的校验。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModeEntry {
    pub width: u32,
    pub height: u32,
    /// 刷新率；0 表示驱动没报（部分虚拟屏就是这样）。
    pub refresh: u32,
}

impl DisplayModeEntry {
    pub fn new(width: u32, height: u32, refresh: u32) -> Self {
        Self {
            width,
            height,
            refresh,
        }
    }

    /// 「1920x1080@60」/「1920x1080」单行描述，日志与界面共用同一份格式。
    pub fn describe(&self) -> String {
        if self.refresh == 0 {
            format!("{}x{}", self.width, self.height)
        } else {
            format!("{}x{}@{}", self.width, self.height, self.refresh)
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(MIN_DISPLAY_DIM..=MAX_DISPLAY_DIM).contains(&self.width)
            || !(MIN_DISPLAY_DIM..=MAX_DISPLAY_DIM).contains(&self.height)
        {
            return Err(ProtoError::InvalidFragment(format!(
                "显示模式 {}x{} 非法：边长应为 {}..={}",
                self.width, self.height, MIN_DISPLAY_DIM, MAX_DISPLAY_DIM
            )));
        }
        if self.refresh > MAX_DISPLAY_REFRESH {
            return Err(ProtoError::InvalidFragment(format!(
                "刷新率 {} 非法：上限 {}",
                self.refresh, MAX_DISPLAY_REFRESH
            )));
        }
        Ok(())
    }
}

/// 一块显示器的当前模式与可选模式；当前模式单独成字段，因为驱动可能压根不把当前模式列进清单。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputModes {
    pub index: u32,
    pub current: DisplayModeEntry,
    /// 驱动报出的可选模式（可能为空：少数虚拟屏没有模式表）。
    pub modes: Vec<DisplayModeEntry>,
}

impl OutputModes {
    pub fn new(index: u32, current: DisplayModeEntry, modes: Vec<DisplayModeEntry>) -> Self {
        Self {
            index,
            current,
            modes,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.index >= MAX_OUTPUT_INDEX {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器编号 {} 超出上限 {}",
                self.index, MAX_OUTPUT_INDEX
            )));
        }
        self.current.validate()?;
        if self.modes.len() > MAX_DISPLAY_MODES_PER_OUTPUT {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器 {} 的模式过多：{} 条（上限 {}）",
                self.index,
                self.modes.len(),
                MAX_DISPLAY_MODES_PER_OUTPUT
            )));
        }
        for m in &self.modes {
            m.validate()?;
        }
        Ok(())
    }
}

/// 每块显示器的模式表：与 [`OutputList`] 分开——模式表随显示模式切换而变化且条目多得多，控制端在切换输出、切换模式之后各请求一次。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModes {
    pub outputs: Vec<OutputModes>,
}

impl DisplayModes {
    pub fn new(outputs: Vec<OutputModes>) -> Self {
        Self { outputs }
    }

    pub fn find(&self, index: u32) -> Option<&OutputModes> {
        self.outputs.iter().find(|o| o.index == index)
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.outputs.len() > MAX_OUTPUTS {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器条目过多：{} 条（上限 {}）",
                self.outputs.len(),
                MAX_OUTPUTS
            )));
        }
        // 同一序号出现两次会让界面把一块屏列两遍，用户点下去落到哪一条也不好说。
        let mut seen = [false; MAX_OUTPUTS];
        for o in &self.outputs {
            o.validate()?;
            let slot = &mut seen[o.index as usize];
            if *slot {
                return Err(ProtoError::InvalidFragment(format!(
                    "显示器编号 {} 重复",
                    o.index
                )));
            }
            *slot = true;
        }
        Ok(())
    }
}

/// 请求模式表（控制端 → 被控端，空载荷）。
///
/// 用独立消息而不是给 [`OutputList`] 加字段：OutputList 已经在线格式里，加字段会让老控制端解不出新版本推送的列表。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayModesRequest;

/// 把指定显示器切到某个模式（控制端 → 被控端，需 CAP_DISPLAY_MODES）。
///
/// 与 [`SetDisplayMode`] 的差别只有按序号寻址：多屏机器上要改的不一定是正在采集的那块。被控端只接受当前正在采集的那块屏——改别的屏既看不见也没法回滚。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOutputMode {
    pub output: u32,
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

impl SetOutputMode {
    pub fn new(output: u32, width: u32, height: u32, refresh: u32) -> Self {
        Self {
            output,
            width,
            height,
            refresh,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.output >= MAX_OUTPUT_INDEX {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器编号 {} 超出上限 {}",
                self.output, MAX_OUTPUT_INDEX
            )));
        }
        // 复用同一条尺寸规则：改的是同一块物理屏，编码器约束不会因为换了条消息就消失。
        SetDisplayMode::new(self.width, self.height, self.refresh).validate()
    }
}
/// 调整采集帧率（控制端 → 被控端，会话中随时可调）。
///
/// 帧率是「流畅度 ↔ 带宽/CPU」的另一半旋钮（另一半是码率）：静态画面提高帧率无意义，快速拖窗口时降帧率比降码率更省；采集线程更新节奏并重建编码器，使编码时间基与帧率一致。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetFps {
    /// 目标帧率（1..=MAX_FPS）。
    pub fps: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManagementAction {
    DisplayScale { output: u32, percent: Option<u32> },
    RevokePairing,
    WindowsSessions,
    SelectWindowsSession(crate::WindowsSessionTarget),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagementRequest {
    pub id: u32,
    pub action: ManagementAction,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ManagementResult {
    DisplayScale {
        output: u32,
        current: u32,
        choices: Vec<u32>,
    },
    PairingRevoked,
    Error(String),
    WindowsSessions(Vec<crate::WindowsSession>),
    WindowsSessionSelected(crate::WindowsSessionOffer),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Management {
    Request(ManagementRequest),
    Reply { id: u32, result: ManagementResult },
}

impl Management {
    pub fn validate(&self) -> Result<(), ProtoError> {
        let valid_scale =
            |p: u32| [100, 125, 150, 175, 200, 225, 250, 300, 350, 400, 450, 500].contains(&p);
        let valid = match self {
            Self::Request(ManagementRequest {
                action: ManagementAction::DisplayScale { output, percent },
                ..
            }) => *output < MAX_OUTPUT_INDEX && percent.is_none_or(valid_scale),
            Self::Request(ManagementRequest {
                action: ManagementAction::SelectWindowsSession(target),
                ..
            }) => target.valid(),
            Self::Request(_) => true,
            Self::Reply {
                result:
                    ManagementResult::DisplayScale {
                        output,
                        current,
                        choices,
                    },
                ..
            } => {
                *output < MAX_OUTPUT_INDEX
                    && valid_scale(*current)
                    && !choices.is_empty()
                    && choices.len() <= 12
                    && choices.iter().all(|&p| valid_scale(p))
                    && choices.contains(current)
            }
            Self::Reply {
                result: ManagementResult::Error(message),
                ..
            } => message.len() <= 512,
            Self::Reply {
                result: ManagementResult::WindowsSessions(entries),
                ..
            } => crate::windows_sessions::validate_catalog(entries).is_ok(),
            Self::Reply {
                result: ManagementResult::WindowsSessionSelected(offer),
                ..
            } => offer.valid(),
            Self::Reply { .. } => true,
        };
        if valid {
            Ok(())
        } else {
            Err(ProtoError::InvalidFragment("会话管理参数无效".into()))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSettings {
    pub requested_kbps: u32,
    pub applied_kbps: u32,
    pub requested_fps: u8,
    pub applied_fps: u8,
    pub width: u32,
    pub height: u32,
}

impl StreamSettings {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.requested_kbps > MAX_BITRATE_KBPS
            || self.applied_kbps > MAX_BITRATE_KBPS
            || !(MIN_FPS..=MAX_FPS).contains(&self.requested_fps)
            || !(MIN_FPS..=MAX_FPS).contains(&self.applied_fps)
            || self.width == 0
            || self.height == 0
            || self.width > MAX_DISPLAY_DIM
            || self.height > MAX_DISPLAY_DIM
        {
            return Err(ProtoError::InvalidFragment("编码参数回执超出范围".into()));
        }
        Ok(())
    }
}

impl SetFps {
    pub fn new(fps: u8) -> Self {
        Self { fps }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(MIN_FPS..=MAX_FPS).contains(&self.fps) {
            return Err(ProtoError::InvalidFragment(format!(
                "帧率 {} 非法：应为 {}..={}",
                self.fps, MIN_FPS, MAX_FPS
            )));
        }
        Ok(())
    }
}

/// 一块可采集的显示器。
///
/// 会话开始时推一次，带上分辨率与主屏标记，选择界面才能按真实编号给用户选，而不是硬编码 1..=4。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputDesc {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub left: i32,
    pub top: i32,
    pub primary: bool,
    pub name: String,
}

impl OutputDesc {
    /// 「1 · 1920x1080 主屏」这样的单行描述，控制端与日志共用同一份格式。
    pub fn describe(&self) -> String {
        let mut text = format!("{} · {}x{}", self.index + 1, self.width, self.height);
        if self.primary {
            text.push_str(" 主屏");
        }
        if self.left != 0 || self.top != 0 {
            text.push_str(&format!(" @({}, {})", self.left, self.top));
        }
        if !self.name.is_empty() {
            text.push(' ');
            text.push_str(&self.name);
        }
        text
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.index >= MAX_OUTPUT_INDEX {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器编号 {} 超出上限 {}",
                self.index, MAX_OUTPUT_INDEX
            )));
        }
        if self.width == 0 || self.height == 0 {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器 {} 尺寸非法：{}x{}",
                self.index, self.width, self.height
            )));
        }
        if self.name.len() > MAX_OUTPUT_NAME {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器名字过长：{} 字节",
                self.name.len()
            )));
        }
        Ok(())
    }
}

/// 可采集的显示器列表。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputList {
    pub outputs: Vec<OutputDesc>,
}

impl OutputList {
    pub fn new(outputs: Vec<OutputDesc>) -> Self {
        Self { outputs }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.outputs.len() > MAX_OUTPUTS {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器条目过多：{} 条（上限 {}）",
                self.outputs.len(),
                MAX_OUTPUTS
            )));
        }
        for o in &self.outputs {
            o.validate()?;
        }
        Ok(())
    }
}

/// 注入一段已经「上屏」的文本：语义是「这些字符应该出现在当前焦点窗口里」，不是按键序列；被控端不用管输入法与键盘布局，按 UTF-16 码点逐个注入。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputText {
    /// 要注入的文本（UTF-8）。
    pub text: String,
}

impl InputText {
    pub fn new(text: impl Into<String>) -> Self {
        Self { text: text.into() }
    }

    /// 拒绝空文本与 NUL：空文本只会让被控端白跑一趟；
    /// NUL 在部分控件里会被截断，表现为"只输入了前一半"，排查起来极其费劲。
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.text.is_empty() {
            return Err(ProtoError::InvalidFragment("文本不能为空".into()));
        }
        if self.text.len() > MAX_INPUT_TEXT {
            return Err(ProtoError::InvalidLength(self.text.len() as u32));
        }
        if self.text.contains('\0') {
            return Err(ProtoError::InvalidFragment("文本里不能有 NUL".into()));
        }
        Ok(())
    }
}

/// 光标位置（被控端 → 控制端）：坐标是采集画面内的像素而非屏幕坐标（多显示器时已减去屏幕原点），控制端可直接画在画面里。
/// 不塞进视频帧头：光标移动频率与画面帧率无关，混在帧头里会逼着被控端为一个光标去编一整帧。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorUpdate {
    pub x: i32,
    pub y: i32,
    /// 光标是否可见（拖动窗口、鼠标离开画面、锁屏时可能不可见）。
    pub visible: bool,
}

impl CursorUpdate {
    pub fn new(x: i32, y: i32, visible: bool) -> Self {
        Self { x, y, visible }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        // 允许负值（光标可能在画面左侧偏出一点），但拒绝荒谬的坐标以挡住坏实现。
        const LIMIT: i32 = 1_000_000;
        if self.x.abs() > LIMIT || self.y.abs() > LIMIT {
            return Err(ProtoError::InvalidFragment(format!(
                "光标坐标 ({}, {}) 超出合理范围",
                self.x, self.y
            )));
        }
        Ok(())
    }
}

/// 光标形状位图（BGRA，未预乘）：只在形状变化时发一次；位置每秒几十次，把位图贴在位置消息里会让每次移动多背几 KB。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorShape {
    /// 形状序号：控制端用它判断自己有没有错过更新。
    pub id: u32,
    pub width: u16,
    pub height: u16,
    /// 热点相对位图左上角的偏移（箭头尖、文本插入点）。
    pub hotspot_x: i16,
    pub hotspot_y: i16,
    /// 长度必须是 width * height * 4。
    pub bgra: Vec<u8>,
}

impl CursorShape {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.width == 0 || self.height == 0 {
            return Err(ProtoError::InvalidFragment("光标位图尺寸不能为 0".into()));
        }
        if self.width > MAX_CURSOR_DIM || self.height > MAX_CURSOR_DIM {
            return Err(ProtoError::InvalidFragment(format!(
                "光标位图 {}x{} 超过上限 {}x{}",
                self.width, self.height, MAX_CURSOR_DIM, MAX_CURSOR_DIM
            )));
        }
        let expected = usize::from(self.width) * usize::from(self.height) * 4;
        if self.bgra.len() != expected {
            return Err(ProtoError::InvalidFragment(format!(
                "光标位图长度 {} 应为 {}",
                self.bgra.len(),
                expected
            )));
        }
        // 热点必须在位图附近：偏移太远意味着发送端算错了，画出来会错位到画面外。
        if self.hotspot_x < 0
            || self.hotspot_y < 0
            || self.hotspot_x as i32 > i32::from(self.width)
            || self.hotspot_y as i32 > i32::from(self.height)
        {
            return Err(ProtoError::InvalidFragment(format!(
                "光标热点 ({}, {}) 不在 {}x{} 位图内",
                self.hotspot_x, self.hotspot_y, self.width, self.height
            )));
        }
        Ok(())
    }
}

/// 动画光标的帧序列（.ani 这类：忙碌圈、旋转沙漏）：只带各帧 CursorShape 的 id 与时长，位图照旧走 CursorShape 消息。
/// 一整套动画 18 帧 × 64×64×4 字节 ≈ 295 KB 而位图几乎不变，故按 id + 时长单发一条几十字节的消息，控制端本地按时间循环选帧。
/// 老控制端不声明 CAP_CURSOR_ANIM 时被控端只发静态第 0 帧。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorAnim {
    /// 各帧的 CursorShape.id，按播放顺序。
    pub ids: Vec<u32>,
    /// 各帧显示时长（毫秒），与 ids 一一对应。
    pub durations_ms: Vec<u16>,
}

/// 动画光标的帧数上限：真实动画光标最多几十帧（系统 aero_busy 是 18 帧），超过说明文件不对。
pub const MAX_CURSOR_ANIM_FRAMES: usize = 64;

/// 单帧时长的上下限。太长会让动画看着卡，太短控制端根本来不及画。
pub const MIN_CURSOR_ANIM_FRAME_MS: u16 = 10;
pub const MAX_CURSOR_ANIM_FRAME_MS: u16 = 2000;

impl CursorAnim {
    pub fn total_ms(&self) -> u32 {
        self.durations_ms.iter().map(|d| u32::from(*d)).sum()
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.ids.is_empty() {
            return Err(ProtoError::InvalidFragment("动画光标没有任何帧".into()));
        }
        if self.ids.len() != self.durations_ms.len() {
            return Err(ProtoError::InvalidFragment(format!(
                "动画光标帧数 {} 与时长数 {} 不一致",
                self.ids.len(),
                self.durations_ms.len()
            )));
        }
        if self.ids.len() > MAX_CURSOR_ANIM_FRAMES {
            return Err(ProtoError::InvalidFragment(format!(
                "动画光标帧数 {} 超过上限 {}",
                self.ids.len(),
                MAX_CURSOR_ANIM_FRAMES
            )));
        }
        for (i, d) in self.durations_ms.iter().enumerate() {
            if *d < MIN_CURSOR_ANIM_FRAME_MS || *d > MAX_CURSOR_ANIM_FRAME_MS {
                return Err(ProtoError::InvalidFragment(format!(
                    "动画光标第 {i} 帧时长 {d} ms 超出 {MIN_CURSOR_ANIM_FRAME_MS}..{MAX_CURSOR_ANIM_FRAME_MS}"
                )));
            }
        }
        Ok(())
    }
}

/// 切换采集的显示器：只用编号而不用设备名（DXGI 的 `\\.\DISPLAY1` 长度与编码都不稳定），越界编号被直接拒绝。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetOutput {
    /// 显示器序号（0 起，与 DXGI EnumOutputs 的顺序一致）。
    pub index: u32,
}

impl SetOutput {
    pub fn new(index: u32) -> Self {
        Self { index }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.index >= MAX_OUTPUT_INDEX {
            return Err(ProtoError::InvalidFragment(format!(
                "显示器编号 {} 超出上限 {}",
                self.index, MAX_OUTPUT_INDEX
            )));
        }
        Ok(())
    }
}

/// 被控端的采集/编码耗时（每秒一条）：编码端追不上帧率时，只看丢包与 RTT 会误判成「链路没问题」，而这个信号只存在于被控端。
/// 三个字段都是上一秒窗口的平均值而非累计值：累计值需要控制端保存上次读数做差，重连后还要清零。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderStats {
    /// 这一秒编了多少帧（0 表示上一秒没有输出，例如静态画面全被跳过）。
    pub frames: u32,
    /// 单帧采集耗时平均值（微秒）。
    pub capture_us_avg: u32,
    /// 单帧编码耗时平均值（微秒）。
    pub encode_us_avg: u32,
}

impl EncoderStats {
    pub fn new(frames: u32, capture_us_avg: u32, encode_us_avg: u32) -> Self {
        Self {
            frames,
            capture_us_avg,
            encode_us_avg,
        }
    }

    /// 理智检查：防止畸形值让控制端的决策逻辑溢出。
    pub fn validate(&self) -> Result<(), ProtoError> {
        const MAX_FRAMES_PER_SEC: u32 = 1000;
        const MAX_US: u32 = 60_000_000;
        if self.frames > MAX_FRAMES_PER_SEC {
            return Err(ProtoError::InvalidFragment(format!(
                "编码统计帧数 {} 不合理（上限 {}）",
                self.frames, MAX_FRAMES_PER_SEC
            )));
        }
        if self.capture_us_avg > MAX_US || self.encode_us_avg > MAX_US {
            return Err(ProtoError::InvalidFragment(format!(
                "编码统计耗时 {} / {} us 不合理（上限 {}）",
                self.capture_us_avg, self.encode_us_avg, MAX_US
            )));
        }
        Ok(())
    }
}

/// 崩溃报告 Bounds：文件名上限 128 字节（够放时间戳 + pid + 序号），
/// 内容上限 256 KiB（单文件上限是 1 MiB，取更小值避免一条消息把链路占满）。
pub const MAX_CRASH_NAME: usize = 128;
pub const MAX_CRASH_BYTES: usize = 256 * 1024;

/// 一份崩溃报告。内容原样是 UTF-8 文本：控制端只是搬运与落盘，不做解析。
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrashReport {
    /// 文件名（不含目录）。被控端生成时就只带文件名，避免路径穿越。
    pub name: String,
    pub data: Vec<u8>,
}

impl CrashReport {
    pub fn new(name: impl Into<String>, data: Vec<u8>) -> Self {
        Self {
            name: name.into(),
            data,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        let bad = self.name.is_empty()
            || self.name.len() > MAX_CRASH_NAME
            || self.name == "."
            || self.name == ".."
            || self.name.contains(['/', '\\', '\0'])
            || self.data.is_empty()
            || self.data.len() > MAX_CRASH_BYTES;
        if bad {
            return Err(ProtoError::InvalidFragment(format!(
                "崩溃报告非法: name_len={} data_len={}",
                self.name.len(),
                self.data.len()
            )));
        }
        Ok(())
    }
}

impl std::fmt::Debug for CrashReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CrashReport")
            .field("name", &self.name)
            .field("len", &self.data.len())
            .finish()
    }
}
/// 文件传输开始：名字只允许单个路径组件（不含分隔符），接收方落盘前仍要再清理一次——协议层校验是防线之一，不是唯一防线。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStart {
    /// 一次会话内唯一的传输编号，由发送方分配。
    pub transfer_id: u32,
    pub name: String,
    pub size: u64,
    /// 整文件 SHA-256，发送方在发 FileStart 之前算完；接收方靠它判断上次留下的半截 .part 是不是同一个文件（同名的不同文件绝不能续传）。
    pub sha256: [u8; 32],
}

impl FileStart {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.name.is_empty() || self.name.len() > MAX_FILE_NAME {
            return Err(ProtoError::InvalidLength(self.name.len() as u32));
        }
        if self.size > MAX_FILE_SIZE {
            return Err(ProtoError::InvalidLength(0));
        }
        if self.name.contains(['/', '\\']) || self.name.contains('\0') {
            return Err(ProtoError::InvalidFragment(
                "文件名不得包含路径分隔符".into(),
            ));
        }
        // "." 与 ".." 本身不含分隔符，但配合目录就能穿越，必须单独拦。
        if self.name == "." || self.name == ".." {
            return Err(ProtoError::InvalidFragment("文件名不得为 . 或 ..".into()));
        }
        // Windows 会静默吃掉结尾的点与空格（"a." 落到磁盘是 "a"），
        // 一旦允许，发送方与接收方看到的名字就不一致了。
        if self.name.ends_with('.') || self.name.ends_with(' ') {
            return Err(ProtoError::InvalidFragment(
                "文件名不得以点或空格结尾".into(),
            ));
        }
        Ok(())
    }
}

/// 带相对目录的文件传输开始；不给 FileStart 加字段是因为 postcard 结构体没有版本号，加字段会让老实现解成垃圾，用新类型号 + 能力位则老端根本收不到。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileStartTree {
    pub transfer_id: u32,
    /// 相对目录，用 / 分隔；空串表示直接落在接收目录下。
    pub dir: String,
    pub name: String,
    pub size: u64,
    pub sha256: [u8; 32],
}

impl FileStartTree {
    pub fn validate(&self) -> Result<(), ProtoError> {
        // 名字规则与 FileStart 完全一致（复用同一段校验，避免两套标准）。
        FileStart {
            transfer_id: self.transfer_id,
            name: self.name.clone(),
            size: self.size,
            sha256: self.sha256,
        }
        .validate()?;
        if self.dir.len() > MAX_DIR_PATH {
            return Err(ProtoError::InvalidLength(self.dir.len() as u32));
        }
        if self.dir.is_empty() {
            return Ok(());
        }
        if self.dir.starts_with('/') || self.dir.ends_with('/') {
            return Err(ProtoError::InvalidFragment(
                "相对目录不得以分隔符开头或结尾".into(),
            ));
        }
        if self.dir.contains('\\') || self.dir.contains('\0') || self.dir.contains(':') {
            return Err(ProtoError::InvalidFragment(
                "相对目录只允许 / 分隔，且不得含冒号".into(),
            ));
        }
        for seg in self.dir.split('/') {
            if seg.is_empty() || seg == "." || seg == ".." {
                return Err(ProtoError::InvalidFragment(
                    "相对目录里出现了空的或 . 或 .. 的路径分量（目录穿越）".into(),
                ));
            }
            if seg.len() > MAX_FILE_NAME {
                return Err(ProtoError::InvalidLength(seg.len() as u32));
            }
            // Windows 会静默吃掉结尾的点与空格，名字必须两端一致。
            if seg.ends_with('.') || seg.ends_with(' ') {
                return Err(ProtoError::InvalidFragment(
                    "目录名不得以点或空格结尾".into(),
                ));
            }
        }
        Ok(())
    }
}

/// 文件数据块。偏移不显式传输：按块顺序累加，少一块就是错误，
/// 这比"带偏移的随机写入"更容易在对端发现丢块。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChunk {
    pub transfer_id: u32,
    pub data: Vec<u8>,
}

impl FileChunk {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.data.is_empty() || self.data.len() > MAX_FILE_CHUNK {
            return Err(ProtoError::InvalidLength(self.data.len() as u32));
        }
        Ok(())
    }
}

/// 文件接收起点：接收方已经有前 offset 字节（断点续传）；发送方必须在收到它之后才开始发数据块。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileAccept {
    pub transfer_id: u32,
    /// 已经落盘的字节数（0 表示从头开始）。
    pub offset: u64,
}

impl FileAccept {
    pub fn new(transfer_id: u32, offset: u64) -> Self {
        Self {
            transfer_id,
            offset,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.offset > MAX_FILE_SIZE {
            return Err(ProtoError::InvalidLength(0));
        }
        Ok(())
    }
}

/// 文件发送完毕（发送方声明「字节已经全部发出」）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileFinish {
    pub transfer_id: u32,
}

/// 文件接收结果（接收方 → 发送方）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileResult {
    pub transfer_id: u32,
    pub ok: bool,
    /// 实际落盘字节数。失败时是已写入的部分。
    pub written: u64,
    /// 失败原因（人类可读，不参与逻辑判断）。
    pub error: String,
}

/// 取消传输。任一方发现异常都可以发，收到的一方清理临时文件。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileCancel {
    pub transfer_id: u32,
    pub reason: String,
}

/// 音频参数：被控端在开始推流后发一次；参数放线上而不是写死，换采样率/声道数不用改协议版本。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u8,
}

pub const MIN_AUDIO_SAMPLE_RATE: u32 = 8_000;
pub const MAX_AUDIO_SAMPLE_RATE: u32 = 192_000;
/// Opus 一包最大可能长度（20 ms 高码率也就几百字节，这里给足余量）。
pub const MAX_AUDIO_PAYLOAD: usize = 8 * 1024;

impl AudioFormat {
    pub fn new(sample_rate: u32, channels: u8) -> Self {
        Self {
            sample_rate,
            channels,
        }
    }

    pub fn validate(&self) -> Result<(), ProtoError> {
        if !(MIN_AUDIO_SAMPLE_RATE..=MAX_AUDIO_SAMPLE_RATE).contains(&self.sample_rate) {
            return Err(ProtoError::InvalidFragment(format!(
                "音频采样率越界: {}",
                self.sample_rate
            )));
        }
        if self.channels != 1 && self.channels != 2 {
            return Err(ProtoError::InvalidFragment(format!(
                "音频声道数不支持: {}",
                self.channels
            )));
        }
        Ok(())
    }
}

/// 一个音频包。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioFrame {
    /// 包序号，从 0 开始。控制端据此统计丢包（Opus 每包独立，丢包只影响 20 ms）。
    pub seq: u32,
    /// 采集时间戳（会话时钟微秒），用于对齐与统计。
    pub capture_ts_us: u64,
    pub data: Vec<u8>,
}

impl AudioFrame {
    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.data.is_empty() {
            return Err(ProtoError::InvalidFragment("音频包为空".into()));
        }
        if self.data.len() > MAX_AUDIO_PAYLOAD {
            return Err(ProtoError::InvalidFragment(format!(
                "音频包过大: {} 字节",
                self.data.len()
            )));
        }
        Ok(())
    }
}

/// 已解析的消息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Hello(Hello),
    HelloAck(HelloAck),
    StartStream(StartStream),
    StopStream,
    /// 媒体帧：载荷是 FrameHeader 加 分片数据，**不经 postcard**。
    Video(Vec<u8>),
    Input(InputEvent),
    Stats(StatsReport),
    Ping(u64),
    Pong(u64),
    Bye,
    Notice(Notice),
    AuthChallenge(AuthChallenge),
    AuthResponse(AuthResponse),
    AuthResult(AuthResult),
    /// 剪贴板文本（需双方协商 CAP_CLIPBOARD）。
    Clipboard(ClipboardUpdate),
    /// 剪贴板图片（需双方协商 CAP_CLIPBOARD_IMAGE）。
    ClipboardImage(ClipboardImage),
    /// 请求改显示器模式（需双方协商 CAP_DISPLAY_MODE）。
    SetDisplayMode(SetDisplayMode),
    /// 显示器模式修改结果。
    DisplayModeResult(DisplayModeResult),
    /// 剪贴板里的文件列表（需双方协商 CAP_CLIPBOARD_FILES）。
    ClipboardFiles(ClipboardFiles),
    /// 文件最终落盘路径（需双方协商 CAP_FILE_WRITTEN）。
    FileWritten(FileWritten),
    /// 请求对端推一个文件过来（需双方协商 CAP_PULL）。
    PullRequest(PullRequest),
    /// 目录拉取的展开结果（被控端 → 控制端）。
    PullPlan(PullPlan),
    /// 会话状态通告（被控端 → 控制端，需 CAP_SESSION_NOTICE）。
    SessionNotice(SessionNotice),
    Kicked(Kicked),
    /// 文件传输（需双方协商 CAP_FILE_TRANSFER）。
    FileStart(FileStart),
    FileChunk(FileChunk),
    FileFinish(FileFinish),
    FileResult(FileResult),
    FileCancel(FileCancel),
    /// 点名重传若干帧（需双方协商 CAP_RETRANSMIT）。
    RetransmitRequest(RetransmitRequest),
    /// 请求一个关键帧（空载荷）。
    RequestKeyframe,
    /// 运行时改码率。
    SetBitrate(SetBitrate),
    /// 文件整体 SHA-256（可选；对端不发就不校验，兼容旧实现）。
    FileVerify(FileVerify),
    FileAccept(FileAccept),
    /// 带相对目录的文件传输开始（需双方协商 CAP_FILE_TREE）。
    FileStartTree(FileStartTree),
    VoiceFormat(AudioFormat),
    VoiceFrame(AudioFrame),
    /// 音频参数与音频包（需双方协商 CAP_AUDIO）。
    AudioFormat(AudioFormat),
    AudioFrame(AudioFrame),
    /// 切换采集的显示器（需双方协商 CAP_OUTPUT_SELECT）。
    SetOutput(SetOutput),
    /// 被控端每秒通告采集/编码耗时（需双方协商 CAP_ENCODER_STATS）。
    EncoderStats(EncoderStats),
    /// 一份崩溃报告（被控端 → 控制端，需双方协商 CAP_CRASH_REPORT）。
    CrashReport(CrashReport),
    /// 调整前向纠错强度（需双方协商 CAP_FEC_CONTROL）。
    SetFec(SetFec),
    /// 调整采集帧率（控制端 → 被控端，需 CAP_FPS_CONTROL）。
    SetFps(SetFps),
    StreamSettings(StreamSettings),
    Management(Management),
    /// 被控端可采集的显示器列表（需 CAP_OUTPUT_LIST）。
    OutputList(OutputList),
    /// 注入一段文本（需双方协商 CAP_INPUT_TEXT）。
    InputText(InputText),
    /// 光标位置（需双方协商 CAP_CURSOR_SHAPE）。
    CursorUpdate(CursorUpdate),
    /// 光标形状（需双方协商 CAP_CURSOR_SHAPE）。
    CursorShape(CursorShape),
    /// 动画光标的帧序列（需双方协商 CAP_CURSOR_ANIM）。
    CursorAnim(CursorAnim),
    /// 每块显示器的模式表（被控端 → 控制端，需 CAP_DISPLAY_MODES）。
    DisplayModes(DisplayModes),
    /// 请求模式表（控制端 → 被控端，空载荷）。
    DisplayModesRequest,
    /// 按显示器序号切换模式（需 CAP_DISPLAY_MODES）。
    SetOutputMode(SetOutputMode),
    /// Optional intent on the SetOutputMode payload.
    FollowController(SetOutputMode),
}

impl Message {
    pub fn kind(&self) -> MessageKind {
        match self {
            Self::Hello(_) => MessageKind::Hello,
            Self::HelloAck(_) => MessageKind::HelloAck,
            Self::StartStream(_) => MessageKind::StartStream,
            Self::StopStream => MessageKind::StopStream,
            Self::Video(_) => MessageKind::Video,
            Self::Input(_) => MessageKind::Input,
            Self::Stats(_) => MessageKind::Stats,
            Self::Ping(_) => MessageKind::Ping,
            Self::Pong(_) => MessageKind::Pong,
            Self::Notice(_) => MessageKind::Notice,
            Self::AuthChallenge(_) => MessageKind::AuthChallenge,
            Self::AuthResponse(_) => MessageKind::AuthResponse,
            Self::AuthResult(_) => MessageKind::AuthResult,
            Self::Clipboard(_) => MessageKind::Clipboard,
            Self::ClipboardImage(_) => MessageKind::ClipboardImage,
            Self::SetDisplayMode(_) => MessageKind::SetDisplayMode,
            Self::DisplayModeResult(_) => MessageKind::DisplayModeResult,
            Self::ClipboardFiles(_) => MessageKind::ClipboardFiles,
            Self::FileWritten(_) => MessageKind::FileWritten,
            Self::PullRequest(_) => MessageKind::PullRequest,
            Self::PullPlan(_) => MessageKind::PullPlan,
            Self::SessionNotice(_) => MessageKind::SessionNotice,
            Self::Kicked(_) => MessageKind::Kicked,
            Self::FileStart(_) => MessageKind::FileStart,
            Self::FileChunk(_) => MessageKind::FileChunk,
            Self::FileFinish(_) => MessageKind::FileFinish,
            Self::FileResult(_) => MessageKind::FileResult,
            Self::FileCancel(_) => MessageKind::FileCancel,
            Self::RequestKeyframe => MessageKind::RequestKeyframe,
            Self::SetBitrate(_) => MessageKind::SetBitrate,
            Self::FileVerify(_) => MessageKind::FileVerify,
            Self::RetransmitRequest(_) => MessageKind::RetransmitRequest,
            Self::AudioFormat(_) => MessageKind::AudioFormat,
            Self::AudioFrame(_) => MessageKind::AudioFrame,
            Self::SetOutput(_) => MessageKind::SetOutput,
            Self::FileStartTree(_) => MessageKind::FileStartTree,
            Self::FileAccept(_) => MessageKind::FileAccept,
            Self::VoiceFormat(_) => MessageKind::VoiceFormat,
            Self::VoiceFrame(_) => MessageKind::VoiceFrame,
            Self::EncoderStats(_) => MessageKind::EncoderStats,
            Self::CrashReport(_) => MessageKind::CrashReport,
            Self::SetFec(_) => MessageKind::SetFec,
            Self::SetFps(_) => MessageKind::SetFps,
            Self::StreamSettings(_) => MessageKind::StreamSettings,
            Self::Management(_) => MessageKind::Management,
            Self::OutputList(_) => MessageKind::OutputList,
            Self::InputText(_) => MessageKind::InputText,
            Self::CursorUpdate(_) => MessageKind::CursorUpdate,
            Self::CursorShape(_) => MessageKind::CursorShape,
            Self::CursorAnim(_) => MessageKind::CursorAnim,
            Self::DisplayModes(_) => MessageKind::DisplayModes,
            Self::DisplayModesRequest => MessageKind::DisplayModesRequest,
            Self::SetOutputMode(_) | Self::FollowController(_) => MessageKind::SetOutputMode,
            Self::Bye => MessageKind::Bye,
        }
    }

    /// 这条消息是不是「尽力而为」的剪贴板同步：内容超限时序列化会失败，发送方不能把这种失败当成会话错误，否则画面会被一行粘贴打断。
    pub fn is_clipboard_like(&self) -> bool {
        matches!(
            self,
            Self::Clipboard(_) | Self::ClipboardImage(_) | Self::ClipboardFiles(_)
        )
    }

    /// 序列化为可直接写入流的完整字节（含长度前缀）。
    pub fn to_bytes(&self) -> Result<Vec<u8>, ProtoError> {
        // 剪贴板在序列化前就校验：超长文本要在发送端拦住，而不是等对端拒绝。
        match self {
            Self::Hello(m) => validate_capability_width(m.protocol_version, m.caps)?,
            Self::HelloAck(m) => validate_capability_width(m.protocol_version, m.caps)?,
            Self::Clipboard(m) => m.validate()?,
            Self::ClipboardImage(m) => m.validate()?,
            Self::SetDisplayMode(m) => m.validate()?,
            Self::DisplayModeResult(m) => m.validate()?,
            Self::ClipboardFiles(m) => m.validate()?,
            Self::FileWritten(m) => m.validate()?,
            Self::PullRequest(m) => m.validate()?,
            Self::PullPlan(m) => m.validate()?,
            Self::SessionNotice(m) => m.validate()?,
            Self::Kicked(m) => m.validate()?,
            Self::FileStart(m) => m.validate()?,
            Self::FileChunk(m) => m.validate()?,
            Self::SetBitrate(m) => m.validate()?,
            Self::RetransmitRequest(m) => m.validate()?,
            Self::AudioFormat(m) => m.validate()?,
            Self::AudioFrame(m) => m.validate()?,
            Self::SetOutput(m) => m.validate()?,
            Self::CursorUpdate(m) => m.validate()?,
            Self::CursorShape(m) => m.validate()?,
            Self::CursorAnim(m) => m.validate()?,
            Self::DisplayModes(m) => m.validate()?,
            Self::SetOutputMode(m) | Self::FollowController(m) => m.validate()?,
            Self::FileStartTree(m) => m.validate()?,
            Self::FileAccept(m) => m.validate()?,
            Self::VoiceFormat(m) => m.validate()?,
            Self::VoiceFrame(m) => m.validate()?,
            Self::EncoderStats(m) => m.validate()?,
            Self::CrashReport(m) => m.validate()?,
            Self::SetFec(m) => m.validate()?,
            Self::SetFps(m) => m.validate()?,
            Self::StreamSettings(m) => m.validate()?,
            Self::Management(m) => m.validate()?,
            Self::OutputList(m) => m.validate()?,
            Self::InputText(m) => m.validate()?,
            _ => {}
        }
        let kind = self.kind().to_u8();
        let payload: Vec<u8> = match self {
            Self::Hello(m) => postcard::to_allocvec(m),
            Self::HelloAck(m) => postcard::to_allocvec(m),
            Self::StartStream(m) => postcard::to_allocvec(m),
            Self::StopStream | Self::Bye | Self::RequestKeyframe | Self::DisplayModesRequest => {
                Ok(Vec::new())
            }
            Self::Video(b) => Ok(b.clone()),
            Self::Input(m) => postcard::to_allocvec(m),
            Self::Stats(m) => postcard::to_allocvec(m),
            Self::Ping(t) | Self::Pong(t) => postcard::to_allocvec(t),
            Self::Notice(m) => postcard::to_allocvec(m),
            Self::AuthChallenge(m) => postcard::to_allocvec(m),
            Self::AuthResponse(m) => postcard::to_allocvec(m),
            Self::AuthResult(m) => postcard::to_allocvec(m),
            Self::Clipboard(m) => postcard::to_allocvec(m),
            Self::ClipboardImage(m) => postcard::to_allocvec(m),
            Self::SetDisplayMode(m) => postcard::to_allocvec(m),
            Self::DisplayModeResult(m) => postcard::to_allocvec(m),
            Self::ClipboardFiles(m) => postcard::to_allocvec(m),
            Self::FileWritten(m) => postcard::to_allocvec(m),
            Self::PullRequest(m) => postcard::to_allocvec(m),
            Self::PullPlan(m) => postcard::to_allocvec(m),
            Self::SessionNotice(m) => postcard::to_allocvec(m),
            Self::Kicked(m) => postcard::to_allocvec(m),
            Self::FileStart(m) => postcard::to_allocvec(m),
            Self::FileChunk(m) => postcard::to_allocvec(m),
            Self::FileFinish(m) => postcard::to_allocvec(m),
            Self::FileResult(m) => postcard::to_allocvec(m),
            Self::FileCancel(m) => postcard::to_allocvec(m),
            Self::AudioFormat(m) => postcard::to_allocvec(m),
            Self::AudioFrame(m) => postcard::to_allocvec(m),
            Self::SetBitrate(m) => postcard::to_allocvec(m),
            Self::FileVerify(m) => postcard::to_allocvec(m),
            Self::RetransmitRequest(m) => postcard::to_allocvec(m),
            Self::SetOutput(m) => postcard::to_allocvec(m),
            Self::CursorUpdate(m) => postcard::to_allocvec(m),
            Self::CursorShape(m) => postcard::to_allocvec(m),
            Self::CursorAnim(m) => postcard::to_allocvec(m),
            Self::DisplayModes(m) => postcard::to_allocvec(m),
            Self::SetOutputMode(m) => postcard::to_allocvec(m),
            Self::FollowController(m) => postcard::to_allocvec(m).map(|mut payload| {
                // Older peers read the original four fields and ignore trailing bytes.
                payload.push(1);
                payload
            }),
            Self::FileStartTree(m) => postcard::to_allocvec(m),
            Self::FileAccept(m) => postcard::to_allocvec(m),
            Self::VoiceFormat(m) => postcard::to_allocvec(m),
            Self::VoiceFrame(m) => postcard::to_allocvec(m),
            Self::EncoderStats(m) => postcard::to_allocvec(m),
            Self::CrashReport(m) => postcard::to_allocvec(m),
            Self::SetFec(m) => postcard::to_allocvec(m),
            Self::SetFps(m) => postcard::to_allocvec(m),
            Self::StreamSettings(m) => postcard::to_allocvec(m),
            Self::Management(m) => postcard::to_allocvec(m),
            Self::OutputList(m) => postcard::to_allocvec(m),
            Self::InputText(m) => postcard::to_allocvec(m),
        }
        .map_err(|e| ProtoError::Encode(e.to_string()))?;

        if payload.len() as u32 > MAX_PAYLOAD_LEN {
            return Err(ProtoError::InvalidLength(payload.len() as u32));
        }
        let mut out = Vec::with_capacity(LEN_PREFIX + 1 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.push(kind);
        out.extend_from_slice(&payload);
        Ok(out)
    }

    /// 由已读出的类型与载荷构造消息。载荷边界由传输层保证。
    pub fn from_payload(kind: MessageKind, payload: &[u8]) -> Result<Self, ProtoError> {
        let dec = |e: postcard::Error| ProtoError::Decode(e.to_string());
        Ok(match kind {
            MessageKind::Hello => {
                let m: Hello = postcard::from_bytes(payload).map_err(dec)?;
                validate_capability_width(m.protocol_version, m.caps)?;
                Self::Hello(m)
            }
            MessageKind::HelloAck => {
                let m: HelloAck = postcard::from_bytes(payload).map_err(dec)?;
                validate_capability_width(m.protocol_version, m.caps)?;
                Self::HelloAck(m)
            }
            MessageKind::StartStream => {
                Self::StartStream(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::StopStream => Self::StopStream,
            MessageKind::Video => Self::Video(payload.to_vec()),
            MessageKind::Input => Self::Input(postcard::from_bytes(payload).map_err(dec)?),
            MessageKind::Stats => Self::Stats(postcard::from_bytes(payload).map_err(dec)?),
            MessageKind::Ping => Self::Ping(postcard::from_bytes(payload).map_err(dec)?),
            MessageKind::Pong => Self::Pong(postcard::from_bytes(payload).map_err(dec)?),
            MessageKind::Bye => Self::Bye,
            MessageKind::Notice => Self::Notice(postcard::from_bytes(payload).map_err(dec)?),
            MessageKind::AuthChallenge => {
                Self::AuthChallenge(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::AuthResponse => {
                Self::AuthResponse(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::AuthResult => {
                Self::AuthResult(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::Clipboard => {
                let m: ClipboardUpdate = postcard::from_bytes(payload).map_err(dec)?;
                // 对端可能不老实：解码后仍按上限校验，超长直接拒绝而不是塞进内存。
                m.validate()?;
                Self::Clipboard(m)
            }
            MessageKind::ClipboardImage => {
                let m: ClipboardImage = postcard::from_bytes(payload).map_err(dec)?;
                // 解码后必须再校验一次：长度对不上会直接越界读，尺寸超限会撑爆内存。
                m.validate()?;
                Self::ClipboardImage(m)
            }
            MessageKind::SetDisplayMode => {
                let m: SetDisplayMode = postcard::from_bytes(payload).map_err(dec)?;
                // 尺寸/刷新率在解析后立刻校验：后面会直接拿它调系统的显示设置 API。
                m.validate()?;
                Self::SetDisplayMode(m)
            }
            MessageKind::DisplayModeResult => {
                let m: DisplayModeResult = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::DisplayModeResult(m)
            }
            MessageKind::ClipboardFiles => {
                let m: ClipboardFiles = postcard::from_bytes(payload).map_err(dec)?;
                // 解析后校验：路径会被原样写进对端剪贴板，长度与 NUL 必须在这里拦住。
                m.validate()?;
                Self::ClipboardFiles(m)
            }
            MessageKind::FileWritten => {
                let m: FileWritten = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::FileWritten(m)
            }
            MessageKind::PullRequest => {
                let m: PullRequest = postcard::from_bytes(payload).map_err(dec)?;
                // 解析后校验：这条路径会被用来打开本机文件，长度与 NUL 必须在这里拦住。
                m.validate()?;
                Self::PullRequest(m)
            }
            MessageKind::PullPlan => {
                let m: PullPlan = postcard::from_bytes(payload).map_err(dec)?;
                // 解析后校验：这个数字决定控制端要等几个文件，报大了会永远等下去。
                m.validate()?;
                Self::PullPlan(m)
            }
            MessageKind::SessionNotice => {
                let m: SessionNotice = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::SessionNotice(m)
            }
            MessageKind::Kicked => {
                let m: Kicked = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::Kicked(m)
            }
            MessageKind::FileStart => {
                let m: FileStart = postcard::from_bytes(payload).map_err(dec)?;
                // 名字里的路径分隔符必须在解析后就拦下：后面落盘逻辑再信任它一次就晚了。
                m.validate()?;
                Self::FileStart(m)
            }
            MessageKind::FileChunk => {
                let m: FileChunk = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::FileChunk(m)
            }
            MessageKind::FileFinish => {
                Self::FileFinish(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::FileResult => {
                Self::FileResult(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::RequestKeyframe => Self::RequestKeyframe,
            MessageKind::FileVerify => {
                Self::FileVerify(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::FileStartTree => {
                let m: FileStartTree = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::FileStartTree(m)
            }
            MessageKind::FileAccept => {
                let a: FileAccept = postcard::from_bytes(payload).map_err(dec)?;
                a.validate()?;
                Self::FileAccept(a)
            }
            MessageKind::VoiceFormat => {
                let f: AudioFormat = postcard::from_bytes(payload).map_err(dec)?;
                f.validate()?;
                Self::VoiceFormat(f)
            }
            MessageKind::VoiceFrame => {
                let f: AudioFrame = postcard::from_bytes(payload).map_err(dec)?;
                f.validate()?;
                Self::VoiceFrame(f)
            }
            MessageKind::SetBitrate => {
                let b: SetBitrate = postcard::from_bytes(payload).map_err(dec)?;
                b.validate()?;
                Self::SetBitrate(b)
            }
            MessageKind::RetransmitRequest => {
                let r: RetransmitRequest = postcard::from_bytes(payload).map_err(dec)?;
                r.validate()?;
                Self::RetransmitRequest(r)
            }
            MessageKind::FileCancel => {
                Self::FileCancel(postcard::from_bytes(payload).map_err(dec)?)
            }
            MessageKind::AudioFormat => {
                let f: AudioFormat = postcard::from_bytes(payload).map_err(dec)?;
                f.validate()?;
                Self::AudioFormat(f)
            }
            MessageKind::AudioFrame => {
                let f: AudioFrame = postcard::from_bytes(payload).map_err(dec)?;
                f.validate()?;
                Self::AudioFrame(f)
            }
            MessageKind::SetOutput => {
                let s: SetOutput = postcard::from_bytes(payload).map_err(dec)?;
                s.validate()?;
                Self::SetOutput(s)
            }
            MessageKind::EncoderStats => {
                let s: EncoderStats = postcard::from_bytes(payload).map_err(dec)?;
                s.validate()?;
                Self::EncoderStats(s)
            }
            MessageKind::CrashReport => {
                let r: CrashReport = postcard::from_bytes(payload).map_err(dec)?;
                r.validate()?;
                Self::CrashReport(r)
            }
            MessageKind::SetFec => {
                let f: SetFec = postcard::from_bytes(payload).map_err(dec)?;
                f.validate()?;
                Self::SetFec(f)
            }
            MessageKind::SetFps => {
                let f: SetFps = postcard::from_bytes(payload).map_err(dec)?;
                f.validate()?;
                Self::SetFps(f)
            }
            MessageKind::Management => {
                let m: Management = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::Management(m)
            }
            MessageKind::StreamSettings => {
                let report: StreamSettings = postcard::from_bytes(payload).map_err(dec)?;
                report.validate()?;
                Self::StreamSettings(report)
            }
            MessageKind::OutputList => {
                let l: OutputList = postcard::from_bytes(payload).map_err(dec)?;
                l.validate()?;
                Self::OutputList(l)
            }
            MessageKind::InputText => {
                let m: InputText = postcard::from_bytes(payload).map_err(dec)?;
                m.validate()?;
                Self::InputText(m)
            }
            MessageKind::CursorUpdate => {
                let c: CursorUpdate = postcard::from_bytes(payload).map_err(dec)?;
                c.validate()?;
                Self::CursorUpdate(c)
            }
            MessageKind::CursorShape => {
                let c: CursorShape = postcard::from_bytes(payload).map_err(dec)?;
                c.validate()?;
                Self::CursorShape(c)
            }
            MessageKind::CursorAnim => {
                let a: CursorAnim = postcard::from_bytes(payload).map_err(dec)?;
                a.validate()?;
                Self::CursorAnim(a)
            }
            MessageKind::DisplayModesRequest => Self::DisplayModesRequest,
            MessageKind::DisplayModes => {
                let m: DisplayModes = postcard::from_bytes(payload).map_err(dec)?;
                // 解码后立刻校验：条目数与每条的尺寸都决定后面要不要分配内存。
                m.validate()?;
                Self::DisplayModes(m)
            }
            MessageKind::SetOutputMode => {
                let (m, intent): (SetOutputMode, _) =
                    postcard::take_from_bytes(payload).map_err(dec)?;
                // 这条请求最终会调系统的显示设置 API，尺寸规则必须在解析处就拦住。
                m.validate()?;
                if intent == [1] {
                    Self::FollowController(m)
                } else {
                    Self::SetOutputMode(m)
                }
            }
        })
    }
}

#[test]
fn hello_ack_carries_device_identity() {
    // 控制端要靠这两个字段核对连接码里的指纹，所以它们必须真的过一遍线格式。
    let ack = HelloAck {
        protocol_version: PROTOCOL_VERSION,
        server_name: "agent".to_string(),
        device_name: "张三的笔记本".to_string(),
        session_id: 1,
        width: 1920,
        height: 1080,
        caps: CAP_NO_AUTH,
        device_pubkey: vec![7u8; 32],
        device_id: vec![3u8; 16],
    };
    let bytes = postcard::to_allocvec(&ack).expect("encode");
    let back: HelloAck = postcard::from_bytes(&bytes).expect("decode");
    assert_eq!(back.device_pubkey.len(), 32);
    assert_eq!(back.device_id.len(), 16);
    assert_eq!(back.device_pubkey, ack.device_pubkey);
    // 中文设备名必须原样过线：它跟 session_id 之间没有分隔符，编码顺序错了就会读成别的字段。
    assert_eq!(back.device_name, "张三的笔记本");
    assert_eq!(back.server_name, "agent");
    assert_eq!(back.session_id, 1);
}
#[cfg(test)]
mod tests {
    #[test]
    fn expanded_capabilities_preserve_both_v5_handshake_payloads_byte_for_byte() {
        #[derive(serde::Serialize)]
        struct LegacyHello<'a> {
            protocol_version: u16,
            client_name: &'a str,
            caps: u32,
            client_id: &'a [u8],
            client_pubkey: &'a [u8],
        }
        #[derive(serde::Serialize)]
        struct LegacyAck<'a> {
            protocol_version: u16,
            server_name: &'a str,
            device_name: &'a str,
            session_id: u32,
            width: u16,
            height: u16,
            caps: u32,
            device_pubkey: &'a [u8],
            device_id: &'a [u8],
        }
        for caps in [0, CAP_TOUCH, CAP_MANAGEMENT, u64::from(u32::MAX)] {
            let hello = Hello {
                protocol_version: 5,
                client_name: "控制端".into(),
                caps,
                client_id: vec![1; 16],
                client_pubkey: vec![2; 32],
            };
            let old = LegacyHello {
                protocol_version: 5,
                client_name: &hello.client_name,
                caps: caps as u32,
                client_id: &hello.client_id,
                client_pubkey: &hello.client_pubkey,
            };
            assert_eq!(
                postcard::to_allocvec(&hello).unwrap(),
                postcard::to_allocvec(&old).unwrap()
            );
            let ack = HelloAck {
                protocol_version: 5,
                server_name: "agent".into(),
                device_name: "书房".into(),
                session_id: 7,
                width: 2560,
                height: 1600,
                caps,
                device_pubkey: vec![3; 32],
                device_id: vec![4; 16],
            };
            let old = LegacyAck {
                protocol_version: 5,
                server_name: &ack.server_name,
                device_name: &ack.device_name,
                session_id: 7,
                width: 2560,
                height: 1600,
                caps: caps as u32,
                device_pubkey: &ack.device_pubkey,
                device_id: &ack.device_id,
            };
            assert_eq!(
                postcard::to_allocvec(&ack).unwrap(),
                postcard::to_allocvec(&old).unwrap()
            );
        }
    }

    #[test]
    fn broker_capability_cannot_leak_into_a_legacy_handshake() {
        let mut hello = Hello::anonymous("broker client");
        hello.caps = CAP_SESSION_BROKER;
        assert!(Message::Hello(hello.clone()).to_bytes().is_err());
        let raw = postcard::to_allocvec(&hello).unwrap();
        assert!(Message::from_payload(MessageKind::Hello, &raw).is_err());
        hello.protocol_version = SESSION_BROKER_PROTOCOL_VERSION;
        roundtrip(Message::Hello(hello));
    }

    #[test]
    fn pull_request_roundtrip_and_limits() {
        assert_eq!(MessageKind::PullRequest.to_u8(), 45);
        assert_eq!(MessageKind::from_u8(45), Ok(MessageKind::PullRequest));
        assert_eq!(CAP_PULL, 1 << 21);

        roundtrip(Message::PullRequest(PullRequest::new(
            r"D:\share\报告.pdf".to_string(),
        )));

        assert!(PullRequest::new(String::new()).validate().is_err());
        assert!(PullRequest::new("x".repeat(MAX_PULL_PATH + 1))
            .validate()
            .is_err());
        assert!(PullRequest::new("bad\u{0}path".to_string())
            .validate()
            .is_err());
    }

    #[test]
    fn pull_plan_roundtrip_and_limits() {
        assert_eq!(MessageKind::PullPlan.to_u8(), 46);
        assert_eq!(MessageKind::from_u8(46), Ok(MessageKind::PullPlan));
        roundtrip(Message::PullPlan(PullPlan::new("D:/logs", 12)));

        assert_eq!(MessageKind::Kicked.to_u8(), 48);
        assert_eq!(MessageKind::from_u8(48), Ok(MessageKind::Kicked));
        roundtrip(Message::Kicked(Kicked::new(30)));
        assert!(Kicked::new(MAX_KICK_RETRY_SEC + 1).validate().is_err());
        assert_eq!(MessageKind::SessionNotice.to_u8(), 47);
        assert_eq!(MessageKind::from_u8(47), Ok(MessageKind::SessionNotice));
        roundtrip(Message::SessionNotice(SessionNotice::new(true, "Winlogon")));
        assert!(SessionNotice::new(true, "x".repeat(MAX_SESSION_DETAIL + 1))
            .validate()
            .is_err());
        assert!(SessionNotice::new(false, "bad\u{0}".to_string())
            .validate()
            .is_err());
        // 路径为空 / 过长 / 含 NUL、文件数超上限都必须拒绝：
        // 文件数报大了控制端会永远等不到收尾。
        assert!(PullPlan::new(String::new(), 1).validate().is_err());
        assert!(PullPlan::new("x".repeat(MAX_PULL_PATH + 1), 1)
            .validate()
            .is_err());
        assert!(PullPlan::new("bad\u{0}path".to_string(), 1)
            .validate()
            .is_err());
        assert!(PullPlan::new("D:/logs", MAX_PULL_FILES as u32 + 1)
            .validate()
            .is_err());
        assert!(PullPlan::new("D:/logs", MAX_PULL_FILES as u32)
            .validate()
            .is_ok());
    }

    #[test]
    fn clipboard_files_and_file_written_roundtrip() {
        assert_eq!(MessageKind::ClipboardFiles.to_u8(), 43);
        assert_eq!(MessageKind::FileWritten.to_u8(), 44);
        assert_eq!(MessageKind::from_u8(43), Ok(MessageKind::ClipboardFiles));
        assert_eq!(MessageKind::from_u8(44), Ok(MessageKind::FileWritten));
        assert_eq!(CAP_CLIPBOARD_FILES, 1 << 19);
        assert_eq!(CAP_FILE_WRITTEN, 1 << 20);

        roundtrip(Message::ClipboardFiles(ClipboardFiles::new(vec![
            r"C:\Users\me\Desktop\报告.docx".to_string(),
            r"D:\data\a.bin".to_string(),
        ])));
        // 接收侧会改名，所以落盘路径带括号与空格是常态。
        roundtrip(Message::FileWritten(FileWritten::new(
            7,
            r"C:\recv\a (1).txt".to_string(),
        )));

        // 空列表 / 超量 / 超长 / NUL 必须拒：它们都会被原样写进对端剪贴板。
        assert!(ClipboardFiles::new(Vec::new()).validate().is_err());
        let too_many = vec!["a".to_string(); MAX_CLIPBOARD_FILES + 1];
        assert!(ClipboardFiles::new(too_many).validate().is_err());
        assert!(
            ClipboardFiles::new(vec!["x".repeat(MAX_CLIPBOARD_PATH + 1)])
                .validate()
                .is_err()
        );
        assert!(ClipboardFiles::new(vec!["bad\u{0}path".to_string()])
            .validate()
            .is_err());
        assert!(FileWritten::new(1, String::new()).validate().is_err());
    }

    use super::*;

    #[test]
    fn management_roundtrips_and_rejects_invalid_scale_and_oversized_replies() {
        roundtrip(Message::Management(Management::Request(
            ManagementRequest {
                id: 7,
                action: ManagementAction::RevokePairing,
            },
        )));
        roundtrip(Message::Management(Management::Reply {
            id: 7,
            result: ManagementResult::PairingRevoked,
        }));
        roundtrip(Message::Management(Management::Reply {
            id: 8,
            result: ManagementResult::DisplayScale {
                output: 0,
                current: 125,
                choices: vec![100, 125, 150],
            },
        }));
        assert!(Management::Request(ManagementRequest {
            id: 9,
            action: ManagementAction::DisplayScale {
                output: 0,
                percent: Some(123)
            }
        })
        .validate()
        .is_err());
        assert!(Management::Reply {
            id: 9,
            result: ManagementResult::Error("x".repeat(513))
        }
        .validate()
        .is_err());
        assert_eq!(MessageKind::from_u8(54), Ok(MessageKind::Management));
    }

    #[test]
    fn stream_settings_reports_actual_values_and_validates_ranges() {
        let settings = StreamSettings {
            requested_kbps: 20_000,
            applied_kbps: 8_000,
            requested_fps: 60,
            applied_fps: 30,
            width: 2560,
            height: 1600,
        };
        roundtrip(Message::StreamSettings(settings));
        assert_eq!(MessageKind::from_u8(53), Ok(MessageKind::StreamSettings));
        assert!(StreamSettings {
            applied_fps: 0,
            ..settings
        }
        .validate()
        .is_err());
        assert!(StreamSettings {
            width: 0,
            ..settings
        }
        .validate()
        .is_err());
        assert!(StreamSettings {
            applied_kbps: MAX_BITRATE_KBPS + 1,
            ..settings
        }
        .validate()
        .is_err());
    }

    fn roundtrip(m: Message) {
        let bytes = m.to_bytes().expect("编码失败");
        let len = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        // 长度前缀只计类型字节之后的部分
        assert_eq!(
            len + LEN_PREFIX + 1,
            bytes.len(),
            "长度前缀与实际长度不一致"
        );
        let kind = MessageKind::from_u8(bytes[4]).expect("类型非法");
        let back = Message::from_payload(kind, &bytes[5..]).expect("解码失败");
        assert_eq!(m, back);
    }

    #[test]
    fn touch_and_pen_roundtrip() {
        roundtrip(Message::Input(InputEvent::Touch {
            phase: TouchPhase::Start,
            points: vec![
                TouchPoint {
                    id: 0,
                    x: 10,
                    y: 20,
                    radius_x: 6,
                    radius_y: 4,
                },
                TouchPoint {
                    id: 1,
                    x: -30,
                    y: 40,
                    radius_x: 0,
                    radius_y: 0,
                },
            ],
        }));
        // 抬指允许不带触点：只有 phase 也有意义。
        roundtrip(Message::Input(InputEvent::Touch {
            phase: TouchPhase::End,
            points: Vec::new(),
        }));
        roundtrip(Message::Input(InputEvent::Pen {
            phase: PenPhase::Move,
            x: 1280,
            y: 720,
            pressure: 1024,
            tilt_x: -45,
            tilt_y: 30,
            rotation: 359,
            flags: PEN_FLAG_ERASER | PEN_FLAG_BARREL,
        }));
    }

    #[test]
    fn repeated_key_down_burst_roundtrip_keeps_count_and_order() {
        // 协议里没有 repeat 标志：长按的重复只能表达成「同一 vk 的连续 KeyDown 帧」。
        // 所以编解码必须一帧一帧保序通过，任何合并都等于「丢重复」。
        let keydown = InputEvent::KeyDown {
            vk: 65,
            scan: 0x1E,
            extended: false,
        };
        let keyup = InputEvent::KeyUp {
            vk: 65,
            scan: 0x1E,
            extended: false,
        };
        let burst: Vec<Message> = std::iter::repeat_n(Message::Input(keydown), 12)
            .chain(std::iter::once(Message::Input(keyup)))
            .collect();

        let mut decoded = Vec::with_capacity(burst.len());
        let mut sizes = Vec::new();
        for m in &burst {
            let bytes = m.to_bytes().expect("编码失败");
            sizes.push(bytes.len());
            let kind = MessageKind::from_u8(bytes[4]).expect("类型非法");
            decoded.push(Message::from_payload(kind, &bytes[5..]).expect("解码失败"));
        }
        assert_eq!(decoded, burst, "重复帧必须逐帧保序通过，协议不做去重");
        assert_eq!(
            decoded
                .iter()
                .filter(|m| matches!(m, Message::Input(InputEvent::KeyDown { .. })))
                .count(),
            12
        );
        // 同一 vk 的重复帧编码长度完全相同：帧与帧之间没有任何「第几次」的差异，
        // 唯一区分它们的是顺序（这与「协议无 repeat 字段」是同一件事实）。
        assert!(
            sizes.iter().all(|s| *s == sizes[0]),
            "重复帧的编码长度应当一致，实际 {sizes:?}"
        );
    }

    #[test]
    fn hello_roundtrip() {
        roundtrip(Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "测试客户端".into(),
            caps: 0b1011,
            client_id: vec![1u8; 16],
            client_pubkey: vec![2u8; 32],
        }));
        roundtrip(Message::Hello(Hello::anonymous("匿名")));
    }

    #[test]
    fn stats_and_input_roundtrip() {
        roundtrip(Message::Stats(StatsReport {
            frames_sent: 1,
            frames_dropped: 2,
            bytes_sent: 3,
            capture_us_avg: 4,
            encode_us_avg: 5,
        }));
        roundtrip(Message::Input(InputEvent::MouseMove { x: -5, y: 1080 }));
        roundtrip(Message::Input(InputEvent::KeyDown {
            vk: 0x41,
            scan: 0x1e,
            extended: false,
        }));
        roundtrip(Message::Ping(u64::MAX));
        roundtrip(Message::Bye);
    }

    #[test]
    fn every_input_variant_roundtrips() {
        for ev in [
            InputEvent::KeyDown {
                vk: 0x0D,
                scan: 0x1C,
                extended: true,
            },
            InputEvent::KeyUp {
                vk: 0x1B,
                scan: 0x01,
                extended: false,
            },
            InputEvent::MouseMove { x: 0, y: 0 },
            InputEvent::MouseButtonDown {
                button: 2,
                x: 1919,
                y: 1079,
            },
            InputEvent::MouseButtonUp {
                button: 1,
                x: -1920,
                y: 0,
            },
            InputEvent::Wheel {
                delta: -120,
                x: 100,
                y: 200,
            },
        ] {
            roundtrip(Message::Input(ev));
        }
    }

    #[test]
    fn notice_roundtrip_and_kind_number() {
        // 类型号已写进文档与线格式，改动它等于破坏兼容
        assert_eq!(MessageKind::Notice.to_u8(), 11);
        roundtrip(Message::Notice(Notice::new(
            NoticeLevel::Warn,
            NoticeCode::CaptureUnavailable,
            "会话已锁定，画面暂停",
        )));
        roundtrip(Message::Notice(Notice::new(
            NoticeLevel::Info,
            NoticeCode::CaptureResumed,
            "",
        )));
    }

    #[test]
    fn auth_messages_roundtrip_and_kind_numbers() {
        // 类型号是线格式的一部分，调整等于破坏兼容
        assert_eq!(MessageKind::AuthChallenge.to_u8(), 12);
        assert_eq!(MessageKind::AuthResponse.to_u8(), 13);
        assert_eq!(MessageKind::AuthResult.to_u8(), 14);

        roundtrip(Message::AuthChallenge(AuthChallenge {
            nonce: vec![9u8; 32],
            device_id: vec![3u8; 16],
            salt: Some(vec![7u8; 16]),
            argon2: Some(Argon2Wire {
                m_kib: 65536,
                t_cost: 3,
                p_cost: 1,
            }),
        }));
        // 免码流程：没有 salt / argon2 参数
        roundtrip(Message::AuthChallenge(AuthChallenge {
            nonce: vec![9u8; 32],
            device_id: vec![3u8; 16],
            salt: None,
            argon2: None,
        }));
        roundtrip(Message::AuthResponse(AuthResponse {
            client_id: vec![1u8; 16],
            proof: vec![0xABu8; 32],
        }));
        roundtrip(Message::AuthResult(AuthResult::ok()));
        roundtrip(Message::AuthResult(AuthResult::denied("配对码错误")));
    }

    #[test]
    fn clipboard_roundtrip_and_kind_number() {
        // 类型号是线格式的一部分：15 一旦发布就不能改
        assert_eq!(MessageKind::Clipboard.to_u8(), 15);
        roundtrip(Message::Clipboard(ClipboardUpdate::new("hello 剪贴板")));
        // 空文本是合法的（表示"清空"），不能当成错误
        roundtrip(Message::Clipboard(ClipboardUpdate::new("")));
    }

    #[test]
    fn clipboard_rejects_oversized_text() {
        let huge = ClipboardUpdate::new("x".repeat(MAX_CLIPBOARD_TEXT + 1));
        assert!(
            Message::Clipboard(huge.clone()).to_bytes().is_err(),
            "超长文本必须在发送端被拦住"
        );
        // 恰好到上限是允许的
        let ok = ClipboardUpdate::new("x".repeat(MAX_CLIPBOARD_TEXT));
        assert!(Message::Clipboard(ok).to_bytes().is_ok());
    }

    #[test]
    fn request_keyframe_roundtrip_and_kind_number() {
        assert_eq!(MessageKind::RequestKeyframe.to_u8(), 21);
        roundtrip(Message::RequestKeyframe);
        // 空载荷：不能因为长度为 0 被当成畸形消息
        let bytes = Message::RequestKeyframe.to_bytes().expect("编码失败");
        assert_eq!(
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            0
        );
        assert_eq!(bytes.len(), 5);
    }

    #[test]
    fn set_bitrate_roundtrip_and_range() {
        assert_eq!(MessageKind::SetBitrate.to_u8(), 22);
        roundtrip(Message::SetBitrate(SetBitrate::new(2_500)));
        // 0 会让编码器退化成极低画质，超出上限又可能被 MFT 直接拒绝：两端都要拦
        assert!(SetBitrate::new(0).validate().is_err());
        assert!(SetBitrate::new(MIN_BITRATE_KBPS - 1).validate().is_err());
        assert!(SetBitrate::new(MAX_BITRATE_KBPS + 1).validate().is_err());
        assert!(SetBitrate::new(MIN_BITRATE_KBPS).validate().is_ok());
        // 发送端在序列化前就拦住，不能等到对端解包才发现
        assert!(Message::SetBitrate(SetBitrate::new(0)).to_bytes().is_err());
    }

    #[test]
    fn file_verify_roundtrip_and_kind_number() {
        assert_eq!(MessageKind::FileVerify.to_u8(), 23);
        let digest = [7u8; 32];
        roundtrip(Message::FileVerify(FileVerify {
            transfer_id: 9,
            sha256: digest,
        }));
    }

    #[test]
    fn audio_messages_roundtrip_and_kind_numbers() {
        roundtrip(Message::AudioFormat(AudioFormat::new(48000, 2)));
        roundtrip(Message::AudioFrame(AudioFrame {
            seq: 7,
            capture_ts_us: 123_456,
            data: vec![1u8, 2, 3, 4],
        }));
        assert_eq!(MessageKind::AudioFormat.to_u8(), 25);
        assert_eq!(MessageKind::AudioFrame.to_u8(), 26);
        assert_eq!(CAP_AUDIO, 1 << 6);
    }

    #[test]
    fn set_output_roundtrip_and_limits() {
        roundtrip(Message::SetOutput(SetOutput::new(0)));
        roundtrip(Message::SetOutput(SetOutput::new(MAX_OUTPUT_INDEX - 1)));
        assert_eq!(MessageKind::SetOutput.to_u8(), 27);
        assert_eq!(CAP_OUTPUT_SELECT, 1 << 7);
        // 越界编号在序列化前就被拦住：被控端不需要为畸形编号写防御逻辑。
        assert!(SetOutput::new(MAX_OUTPUT_INDEX).validate().is_err());
        assert!(Message::SetOutput(SetOutput::new(u32::MAX))
            .to_bytes()
            .is_err());
    }
    #[test]
    fn clipboard_like_covers_only_best_effort_messages() {
        assert!(Message::Clipboard(ClipboardUpdate::new("x")).is_clipboard_like());
        assert!(Message::ClipboardImage(ClipboardImage::new(1, 1, vec![0; 4])).is_clipboard_like());
        assert!(!Message::Ping(1).is_clipboard_like());
        assert!(!Message::Bye.is_clipboard_like());
    }

    #[test]
    fn clipboard_image_roundtrip_and_limits() {
        assert_eq!(MessageKind::ClipboardImage as u8, 40);
        let image = ClipboardImage::new(2, 2, vec![0u8; 16]);
        roundtrip(Message::ClipboardImage(image.clone()));
        // 长度不符：宁可拒绝，也不要让接收方按尺寸去读越界内存。
        assert!(
            Message::ClipboardImage(ClipboardImage::new(2, 2, vec![0u8; 15]))
                .to_bytes()
                .is_err()
        );
        // 尺寸为 0：没有任何语义，直接拒绝。
        assert!(
            Message::ClipboardImage(ClipboardImage::new(0, 0, Vec::new()))
                .to_bytes()
                .is_err()
        );
        // 单边超限。
        let dim = MAX_CLIPBOARD_IMAGE_DIM + 1;
        assert!(
            Message::ClipboardImage(ClipboardImage::new(dim, 1, vec![0u8; dim as usize * 4]))
                .to_bytes()
                .is_err()
        );
    }

    #[test]
    fn cursor_messages_roundtrip_and_reject_bad_shapes() {
        roundtrip(Message::CursorUpdate(CursorUpdate::new(100, 80, true)));
        roundtrip(Message::CursorUpdate(CursorUpdate::new(-3, -4, false)));
        assert_eq!(MessageKind::CursorUpdate.to_u8(), 36);
        assert_eq!(MessageKind::CursorShape.to_u8(), 37);

        let shape = CursorShape {
            id: 7,
            width: 2,
            height: 2,
            hotspot_x: 1,
            hotspot_y: 0,
            bgra: vec![255; 2 * 2 * 4],
        };
        roundtrip(Message::CursorShape(shape.clone()));

        // 长度与尺寸必须自洽：长度对不上就是发送端算错了，早拒绝比画错位好。
        let mut bad = shape.clone();
        bad.bgra.pop();
        assert!(bad.validate().is_err());
        let mut bad = shape.clone();
        bad.width = 0;
        assert!(bad.validate().is_err());
        let mut bad = shape;
        bad.hotspot_x = 9;
        assert!(bad.validate().is_err());
        // 荒谬坐标挡住坏实现，但允许负值（光标可以偏出画面一点）。
        assert!(CursorUpdate::new(0, 0, true).validate().is_ok());
        assert!(CursorUpdate::new(2_000_000, 0, true).validate().is_err());
    }

    #[test]
    fn cursor_animation_roundtrip_and_limits() {
        assert_eq!(MessageKind::CursorAnim.to_u8(), 49);
        assert_eq!(MessageKind::from_u8(49), Ok(MessageKind::CursorAnim));

        let anim = CursorAnim {
            ids: vec![10, 11, 12],
            durations_ms: vec![50, 50, 100],
        };
        assert_eq!(anim.total_ms(), 200);
        roundtrip(Message::CursorAnim(anim.clone()));

        // 长度不一致 / 空 / 时长越界都必须拒绝：控制端靠这两个数组对齐播放。
        assert!(CursorAnim {
            ids: vec![1],
            durations_ms: vec![],
        }
        .validate()
        .is_err());
        assert!(CursorAnim {
            ids: vec![],
            durations_ms: vec![],
        }
        .validate()
        .is_err());
        assert!(CursorAnim {
            ids: vec![1],
            durations_ms: vec![0],
        }
        .validate()
        .is_err());
        assert!(CursorAnim {
            ids: vec![1],
            durations_ms: vec![MAX_CURSOR_ANIM_FRAME_MS + 1],
        }
        .validate()
        .is_err());
        let too_many: Vec<u32> = (0..=MAX_CURSOR_ANIM_FRAMES as u32).collect();
        assert!(CursorAnim {
            ids: too_many,
            durations_ms: vec![50; MAX_CURSOR_ANIM_FRAMES + 1],
        }
        .validate()
        .is_err());
    }

    /// 能力位不能撞：两个功能共用一个 bit 时，对端"支持 A"会被当成"支持 B"。
    #[test]
    fn capability_bits_are_unique() {
        const ALL: &[(&str, u64)] = &[
            ("NO_AUTH", CAP_NO_AUTH),
            ("CLIPBOARD", CAP_CLIPBOARD),
            ("FILE_TRANSFER", CAP_FILE_TRANSFER),
            ("FILE_TREE", CAP_FILE_TREE),
            ("KEYFRAME_REQUEST", CAP_KEYFRAME_REQUEST),
            ("BITRATE_CONTROL", CAP_BITRATE_CONTROL),
            ("RETRANSMIT", CAP_RETRANSMIT),
            ("AUDIO", CAP_AUDIO),
            ("OUTPUT_SELECT", CAP_OUTPUT_SELECT),
            ("VOICE", CAP_VOICE),
            ("ENCODER_STATS", CAP_ENCODER_STATS),
            ("CRASH_REPORT", CAP_CRASH_REPORT),
            ("FEC_CONTROL", CAP_FEC_CONTROL),
            ("INPUT_TEXT", CAP_INPUT_TEXT),
            ("CURSOR_SHAPE", CAP_CURSOR_SHAPE),
            ("FPS_CONTROL", CAP_FPS_CONTROL),
            ("OUTPUT_LIST", CAP_OUTPUT_LIST),
            ("CLIPBOARD_IMAGE", CAP_CLIPBOARD_IMAGE),
            ("CLIPBOARD_FILES", CAP_CLIPBOARD_FILES),
            ("FILE_WRITTEN", CAP_FILE_WRITTEN),
            ("DISPLAY_MODE", CAP_DISPLAY_MODE),
            ("PULL", CAP_PULL),
            ("KICK", CAP_KICK),
            ("SESSION_NOTICE", CAP_SESSION_NOTICE),
            ("CURSOR_ANIM", CAP_CURSOR_ANIM),
            ("RELATIVE_MOUSE", CAP_RELATIVE_MOUSE),
            ("DISPLAY_MODES", CAP_DISPLAY_MODES),
            ("CODEC_HEVC", CAP_CODEC_HEVC),
            ("TOUCH", CAP_TOUCH),
            ("PEN", CAP_PEN),
            ("STREAM_SETTINGS", CAP_STREAM_SETTINGS),
            ("MANAGEMENT", CAP_MANAGEMENT),
            ("SESSION_BROKER", CAP_SESSION_BROKER),
        ];
        for (i, (name, bit)) in ALL.iter().enumerate() {
            assert_eq!(bit.count_ones(), 1, "{name} 必须只占一位");
            for (other, obit) in &ALL[i + 1..] {
                assert_ne!(bit, obit, "{name} 与 {other} 用了同一个能力位");
            }
        }
    }

    #[test]
    fn file_accept_roundtrip_and_limits() {
        roundtrip(Message::FileAccept(FileAccept::new(3, 0)));
        roundtrip(Message::FileAccept(FileAccept::new(3, 12_345)));
        assert_eq!(MessageKind::FileAccept.to_u8(), 28);
        // 起点超过文件大小上限就是畸形：接收方不该为此写防御逻辑。
        assert!(FileAccept::new(1, MAX_FILE_SIZE + 1).validate().is_err());
        assert!(Message::FileAccept(FileAccept::new(1, MAX_FILE_SIZE + 1))
            .to_bytes()
            .is_err());
        // 起点 0 与上限本身都必须通过（边界是闭区间）。
        assert!(FileAccept::new(1, MAX_FILE_SIZE).validate().is_ok());
    }

    #[test]
    fn file_start_carries_digest() {
        // 摘要进线格式：接收方靠它区分「同名但不同内容」的 .part。
        let mut digest = [0u8; 32];
        digest[0] = 0x5A;
        let msg = Message::FileStart(FileStart {
            transfer_id: 9,
            name: "a.bin".into(),
            size: 4,
            sha256: digest,
        });
        roundtrip(msg.clone());
        let bytes = msg.to_bytes().expect("序列化失败");
        let kind = MessageKind::from_u8(bytes[4]).expect("类型非法");
        match Message::from_payload(kind, &bytes[5..]).expect("解码失败") {
            Message::FileStart(f) => assert_eq!(f.sha256, digest),
            other => panic!("类型错了: {other:?}"),
        }
    }
    #[test]
    fn voice_messages_roundtrip_and_kind_numbers() {
        roundtrip(Message::VoiceFormat(AudioFormat::new(48_000, 1)));
        roundtrip(Message::VoiceFrame(AudioFrame {
            seq: 5,
            capture_ts_us: 1_234_567,
            data: vec![0x5A; 120],
        }));
        assert_eq!(MessageKind::VoiceFormat.to_u8(), 29);
        assert_eq!(MessageKind::VoiceFrame.to_u8(), 30);
        assert_eq!(CAP_VOICE, 1 << 8);
        // 参数与负载的校验跟音频方向共用同一套规则。
        assert!(Message::VoiceFormat(AudioFormat::new(4_000, 1))
            .to_bytes()
            .is_err());
        assert!(Message::VoiceFrame(AudioFrame {
            seq: 0,
            capture_ts_us: 0,
            data: Vec::new(),
        })
        .to_bytes()
        .is_err());
    }
    #[test]
    fn audio_limits_are_enforced() {
        // 采样率与声道数都必须落在播放端能接受的范围内。
        let bad = Message::AudioFormat(AudioFormat::new(4000, 2));
        assert!(bad.to_bytes().is_err());
        let bad = Message::AudioFormat(AudioFormat::new(48000, 3));
        assert!(bad.to_bytes().is_err());
        // 空载荷没有意义：线上不该出现 0 字节音频包。
        let empty = Message::AudioFrame(AudioFrame {
            seq: 0,
            capture_ts_us: 0,
            data: Vec::new(),
        });
        assert!(empty.to_bytes().is_err());
        let over = Message::AudioFrame(AudioFrame {
            seq: 0,
            capture_ts_us: 0,
            data: vec![0u8; MAX_AUDIO_PAYLOAD + 1],
        });
        assert!(over.to_bytes().is_err());
    }

    #[test]
    fn retransmit_request_roundtrip_and_limits() {
        assert_eq!(MessageKind::RetransmitRequest.to_u8(), 24);
        roundtrip(Message::RetransmitRequest(RetransmitRequest::new(vec![
            7, 8, 9,
        ])));
        // 空请求只会让被控端白跑一趟，直接拒
        assert!(RetransmitRequest::new(Vec::new()).validate().is_err());
        // 超限同理：防止一条消息要求重发整段历史
        let too_many: Vec<u32> = (0..MAX_RETRANSMIT_IDS as u32 + 1).collect();
        assert!(RetransmitRequest::new(too_many).validate().is_err());
        let just_fit: Vec<u32> = (0..MAX_RETRANSMIT_IDS as u32).collect();
        assert!(RetransmitRequest::new(just_fit).validate().is_ok());
    }

    #[test]
    fn encoder_stats_roundtrip_and_limits() {
        assert_eq!(MessageKind::EncoderStats.to_u8(), 32);
        assert_eq!(MessageKind::CrashReport.to_u8(), 33);
        roundtrip(Message::CrashReport(CrashReport::new(
            "crash-1.log",
            b"boom".to_vec(),
        )));
        assert!(CrashReport::new("crash-1.log", vec![1, 2, 3])
            .validate()
            .is_ok());
        assert!(CrashReport::new("", vec![1]).validate().is_err());
        assert!(CrashReport::new("a/b.log", vec![1]).validate().is_err());
        assert!(CrashReport::new("x.log", Vec::new()).validate().is_err());
        assert_eq!(CAP_CRASH_REPORT, 1 << 11);
        roundtrip(Message::EncoderStats(EncoderStats::new(60, 1200, 8000)));
        // 0 帧是合法值：静态画面全被跳过的那一秒就是 0
        assert!(EncoderStats::new(0, 0, 0).validate().is_ok());
        assert!(EncoderStats::new(1001, 0, 0).validate().is_err());
        assert!(EncoderStats::new(60, 0, 60_000_001).validate().is_err());
        // 畸形值在序列化阶段就被拦住，不依赖对端做防御
        assert!(Message::EncoderStats(EncoderStats::new(5000, 0, 0))
            .to_bytes()
            .is_err());
    }

    #[test]
    fn display_mode_messages_roundtrip_and_limits() {
        assert_eq!(MessageKind::SetDisplayMode.to_u8(), 41);
        assert_eq!(MessageKind::DisplayModeResult.to_u8(), 42);
        assert_eq!(MessageKind::from_u8(41), Ok(MessageKind::SetDisplayMode));
        assert_eq!(MessageKind::from_u8(42), Ok(MessageKind::DisplayModeResult));
        assert_eq!(CAP_DISPLAY_MODE, 1 << 18);

        roundtrip(Message::SetDisplayMode(SetDisplayMode::new(1920, 1080, 60)));
        // refresh = 0 表示沿用当前刷新率，必须合法。
        roundtrip(Message::SetDisplayMode(SetDisplayMode::new(1280, 720, 0)));
        roundtrip(Message::DisplayModeResult(DisplayModeResult::new(
            true,
            1920,
            1080,
            60,
            "已切换",
        )));

        // 太小的尺寸会把任务栏挤没；太大只能是算错了。
        assert!(SetDisplayMode::new(100, 100, 0).validate().is_err());
        assert!(SetDisplayMode::new(20000, 1080, 0).validate().is_err());
        // 奇数边长在 4:2:0 编码里会被裁掉一列/一行，必须发之前就拦住。
        assert!(SetDisplayMode::new(1921, 1080, 0).validate().is_err());
        assert!(SetDisplayMode::new(1920, 1081, 0).validate().is_err());
        assert!(SetDisplayMode::new(1920, 1080, 1000).validate().is_err());
        assert!(Message::SetDisplayMode(SetDisplayMode::new(0, 0, 0))
            .to_bytes()
            .is_err());

        // 解码路径也要挡住非法值，而不是只挡发送端。
        let bad = postcard::to_allocvec(&SetDisplayMode::new(1921, 1080, 0)).unwrap();
        assert!(Message::from_payload(MessageKind::SetDisplayMode, &bad).is_err());

        let long = "长".repeat(MAX_DISPLAY_MESSAGE);
        assert!(DisplayModeResult::new(false, 0, 0, 0, long)
            .validate()
            .is_err());
    }

    #[test]
    fn display_modes_roundtrip_and_limits() {
        assert_eq!(MessageKind::DisplayModesRequest.to_u8(), 50);
        assert_eq!(MessageKind::DisplayModes.to_u8(), 51);
        assert_eq!(MessageKind::SetOutputMode.to_u8(), 52);
        assert_eq!(
            MessageKind::from_u8(50),
            Ok(MessageKind::DisplayModesRequest)
        );
        assert_eq!(MessageKind::from_u8(51), Ok(MessageKind::DisplayModes));
        assert_eq!(MessageKind::from_u8(52), Ok(MessageKind::SetOutputMode));
        // 新能力位必须与老的 CAP_DISPLAY_MODE 分开：老实现收到未知类型号会直接断连。
        assert_eq!(CAP_DISPLAY_MODES, 1 << 26);
        assert_ne!(CAP_DISPLAY_MODES, CAP_DISPLAY_MODE);

        roundtrip(Message::DisplayModesRequest);
        let modes = DisplayModes::new(vec![
            OutputModes::new(
                0,
                DisplayModeEntry::new(1920, 1080, 60),
                vec![
                    DisplayModeEntry::new(1920, 1080, 60),
                    DisplayModeEntry::new(1280, 720, 60),
                    DisplayModeEntry::new(1280, 720, 0),
                ],
            ),
            OutputModes::new(1, DisplayModeEntry::new(3840, 2160, 144), Vec::new()),
        ]);
        roundtrip(Message::DisplayModes(modes.clone()));
        roundtrip(Message::SetOutputMode(SetOutputMode::new(1, 1280, 720, 60)));
        let mode = SetOutputMode::new(1, 1280, 720, 60);
        let follow = Message::FollowController(mode);
        let bytes = follow.to_bytes().unwrap();
        let legacy: SetOutputMode = postcard::from_bytes(&bytes[5..]).unwrap();
        assert_eq!(legacy, mode);
        roundtrip(follow);

        // 单行描述是日志与界面共用的格式，refresh=0 不能多出一个 "@0"。
        assert_eq!(
            DisplayModeEntry::new(1920, 1080, 60).describe(),
            "1920x1080@60"
        );
        assert_eq!(DisplayModeEntry::new(1920, 1080, 0).describe(), "1920x1080");
        assert_eq!(modes.find(1).map(|o| o.current.width), Some(3840));
        assert!(modes.find(9).is_none());

        // 重复序号会让界面把同一块屏列两遍，点下去落到哪一条都不确定。
        let dup = DisplayModes::new(vec![
            OutputModes::new(0, DisplayModeEntry::new(1920, 1080, 60), Vec::new()),
            OutputModes::new(0, DisplayModeEntry::new(1280, 720, 60), Vec::new()),
        ]);
        assert!(dup.validate().is_err());
        assert!(DisplayModes::new(vec![OutputModes::new(
            MAX_OUTPUT_INDEX,
            DisplayModeEntry::new(1920, 1080, 60),
            Vec::new(),
        )])
        .validate()
        .is_err());

        let many: Vec<DisplayModeEntry> = (0..=MAX_DISPLAY_MODES_PER_OUTPUT as u32)
            .map(|_| DisplayModeEntry::new(1280, 720, 60))
            .collect();
        assert!(
            OutputModes::new(0, DisplayModeEntry::new(1280, 720, 60), many)
                .validate()
                .is_err()
        );
        assert!(DisplayModeEntry::new(1920, 1080, MAX_DISPLAY_REFRESH + 1)
            .validate()
            .is_err());
        assert!(DisplayModeEntry::new(0, 1080, 60).validate().is_err());

        // 切换请求沿用 SetDisplayMode 的尺寸规则：奇数边长一样要拦。
        assert!(SetOutputMode::new(0, 1921, 1080, 60).validate().is_err());
        assert!(SetOutputMode::new(MAX_OUTPUT_INDEX, 1920, 1080, 60)
            .validate()
            .is_err());
        assert!(SetOutputMode::new(0, 1920, 1080, 60).validate().is_ok());

        // 解码路径：非法编号必须在 from_payload 就被挡下，而不是留给上层。
        let bad =
            postcard::to_allocvec(&SetOutputMode::new(MAX_OUTPUT_INDEX, 1920, 1080, 60)).unwrap();
        assert!(Message::from_payload(MessageKind::SetOutputMode, &bad).is_err());
    }

    #[test]
    fn set_fps_roundtrip_and_limits() {
        assert_eq!(MessageKind::SetFps.to_u8(), 38);
        assert_eq!(MessageKind::from_u8(38), Ok(MessageKind::SetFps));
        roundtrip(Message::SetFps(SetFps::new(15)));
        roundtrip(Message::SetFps(SetFps::new(60)));
        assert_eq!(CAP_FPS_CONTROL, 1 << 15);
        assert!(Message::SetFps(SetFps::new(0)).to_bytes().is_err());
        assert!(SetFps::new(0).validate().is_err());
        assert!(SetFps::new(121).validate().is_err());
        assert!(SetFps::new(1).validate().is_ok());
        assert!(SetFps::new(120).validate().is_ok());
    }

    #[test]
    fn output_list_roundtrip_and_limits() {
        assert_eq!(MessageKind::OutputList.to_u8(), 39);
        assert_eq!(MessageKind::from_u8(39), Ok(MessageKind::OutputList));
        let list = OutputList::new(vec![
            OutputDesc {
                index: 0,
                width: 1920,
                height: 1080,
                left: 0,
                top: 0,
                primary: true,
                name: "DISPLAY1".into(),
            },
            OutputDesc {
                index: 1,
                width: 1280,
                height: 720,
                left: 1920,
                top: 0,
                primary: false,
                name: String::new(),
            },
        ]);
        roundtrip(Message::OutputList(list.clone()));
        assert_eq!(CAP_OUTPUT_LIST, 1 << 16);
        assert_eq!(list.outputs[0].describe(), "1 · 1920x1080 主屏 DISPLAY1");
        assert_eq!(list.outputs[1].describe(), "2 · 1280x720 @(1920, 0)");
        // 尺寸为 0 与编号越界必须在发送前拦住。
        let mut bad = list.clone();
        bad.outputs[0].width = 0;
        assert!(bad.validate().is_err());
        let mut bad = list.clone();
        bad.outputs[0].index = MAX_OUTPUT_INDEX;
        assert!(bad.validate().is_err());
        let mut bad = list;
        bad.outputs[0].name = "x".repeat(MAX_OUTPUT_NAME + 1);
        assert!(bad.validate().is_err());
    }

    #[test]
    fn set_fec_roundtrip_and_group_limits() {
        assert_eq!(MessageKind::SetFec.to_u8(), 34);
        roundtrip(Message::SetFec(SetFec::new(0)));
        roundtrip(Message::SetFec(SetFec::new(8)));
        // 关闭与 2..=MAX 合法；1 与超上限必须在发送前拦住。
        assert_eq!(CAP_FEC_CONTROL, 1 << 12);
        assert!(SetFec::new(0).validate().is_ok());
        assert!(SetFec::new(1).validate().is_err());
        assert!(SetFec::new(2).validate().is_ok());
        assert!(SetFec::new(MAX_FEC_GROUP).validate().is_ok());
        assert!(SetFec::new(MAX_FEC_GROUP + 1).validate().is_err());
        assert!(Message::SetFec(SetFec::new(1)).to_bytes().is_err());
    }

    #[test]
    fn input_text_roundtrip_and_limits() {
        roundtrip(Message::InputText(InputText::new("hello")));
        roundtrip(Message::InputText(InputText::new("中文 😀 混排")));
        assert_eq!(MessageKind::InputText.to_u8(), 35);
        assert_eq!(MessageKind::from_u8(35), Ok(MessageKind::InputText));
        assert_eq!(CAP_INPUT_TEXT, 1 << 13);
        // 空文本与 NUL 都必须拒绝：前者白跑一趟，后者会让控件静默截断。
        assert!(InputText::new("").validate().is_err());
        assert!(InputText::new("a\0b").validate().is_err());
        assert!(Message::InputText(InputText::new("")).to_bytes().is_err());
        let long = "a".repeat(MAX_INPUT_TEXT + 1);
        assert!(InputText::new(long).validate().is_err());
        let ok = "a".repeat(MAX_INPUT_TEXT);
        assert!(InputText::new(ok).validate().is_ok());
    }

    #[test]
    fn protocol_version_is_five() {
        // 版本号不变即在声明「老端仍能解」：枚举加变体、结构插字段都必须自增版本号，否则会出现「字段对得上、语义对不上」的静默错位。
        assert_eq!(PROTOCOL_VERSION, 5);
    }

    #[test]
    fn empty_payload_for_stateless_kinds() {
        roundtrip(Message::StopStream);
    }

    #[test]
    fn unknown_kind_rejected() {
        assert_eq!(MessageKind::from_u8(200), Err(ProtoError::UnknownKind(200)));
    }

    #[test]
    fn garbage_payload_does_not_panic() {
        // 任意字节都必须被安全拒绝，绝不能 panic
        for seed in 0u8..=255 {
            let junk = vec![seed; 17];
            let _ = Message::from_payload(MessageKind::StartStream, &junk);
            let _ = Message::from_payload(MessageKind::Hello, &junk);
        }
    }

    #[test]
    fn file_messages_roundtrip_and_kind_numbers() {
        // 类型号进入线格式：16..=20 一旦发布就不能改
        assert_eq!(MessageKind::FileStart.to_u8(), 16);
        assert_eq!(MessageKind::FileChunk.to_u8(), 17);
        assert_eq!(MessageKind::FileFinish.to_u8(), 18);
        assert_eq!(MessageKind::FileResult.to_u8(), 19);
        assert_eq!(MessageKind::FileCancel.to_u8(), 20);
        roundtrip(Message::FileStart(FileStart {
            transfer_id: 7,
            name: "报告 2026.pdf".into(),
            size: 12_345,
            sha256: [0x11; 32],
        }));
        roundtrip(Message::FileChunk(FileChunk {
            transfer_id: 7,
            data: vec![0xAB; 100],
        }));
        roundtrip(Message::FileFinish(FileFinish { transfer_id: 7 }));
        roundtrip(Message::FileResult(FileResult {
            transfer_id: 7,
            ok: false,
            written: 4096,
            error: "磁盘已满".into(),
        }));
        roundtrip(Message::FileCancel(FileCancel {
            transfer_id: 7,
            reason: "用户取消".into(),
        }));
    }

    #[test]
    fn file_start_rejects_path_traversal_names() {
        // 目录穿越是文件传输最直接的安全洞：任何分隔符都必须在协议层拒绝
        let backslash = char::from(92u8);
        let bad_names = vec![
            "../evil.exe".to_string(),
            "a/b.txt".to_string(),
            format!("a{backslash}b.txt"),
            "..".to_string(),
            format!("{backslash}x"),
            format!("x{backslash}"),
        ];
        for bad in bad_names {
            let m = Message::FileStart(FileStart {
                transfer_id: 1,
                name: bad.clone(),
                size: 1,
                sha256: [0u8; 32],
            });
            assert!(m.to_bytes().is_err(), "非法文件名必须被拒绝: {bad}");
        }
        // 带空格的正常文件名要能通过
        assert!(Message::FileStart(FileStart {
            transfer_id: 1,
            name: "a b.txt".into(),
            size: 1,
            sha256: [0u8; 32],
        })
        .to_bytes()
        .is_ok());
    }

    #[test]
    fn file_limits_are_enforced() {
        let long_name = "x".repeat(MAX_FILE_NAME + 1);
        assert!(Message::FileStart(FileStart {
            transfer_id: 1,
            name: long_name,
            size: 1,
            sha256: [0u8; 32],
        })
        .to_bytes()
        .is_err());

        // 空块没有意义，超长块会挤掉控制面带宽，两者都要拒绝
        assert!(Message::FileChunk(FileChunk {
            transfer_id: 1,
            data: Vec::new(),
        })
        .to_bytes()
        .is_err());

        assert!(Message::FileChunk(FileChunk {
            transfer_id: 1,
            data: vec![0u8; MAX_FILE_CHUNK + 1],
        })
        .to_bytes()
        .is_err());

        assert!(Message::FileChunk(FileChunk {
            transfer_id: 1,
            data: vec![0u8; MAX_FILE_CHUNK],
        })
        .to_bytes()
        .is_ok());

        assert!(Message::FileStart(FileStart {
            transfer_id: 1,
            name: "big.bin".into(),
            size: MAX_FILE_SIZE + 1,
            sha256: [0u8; 32],
        })
        .to_bytes()
        .is_err());
    }

    #[test]
    fn file_start_tree_validates_relative_dir() {
        let digest = [7u8; 32];
        let good = FileStartTree {
            transfer_id: 5,
            dir: "projects/sub".into(),
            name: "x.bin".into(),
            size: 10,
            sha256: digest,
        };
        good.validate().expect("合法相对目录应当通过");
        roundtrip(Message::FileStartTree(good.clone()));
        assert_eq!(MessageKind::FileStartTree.to_u8(), 31);
        assert_eq!(CAP_FILE_TREE, 1 << 9);

        let flat = FileStartTree {
            dir: String::new(),
            ..good.clone()
        };
        flat.validate().expect("空目录表示直接落在接收目录");

        let backslash = char::from(92u8);
        let bad_dirs = [
            "/abs".to_string(),
            "a/".to_string(),
            "a//b".to_string(),
            ".".to_string(),
            "..".to_string(),
            "a/../b".to_string(),
            "a/./b".to_string(),
            format!("a{backslash}b"),
            "C:/x".to_string(),
        ];
        for dir in bad_dirs {
            let bad = FileStartTree {
                dir: dir.clone(),
                ..good.clone()
            };
            assert!(bad.validate().is_err(), "必须拒绝非法目录: {dir}");
            assert!(
                Message::FileStartTree(bad).to_bytes().is_err(),
                "编码前就要拦住: {dir}"
            );
        }
    }

    #[test]
    fn coalescing_preserves_incompatible_contacts_and_extreme_relative_deltas() {
        let relative = vec![
            InputEvent::MouseMoveRelative {
                dx: i32::MIN,
                dy: 0,
            },
            InputEvent::MouseMoveRelative { dx: 0, dy: 1 },
        ];
        assert_eq!(coalesce_input_events(relative.clone()), relative);
        let contacts: Vec<_> = [1, 2]
            .into_iter()
            .map(|id| InputEvent::Touch {
                phase: TouchPhase::Move,
                points: vec![TouchPoint {
                    id,
                    x: 10,
                    y: 20,
                    radius_x: 0,
                    radius_y: 0,
                }],
            })
            .collect();
        assert_eq!(coalesce_input_events(contacts.clone()), contacts);
    }

    #[test]
    fn coalesce_input_events_preserves_semantics() {
        // 1. Consecutive MouseMove collapses to latest, while button edges act as barriers.
        let drag = coalesce_input_events([
            InputEvent::MouseMove { x: 10, y: 10 },
            InputEvent::MouseMove { x: 20, y: 20 },
            InputEvent::MouseButtonDown {
                button: 0,
                x: 20,
                y: 20,
            },
            InputEvent::MouseMove { x: 30, y: 30 },
            InputEvent::MouseMove { x: 40, y: 40 },
            InputEvent::MouseMove { x: 100, y: 120 },
            InputEvent::MouseButtonUp {
                button: 0,
                x: 100,
                y: 120,
            },
        ]);
        assert_eq!(
            drag,
            vec![
                InputEvent::MouseMove { x: 20, y: 20 },
                InputEvent::MouseButtonDown {
                    button: 0,
                    x: 20,
                    y: 20,
                },
                InputEvent::MouseMove { x: 100, y: 120 },
                InputEvent::MouseButtonUp {
                    button: 0,
                    x: 100,
                    y: 120,
                },
            ]
        );

        // 2. Relative moves sum up to MAX_RELATIVE_DELTA, then start a new event.
        let rel = coalesce_input_events([
            InputEvent::MouseMoveRelative { dx: 3000, dy: -100 },
            InputEvent::MouseMoveRelative { dx: 1096, dy: 50 },
            InputEvent::MouseMoveRelative { dx: 1, dy: 10 },
        ]);
        assert_eq!(
            rel,
            vec![
                InputEvent::MouseMoveRelative {
                    dx: MAX_RELATIVE_DELTA,
                    dy: -50
                },
                InputEvent::MouseMoveRelative { dx: 1, dy: 10 },
            ]
        );

        // 3. Wheel merges at same (x, y) when sum != 0 and no i16 overflow; separate (x, y) stays distinct.
        let wheel = coalesce_input_events([
            InputEvent::Wheel {
                delta: 120,
                x: 10,
                y: 20,
            },
            InputEvent::Wheel {
                delta: 120,
                x: 10,
                y: 20,
            },
            InputEvent::Wheel {
                delta: i16::MAX,
                x: 11,
                y: 20,
            },
            InputEvent::Wheel {
                delta: 120,
                x: 11,
                y: 20,
            },
        ]);
        assert_eq!(
            wheel,
            vec![
                InputEvent::Wheel {
                    delta: 240,
                    x: 10,
                    y: 20,
                },
                InputEvent::Wheel {
                    delta: i16::MAX,
                    x: 11,
                    y: 20,
                },
                InputEvent::Wheel {
                    delta: 120,
                    x: 11,
                    y: 20,
                },
            ]
        );

        // 4. Touch::Move collapses while Start/End/Cancel remain barriers.
        let p1 = TouchPoint {
            id: 1,
            x: 10,
            y: 10,
            radius_x: 2,
            radius_y: 2,
        };
        let p2 = TouchPoint {
            id: 1,
            x: 50,
            y: 60,
            radius_x: 3,
            radius_y: 3,
        };
        let p3 = TouchPoint {
            id: 1,
            x: 80,
            y: 90,
            radius_x: 3,
            radius_y: 3,
        };
        let touch = coalesce_input_events([
            InputEvent::Touch {
                phase: TouchPhase::Start,
                points: vec![p1],
            },
            InputEvent::Touch {
                phase: TouchPhase::Move,
                points: vec![p2],
            },
            InputEvent::Touch {
                phase: TouchPhase::Move,
                points: vec![p3],
            },
            InputEvent::Touch {
                phase: TouchPhase::End,
                points: vec![],
            },
        ]);
        assert_eq!(
            touch,
            vec![
                InputEvent::Touch {
                    phase: TouchPhase::Start,
                    points: vec![p1],
                },
                InputEvent::Touch {
                    phase: TouchPhase::Move,
                    points: vec![p3],
                },
                InputEvent::Touch {
                    phase: TouchPhase::End,
                    points: vec![],
                },
            ]
        );

        // 5. Pen::Move collapses only when flags match; Down/Up and Keys are never dropped.
        let pen = coalesce_input_events([
            InputEvent::Pen {
                phase: PenPhase::Down,
                x: 1,
                y: 2,
                pressure: 100,
                tilt_x: 0,
                tilt_y: 0,
                rotation: 0,
                flags: 0,
            },
            InputEvent::Pen {
                phase: PenPhase::Move,
                x: 5,
                y: 6,
                pressure: 200,
                tilt_x: 1,
                tilt_y: 2,
                rotation: 3,
                flags: 0,
            },
            InputEvent::Pen {
                phase: PenPhase::Move,
                x: 15,
                y: 16,
                pressure: 300,
                tilt_x: 4,
                tilt_y: 5,
                rotation: 6,
                flags: 0,
            },
            InputEvent::Pen {
                phase: PenPhase::Move,
                x: 17,
                y: 18,
                pressure: 310,
                tilt_x: 4,
                tilt_y: 5,
                rotation: 6,
                flags: PEN_FLAG_BARREL,
            },
            InputEvent::KeyDown {
                vk: 0x41,
                scan: 0x1E,
                extended: false,
            },
            InputEvent::KeyUp {
                vk: 0x41,
                scan: 0x1E,
                extended: false,
            },
        ]);
        assert_eq!(pen.len(), 5);
        assert_eq!(
            pen[1],
            InputEvent::Pen {
                phase: PenPhase::Move,
                x: 15,
                y: 16,
                pressure: 300,
                tilt_x: 4,
                tilt_y: 5,
                rotation: 6,
                flags: 0,
            }
        );
    }
}
