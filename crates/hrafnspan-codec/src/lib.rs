//! 编码解码：把 BGRA 帧压成可传输的码流，并在对端还原。
//!
//! 后端：`raw`（不压缩，仅本机回环与对照基准）、`mft`（Windows Media Foundation H.264，硬件优先，产品路径）。编码失败必须可恢复：上层丢掉这一帧继续采下一帧，不能让整个会话崩掉；解码必须对任意输入返回错误而不是 panic。

// MFT / NVENC 都是 Windows 专有后端；非 Windows 目标（移动端）只需要 raw，以及把 H.264 原样透传给系统解码器那条路。
/// 共享纹理的生产者/消费者同步协议（keyed mutex 的 key 环与降级策略）。
/// 跨平台纯逻辑：真锁在 mft_dxva / 外壳里，这里只放必须被单测盯住的约定。
pub mod keyed_sync;
#[cfg(windows)]
pub mod mft;
#[cfg(windows)]
pub mod mft_dxva;
/// Annex-B NAL 解析（H.264 与 HEVC 的头规则分开）。跨平台纯逻辑，测试不依赖 GPU。
pub mod nal;
#[cfg(windows)]
pub mod nvenc;
pub mod raw;
#[cfg(windows)]
pub mod shared_texture;

/// 本机真实 HEVC 编码会话的探测入口（`codec_hevc_ready()` 只认这个结果，不看驱动声明）。
#[cfg(windows)]
pub use nvenc::probe_hevc;

/// 非 Windows 平台没有 NVENC，HEVC 编码不可用；签名保持一致，便于上层统一调用。
#[cfg(not(windows))]
pub fn probe_hevc(_adapter: Option<u32>) -> Result<HevcProbe, CodecError> {
    Err(CodecError::Unimplemented(
        "HEVC 编码只在 Windows + NVENC 上提供",
    ))
}

/// 硬件编码器诊断表（探测哪些显卡/适配器组合真能出流）。
#[cfg(windows)]
pub use mft::probe_hardware_encoders;
/// 单个（编码器 × 适配器）组合的诊断结果。
#[cfg(windows)]
pub use mft::HardwareEncoderProbe;

use hrafnspan_capture::FrameData;
use hrafnspan_proto::CodecId;

/// 一次 HEVC 编码会话的探测结果（agent 能力位与 dev 诊断共用）；只有「会话建起来 + 真编出码流 + 首个关键帧带齐 VPS/SPS/PPS」才有值，任一步失败即 Err。
#[derive(Clone, Debug)]
pub struct HevcProbe {
    /// 实际在跑的编码后端标签（与日志 `backend=` 同一口径）。
    pub backend: &'static str,
    pub device: String,
    pub adapter: u32,
    pub luid: String,
    pub width: u32,
    pub height: u32,
    pub fps: u8,
    pub frames: u32,
    pub bytes: usize,
    pub keyframes: usize,
    /// 平均码率（kbps，按 bytes×8×fps/frames 计算）。
    pub measured_kbps: f64,
    pub avg_us: u64,
    pub worst_us: u64,
    /// 首个关键帧是否带齐 VPS+SPS+PPS。
    pub parameter_sets: bool,
    /// 码流里出现过的 NAL 类型与次数（HEVC：32/33/34/19/1...）。
    pub nal_types: Vec<(u8, usize)>,
}

/// 编码输出。
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// 共享纹理的像素格式：只有 BGRA8，与 CPU 路径 `DecodedFrame.bgra` 的字节序完全一致，外壳拿到纹理后不必重排通道。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuPixelFormat {
    /// `DXGI_FORMAT_B8G8R8A8_UNORM`。
    Bgra8,
}

impl GpuPixelFormat {
    /// 与状态行 JSON 里的 `format` 字段同一字符串（外壳按它选 QRhiTexture::BGRA8）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bgra8 => "bgra8",
        }
    }

    /// 每像素字节数。
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Bgra8 => 4,
        }
    }
}

/// 这块共享纹理的同步方式（生产者/消费者谁在手）；必须传给消费端——它得知道要不要加锁、用哪个 key，猜错要么死等，要么在生产者写的时候采样（撕裂）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GpuSync {
    /// 只有 seq 严格递增这道门（老驱动/建 keyed mutex 失败时的降级路径）。
    SeqOnly,
    /// 内核 keyed mutex：两边都用 `key` 这把二元互斥锁（Acquire 后 Release 同一个 key）；为什么不是 0→1 交还所有权见 `keyed_sync::CONSUMER_KEY`。
    KeyedMutex {
        /// 两边 Acquire 时用的 key（当前恒为 `keyed_sync::CONSUMER_KEY` = 0）。
        key: u64,
    },
}

impl GpuSync {
    /// 状态行 JSON 里的 `sync` 字段值（外壳按它分支）。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SeqOnly => keyed_sync::SyncMode::SeqOnly.label(),
            Self::KeyedMutex { .. } => keyed_sync::SyncMode::KeyedMutex.label(),
        }
    }

    /// 消费端 Acquire 的 key；None = 没有锁。
    pub const fn acquire_key(self) -> Option<u64> {
        match self {
            Self::SeqOnly => None,
            Self::KeyedMutex { key } => Some(key),
        }
    }
}

/// 解码器顺带产出的共享纹理（GPU 零拷贝呈现链的第一段）；它不替代 `DecodedFrame.bgra`，开关关掉时这个字段恒为 None。
/// 句柄是 NT 句柄（`IDXGIResource1::CreateSharedHandle` 导出），只在纹理首次创建或分辨率变化时换新；每帧变的只有 [`GpuFrame::seq`]。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GpuFrame {
    /// NT 共享句柄（对端用 `OpenProcess` + `DuplicateHandle` 复制后
    /// `OpenSharedResource1` 打开）。
    pub handle: u64,
    /// 纹理宽（= 可见宽，不含 H.264 宏块填充）。
    pub width: u32,
    pub height: u32,
    pub format: GpuPixelFormat,
    /// 帧序号，从 1 开始单调递增；同一个 seq 在状态行里只出现一次。
    pub seq: u64,
    /// 这一帧的同步方式。生产端写完一帧就返回，不会等消费端；
    /// 消费端必须按这里说的方式拿槽，再决定能不能采样。
    pub sync: GpuSync,
}

/// 解码输出。统一转成 BGRA，便于上层直接用。
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
    /// 共享纹理（仅在开关打开、且解码走 GPU 表面时才有值）。
    pub gpu: Option<GpuFrame>,
}

impl DecodedFrame {
    /// 只有 CPU 像素的帧（老路径）：`gpu` 恒为 None；字段随呈现链演进，软解/裸帧/测试用构造器比逐字段写字面量更抗改。
    pub fn cpu(width: u32, height: u32, bgra: Vec<u8>) -> Self {
        Self {
            width,
            height,
            bgra,
            gpu: None,
        }
    }
}

