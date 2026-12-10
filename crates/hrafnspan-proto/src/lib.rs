//! 线格式与消息定义。
//!
//! 不做任何 IO、不依赖平台 API，可在任何平台编译与测试。
//! 解析路径对任意不可信输入必须返回错误或安全忽略，不得 panic、不得无界分配内存。

#![forbid(unsafe_code)]

pub mod error;
pub mod linkcode;
pub mod message;
pub mod windows_sessions;
pub use windows_sessions::{
    WindowsSession, WindowsSessionOffer, WindowsSessionState, WindowsSessionTarget,
    WindowsSessionUnavailable, MAX_WINDOWS_SESSIONS,
};
pub mod service;
pub mod video;

pub use error::ProtoError;
pub use message::{coalesce_input_events, push_coalesced_input};
pub use message::{
    Argon2Wire, AudioFormat, AudioFrame, AuthChallenge, AuthResponse, AuthResult, ClipboardFiles,
    ClipboardImage, ClipboardUpdate, CodecId, CrashReport, CursorAnim, CursorShape, CursorUpdate,
    DisplayModeEntry, DisplayModeResult, DisplayModes, DisplayModesRequest, EncoderStats,
    FileAccept, FileCancel, FileChunk, FileFinish, FileResult, FileStart, FileStartTree,
    FileVerify, FileWritten, Hello, HelloAck, InputEvent, InputText, Kicked, Message, MessageKind,
    Notice, NoticeCode, NoticeLevel, OutputDesc, OutputList, OutputModes, PenPhase, PullPlan,
    PullRequest, RetransmitRequest, SessionNotice, SetBitrate, SetDisplayMode, SetFec, SetFps,
    SetOutput, SetOutputMode, StartStream, StatsReport, TouchPhase, TouchPoint, CAP_AUDIO,
    CAP_BITRATE_CONTROL, CAP_CLIPBOARD, CAP_CLIPBOARD_FILES, CAP_CLIPBOARD_IMAGE, CAP_CODEC_HEVC,
    CAP_CRASH_REPORT, CAP_CURSOR_ANIM, CAP_CURSOR_SHAPE, CAP_DISPLAY_MODE, CAP_DISPLAY_MODES,
    CAP_ENCODER_STATS, CAP_FEC_CONTROL, CAP_FILE_TRANSFER, CAP_FILE_TREE, CAP_FILE_WRITTEN,
    CAP_FPS_CONTROL, CAP_INPUT_TEXT, CAP_KEYFRAME_REQUEST, CAP_KICK, CAP_NO_AUTH, CAP_OUTPUT_LIST,
    CAP_OUTPUT_SELECT, CAP_PEN, CAP_PULL, CAP_RELATIVE_MOUSE, CAP_RETRANSMIT, CAP_SESSION_NOTICE,
    CAP_TOUCH, CAP_VOICE, LEN_PREFIX, MAX_AUDIO_PAYLOAD, MAX_AUDIO_SAMPLE_RATE, MAX_BITRATE_KBPS,
    MAX_CLIPBOARD_FILES, MAX_CLIPBOARD_IMAGE_BYTES, MAX_CLIPBOARD_IMAGE_DIM, MAX_CLIPBOARD_PATH,
    MAX_CLIPBOARD_TEXT, MAX_CRASH_BYTES, MAX_CRASH_NAME, MAX_CURSOR_ANIM_FRAMES,
    MAX_CURSOR_ANIM_FRAME_MS, MAX_CURSOR_BYTES, MAX_CURSOR_DIM, MAX_DIR_PATH, MAX_DISPLAY_DIM,
    MAX_DISPLAY_MESSAGE, MAX_DISPLAY_MODES_PER_OUTPUT, MAX_DISPLAY_REFRESH, MAX_FEC_GROUP,
    MAX_FILE_CHUNK, MAX_FILE_NAME, MAX_FILE_SIZE, MAX_FPS, MAX_INPUT_TEXT, MAX_KICK_RETRY_SEC,
    MAX_OUTPUTS, MAX_OUTPUT_INDEX, MAX_OUTPUT_NAME, MAX_PAYLOAD_LEN, MAX_PULL_FILES, MAX_PULL_PATH,
    MAX_RELATIVE_DELTA, MAX_RETRANSMIT_IDS, MAX_SESSION_DETAIL, MAX_TOUCH_POINTS,
    MIN_AUDIO_SAMPLE_RATE, MIN_BITRATE_KBPS, MIN_DISPLAY_DIM, MIN_FPS, PEN_FLAG_BARREL,
    PEN_FLAG_ERASER, PEN_FLAG_INVERTED, PROTOCOL_VERSION,
};
pub use message::{
    Management, ManagementAction, ManagementRequest, ManagementResult, StreamSettings,
    CAP_MANAGEMENT, CAP_STREAM_SETTINGS, VIDEO_IDLE_OPT_IN,
};
pub use message::{CAP_SESSION_BROKER, SESSION_BROKER_PROTOCOL_VERSION};
pub use video::{
    fec_parity, flags, fragment_frame, weighted_fec_group, Frame, FrameHeader, FrameMeta,
    Reassembler, DEFAULT_FRAGMENT_SIZE, FEC_BLOCK, FRAME_HEADER_LEN, FRAME_MAGIC,
    KEYFRAME_FEC_GROUP, MAX_FRAGMENTS, MAX_PENDING_FRAMES, REORDER_WINDOW,
};

pub use service::{
    pipe_name, ServiceBrokerMessage, ServiceHello, ServiceKind, ServiceMessage, SessionStatus,
    StartSession, StopSession, MAX_CLIENTS, MAX_LISTEN_ADDR, MAX_SERVICE_VERSION, MAX_STOP_REASON,
};

/// 本 crate 的语义版本，便于握手时排查版本错配。
pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