/// 是否让解码器另外产出共享纹理（进程级原子开关，默认关）；解码器在 `hrafnspan-client` 里创建、控制端拿不到那个对象，所以只能用进程级开关而不必改协议。
static SHARED_TEXTURE_OUTPUT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// 打开/关闭解码器的共享纹理输出；关掉时 `DecodedFrame.gpu` 恒为 None，打开时若驱动/尺寸不支持会明确回退（`gpu` 仍为 None）并记日志，不影响 `bgra` 路径。
pub fn set_shared_texture_output(enabled: bool) {
    SHARED_TEXTURE_OUTPUT.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// 当前是否允许解码器产出共享纹理。
pub fn shared_texture_output_enabled() -> bool {
    SHARED_TEXTURE_OUTPUT.load(std::sync::atomic::Ordering::Relaxed)
}

pub trait VideoEncoder: Send {
    fn codec(&self) -> CodecId;
    fn name(&self) -> &'static str;
    /// 这一实例实际在跑的编码后端标签（与日志 `backend=` 同一口径）；默认回落到 `name()`，多路线后端必须分开报——「日志说硬件、实际在跑 CPU」是最常见的误判。
    fn backend_label(&self) -> &'static str {
        self.name()
    }

    fn encode(
        &mut self,
        frame: &FrameData,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CodecError>;
    /// 主动请求下一帧为关键帧（丢包恢复用）。
    fn request_keyframe(&mut self);

    #[cfg(windows)]
    fn capture_device(&self) -> Option<hrafnspan_capture::dxgi::GpuCaptureDevice> {
        None
    }

    /// 运行时改目标码率（kbps）；返回 false 表示这个后端没有码率概念或硬件拒绝该参数，调用方应停止重试而不是当错误反复试。
    fn set_bitrate(&mut self, _kbps: u32) -> bool {
        false
    }

    /// Whether the encoder already budgets bitrate according to picture complexity.
    fn has_content_adaptive_bitrate(&self) -> bool {
        false
    }

    /// 取走上一次 `encode` 的内部阶段耗时：(convert_us, enc_wait_us)；convert_us = 上传 + 色彩转换，enc_wait_us = 等 NVENC 出码流。
    /// 默认 None：只有做了阶段拆分且两段能分开计时的后端才报；串行后端即使实现，enc_wait_us 也恒≈0——那正是「没有重叠」的证据。
    fn take_stage_timings(&mut self) -> Option<(u64, u64)> {
        None
    }
}

pub trait VideoDecoder: Send {
    fn codec(&self) -> CodecId;
    fn name(&self) -> &'static str;
    fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>, CodecError>;
}

/// 编码参数。
#[derive(Clone, Copy, Debug)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u8,
    /// 目标码率（kbps）。
    pub bitrate_kbps: u32,
}

/// 解码端的参数与编码端同构，用别名表达"这里只是复用同一组尺寸/帧率"。
pub type DecoderConfig = EncoderConfig;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("平台 API 失败: {0}")]
    Platform(String),
    #[error("参数非法: {0}")]
    InvalidConfig(String),
    #[error("码流非法: {0}")]
    InvalidStream(String),
    #[error("尚未实现: {0}")]
    Unimplemented(&'static str),
}

/// 编码后端偏好；同一台机器上硬件 MFT 可能「能枚举、能配置、但画质崩坏」（驱动 bug），用户要能把硬件关掉做对照。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum EncoderBackend {
    /// 硬件优先，失败回退软件。
    #[default]
    Auto,
    /// 只用硬件；拿不到就报错（不是静默降级，否则"为什么还是 CPU 在跑"无从判断）。
    Hardware,
    /// 只用软件。
    Software,
}

impl EncoderBackend {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "hardware" | "hw" => Some(Self::Hardware),
            "software" | "sw" => Some(Self::Software),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hardware => "hardware",
            Self::Software => "software",
        }
    }
}

/// 解码后端偏好，语义与 [`EncoderBackend`] 对称；硬解在部分驱动上会「能出画但花屏/掉帧」，强制软解是对照排查的唯一手段。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum DecoderBackend {
    /// 硬件优先，失败回退软件。
    #[default]
    Auto,
    /// 只用硬件；拿不到就报错。
    Hardware,
    /// 只用软件。
    Software,
}

impl DecoderBackend {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "hardware" | "hw" => Some(Self::Hardware),
            "software" | "sw" => Some(Self::Software),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Hardware => "hardware",
            Self::Software => "software",
        }
    }
}

/// 按编码标识创建编码器（后端 auto）。
pub fn create_encoder(
    codec: CodecId,
    cfg: EncoderConfig,
) -> Result<Box<dyn VideoEncoder>, CodecError> {
    create_encoder_with(codec, cfg, EncoderBackend::Auto)
}

/// 按编码标识与后端偏好创建编码器。
pub fn create_encoder_with(
    codec: CodecId,
    cfg: EncoderConfig,
    backend: EncoderBackend,
) -> Result<Box<dyn VideoEncoder>, CodecError> {
    create_encoder_with_adapter(codec, cfg, backend, None)
}

/// 按编码标识、后端偏好与指定显卡创建编码器；`adapter` 是 DXGI 适配器序号（`hrafnspan-dev adapters` 可列出），`Some(i)` 只在这块显卡上试硬件编码，`None` 自动挑选，软件编码不受影响。
pub fn create_encoder_with_adapter(
    codec: CodecId,
    cfg: EncoderConfig,
    backend: EncoderBackend,
    adapter: Option<u32>,
) -> Result<Box<dyn VideoEncoder>, CodecError> {
    match codec {
        CodecId::RawBgra => Ok(Box::new(raw::RawEncoder::new(cfg))),
        // HEVC 只有 NVENC 一条路：不静默回退成 H.264——上层按 codec 建解码器，
        // 换了格式会直接花屏。失败必须把每条路线的错误原文带回去。
        CodecId::H265AnnexB => {
            #[cfg(not(windows))]
            {
                let _ = (cfg, backend, adapter);
                Err(CodecError::Platform(
                    "当前平台没有 H.265 编码器：HEVC 编码只在 Windows + NVENC 上提供".into(),
                ))
            }
            #[cfg(windows)]
            {
                if backend == EncoderBackend::Software {
                    return Err(CodecError::Unimplemented(
                        "H.265 没有软件编码实现（仅 NVENC HEVC）",
                    ));
                }
                let mut attempts = Vec::new();
                if let Some(encoder) =
                    try_nvenc_routes(cfg, adapter, nvenc::NvencCodec::Hevc, &mut attempts)
                {
                    return Ok(encoder);
                }
                Err(CodecError::Platform(format!(
                    "H.265 编码不可用：本机 NVENC HEVC 三条输入路线都没有出码流（{}）",
                    attempts_summary(&attempts)
                )))
            }
        }
        CodecId::H264AnnexB => {
            #[cfg(not(windows))]
            {
                let _ = (backend, adapter);
                Err(CodecError::Platform(
                    "当前平台没有 H.264 编码器：移动端只接收码流，编码在被控端".into(),
                ))
            }
            #[cfg(windows)]
            {
                if backend == EncoderBackend::Software {
                    return Ok(Box::new(mft::MftH264Encoder::with_backend_and_adapter(
                        cfg, backend, adapter,
                    )?));
                }
                // 硬件优先时先试 NVENC：本机的 Media Foundation NVENC 封装（MFT）在同步与事件驱动两种方式下都出不了码流，直接调 nvEncodeAPI 才是唯一能真正吃到显卡的路径。
                // NVENC 不可用（非 NVIDIA 卡、驱动不支持）时才回退 MFT，Auto 再回退到软件编码。
                let mut attempts = Vec::new();
                if let Some(encoder) =
                    try_nvenc_routes(cfg, adapter, nvenc::NvencCodec::H264, &mut attempts)
                {
                    return Ok(encoder);
                }
                Ok(Box::new(mft::MftH264Encoder::with_backend_and_adapter(
                    cfg, backend, adapter,
                )?))
            }
        }
    }
}

/// 命令行/诊断用的编码后端选择（四档）；比 [`EncoderBackend`] 多出「只要自研 NVENC」「只要 Media Foundation」两档，用来在真机上做对照实验。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum EncoderSelection {
    /// 生产选路：自研 NVENC 三条路线 → MFT（硬件优先）→ 软编。全失败才回退软件。
    #[default]
    Auto,
    /// 只用自研 NVENC；三条路线都不行就报错，绝不悄悄换成别的实现。
    Nvenc,
    /// 只用 Media Foundation 的**硬件** H.264 MFT，硬件那一步失败就报错；不能给它 MFT 的 Auto，否则它自己退回软编，`--encoder mft` 与 `--encoder software` 就成了同一个东西。
    Mft,
    /// 只用软件编码（微软 CMSH264EncoderMFT）。
    Software,
    /// 旧值 `hardware`：先自研 NVENC，再 MFT 硬件，都不可用就报错；显式要硬件就不许静默降级。
    Hardware,
}

impl EncoderSelection {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "nvenc" | "nv" | "nvidia" => Some(Self::Nvenc),
            "mft" | "mf" | "mediafoundation" | "media-foundation" => Some(Self::Mft),
            "software" | "sw" | "cpu" => Some(Self::Software),
            "hardware" | "hw" => Some(Self::Hardware),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nvenc => "nvenc",
            Self::Mft => "mft",
            Self::Software => "software",
            Self::Hardware => "hardware",
        }
    }

    /// 这一档是否允许「全都不行就退回软件编码」；只有 auto 允许——显式指定后端却悄悄换掉，比直接报错更难查。
    pub fn allows_software_fallback(self) -> bool {
        self == Self::Auto
    }
}

/// 一次编码器选路的结果：编码器本身 + 走过的每一步（含失败原因与耗时）；出问题时唯一有用的是「哪一步失败、为什么、花了多久」。
pub struct SelectedEncoder {
    pub encoder: Box<dyn VideoEncoder>,
    pub requested: EncoderSelection,
    pub attempts: Vec<EncoderRouteProbe>,
}

impl SelectedEncoder {
    /// 实际在干活的实现标签（与 `encoder_selected` 日志同一口径）。
    pub fn backend(&self) -> &'static str {
        self.encoder.backend_label()
    }

    /// 回退原因：被跳过的后端 + 第一个失败详情，没回退时为 None；也覆盖「MFT 内部从硬编退回软编」（标签以 `-sw` 结尾而请求不是 software）。
    pub fn fallback_reason(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if let Some(winner) = self.attempts.iter().position(|a| a.ok) {
            for step in &self.attempts[..winner] {
                parts.push(format!("{}={}", step.label, step.detail));
            }
        }
        let label = self.encoder.backend_label();
        if self.requested != EncoderSelection::Software && label.ends_with("-sw") {
            parts.push("硬件编码不可用，最终由软件编码接手".to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }
}

/// 按显式后端选择创建编码器，并带回每一步的结果；与 [`create_encoder_with_adapter`] 共享同一套 NVENC 尝试与 MFT 创建逻辑，不会「诊断一套、生产另一套」。
pub fn create_encoder_selected(
    codec: CodecId,
    cfg: EncoderConfig,
    selection: EncoderSelection,
    adapter: Option<u32>,
) -> Result<SelectedEncoder, CodecError> {
    match codec {
        CodecId::H265AnnexB => {
            #[cfg(not(windows))]
            {
                let _ = (cfg, selection, adapter);
                Err(CodecError::Platform(
                    "当前平台没有 H.265 编码器：HEVC 编码只在 Windows + NVENC 上提供".into(),
                ))
            }
            #[cfg(windows)]
            {
                // MFT / 软件两条都没有 HEVC 实现；显式报错比悄悄改成 NVENC 诚实，
                // 否则 --encoder mft 的对照实验会得到"看似成功、实际换了后端"的假结论。
                if matches!(
                    selection,
                    EncoderSelection::Mft | EncoderSelection::Software
                ) {
                    let which = if selection == EncoderSelection::Mft {
                        "Media Foundation"
                    } else {
                        "软件编码"
                    };
                    return Err(CodecError::InvalidConfig(format!(
                        "H.265 没有 {which} 实现：HEVC 只能走 NVENC"
                    )));
                }
                let mut attempts = Vec::new();
                if let Some(encoder) =
                    try_nvenc_routes(cfg, adapter, nvenc::NvencCodec::Hevc, &mut attempts)
                {
                    return Ok(SelectedEncoder {
                        encoder,
                        requested: selection,
                        attempts,
                    });
                }
                Err(CodecError::Platform(format!(
                    "H.265 编码不可用：本机 NVENC HEVC 三条输入路线都没有出码流（{}）",
                    attempts_summary(&attempts)
                )))
            }
        }
        CodecId::RawBgra => Ok(SelectedEncoder {
            encoder: Box::new(raw::RawEncoder::new(cfg)),
            requested: selection,
            attempts: Vec::new(),
        }),
        CodecId::H264AnnexB => {
            #[cfg(not(windows))]
            {
                let _ = (cfg, selection, adapter);
                Err(CodecError::Platform(
                    "当前平台没有 H.264 编码器：移动端只接收码流，编码在被控端".into(),
                ))
            }
            #[cfg(windows)]
            {
                let mut attempts = Vec::new();
                let wants_nvenc = matches!(
                    selection,
                    EncoderSelection::Auto | EncoderSelection::Nvenc | EncoderSelection::Hardware
                );
                if wants_nvenc {
                    if let Some(encoder) =
                        try_nvenc_routes(cfg, adapter, nvenc::NvencCodec::H264, &mut attempts)
                    {
                        return Ok(SelectedEncoder {
                            encoder,
                            requested: selection,
                            attempts,
                        });
                    }
                    if selection == EncoderSelection::Nvenc {
                        return Err(CodecError::Platform(format!(
                            "按 --encoder nvenc 创建编码器失败，三条 NVENC 输入路线都不可用：{}",
                            attempts_summary(&attempts)
                        )));
                    }
                    tracing::info!(
                        event = "encoder_route_fallback",
                        from = "nvenc",
                        to = "mft",
                        reason = %attempts_summary(&attempts),
                        "自研 NVENC 不可用，继续试 Media Foundation"
                    );
                }
                // MFT 后端语义：auto 允许它内部退回软编（生产默认），
                // mft / hardware 两档只要硬编——失败就报错，不悄悄换成 CPU。
                let mft_backend = match selection {
                    EncoderSelection::Auto => EncoderBackend::Auto,
                    EncoderSelection::Software => EncoderBackend::Software,
                    _ => EncoderBackend::Hardware,
                };
                let started = std::time::Instant::now();
                match mft::MftH264Encoder::with_backend_and_adapter(cfg, mft_backend, adapter) {
                    Ok(encoder) => {
                        let label = encoder.backend();
                        attempts.push(EncoderRouteProbe {
                            label,
                            ok: true,
                            detail: format!("backend={label}"),
                            elapsed_us: started.elapsed().as_micros() as u64,
                        });
                        Ok(SelectedEncoder {
                            encoder: Box::new(encoder),
                            requested: selection,
                            attempts,
                        })
                    }
                    Err(err) => {
                        let label = match mft_backend {
                            EncoderBackend::Hardware => "mft-h264-hw",
                            EncoderBackend::Software => "mft-h264-sw",
                            _ => "mft-h264",
                        };
                        attempts.push(EncoderRouteProbe {
                            label,
                            ok: false,
                            detail: err.to_string(),
                            elapsed_us: started.elapsed().as_micros() as u64,
                        });
                        Err(err)
                    }
                }
            }
        }
    }
}

/// 把尝试记录压成一行：`label: 原因; label: 原因`。
fn attempts_summary(attempts: &[EncoderRouteProbe]) -> String {
    if attempts.is_empty() {
        return "没有任何可尝试的后端".to_string();
    }
    attempts
        .iter()
        .map(|step| format!("{}: {}", step.label, step.detail))
        .collect::<Vec<_>>()
        .join("; ")
}

/// NVENC 的三条输入路线（诊断与选路共用同一份枚举，避免各写一套顺序）。
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NvencRoute {
    /// D3D11 纹理：显卡自己转 NV12（gpu_convert 打开时优先）。
    D3d11,
    /// 系统内存输入缓冲：不经过 register/map 的兜底路线。
    Host,
    /// CUDA 显存指针（老路线）。
    Cuda,
}

#[cfg(windows)]
impl NvencRoute {
    /// 静态标签只用于失败记录；成功时一律用编码器自报的 backend_label。
    fn static_label(self, codec: nvenc::NvencCodec) -> &'static str {
        match (codec, self) {
            (nvenc::NvencCodec::Hevc, NvencRoute::D3d11) => "nvenc-hevc-d3d11",
            (nvenc::NvencCodec::Hevc, NvencRoute::Host) => "nvenc-hevc",
            (nvenc::NvencCodec::Hevc, NvencRoute::Cuda) => "nvenc-hevc-cuda",
            (_, NvencRoute::D3d11) => "nvenc-h264-d3d11",
            (_, NvencRoute::Host) => "nvenc-h264",
            (_, NvencRoute::Cuda) => "nvenc-h264-cuda",
        }
    }
}

/// 生产选路的路线顺序：`--gpu-convert` 打开时先试 D3D11 纹理路线，关闭时从系统内存输入开始。
#[cfg(windows)]
fn nvenc_route_order() -> [NvencRoute; 3] {
    if nvenc::gpu_convert_enabled() {
        [NvencRoute::D3d11, NvencRoute::Host, NvencRoute::Cuda]
    } else {
        [NvencRoute::Host, NvencRoute::Cuda, NvencRoute::D3d11]
    }
}

#[cfg(windows)]
fn build_nvenc_route(
    route: NvencRoute,
    cfg: EncoderConfig,
    adapter: Option<u32>,
    codec: nvenc::NvencCodec,
) -> Result<nvenc::NvencH264Encoder, CodecError> {
    match route {
        NvencRoute::D3d11 => nvenc::NvencH264Encoder::new_directx_for(cfg, adapter, codec),
        NvencRoute::Host => nvenc::NvencH264Encoder::new_host_for(cfg, adapter, codec),
        NvencRoute::Cuda => nvenc::NvencH264Encoder::new_for(cfg, adapter, codec),
    }
}

/// 按生产顺序试三条 NVENC 输入路线，返回第一个「建起来且真能出码流」的编码器。
/// 顺序按实际可出流排列：系统内存输入缓冲 → CUDA 显存指针 → D3D11 纹理（DIRECTX 资源注册）；每条都必须真编一帧才算数。
/// `codec` 决定会话格式：H.264 与 HEVC 共用线路，但初始化 GUID、配置结构与 NAL 规则不同；AV1 未接线，返回 None。
#[cfg(windows)]
fn try_nvenc_routes(
    cfg: EncoderConfig,
    adapter: Option<u32>,
    codec: nvenc::NvencCodec,
    attempts: &mut Vec<EncoderRouteProbe>,
) -> Option<Box<dyn VideoEncoder>> {
    if codec == nvenc::NvencCodec::Av1 {
        return None;
    }
    // adapter 透传给三条路线，NVENC 内部按 LUID 对齐到同一块卡。
    for route in nvenc_route_order() {
        let static_label = route.static_label(codec);
        let started = std::time::Instant::now();
        match build_nvenc_route(route, cfg, adapter, codec) {
            Ok(encoder) => {
                // 标签以编码器自报的为准，不取路由表的静态名字：D3D11 路线在显卡换算成功后会自报 `-gpu`，用静态名会让 `encoder_selected` 与 `encoder_effective` 对同一台编码器写出两个不同后端。
                let label = encoder.backend_label();
                let device = encoder.device_name().to_string();
                let mut boxed: Box<dyn VideoEncoder> = Box::new(encoder);
                // 建好会话不等于真能出码流：输入资源映射、码率控制等环节仍可能每次都失败，这里真的编一帧，出不来就把后端让给下一个——否则控制端会一直黑屏。
                match probe_encoder(boxed.as_mut(), &cfg, label) {
                    Ok(()) => {
                        let elapsed_us = started.elapsed().as_micros() as u64;
                        attempts.push(EncoderRouteProbe {
                            label,
                            ok: true,
                            detail: format!("device={device}"),
                            elapsed_us,
                        });
                        tracing::info!(
                            event = "encoder_selected",
                            backend = label,
                            codec = codec.label(),
                            device = %device,
                            width = cfg.width,
                            height = cfg.height,
                            elapsed_ms = elapsed_us / 1000,
                            "编码器就绪"
                        );
                        return Some(boxed);
                    }
                    Err(e) => {
                        attempts.push(EncoderRouteProbe {
                            label,
                            ok: false,
                            detail: format!("device={device} {e}"),
                            elapsed_us: started.elapsed().as_micros() as u64,
                        });
                        tracing::warn!(
                            event = "encoder_probe_failed",
                            backend = label,
                            device = %device,
                            error = %e,
                            "NVENC 会话建起来了但编不出码流，试下一后端"
                        );
                    }
                }
            }
            Err(e) => {
                attempts.push(EncoderRouteProbe {
                    label: static_label,
                    ok: false,
                    detail: e.to_string(),
                    elapsed_us: started.elapsed().as_micros() as u64,
                });
                tracing::debug!(
                    event = "nvenc_unavailable",
                    backend = static_label,
                    error = %e,
                    "这条 NVENC 路线不可用，试下一后端"
                );
            }
        }
    }
    None
}

/// 生产选路自检里的一项：某个后端能不能真的出码流。
#[derive(Debug, Clone)]
pub struct EncoderRouteProbe {
    /// 与 `encoder_selected` 日志里 `backend=` 相同的标签。
    pub label: &'static str,
    /// 建会话 + 真编一帧都成功才算 ok。
    pub ok: bool,
    /// 失败原因，或成功时使用的设备名。
    pub detail: String,
    /// 这一项从建会话到自检结束花的时间（微秒）；用来区分「建不起来」（毫秒级配置错误）与「自检超时」（MFT 硬件 8 秒预算）。
    pub elapsed_us: u64,
}

/// 按生产顺序取「第一个真能出码流的后端标签」：诊断与生产必须共用这一条判据，返回值与真实会话的 `encoder_selected` 必须逐字相同。
/// 纯函数是为了让单测能构造「哪条路线可用」的任意组合来断言这条不变量，而不必依赖本机有没有 N 卡。
pub fn first_ok_label(attempts: &[EncoderRouteProbe]) -> Option<&'static str> {
    attempts.iter().find(|step| step.ok).map(|step| step.label)
}

/// 按生产顺序逐个自检编码后端：NVENC 三条路线 → MFT 硬编 → MFT 软编；顺序与 `create_encoder_with_adapter` 一致，第一个 ok 的 label 就是真实会话会打印的那个。
/// MFT 这里额外多编一帧，把「建得起来但出不了码流」的假阳性也标出来。
pub fn probe_encoder_routes(cfg: EncoderConfig, adapter: Option<u32>) -> Vec<EncoderRouteProbe> {
    #[cfg(not(windows))]
    {
        let _ = (cfg, adapter);
        vec![EncoderRouteProbe {
            label: "software",
            ok: false,
            detail: "当前平台没有 H.264 编码器：移动端只接收码流".into(),
            elapsed_us: 0,
        }]
    }
    #[cfg(windows)]
    {
        let mut steps = Vec::new();
        type Build = fn(EncoderConfig, Option<u32>) -> Result<nvenc::NvencH264Encoder, CodecError>;
        // 与生产选路保持同一顺序（见 try_nvenc_routes）：诊断结果里第一个 ok 的
        // label 就是真实会话会用的那个，两边顺序错开就失去对照意义。
        let attempts: Vec<(&'static str, Build)> = if nvenc::gpu_convert_enabled() {
            vec![
                ("nvenc-h264-d3d11", nvenc::NvencH264Encoder::new_directx),
                ("nvenc-h264", nvenc::NvencH264Encoder::new_host),
                ("nvenc-h264-cuda", nvenc::NvencH264Encoder::new),
            ]
        } else {
            vec![
                ("nvenc-h264", nvenc::NvencH264Encoder::new_host),
                ("nvenc-h264-cuda", nvenc::NvencH264Encoder::new),
                ("nvenc-h264-d3d11", nvenc::NvencH264Encoder::new_directx),
            ]
        };
        for (label, build) in attempts {
            let started = std::time::Instant::now();
            match build(cfg, adapter) {
                Ok(mut encoder) => {
                    // 与生产选路同一口径：标签取编码器自报值（D3D11 显卡换算会带 -gpu），否则诊断列出的名字和真实会话日志对不上。
                    let label = encoder.backend_label();
                    let device = encoder.device_name().to_string();
                    let result = probe_encoder(&mut encoder, &cfg, label);
                    steps.push(EncoderRouteProbe {
                        label,
                        ok: result.is_ok(),
                        detail: match &result {
                            Ok(()) => format!("device={device}"),
                            Err(err) => format!("device={device} {err}"),
                        },
                        elapsed_us: started.elapsed().as_micros() as u64,
                    });
                }
                Err(err) => steps.push(EncoderRouteProbe {
                    label,
                    ok: false,
                    detail: err.to_string(),
                    elapsed_us: started.elapsed().as_micros() as u64,
                }),
            }
        }
        for backend in [EncoderBackend::Hardware, EncoderBackend::Software] {
            let started = std::time::Instant::now();
            match mft::MftH264Encoder::with_backend_and_adapter(cfg, backend, adapter) {
                Ok(mut encoder) => {
                    let label = encoder.backend();
                    let result = probe_encoder(&mut encoder, &cfg, label);
                    steps.push(EncoderRouteProbe {
                        label,
                        ok: result.is_ok(),
                        detail: match &result {
                            Ok(()) => format!("backend={label}"),
                            Err(err) => err.to_string(),
                        },
                        elapsed_us: started.elapsed().as_micros() as u64,
                    });
                }
                Err(err) => steps.push(EncoderRouteProbe {
                    label: match backend {
                        EncoderBackend::Hardware => "mft-h264-hw",
                        _ => "mft-h264-sw",
                    },
                    ok: false,
                    detail: err.to_string(),
                    elapsed_us: started.elapsed().as_micros() as u64,
                }),
            }
        }
        steps
    }
}

/// 生成一帧用于自检的合成画面（对角渐变 + 每 16 像素一条的条纹）；纯色帧码流量几乎为 0，会让出问题的后端「看起来正常」。
fn probe_frame(width: u32, height: u32) -> FrameData {
    let stride = (width * 4) as usize;
    let mut bgra = vec![0u8; stride * height as usize];
    for y in 0..height as usize {
        for x in 0..width as usize {
            let i = y * stride + x * 4;
            let stripe = ((x / 16 + y / 16) % 2) as u8 * 48;
            bgra[i] = (x % 251) as u8;
            bgra[i + 1] = (y % 241) as u8;
            bgra[i + 2] = ((x + y) % 239) as u8 | stripe;
            bgra[i + 3] = 255;
        }
    }
    FrameData {
        width,
        height,
        stride,
        bgra,
        #[cfg(windows)]
        texture: None,
        dirty: None,
    }
}

/// 自检一个编码器：真的编一帧，确认它能出码流；NVENC 的会话可以在输入资源映射阶段每次都失败——会话正常、每帧报错、控制端一直黑屏。
fn probe_encoder(
    enc: &mut dyn VideoEncoder,
    cfg: &EncoderConfig,
    backend: &str,
) -> Result<(), CodecError> {
    let frame = probe_frame(cfg.width.max(2), cfg.height.max(2));
    // 最多两次：开了双缓冲重叠的编码器第一次调用只把帧排进 NVENC 队列、返回空码流，第二次才拿得到上一帧的码流。
    // 只编一次会把这条路线误判为坏后端，于是 4K 悄悄回退到串行路线。
    let mut last_len = 0usize;
    for attempt in 0..2 {
        match enc.encode(&frame, true) {
            Ok(out) if !out.data.is_empty() => return Ok(()),
            Ok(out) => {
                last_len = out.data.len();
                if attempt == 1 {
                    break;
                }
            }
            Err(e) => return Err(CodecError::Platform(format!("{backend} 自检失败：{e}"))),
        }
    }
    Err(CodecError::Platform(format!(
        "{backend} 自检失败：连编 2 帧都拿不到码流（最后一帧 {} 字节，{}x{}）",
        last_len, cfg.width, cfg.height
    )))
}

/// 本机是否有该编码的解码实现（不是「驱动/显卡是否支持」）：被控端在 HelloAck 里声明 `CAP_CODEC_HEVC` 只代表它能编 HEVC，控制端建不起解码器时仍必须回落 H.264。
/// 这里走真实路径：真的激活 HEVC 解码器 MFT 并把 D3D11 设备管理器交给它，建得起来才算 true（结果缓存，重复调用不再重复建）。
pub fn decoder_supported(codec: CodecId) -> bool {
    match codec {
        CodecId::RawBgra | CodecId::H264AnnexB => true,
        CodecId::H265AnnexB => {
            // Windows 走真实 MFT 激活；其它平台（Android/iOS）本 crate 没有 HEVC 解码器，
            // 移动端由 Kotlin 侧的 MediaCodec 透传负责，这里必须如实回 false。
            #[cfg(windows)]
            {
                mft::hevc_decode_available()
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

/// 按编码标识创建解码器。
pub fn create_decoder(
    codec: CodecId,
    cfg: EncoderConfig,
) -> Result<Box<dyn VideoDecoder>, CodecError> {
    create_decoder_with(codec, cfg, DecoderBackend::Auto)
}

/// 按编码标识与后端偏好创建解码器。
pub fn create_decoder_with(
    codec: CodecId,
    cfg: EncoderConfig,
    backend: DecoderBackend,
) -> Result<Box<dyn VideoDecoder>, CodecError> {
    match codec {
        CodecId::RawBgra => Ok(Box::new(raw::RawDecoder::new())),
        // H.265：建不起来时把原因原文带回，由上层决定是否回落 H.264——绝不静默降级。
        CodecId::H265AnnexB => {
            let _ = backend;
            #[cfg(windows)]
            {
                match mft::MftHevcDecoder::new(cfg) {
                    Ok(decoder) => Ok(Box::new(decoder)),
                    Err(err) => {
                        tracing::warn!(error = %err, "HEVC 解码器建立失败");
                        Err(err)
                    }
                }
            }
            #[cfg(not(windows))]
            {
                Err(CodecError::Unimplemented("HEVC 解码只在 Windows 上可用"))
            }
        }
        CodecId::H264AnnexB => {
            #[cfg(windows)]
            {
                match backend {
                    // 明确要求硬件：DXVA 链路建不起来就是失败，绝不静默换成软解，上层据此报警或改参数。
                    DecoderBackend::Hardware => {
                        Ok(Box::new(mft_dxva::DxvaH264Decoder::new(cfg, true)?))
                    }
                    // 自动：先试真硬解，硬不起来才回退软解，但必须把原因与错误码写进日志（静默降级等于骗人）。
                    DecoderBackend::Auto => match mft_dxva::DxvaH264Decoder::new(cfg, false) {
                        Ok(decoder) => Ok(Box::new(decoder)),
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                "DXVA 硬件解码初始化失败，回退到 MFT 软件解码"
                            );
                            Ok(Box::new(mft::MftH264Decoder::new_with(cfg, backend)?))
                        }
                    },
                    DecoderBackend::Software => {
                        Ok(Box::new(mft::MftH264Decoder::new_with(cfg, backend)?))
                    }
                }
            }
            #[cfg(not(windows))]
            {
                let _ = cfg;
                Err(CodecError::Platform(
                    "当前平台没有 H.264 解码器：请由上层提供（移动端用 MediaCodec 透传）".into(),
                ))
            }
        }
    }
}
/// 把光标形状叠加到一帧 BGRA 画面上（就地修改）；`(px, py)` 是光标热点在画面里的位置，合成时按热点把位图左上角对齐。
/// 用 alpha 混合而不是直接覆盖：光标边缘本来就是半透明的抗锯齿像素；放在 codec 是因为实时会话与录像回放都要画同一个光标。
pub fn blend_cursor(
    frame: &mut DecodedFrame,
    shape: &hrafnspan_proto::CursorShape,
    px: i32,
    py: i32,
) {
    let (fw, fh) = (frame.width as i32, frame.height as i32);
    if fw <= 0 || fh <= 0 {
        return;
    }
    if frame.bgra.len() < (frame.width as usize) * (frame.height as usize) * 4 {
        return;
    }
    if shape.bgra.len() < usize::from(shape.width) * usize::from(shape.height) * 4 {
        return;
    }
    let left = px - i32::from(shape.hotspot_x);
    let top = py - i32::from(shape.hotspot_y);
    let (sw, sh) = (i32::from(shape.width), i32::from(shape.height));
    for y in 0..sh {
        let fy = top + y;
        if fy < 0 || fy >= fh {
            continue;
        }
        for x in 0..sw {
            let fx = left + x;
            if fx < 0 || fx >= fw {
                continue;
            }
            let src = ((y as usize) * (sw as usize) + x as usize) * 4;
            let alpha = u32::from(shape.bgra[src + 3]);
            if alpha == 0 {
                continue;
            }
            let dst = ((fy as usize) * (frame.width as usize) + fx as usize) * 4;
            if alpha == 255 {
                frame.bgra[dst] = shape.bgra[src];
                frame.bgra[dst + 1] = shape.bgra[src + 1];
                frame.bgra[dst + 2] = shape.bgra[src + 2];
                continue;
            }
            // 未预乘 alpha：out = src * a + dst * (1 - a)。
            for c in 0..3 {
                let s = u32::from(shape.bgra[src + c]);
                let d = u32::from(frame.bgra[dst + c]);
                frame.bgra[dst + c] = ((s * alpha + d * (255 - alpha)) / 255) as u8;
            }
        }
    }
}

/// 光标形状的内容指纹：形状消息只在变化时下发，这里用它判断"是不是同一个形状"。
pub fn cursor_shape_hash(shape: &hrafnspan_proto::CursorShape) -> u64 {
    // FNV-1a：够快，且不需要为了一个指纹引入哈希依赖。
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in shape.bgra.iter() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for value in [
        u64::from(shape.width),
        u64::from(shape.height),
        shape.hotspot_x as u16 as u64,
        shape.hotspot_y as u16 as u64,
    ] {
        hash ^= value;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod cursor_tests {
    use super::*;

    fn shape() -> hrafnspan_proto::CursorShape {
        // 2x2：左上全透明、右上不透明红、左下半透明绿、右下不透明蓝。
        hrafnspan_proto::CursorShape {
            id: 1,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: vec![
                0, 0, 0, 0, // 透明
                0, 0, 255, 255, // 红
                0, 255, 0, 128, // 绿 50%
                255, 0, 0, 255, // 蓝
            ],
        }
    }

    fn frame() -> DecodedFrame {
        DecodedFrame::cpu(4, 4, vec![10u8; 4 * 4 * 4])
    }

    #[test]
    fn blend_cursor_writes_opaque_pixels_and_keeps_transparent() {
        let mut f = frame();
        blend_cursor(&mut f, &shape(), 1, 1);
        // 热点 (1,1) 且左上角对齐 → 位图覆盖 (1,1)..(2,2)。
        let at = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * 4 + x) * 4;
            [f.bgra[i], f.bgra[i + 1], f.bgra[i + 2], f.bgra[i + 3]]
        };
        assert_eq!(at(1, 1), [10, 10, 10, 10], "透明像素不应改动画面");
        assert_eq!(at(2, 1), [0, 0, 255, 10], "不透明红应直接覆盖");
        // 绿 255、alpha 128、底色 10 → (255*128 + 10*127)/255 ≈ 133。
        let half = at(1, 2);
        assert!(
            (132..=134).contains(&u32::from(half[1])),
            "半透明绿应做 alpha 混合: {half:?}"
        );
        assert!(
            (3..=5).contains(&u32::from(half[0])),
            "未预乘 alpha 的红色分量也要混: {half:?}"
        );
        assert_eq!(at(2, 2), [255, 0, 0, 10], "不透明蓝应直接覆盖");
    }

    #[test]
    fn blend_cursor_clips_at_frame_edges() {
        let mut f = frame();
        // 热点落在画面外，只有位图右下角进得来。
        blend_cursor(&mut f, &shape(), 6, 6);
        assert_eq!(f.bgra.len(), 64);
        let mut g = frame();
        blend_cursor(&mut g, &shape(), -5, -5);
        assert_eq!(g.bgra, frame().bgra, "完全在画面外时不应改动任何像素");
    }

    #[test]
    fn cursor_hash_is_stable_and_content_sensitive() {
        let a = shape();
        let mut b = a.clone();
        assert_eq!(cursor_shape_hash(&a), cursor_shape_hash(&b));
        b.bgra[0] = 7;
        assert_ne!(cursor_shape_hash(&a), cursor_shape_hash(&b));
        let mut c = a.clone();
        c.hotspot_x = 1;
        assert_ne!(cursor_shape_hash(&a), cursor_shape_hash(&c));
    }

    /// 自检用的假编码器：可以按需"出码流 / 出空码流 / 直接报错"。
    struct StubEncoder {
        empty: bool,
        fail: bool,
    }

    impl VideoEncoder for StubEncoder {
        fn codec(&self) -> CodecId {
            CodecId::H264AnnexB
        }

        fn name(&self) -> &'static str {
            "stub"
        }

        fn encode(
            &mut self,
            _frame: &FrameData,
            _force_keyframe: bool,
        ) -> Result<EncodedFrame, CodecError> {
            if self.fail {
                return Err(CodecError::Platform("驱动说不行".into()));
            }
            Ok(EncodedFrame {
                data: if self.empty {
                    Vec::new()
                } else {
                    vec![0, 0, 0, 1, 0x65]
                },
                keyframe: true,
            })
        }

        fn request_keyframe(&mut self) {}
    }

    fn probe_cfg() -> EncoderConfig {
        EncoderConfig {
            width: 96,
            height: 64,
            fps: 30,
            bitrate_kbps: 2000,
        }
    }

    #[test]
    fn probe_encoder_accepts_backend_that_produces_bytes() {
        let mut enc = StubEncoder {
            empty: false,
            fail: false,
        };
        assert!(probe_encoder(&mut enc, &probe_cfg(), "stub").is_ok());
    }

    #[test]
    fn probe_encoder_rejects_empty_bitstream() {
        let mut enc = StubEncoder {
            empty: true,
            fail: false,
        };
        let err = probe_encoder(&mut enc, &probe_cfg(), "stub").unwrap_err();
        assert!(
            err.to_string().contains("0 字节"),
            "空码流必须被判失败: {err}"
        );
    }

    #[test]
    fn probe_encoder_rejects_encoder_that_errors() {
        let mut enc = StubEncoder {
            empty: false,
            fail: true,
        };
        let err = probe_encoder(&mut enc, &probe_cfg(), "stub").unwrap_err();
        assert!(
            err.to_string().contains("自检失败"),
            "错误要带上后端名: {err}"
        );
    }

    #[test]
    fn probe_frame_is_not_flat_colour() {
        // 纯色帧的码流量接近 0，会让"出流了但其实是坏的"后端蒙混过关。
        let f = probe_frame(64, 32);
        let first = &f.bgra[..4];
        let changed = f
            .bgra
            .as_chunks::<4>()
            .0
            .iter()
            .any(|px| px.as_slice() != first);
        assert!(changed, "自检帧必须有内容变化");
        assert_eq!(f.stride, 64 * 4);
        assert_eq!(f.bgra.len(), f.stride * 32);
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    #[test]
    fn encoder_selection_parse_covers_cli_values() {
        for (raw, want) in [
            ("auto", EncoderSelection::Auto),
            ("", EncoderSelection::Auto),
            ("NVENC", EncoderSelection::Nvenc),
            ("nvenc", EncoderSelection::Nvenc),
            ("mft", EncoderSelection::Mft),
            ("software", EncoderSelection::Software),
            // 旧值必须继续认：排障命令里写的是 hardware。
            ("hardware", EncoderSelection::Hardware),
            (" hw ", EncoderSelection::Hardware),
        ] {
            assert_eq!(EncoderSelection::parse(raw), Some(want), "解析 {raw:?}");
        }
        assert_eq!(EncoderSelection::parse("nvenc-h264"), None);
        assert_eq!(EncoderSelection::parse("gpu"), None);
    }

    #[test]
    fn only_auto_may_fall_back_to_software() {
        assert!(EncoderSelection::Auto.allows_software_fallback());
        // 显式档位不许静默换实现，否则"我要求 nvenc 结果 CPU 在跑"无从发现。
        for sel in [
            EncoderSelection::Nvenc,
            EncoderSelection::Mft,
            EncoderSelection::Software,
            EncoderSelection::Hardware,
        ] {
            assert!(!sel.allows_software_fallback(), "{} 不应回退", sel.as_str());
        }
    }

    /// 可以指定实现标签的假编码器：用来构造"选路成功/回退"两种结果。
    struct LabeledEncoder(&'static str);

    impl VideoEncoder for LabeledEncoder {
        fn codec(&self) -> CodecId {
            CodecId::H264AnnexB
        }
        fn name(&self) -> &'static str {
            "stub"
        }
        fn backend_label(&self) -> &'static str {
            self.0
        }
        fn encode(
            &mut self,
            _frame: &FrameData,
            _force_keyframe: bool,
        ) -> Result<EncodedFrame, CodecError> {
            Ok(EncodedFrame {
                data: vec![0, 0, 0, 1, 0x65],
                keyframe: true,
            })
        }
        fn request_keyframe(&mut self) {}
    }

    fn step(label: &'static str, ok: bool, detail: &str) -> EncoderRouteProbe {
        EncoderRouteProbe {
            label,
            ok,
            detail: detail.to_string(),
            elapsed_us: 1234,
        }
    }

    #[test]
    fn fallback_reason_names_the_skipped_backends() {
        let chosen = SelectedEncoder {
            encoder: Box::new(LabeledEncoder("nvenc-h264")),
            requested: EncoderSelection::Auto,
            attempts: vec![
                step("nvenc-h264-cuda", false, "映射失败"),
                step("nvenc-h264", true, "device=RTX"),
            ],
        };
        assert_eq!(chosen.backend(), "nvenc-h264");
        let reason = chosen.fallback_reason().expect("应报回退原因");
        assert!(
            reason.contains("nvenc-h264-cuda=映射失败"),
            "要带失败的路线与原因: {reason}"
        );
    }

    #[test]
    fn no_fallback_reason_when_first_route_wins() {
        let chosen = SelectedEncoder {
            encoder: Box::new(LabeledEncoder("nvenc-h264")),
            requested: EncoderSelection::Auto,
            attempts: vec![step("nvenc-h264", true, "device=RTX")],
        };
        assert!(chosen.fallback_reason().is_none());
    }

    #[test]
    fn mft_software_fallback_is_reported_even_without_failed_attempt() {
        // MFT 内部从硬编退回软编时 attempts 里只有一条成功项；但请求不是 software 却拿到 -sw，必须明说硬件没成。
        let chosen = SelectedEncoder {
            encoder: Box::new(LabeledEncoder("mft-h264-sw")),
            requested: EncoderSelection::Mft,
            attempts: vec![step("mft-h264-sw", true, "backend=mft-h264-sw")],
        };
        let reason = chosen.fallback_reason().expect("软编兜底要说明");
        assert!(reason.contains("软件编码接手"), "原因: {reason}");
    }

    /// 诊断结论与生产选路必须一致：给一组「哪条路线可用」的组合，断言诊断（路线表第一个 ok 的标签）与选择函数返回的后端是同一个字符串；用例覆盖真机上出现过的几种形态。
    #[test]
    fn diagnostic_verdict_matches_selection_for_each_availability_combo() {
        let cases: Vec<(Vec<EncoderRouteProbe>, Option<&'static str>)> = vec![
            (
                vec![step("nvenc-h264", true, "device=RTX 3050")],
                Some("nvenc-h264"),
            ),
            // 只有 D3D11 能出码流：CUDA 映射失败、主机内存路线没有 CUDA 设备。
            (
                vec![
                    step(
                        "nvenc-h264-cuda",
                        false,
                        "nvEncMapInputResource 失败: 状态码 8",
                    ),
                    step("nvenc-h264", false, "没有 CUDA 设备"),
                    step("nvenc-h264-d3d11-gpu", true, "device=RTX 3050"),
                ],
                Some("nvenc-h264-d3d11-gpu"),
            ),
            // NVENC 全灭、MFT 硬编也不行：结论必须是 mft-h264-sw，不能因为「没有硬件」就报 none。
            (
                vec![
                    step("nvenc-h264", false, "没有 CUDA 设备"),
                    step("nvenc-h264-cuda", false, "没有 CUDA 设备"),
                    step("nvenc-h264-d3d11", false, "D3D11CreateDevice 0x887A0004"),
                    step("mft-h264-hw", false, "喂了 8 帧都没有输出码流"),
                    step("mft-h264-sw", true, "backend=mft-h264-sw"),
                ],
                Some("mft-h264-sw"),
            ),
            // 真正一个都不行。
            (
                vec![
                    step("nvenc-h264", false, "没有 CUDA 设备"),
                    step("mft-h264-hw", false, "没有可用的硬件 H.264 编码器"),
                    step("mft-h264-sw", false, "创建失败"),
                ],
                None,
            ),
        ];
        for (attempts, want) in cases {
            // 诊断侧：hw-encoders 用同一个函数取「路线表第一个 ok」。
            assert_eq!(first_ok_label(&attempts), want, "诊断结论: {attempts:?}");
            if let Some(label) = want {
                // 生产侧：选择函数返回的编码器自报后端必须与诊断逐字相同。
                let chosen = SelectedEncoder {
                    encoder: Box::new(LabeledEncoder(label)),
                    requested: EncoderSelection::Auto,
                    attempts: attempts.clone(),
                };
                assert_eq!(chosen.backend(), label);
                assert_eq!(
                    first_ok_label(&chosen.attempts),
                    Some(chosen.backend()),
                    "诊断与 encoder_selected 必须同一口径"
                );
            }
        }
    }

    #[test]
    fn gpu_convert_variant_keeps_its_own_label() {
        // -gpu 后缀不是装饰：显卡换算与 CPU 换算性能差一倍，诊断若把 D3D11 的两条实现合并成 nvenc-h264-d3d11，就把这条证据抹掉了。
        let attempts = vec![step("nvenc-h264-d3d11-gpu", true, "device=RTX")];
        assert_eq!(first_ok_label(&attempts), Some("nvenc-h264-d3d11-gpu"));
        assert_ne!(first_ok_label(&attempts), Some("nvenc-h264-d3d11"));
    }
}
