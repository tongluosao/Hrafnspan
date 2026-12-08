//! DXVA 硬件 H.264 解码（D3D11 视频处理器 + GPU 表面回读）。
//!
//! mft 模块那条「硬件」分支只是 CoCreateInstance(CMSH264DecoderMFT)：微软的解码 MFT 没拿到 IMFDXGIDeviceManager 时会安静地跑在 CPU 上（4K 单帧 85–91 ms）；真硬解必须把 D3D11 设备交给解码器（MFT_MESSAGE_SET_D3D_MANAGER），让它把 NV12 直接解进显卡表面，再用 ID3D11VideoProcessor 转 BGRA、拷到 staging 纹理回读。
//!
//! 数据流：H.264 Annex-B → IMFTransform（已绑定设备管理器）→ NV12 的 ID3D11Texture2D → ID3D11VideoProcessor（NV12 → BGRA，BT.709 有限范围）→ CopyResource 到 staging 纹理 → Map 回读 → DecodedFrame(BGRA)。
//!
//! 共享纹理输出：进程级开关 `crate::set_shared_texture_output(true)` 打开后，另建一组（2 块）带 `SHARED_NTHANDLE` 的 BGRA 纹理，用视频处理器把 NV12 直接写进去并用 `IDXGIResource1::CreateSharedHandle` 导出 NT 句柄；句柄只在建槽/换分辨率时导出一次，每帧只递增 `seq`，`bgra` 老路径逐字节不变。
//!
//! 设备、管理器、解码器、视频处理器只在首帧与尺寸变化时创建（4K 建一次 D3D11 设备要几十毫秒，放进每帧会把硬解的优势全部吃掉）。

#![cfg(windows)]

use std::mem::ManuallyDrop;
use std::ptr;
use std::time::Instant;

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, RECT, TRUE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIDevice, IDXGIFactory1, IDXGIKeyedMutex, IDXGIResource1,
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE,
};
use windows::Win32::Media::MediaFoundation::{
    CMSH264DecoderMFT, CODECAPI_AVDecVideoAcceleration_H264, CODECAPI_AVLowLatencyMode, ICodecAPI,
    IMF2DBuffer, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType,
    IMFSample, IMFTransform, IMFVideoSampleAllocatorEx, MFCreateDXGIDeviceManager,
    MFCreateMediaType, MFCreateVideoSampleAllocatorEx, MFMediaType_Video, MFVideoFormat_NV12,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE,
    MF_MT_SUBTYPE,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

use crate::keyed_sync;
use crate::keyed_sync::{acquire_sync_hr, HR_S_OK, HR_WAIT_ABANDONED, HR_WAIT_TIMEOUT};
use crate::mft::convert::{self, YuvFormat};
use crate::mft::{
    annexb, begin_streaming, codecapi, enable_mft_low_latency, ensure_media_foundation,
    mt_set_guid, mt_set_u64, pack_ratio, pack_size, platform_error, sample_from_bytes,
    set_decoder_input_type, unpack_size,
};
use crate::{
    shared_texture_output_enabled, CodecError, DecodedFrame, EncoderConfig, GpuFrame,
    GpuPixelFormat, GpuSync, VideoDecoder,
};

/// 单次调用最多抽取多少轮输出，防御性上限，避免 MFT 异常导致死循环。
const MAX_OUTPUT_ROUNDS: usize = 64;
/// 单个访问单元的大小上限；超过直接判为非法码流（与 mft 模块保持一致）。
const MAX_AU_BYTES: usize = 32 * 1024 * 1024;
/// 确认硬解可用时的后端名。
const NAME_DXVA: &str = "mft-h264-dxva";
/// 解码器其实还在 CPU 上出帧时的后端名（如实标注，不让统计行说谎）。
const NAME_DXVA_CPU: &str = "mft-h264-dxva-cpu";

/// 视频处理器颜色空间位域（D3D11_VIDEO_PROCESSOR_COLOR_SPACE）：Usage(1) | RGB_Range(1) | YCbCr_Matrix(1) | YCbCr_xvYCC(1) | Nominal_Range(2)。
/// 播放用途、RGB 全范围、BT.709、YUV 有限范围 16-235 = RGB_Range=0、YCbCr_Matrix=1、Nominal_Range=1 → 0b0001_0100 = 0x14；换成 0x24（0-255）会整体压到 0.86 倍并偏亮 15 级。
const COLOR_SPACE_BT709_LIMITED: u32 = 0x14;
/// 输出颜色空间：Usage=0、RGB_Range=0（全范围 0-255）、矩阵/范围对 RGB 无意义。
const COLOR_SPACE_RGB_FULL: u32 = 0x00;

fn color_space(bitfield: u32) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: bitfield,
    }
}
/// 输入（NV12）颜色空间，HRAFNSPAN_HWDEC_STREAM_CS 可用十六进制覆盖：不同显卡驱动对颜色空间位域的解释并不一致，现场整体偏亮/偏暗就靠它校准。
fn stream_color_space() -> u32 {
    env_color_space("HRAFNSPAN_HWDEC_STREAM_CS").unwrap_or(COLOR_SPACE_BT709_LIMITED)
}

/// 输出（BGRA）颜色空间，可用环境变量 HRAFNSPAN_HWDEC_OUTPUT_CS 覆盖（十六进制）。
fn output_color_space() -> u32 {
    env_color_space("HRAFNSPAN_HWDEC_OUTPUT_CS").unwrap_or(COLOR_SPACE_RGB_FULL)
}

fn env_color_space(name: &str) -> Option<u32> {
    let raw = std::env::var(name).ok()?;
    let raw = raw.trim();
    let raw = raw.strip_prefix("0x").unwrap_or(raw);
    u32::from_str_radix(raw, 16).ok()
}

/// 分段计时开关：HRAFNSPAN_HWDEC_PROFILE=1 时把每帧各段耗时打进日志；4K 回读是整条链路唯一跨 PCIe 的拷贝，靠猜分不清「转换慢」还是「回读慢」。
fn profile_enabled() -> bool {
    static FLAG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *FLAG.get_or_init(|| {
        matches!(
            std::env::var("HRAFNSPAN_HWDEC_PROFILE").ok().as_deref(),
            Some("1") | Some("true")
        )
    })
}

/// 分段计时用的帧计数器（只用于日志限流，不参与解码逻辑）。
static PROFILE_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// D3D11 设备 + 设备管理器：硬解链路的地基。
struct GpuDevice {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    manager: IMFDXGIDeviceManager,
}

/// 在指定 DXGI 适配器上建一个带视频支持的 D3D11 设备，并造出设备管理器。三个细节缺一不可，缺了任何一个都会退化成「能出画，但 CPU 在跑」：
/// D3D11_CREATE_DEVICE_VIDEO_SUPPORT（否则解码器拒绝用该设备做 DXVA）、ID3D11Multithread::SetMultithreadProtected(TRUE)（解码器在自己的线程上访问设备，不打开会随机花屏/崩溃，MS 文档明确要求）、MFCreateDXGIDeviceManager + ResetDevice。
fn create_gpu(adapter: Option<u32>) -> Result<GpuDevice, CodecError> {
    let dxgi_adapter: Option<IDXGIAdapter> = match adapter {
        Some(index) => {
            // SAFETY: 只做只读枚举与接口转换，工厂/适配器在调用期间有效。
            let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }
                .map_err(|e| platform_error("CreateDXGIFactory1", e))?;
            let adapter = unsafe { factory.EnumAdapters1(index) }
                .map_err(|e| platform_error("EnumAdapters1", e))?;
            Some(
                adapter
                    .cast::<IDXGIAdapter>()
                    .map_err(|e| platform_error("cast IDXGIAdapter", e))?,
            )
        }
        None => None,
    };
    let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: 输出参数都是本栈帧上的 Option，特征级别数组在调用期间有效。
    unsafe {
        match &dxgi_adapter {
            // 指定适配器时必须用 D3D_DRIVER_TYPE_UNKNOWN（D3D11 的硬性要求）。
            Some(a) => D3D11CreateDevice(
                a,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ),
            None => D3D11CreateDevice(
                None::<&IDXGIAdapter>,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ),
        }
    }
    .map_err(|e| platform_error("D3D11CreateDevice(视频)", e))?;
    let device = device.ok_or_else(|| CodecError::Platform("D3D11 设备为空".into()))?;
    let context = context.ok_or_else(|| CodecError::Platform("D3D11 上下文为空".into()))?;

    // 把真正选中的适配器打进日志：笔记本双显卡时「默认适配器」可能是核显，4K 回读快不快、解码在哪块芯片上，全靠这一行判断。
    // SAFETY: 只查询设备所属的 DXGI 适配器与其描述，失败不影响后续流程。
    if let Ok(dxgi_device) = device.cast::<IDXGIDevice>() {
        if let Ok(adapter) = unsafe { dxgi_device.GetAdapter() } {
            // SAFETY: 只读适配器描述。
            if let Ok(desc) = unsafe { adapter.GetDesc() } {
                let name = String::from_utf16_lossy(&desc.Description);
                tracing::info!(
                    adapter = name.trim_end_matches('\u{0}'),
                    vendor_id = desc.VendorId,
                    luid = format!(
                        "{:08x}:{:08x}",
                        desc.AdapterLuid.HighPart, desc.AdapterLuid.LowPart
                    ),
                    dedicated_mb = desc.DedicatedVideoMemory / (1024 * 1024),
                    "DXVA: 选中的 D3D11 适配器"
                );
            }
        }
    }

    // SAFETY: 只查询上下文的多线程接口并打开保护；老驱动不支持时继续，
    // 后续硬解若因此失败会由解码器自己的错误码报出来。
    if let Ok(multithread) = context.cast::<ID3D11Multithread>() {
        // 返回值是「此前是否已打开」的状态位，这里只关心设置动作本身。
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
    }

    let mut token: u32 = 0;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    // SAFETY: 输出参数是本栈帧上的 Option，token 由系统填写。
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
        .map_err(|e| platform_error("MFCreateDXGIDeviceManager", e))?;
    let manager = manager.ok_or_else(|| CodecError::Platform("D3D11 设备管理器为空".into()))?;
    // SAFETY: device 与 manager 都由本对象持有，device 活得更久。
    unsafe { manager.ResetDevice(&device, token) }
        .map_err(|e| platform_error("ResetDevice(D3D11)", e))?;
    Ok(GpuDevice {
        device,
        context,
        manager,
    })
}

fn create_texture(
    device: &ID3D11Device,
    desc: D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, CodecError> {
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 在调用期间有效，初始数据为空（马上会被整幅写入）。
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .map_err(|e| platform_error("CreateTexture2D(BGRA)", e))?;
    texture.ok_or_else(|| CodecError::Platform("BGRA 纹理为空".into()))
}

/// NV12 → BGRA 的 GPU 转换器（一块复用的渲染目标 + 一块 staging 回读纹理）。
struct Converter {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    context: ID3D11DeviceContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    /// BGRA 渲染目标：视频处理器唯一接受的输出形态。
    output: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    /// staging 纹理：只有它能被 CPU Map 读回。
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}

impl Converter {
    fn new(gpu: &GpuDevice, width: u32, height: u32, fps: u32) -> Result<Self, CodecError> {
        if width == 0 || height == 0 {
            return Err(CodecError::Platform("视频处理器尺寸为 0".into()));
        }
        // SAFETY: 只做接口查询，设备与上下文在调用期间有效。
        let video_device: ID3D11VideoDevice = gpu
            .device
            .cast()
            .map_err(|e| platform_error("cast ID3D11VideoDevice", e))?;
        let video_context: ID3D11VideoContext = gpu
            .context
            .cast()
            .map_err(|e| platform_error("cast ID3D11VideoContext", e))?;

        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: desc 在调用期间有效，返回的是新的枚举器对象。
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }
            .map_err(|e| platform_error("CreateVideoProcessorEnumerator", e))?;

        // 先确认驱动真支持这条转换链路，否则后面每一步都只剩无意义的报错。
        // SAFETY: 只查询能力位。
        let input_caps = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }
            .map_err(|e| platform_error("CheckVideoProcessorFormat(NV12)", e))?;
        if input_caps & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 {
            return Err(CodecError::Platform(format!(
                "显卡的视频处理器不支持 NV12 输入（caps=0x{input_caps:x}）"
            )));
        }
        // SAFETY: 同上。
        let output_caps =
            unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
                .map_err(|e| platform_error("CheckVideoProcessorFormat(BGRA)", e))?;
        if output_caps & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            return Err(CodecError::Platform(format!(
                "显卡的视频处理器不支持 BGRA 输出（caps=0x{output_caps:x}）"
            )));
        }

        // SAFETY: 枚举器有效，速率转换索引 0 是驱动保证存在的默认档。
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| platform_error("CreateVideoProcessor", e))?;
        // 显式指定颜色空间：与 CPU 侧同一套 BT.709 有限范围系数，软硬解才可比。
        // SAFETY: 处理器有效；颜色空间结构是栈上值，调用期间有效。
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &color_space(stream_color_space()),
            );
            video_context
                .VideoProcessorSetOutputColorSpace(&processor, &color_space(output_color_space()));
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // 三个矩形都必须显式给足整幅：默认值在 NV12 输入上按「显示区」截断，1920x1088 的表面只写了 1080 行、底部 8 行留在创建时的 0。
            let full = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));
        }

        let sample_desc = DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        };
        let output = create_texture(
            &gpu.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample_desc,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )?;
        let staging = create_texture(
            &gpu.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample_desc,
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            },
        )?;

        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: output 是渲染目标纹理，枚举器与描述在调用期间有效。
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &output,
                &enumerator,
                &view_desc,
                Some(&mut view),
            )
        }
        .map_err(|e| platform_error("CreateVideoProcessorOutputView", e))?;
        let output_view =
            view.ok_or_else(|| CodecError::Platform("视频处理器输出视图为空".into()))?;

        Ok(Self {
            video_device,
            video_context,
            context: gpu.context.clone(),
            enumerator,
            processor,
            output,
            output_view,
            staging,
            width,
            height,
        })
    }

    /// 把一帧 NV12 转成 BGRA 并回读到系统内存（只取左上角 out_w × out_h）；视频处理器只做 1:1 像素搬运（不缩放），回读是整条链路里唯一一次跨 PCIe 的拷贝（4K 一帧 33 MB）。
    fn convert(
        &self,
        source: &ID3D11Texture2D,
        subresource: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<Vec<u8>, CodecError> {
        if out_w == 0 || out_h == 0 || out_w > self.width || out_h > self.height {
            return Err(CodecError::Platform(format!(
                "回读区域 {out_w}x{out_h} 超出转换缓冲 {}x{}",
                self.width, self.height
            )));
        }
        // 解码器每次输出的是不同表面，输入视图只能按表面重建（视图不能换资源）。
        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    // 硬解输出的表面常是纹理数组，子资源序号就是数组切片。
                    ArraySlice: subresource,
                },
            },
        };
        let t_view = Instant::now();
        let mut view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: source 是本帧的输出表面，枚举器与描述在调用期间有效。
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &in_desc,
                Some(&mut view),
            )
        }
        .map_err(|e| platform_error("CreateVideoProcessorInputView", e))?;
        let view = view.ok_or_else(|| CodecError::Platform("视频处理器输入视图为空".into()))?;

        let us_view = t_view.elapsed().as_micros();
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(view)),
            ..Default::default()
        };
        let t_blt = Instant::now();
        // SAFETY: 处理器、输出视图与输入流都是有效对象；单路输入，stream 数组长度 1。
        let blt = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // SAFETY: pInputSurface 在 windows-rs 里是 ManuallyDrop（不自动 Release），
        // 这里手工取回并释放，避免每帧泄漏一个视图引用。
        unsafe { drop(ManuallyDrop::take(&mut stream.pInputSurface)) };
        blt.map_err(|e| platform_error("VideoProcessorBlt", e))?;
        let us_blt = t_blt.elapsed().as_micros();

        let t_copy = Instant::now();
        // SAFETY: 两张纹理尺寸/格式完全相同，CopyResource 是整幅拷贝；同队列顺序执行，
        // 随后的 Map 会自然等待这次拷贝完成。
        unsafe { self.context.CopyResource(&self.staging, &self.output) };
        let us_copy = t_copy.elapsed().as_micros();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging 纹理带 CPU 读权限，Map/Unmap 成对。
        unsafe {
            self.context
                .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| platform_error("Map(回读)", e))?;
        // Map 内部要等 GPU 队列把 CopyResource 做完，所以这一段才是真正的「等回读」。
        let us_map = t_copy.elapsed().as_micros();

        let t_rows = Instant::now();
        let row_bytes = out_w as usize * 4;
        let total = row_bytes * out_h as usize;
        // 未初始化缓冲：4K 一帧 33 MB，vec![0u8; n] 的 memset 本身就要 1~2 ms。
        let mut raw: Vec<core::mem::MaybeUninit<u8>> = Vec::with_capacity(total);
        // SAFETY: MaybeUninit<u8> 允许未初始化，设置长度不会产生非法值；
        // 下面的拷贝会写满整块内存之后才转成 Vec<u8>。
        unsafe { raw.set_len(total) };
        // SAFETY: Map 成功时 pData 指向 height 行、每行 RowPitch 字节的有效内存；
        // 目标缓冲长度正好是 out_h 行 × row_bytes（上面已校验不越界）。
        unsafe {
            let src = mapped.pData as *const u8;
            let dst = raw.as_mut_ptr() as *mut u8;
            for y in 0..out_h as usize {
                ptr::copy_nonoverlapping(
                    src.add(y * mapped.RowPitch as usize),
                    dst.add(y * row_bytes),
                    row_bytes,
                );
            }
        }
        let us_rows = t_rows.elapsed().as_micros();
        // SAFETY: 与上面的 Map 成对。
        unsafe { self.context.Unmap(&self.staging, 0) };
        // 诊断：再 Map 一次——第一次 Map 的耗时里混着「等 GPU 解完这帧」的时间，数据已在系统内存时第二次 Map 几乎不花时间，两者之差就是 GPU 等待。
        let mut second_us = 0u128;
        if profile_enabled() {
            let t = Instant::now();
            let mut again = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: 同上，Map/Unmap 成对。
            let mapped = unsafe {
                self.context
                    .Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut again))
            };
            second_us = t.elapsed().as_micros();
            if mapped.is_ok() {
                // SAFETY: 与上面的 Map 成对。
                unsafe { self.context.Unmap(&self.staging, 0) };
            }
        }
        if profile_enabled() {
            let index = PROFILE_FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // 每 20 帧打一次够看清稳态又不刷屏；用 eprintln 是因为 cargo test 里没有 tracing 订阅者，只有 stderr 一定会到终端。
            if index < 6 || index.is_multiple_of(20) {
                eprintln!(
                    "DXVA 分段耗时 convert 帧 {index} ({out_w}x{out_h}): 建视图 {us_view} us, 转换 Blt {us_blt} us, 拷到 staging {us_copy} us, Map 回读 {us_map} us（其中纯传输约 {} us）, 逐行拷贝 {us_rows} us, 合计 {} us",
                    us_map.saturating_sub(second_us),
                    t_view.elapsed().as_micros()
                );
            }
        }
        // SAFETY: Vec<MaybeUninit<u8>> 与 Vec<u8> 布局相同，且整块内存已写满。
        Ok(unsafe { std::mem::transmute::<Vec<core::mem::MaybeUninit<u8>>, Vec<u8>>(raw) })
    }
}

/// 共享纹理输出的槽数：2 块够用（外壳渲染线程采一次，下一帧才会覆盖同一块）；4K 一块 33 MB，为那一点余量多占 33 MB 显存不值。
const SHARED_SLOTS: usize = 2;

/// 同步统计日志的间隔（帧）。300 帧 ≈ 10 秒（30 fps），够看稳态又不刷屏。
const SYNC_LOG_EVERY: u64 = 300;

/// 一块共享 BGRA 纹理、它的视频处理器输出视图和导出给外部的 NT 句柄。
struct SharedSlot {
    texture: ID3D11Texture2D,
    /// 直接以共享纹理为输出时才有；走中转拷贝路径时为 None。
    view: Option<ID3D11VideoProcessorOutputView>,
    handle: HANDLE,
    /// 这块槽的 keyed mutex。None = 建纹理时就降级了（没有锁，只有 seq 门）。
    mutex: Option<IDXGIKeyedMutex>,
}

/// 解码器侧的共享纹理输出：GPU 内把 NV12 转进共享 BGRA 纹理并导出 NT 句柄；与 `Converter` 的差别只在输出落到哪（这里句柄只在建槽时导出一次，每帧只更新 `seq`）。
/// 颜色空间刻意复用同一组 `stream_color_space()` / `output_color_space()`——系数一旦不同，开关两路的颜色就会对不上；CPU 参考帧也走同一颗视频处理器时两者逐字节一致（MAE 0），残差只来自显卡对 4:2:0 的双线性上采样。
struct SharedOutput {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    context: ID3D11DeviceContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    slots: Vec<SharedSlot>,
    /// 驱动不接受共享纹理当输出视图时的中转 RT（Blt 目标）。
    intermediate: Option<ID3D11Texture2D>,
    intermediate_view: Option<ID3D11VideoProcessorOutputView>,
    width: u32,
    height: u32,
    /// 解码表面的编码尺寸（宏块对齐），只进视频处理器输入侧描述。
    in_width: u32,
    in_height: u32,
    /// 下一个要写的槽（轮转）。
    next: usize,
    /// 已产出的共享帧序号，从 1 开始递增。
    seq: u64,
    // 全部槽是否都带 keyed mutex：要么全加锁，要么全降级——半套协议比不加锁更危险（消费端会按状态行去 Acquire 一块没有锁的纹理）。
    keyed: bool,
    /// 加锁/超时/降级/每帧耗时的计数（日志按帧数限流）。
    stats: keyed_sync::SyncCounters,
}

/// 建一组环形共享纹理槽：keyed = true 时每槽带 SHARED_KEYEDMUTEX | SHARED_NTHANDLE 并取出 IDXGIKeyedMutex（keyed mutex 与 SHARED 互斥，Windows 8 起）。
/// keyed = false 用 SHARED | SHARED_NTHANDLE、只有 seq 门；只要有一块槽没拿到锁，就整组重建为无锁版本。
fn build_shared_slots(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    keyed: bool,
) -> Result<Vec<SharedSlot>, CodecError> {
    let sample_desc = DXGI_SAMPLE_DESC {
        Count: 1,
        Quality: 0,
    };
    // 纹理必须是 RENDER_TARGET（视频处理器输出视图的硬性要求），同时带 SHADER_RESOURCE：消费端（Qt 场景图）要在这块纹理上建 SRV 采样，少了这一位外壳只能黑屏。
    let misc = if keyed {
        (D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32
    } else {
        (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32
    };
    let mut slots = Vec::with_capacity(SHARED_SLOTS);
    for index in 0..SHARED_SLOTS {
        let texture = create_texture(
            device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: sample_desc,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: misc,
            },
        )
        .map_err(|e| CodecError::Platform(format!("共享纹理槽 {index} 创建失败: {e}")))?;
        let mutex = if keyed {
            let what = format!("cast IDXGIKeyedMutex(共享输出槽 {index})");
            Some(
                texture
                    .cast::<IDXGIKeyedMutex>()
                    .map_err(|e| platform_error(&what, e))?,
            )
        } else {
            None
        };
        let handle = export_shared_handle(&texture)?;
        tracing::info!(
            event = "gpu_zerocopy_producer",
            slot = index,
            width,
            height,
            keyed,
            handle = format!("0x{:x}", handle.0 as usize),
            "DXVA: 共享 BGRA 纹理已创建并导出 NT 句柄"
        );
        slots.push(SharedSlot {
            texture,
            view: None,
            handle,
            mutex,
        });
    }
    Ok(slots)
}

impl SharedOutput {
    /// 按目标尺寸建环形共享纹理；`fps` 只进视频处理器内容描述（本路径不做速率转换），是否带 keyed mutex 由 `HRAFNSPAN_GPU_KEYED_MUTEX` 决定（默认开、0 强制关）。
    #[cfg(test)]
    fn new(gpu: &GpuDevice, width: u32, height: u32, fps: u32) -> Result<Self, CodecError> {
        Self::new_with_keyed(gpu, width, height, fps, keyed_sync::keyed_mutex_enabled())
    }

    /// 显式指定是否尝试 keyed mutex；`keyed_requested = false` 是验收用的关闭档，也是环境变量强制关闭时走的同一条路径（建无锁纹理、状态行报 sync="seq"）。
    #[cfg(test)]
    fn new_with_keyed(
        gpu: &GpuDevice,
        width: u32,
        height: u32,
        fps: u32,
        keyed_requested: bool,
    ) -> Result<Self, CodecError> {
        Self::new_cropped(gpu, (width, height), (width, height), fps, keyed_requested)
    }

    /// `input` 是解码表面的编码尺寸（宏块 16 对齐：1080→1088、900→912），`output` 是真正要显示的尺寸；两者不等时视频处理器只做一次 1:1 裁切（源矩形取左上角 output 大小），于是共享纹理尺寸等于状态行报出去的画面尺寸。
    fn new_cropped(
        gpu: &GpuDevice,
        input: (u32, u32),
        output: (u32, u32),
        fps: u32,
        keyed_requested: bool,
    ) -> Result<Self, CodecError> {
        let (in_w, in_h) = input;
        let (width, height) = output;
        if width == 0 || height == 0 {
            return Err(CodecError::Platform("共享纹理尺寸为 0".into()));
        }
        if in_w < width || in_h < height {
            return Err(CodecError::Platform(format!(
                "共享纹理输入 {in_w}x{in_h} 小于输出 {width}x{height}"
            )));
        }
        // SAFETY: 只做接口查询，设备与上下文在调用期间有效。
        let video_device: ID3D11VideoDevice = gpu
            .device
            .cast()
            .map_err(|e| platform_error("cast ID3D11VideoDevice(共享输出)", e))?;
        let video_context: ID3D11VideoContext = gpu
            .context
            .cast()
            .map_err(|e| platform_error("cast ID3D11VideoContext(共享输出)", e))?;

        let rate = DXGI_RATIONAL {
            Numerator: fps.max(1),
            Denominator: 1,
        };
        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: rate,
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: desc 在调用期间有效，返回新的枚举器对象。
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }
            .map_err(|e| platform_error("CreateVideoProcessorEnumerator(共享输出)", e))?;
        // SAFETY: 只查询能力位。
        let input_caps = unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_NV12) }
            .map_err(|e| platform_error("CheckVideoProcessorFormat(NV12,共享输出)", e))?;
        if input_caps & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32 == 0 {
            return Err(CodecError::Platform(format!(
                "显卡的视频处理器不支持 NV12 输入（共享输出 caps=0x{input_caps:x}）"
            )));
        }
        // SAFETY: 同上。
        let output_caps =
            unsafe { enumerator.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
                .map_err(|e| platform_error("CheckVideoProcessorFormat(BGRA,共享输出)", e))?;
        if output_caps & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32 == 0 {
            return Err(CodecError::Platform(format!(
                "显卡的视频处理器不支持 BGRA 输出（共享输出 caps=0x{output_caps:x}）"
            )));
        }
        // SAFETY: 枚举器有效，速率转换索引 0 是驱动保证存在的默认档。
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| platform_error("CreateVideoProcessor(共享输出)", e))?;
        // 与 Converter 完全相同的颜色空间与几何：源/目标/输出矩形都取可见区，不做缩放（视频处理器只做 1:1 搬运）。
        // SAFETY: 处理器有效；颜色空间与矩形都是栈上值，调用期间有效。
        unsafe {
            video_context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &color_space(stream_color_space()),
            );
            video_context
                .VideoProcessorSetOutputColorSpace(&processor, &color_space(output_color_space()));
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            let full = RECT {
                left: 0,
                top: 0,
                right: width as i32,
                bottom: height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&full));
        }

        let sample_desc = DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        };

        // 强制关闭（环境变量）时不再白试一次：直接建无锁纹理，状态行报 "seq"；打开时先按带锁建，任何一步失败就整组退回无锁。
        let (mut slots, keyed) = if !keyed_requested {
            tracing::warn!(
                event = "gpu_zerocopy_sync",
                mode = "seq",
                env = keyed_sync::ENV_KEYED_MUTEX,
                "keyed mutex 被环境变量强制关闭，共享纹理使用无锁纹理（seq 门，仅用于对比验证）"
            );
            let slots = build_shared_slots(&gpu.device, width, height, false).map_err(|e| {
                CodecError::Platform(format!("共享纹理槽创建失败（强制无锁档）: {e}"))
            })?;
            (slots, false)
        } else {
            match build_shared_slots(&gpu.device, width, height, true) {
                Ok(slots) => (slots, true),
                Err(err) => {
                    tracing::warn!(
                        event = "gpu_zerocopy_sync",
                        mode = "seq",
                        error = %err,
                        "共享纹理 keyed mutex 建立失败，降级为 seq 门（本会话不再尝试加锁）"
                    );
                    let slots =
                        build_shared_slots(&gpu.device, width, height, false).map_err(|e| {
                            CodecError::Platform(format!("共享纹理槽创建失败（降级后仍失败）: {e}"))
                        })?;
                    (slots, false)
                }
            }
        };

        // 首选「共享纹理直接当视频处理器输出」少一次显存拷贝；有的驱动/OS 组合会拒绝（输出视图要求专属资源），失败就整体退回「普通 RT 输出 + CopyResource」，仍然只走 GPU、不碰 CPU。
        let mut direct = true;
        for slot in &mut slots {
            match create_output_view(&video_device, &slot.texture, &enumerator) {
                Ok(view) => slot.view = Some(view),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "共享纹理不能直接作为视频处理器输出，改用显存内中转拷贝"
                    );
                    direct = false;
                    break;
                }
            }
        }
        let (intermediate, intermediate_view) = if direct {
            (None, None)
        } else {
            for slot in &mut slots {
                slot.view = None;
            }
            let rt = create_texture(
                &gpu.device,
                D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: sample_desc,
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                },
            )
            .map_err(|e| CodecError::Platform(format!("中转 RT 创建失败: {e}")))?;
            let view = create_output_view(&video_device, &rt, &enumerator)?;
            (Some(rt), Some(view))
        };

        tracing::info!(
            event = "gpu_zerocopy_producer",
            width,
            height,
            slots = slots.len(),
            direct_output_view = direct,
            sync = if keyed { "keyed-mutex" } else { "seq" },
            "DXVA: 共享纹理输出已就绪（GPU 内 NV12→BGRA，句柄只导出这一次）"
        );
        Ok(Self {
            video_device,
            video_context,
            context: gpu.context.clone(),
            enumerator,
            processor,
            slots,
            intermediate,
            intermediate_view,
            width,
            height,
            in_width: in_w,
            in_height: in_h,
            next: 0,
            seq: 0,
            keyed,
            stats: keyed_sync::SyncCounters::default(),
        })
    }

    /// 把本帧 NV12 表面写进下一块共享纹理，返回给外部的句柄描述。
    fn blt(
        &mut self,
        source: &ID3D11Texture2D,
        subresource: u32,
    ) -> Result<Option<GpuFrame>, CodecError> {
        let trace = std::env::var_os("HRAFNSPAN_GPU_TRACE").is_some();
        let trace_mark = self.seq;
        let Some((index, locked)) = self.claim_slot() else {
            if trace && trace_mark < 40 {
                tracing::info!(
                    event = "gpu_zerocopy_blt",
                    seq = trace_mark,
                    "本帧两块槽都没拿到，跳过共享纹理"
                );
            }
            // 两块槽都还在消费端手里：这一帧不写（写别人正在采样的纹理会被 D3D11 判 E_INVALIDARG，那正是要消除的撕裂窗口），上层把 None 当成「本帧没有共享纹理」照常走共享内存呈现。
            return Ok(None);
        };
        let result = self.blt_locked(source, subresource, index);
        // 无论成功失败都必须把锁交还：持锁返回 Err 会让消费端永远等不到这块槽。
        if locked {
            self.release_slot(index);
        }
        result?;
        if trace && trace_mark < 40 {
            tracing::info!(
                event = "gpu_zerocopy_blt",
                seq = trace_mark,
                slot = index,
                locked = locked,
                handle = format!("0x{:x}", self.slots[index].handle.0 as usize),
                "本帧写入共享纹理槽"
            );
        }
        self.seq = self.seq.saturating_add(1);
        self.stats.record_frame();
        if self.stats.should_log(SYNC_LOG_EVERY) {
            tracing::info!(
                event = "gpu_zerocopy_sync",
                mode = if self.keyed { "keyed-mutex" } else { "seq" },
                frames = self.stats.frames,
                locked = self.stats.locked_frames,
                timeouts = self.stats.timeouts,
                degraded = self.stats.degraded_frames,
                release_failures = self.stats.release_failures,
                acquire_avg_us = self.stats.acquire_avg_us(),
                release_avg_us = self.stats.release_avg_us(),
                "共享纹理同步统计（每帧加锁开销）"
            );
        }
        Ok(Some(GpuFrame {
            handle: self.slots[index].handle.0 as usize as u64,
            width: self.width,
            height: self.height,
            format: GpuPixelFormat::Bgra8,
            seq: self.seq,
            sync: if self.keyed {
                GpuSync::KeyedMutex {
                    key: keyed_sync::CONSUMER_KEY,
                }
            } else {
                GpuSync::SeqOnly
            },
        }))
    }

    /// blt 的纯 GPU 部分：按已经选定的槽写入。锁的获取/释放由调用方负责，
    /// 这样任何一步出错都能走同一条释放路径，不会把锁带走。
    fn blt_locked(
        &mut self,
        source: &ID3D11Texture2D,
        subresource: u32,
        index: usize,
    ) -> Result<(), CodecError> {
        // 解码器每次输出的是不同表面，输入视图只能按表面重建（视图不能换资源）。
        let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: subresource,
                },
            },
        };
        let mut view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: source 是本帧输出表面，枚举器与描述在调用期间有效。
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &in_desc,
                Some(&mut view),
            )
        }
        .map_err(|e| platform_error("CreateVideoProcessorInputView(共享输出)", e))?;
        let input = view.ok_or_else(|| CodecError::Platform("共享输出输入视图为空".into()))?;

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(input)),
            ..Default::default()
        };
        let blt = match (&self.intermediate_view, &self.slots[index].view) {
            (Some(view), _) => unsafe {
                self.video_context.VideoProcessorBlt(
                    &self.processor,
                    view,
                    0,
                    std::slice::from_ref(&stream),
                )
            },
            (None, Some(view)) => unsafe {
                self.video_context.VideoProcessorBlt(
                    &self.processor,
                    view,
                    0,
                    std::slice::from_ref(&stream),
                )
            },
            (None, None) => {
                // SAFETY: 与其它分支一致，先取回输入视图引用再报错，避免泄漏。
                unsafe { drop(ManuallyDrop::take(&mut stream.pInputSurface)) };
                return Err(CodecError::Platform("共享输出视图缺失".into()));
            }
        };
        // SAFETY: pInputSurface 在 windows-rs 里是 ManuallyDrop，这里手工释放，
        // 避免每帧泄漏一个输入视图引用。
        unsafe { drop(ManuallyDrop::take(&mut stream.pInputSurface)) };
        blt.map_err(|e| platform_error("VideoProcessorBlt(共享输出)", e))?;

        if let Some(rt) = &self.intermediate {
            // SAFETY: 中转 RT 与共享纹理尺寸/格式完全相同，CopyResource 是整幅拷贝。
            unsafe { self.context.CopyResource(&self.slots[index].texture, rt) };
        }
        // 立刻把命令推给 GPU：外壳按 seq 取帧时句柄里必须已经是这一帧的内容，否则会采到上一帧、画面永远慢一帧。
        // SAFETY: 上下文有效，Flush 只提交已排队的命令。
        unsafe { self.context.Flush() };
        Ok(())
    }

    /// 选一块槽并拿到它的写锁：返回 (槽序号, 是否真的持有锁)。顺序：非阻塞试首选 → 非阻塞试另一块 → 在首选上按预算等。
    /// 都拿不到就返回 None（本帧不写）：写一块正在被消费端采样的槽会被 D3D11 判 E_INVALIDARG（0x80070057 会让整会话回退）；跳过一帧只损失这一帧的零拷贝，解码不会停。
    fn claim_slot(&mut self) -> Option<(usize, bool)> {
        let slots = self.slots.len();
        let preferred = self.next % slots;
        // 轮转按帧推进，不因为这次落到别的槽就打乱节奏。
        self.next = (preferred + 1) % slots;
        if !self.keyed {
            return Some((preferred, false));
        }
        // 连续超时后预算降到 0：只试不等，避免消费端不在时每帧白等 50 ms。
        let budget = keyed_sync::acquire_timeout_ms(self.stats.consecutive_timeouts);
        let candidates = [preferred, keyed_sync::alternate(preferred, slots)];
        for &candidate in &candidates {
            if candidate < slots && self.try_lock(candidate, 0) {
                return Some((candidate, true));
            }
        }
        if budget > 0 && self.try_lock(preferred, budget) {
            return Some((preferred, true));
        }
        self.stats.record_timeout();
        if self.stats.timeouts <= 3 || self.stats.timeouts.is_multiple_of(300) {
            tracing::warn!(
                event = "gpu_zerocopy_sync",
                slot = preferred,
                consecutive = self.stats.consecutive_timeouts,
                timeouts = self.stats.timeouts,
                "消费端未交还共享纹理槽，本帧跳过共享纹理（走共享内存，绝不覆盖正在采样的槽）"
            );
        }
        None
    }

    /// 在指定槽上尝试 AcquireSync；成功则记耗时并返回 true。
    fn try_lock(&mut self, index: usize, timeout_ms: u32) -> bool {
        // clone 只是加一次 COM 引用计数：让后面能改 self.stats 而不与 slots 借用冲突。
        let Some(mutex) = self.slots[index].mutex.clone() else {
            return false;
        };
        let started = Instant::now();
        let hr = acquire_sync_hr(&mutex, keyed_sync::PRODUCER_KEY, timeout_ms);
        let elapsed = started.elapsed().as_micros();
        match hr {
            HR_S_OK => {
                self.stats.record_lock(elapsed);
                true
            }
            HR_WAIT_ABANDONED => {
                // 上一个持有者（消费端进程）异常退出：内核把所有权交给我们。
                // 这一帧会整幅重写，内容不可信但不会被采样到半新半旧，继续写。
                tracing::warn!(
                    event = "gpu_zerocopy_sync",
                    slot = index,
                    "共享纹理锁被遗弃（消费端异常退出），本帧继续写入"
                );
                self.stats.record_lock(elapsed);
                true
            }
            HR_WAIT_TIMEOUT => false,
            other => {
                tracing::warn!(
                    event = "gpu_zerocopy_sync",
                    slot = index,
                    hr = format!("0x{other:08x}"),
                    "AcquireSync 失败，本槽本帧不加锁"
                );
                false
            }
        }
    }

    /// 解锁（ReleaseSync(CONSUMER_KEY=0)：二元互斥，不是交还所有权）。
    fn release_slot(&mut self, index: usize) {
        let Some(mutex) = self.slots[index].mutex.clone() else {
            return;
        };
        let started = Instant::now();
        // SAFETY: mutex 属于本槽的共享纹理，且本帧刚刚由 try_lock 获取。
        let ok = unsafe { mutex.ReleaseSync(keyed_sync::CONSUMER_KEY) }.is_ok();
        self.stats.record_release(started.elapsed().as_micros(), ok);
        if !ok {
            tracing::warn!(
                event = "gpu_zerocopy_sync",
                slot = index,
                "ReleaseSync 失败（key 环可能已被破坏，消费端会一直拿不到锁）"
            );
        }
    }
}

impl Drop for SharedOutput {
    fn drop(&mut self) {
        // 句柄是内核对象，纹理引用计数不会替我们关它；尺寸变化/退出时必须显式关。
        for slot in &mut self.slots {
            if !slot.handle.0.is_null() {
                // SAFETY: 句柄由 CreateSharedHandle 分配且只在本结构里持有。
                unsafe {
                    let _ = CloseHandle(slot.handle);
                }
                slot.handle = HANDLE::default();
            }
        }
    }
}

/// 从共享纹理导出 NT 句柄（读写权限，跨进程可 DuplicateHandle）。
fn export_shared_handle(texture: &ID3D11Texture2D) -> Result<HANDLE, CodecError> {
    let resource = texture
        .cast::<IDXGIResource1>()
        .map_err(|e| platform_error("cast IDXGIResource1(共享输出)", e))?;
    // SAFETY: 共享句柄由系统分配；access 与实际用法一致（读+写）。
    unsafe {
        resource.CreateSharedHandle(
            None,
            DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
            None,
        )
    }
    .map_err(|e| platform_error("CreateSharedHandle(共享输出)", e))
}

/// 给一块 BGRA 纹理建视频处理器输出视图。
fn create_output_view(
    video_device: &ID3D11VideoDevice,
    texture: &ID3D11Texture2D,
    enumerator: &ID3D11VideoProcessorEnumerator,
) -> Result<ID3D11VideoProcessorOutputView, CodecError> {
    let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut view: Option<ID3D11VideoProcessorOutputView> = None;
    // SAFETY: 纹理是渲染目标，枚举器与描述在调用期间有效。
    unsafe {
        video_device.CreateVideoProcessorOutputView(
            texture,
            enumerator,
            &view_desc,
            Some(&mut view),
        )
    }
    .map_err(|e| platform_error("CreateVideoProcessorOutputView(共享输出)", e))?;
    view.ok_or_else(|| CodecError::Platform("共享输出视图为空".into()))
}

/// NV12 直接回读用的 staging 纹理：视频处理器那条路是「GPU 把 NV12 转成 BGRA（33 MB）再 33 MB 跨 PCIe 回读」，4K Map 就要等 14–40 ms；这里换成解码表面 → NV12 staging（12.4 MB，1:1 无颜色转换）→ Map → CPU 多线程转 BGRA，PCIe 上少搬 2.7 倍字节。
struct Nv12Readback {
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}

impl Nv12Readback {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, CodecError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: desc 在调用期间有效，没有初始数据；staging 纹理只用于回读。
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| platform_error("CreateTexture2D(NV12 回读)", e))?;
        let staging = texture.ok_or_else(|| CodecError::Platform("NV12 回读纹理为空".into()))?;
        Ok(Self {
            staging,
            width,
            height,
        })
    }
}

/// 是否走「NV12 直接回读 + CPU 转换」；默认开，`HRAFNSPAN_HWDEC_READBACK=bgra` 强制回到视频处理器老路，用于 A/B 对比（改前改后的 p95 必须能复现）。
fn nv12_readback_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| match std::env::var("HRAFNSPAN_HWDEC_READBACK") {
        Ok(value) => !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "bgra" | "off" | "0" | "false"
        ),
        Err(_) => true,
    })
}

/// 解码输出类型的协商结果。
struct OutputFormat {
    media_type: IMFMediaType,
    format: YuvFormat,
    coded: (u32, u32),
    visible: (u32, u32),
}

fn is_nv12(mt: &IMFMediaType) -> bool {
    // SAFETY: 只读 subtype 属性。
    matches!(unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }, Ok(subtype) if subtype == MFVideoFormat_NV12)
}

/// 把「可见区」收紧到调用方要求的显示尺寸：微软的 H.264 解码 MFT 在 1080p（1080 不是 16 的倍数）上既不报 `MF_MT_MINIMUM_DISPLAY_APERTURE`，又把可见尺寸报成编码尺寸（1088）。
/// 不收紧的话下游拿到的帧尺寸比会话显示尺寸多 8 行，client 的 `crop_decoded` 会判定几何不再对应并丢弃解码器导出的 GPU 句柄（720p/2160p 因尺寸恰好相等而正常）。
fn clamp_visible(visible: (u32, u32), coded: (u32, u32), want: (u32, u32)) -> (u32, u32) {
    let (w, h) = want;
    if w == 0 || h == 0 {
        return visible;
    }
    // 只在「确实存在编码填充」且要求值落在可见区内时收紧。要求值更大说明配置与
    // 码流不一致，此时保留解码器自己报的尺寸更安全。
    if (w < coded.0 || h < coded.1) && w <= visible.0 && h <= visible.1 {
        return (w, h);
    }
    visible
}

/// 协商解码器输出：首选 NV12，失败时退回到驱动给出的可用 NV12 类型；硬件解码只出 NV12（10bit 流给 P010，这里不支持，会明确报错），枚举失败就等于这条硬解链路不可用，不静默降级。
fn negotiate_output(
    transform: &IMFTransform,
    cfg: &EncoderConfig,
) -> Result<OutputFormat, CodecError> {
    // SAFETY: 新建空媒体类型并设置属性。
    let preferred =
        unsafe { MFCreateMediaType() }.map_err(|e| platform_error("MFCreateMediaType", e))?;
    mt_set_guid(&preferred, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt_set_guid(&preferred, &MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    mt_set_u64(
        &preferred,
        &MF_MT_FRAME_SIZE,
        pack_size(cfg.width, cfg.height),
    )?;
    mt_set_u64(
        &preferred,
        &MF_MT_FRAME_RATE,
        pack_ratio(u32::from(cfg.fps.max(1)), 1),
    )?;

    let chosen = match unsafe { transform.SetOutputType(0, &preferred, 0) } {
        Ok(()) => preferred,
        Err(err) => {
            tracing::debug!(error = %err, "解码器不接受首选 NV12 输出，改为枚举可用类型");
            let mut found: Option<IMFMediaType> = None;
            let mut index = 0u32;
            loop {
                // SAFETY: index 递增，返回错误即结束枚举。
                let available = match unsafe { transform.GetOutputAvailableType(0, index) } {
                    Ok(available) => available,
                    Err(_) => break,
                };
                index += 1;
                if !is_nv12(&available) {
                    continue;
                }
                // SAFETY: 只设置输出类型，尚未开始解码。
                if unsafe { transform.SetOutputType(0, &available, 0) }.is_ok() {
                    found = Some(available);
                    break;
                }
            }
            found.ok_or_else(|| {
                CodecError::Platform(
                    "DXVA 解码器没有可用的 NV12 输出类型（硬件解码只支持 NV12）".into(),
                )
            })?
        }
    };

    // SAFETY: 只读所选输出类型的属性。
    let subtype = unsafe { chosen.GetGUID(&MF_MT_SUBTYPE) }
        .map_err(|e| platform_error("GetGUID(解码输出 subtype)", e))?;
    let format = YuvFormat::from_subtype(&subtype)
        .ok_or_else(|| CodecError::Platform("解码输出颜色空间不受支持".into()))?;
    let coded = match unsafe { chosen.GetUINT64(&MF_MT_FRAME_SIZE) } {
        Ok(size) => unpack_size(size),
        Err(_) => (cfg.width, cfg.height),
    };
    if coded.0 == 0 || coded.1 == 0 {
        return Err(CodecError::Platform("解码输出尺寸为 0".into()));
    }
    let mut visible = coded;
    // 硬解常把高度补到宏块边界，真实显示尺寸只在裁剪信息里。
    if let Ok(size) = unsafe { chosen.GetUINT64(&MF_MT_MINIMUM_DISPLAY_APERTURE) } {
        let (right, bottom) = unpack_size(size);
        if right > 0 && bottom > 0 && right <= coded.0 && bottom <= coded.1 {
            visible = (right, bottom);
        }
    }
    // 解码器报的可见区在 1080p 上等于编码尺寸（1088），以会话配置为准。
    visible = clamp_visible(visible, coded, (cfg.width, cfg.height));
    tracing::debug!(
        format = format.name(),
        coded_width = coded.0,
        coded_height = coded.1,
        visible_width = visible.0,
        visible_height = visible.1,
        "DXVA 解码输出已协商"
    );
    Ok(OutputFormat {
        media_type: chosen,
        format,
        coded,
        visible,
    })
}

/// 造一个 DirectX 采样分配器：解码器不自己分配输出样例时必须由调用方提供
/// （样例背后的表面同样是 GPU 表面，所以要走 IMFVideoSampleAllocatorEx）。
fn create_allocator(
    manager: &IMFDXGIDeviceManager,
    media_type: &IMFMediaType,
) -> Result<IMFVideoSampleAllocatorEx, CodecError> {
    let mut raw: *mut core::ffi::c_void = ptr::null_mut();
    // SAFETY: 输出参数是本栈帧上的裸指针；成功后 raw 是有效的 COM 接口指针。
    unsafe { MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw) }
        .map_err(|e| platform_error("MFCreateVideoSampleAllocatorEx", e))?;
    if raw.is_null() {
        return Err(CodecError::Platform("视频采样分配器为空".into()));
    }
    // SAFETY: raw 是 MFCreateVideoSampleAllocatorEx 新建并交给我们的引用，接管所有权。
    let allocator: IMFVideoSampleAllocatorEx = unsafe { Interface::from_raw(raw) };
    // SAFETY: manager 由调用方持有且活得更久；媒体类型是有效对象。
    unsafe { allocator.SetDirectXManager(manager) }
        .map_err(|e| platform_error("SetDirectXManager(采样分配器)", e))?;
    unsafe { allocator.InitializeSampleAllocatorEx(2, 8, None::<&IMFAttributes>, media_type) }
        .map_err(|e| platform_error("InitializeSampleAllocatorEx", e))?;
    Ok(allocator)
}

/// DXVA 硬件 H.264 解码器。
///
/// 与 mft::MftH264Decoder 的接口完全一致（同一个 VideoDecoder trait），
/// 区别只在于解码与颜色转换都发生在显卡上。
pub struct DxvaH264Decoder {
    // 设备必须比所有派生对象活得久：纹理/视图都是设备创建的对象。
    gpu: GpuDevice,
    transform: IMFTransform,
    /// 当前输出媒体类型：采样分配器要用它重新初始化。
    media_type: IMFMediaType,
    allocator: Option<IMFVideoSampleAllocatorEx>,
    converter: Converter,
    format: YuvFormat,
    provides_samples: bool,
    coded: (u32, u32),
    visible: (u32, u32),
    /// 已送入解码器的时间戳计数。
    next_pts: i64,
    /// 严格模式（用户显式要求硬件）：解码器没走 GPU 表面时直接报错。
    strict: bool,
    /// 实际后端名；确认退化后会改成 NAME_DXVA_CPU。
    backend: &'static str,
    /// 是否已经确认过「解码器给的是 GPU 表面」（只判定一次，不逐帧查询）。
    gpu_checked: bool,
    /// 已解码帧数，用于日志与诊断。
    frames: u64,
    /// NV12 直接回读的 staging 缓冲（尺寸变化时重建；None 表示还没用过）。
    nv12: Option<Nv12Readback>,
    /// NV12 回读失败过一次：之后固定走视频处理器，不逐帧重试刷日志。
    nv12_failed: bool,
    /// 共享纹理输出（只在 `shared_texture_output_enabled()` 打开时才有值）。
    gpu_out: Option<SharedOutput>,
    /// 共享纹理输出失败过一次：之后固定只走 CPU 路径，不逐帧重试刷日志。
    gpu_out_failed: bool,
    /// 会话要求的显示尺寸（= EncoderConfig 的宽高）。解码器报的可见区在 1080p
    /// 这类非 16 对齐尺寸上不可靠（报 1088），换流时也要按它收紧。
    display: (u32, u32),
}

impl DxvaH264Decoder {
    /// 创建 DXVA 解码器。strict 为 true 表示用户显式要求硬件解码，
    /// 任何一步失败都必须报错，不允许悄悄退化成 CPU。
    pub fn new(cfg: EncoderConfig, strict: bool) -> Result<Self, CodecError> {
        ensure_media_foundation()?;
        if cfg.width == 0 || cfg.height == 0 {
            return Err(CodecError::InvalidConfig("宽高不能为 0".into()));
        }
        // 笔记本双显卡：默认适配器是核显还是独显由驱动决定，而 4K 回读要跨 PCIe；HRAFNSPAN_HWDEC_ADAPTER=序号 可以强制指定，序号与 DXGI 适配器列表一致。
        let adapter = std::env::var("HRAFNSPAN_HWDEC_ADAPTER")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok());
        let gpu = create_gpu(adapter)?;
        let luid = crate::mft::d3d11::device_luid(&gpu.device);
        tracing::debug!(
            adapter = luid
                .map(|l| crate::mft::d3d11::luid_string(&l))
                .unwrap_or_default(),
            "DXVA: D3D11 设备已就绪"
        );

        // SAFETY: CLSID 为系统注册的微软 H.264 解码器。
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| platform_error("CoCreateInstance(CMSH264DecoderMFT)", e))?;

        // 顺序很重要：设备管理器必须在设置媒体类型之前交出去；类型定好之后多数硬件 MFT 会拒绝再换设备，表现是「配置全成功、ProcessOutput 灾难性故障」。
        // SAFETY: manager 由 gpu 持有，调用期间有效；MFT 只借用它。
        let attached = unsafe {
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager.as_raw() as usize)
        };
        if let Err(err) = attached {
            return Err(CodecError::Platform(format!(
                "MFT_MESSAGE_SET_D3D_MANAGER 失败（解码器不接受 D3D11 设备管理器）: {err}"
            )));
        }

        // 低延迟：解码器默认会缓存多帧做重排，不打开要等十几帧才出第一帧。
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            if let Err(err) = codecapi::set_bool(&api, &CODECAPI_AVLowLatencyMode, true) {
                tracing::debug!(error = %err, "DXVA 解码器不支持低延迟模式");
            }
            // 显式声明要硬件加速的 H.264 解码（默认 TRUE，写一遍防止被驱动策略关掉）。
            if let Err(err) = codecapi::set_bool(&api, &CODECAPI_AVDecVideoAcceleration_H264, true)
            {
                tracing::debug!(error = %err, "DXVA 解码器不支持 CODECAPI_AVDecVideoAcceleration_H264");
            }
        }
        enable_mft_low_latency(&transform);

        set_decoder_input_type(&transform, &cfg)?;
        let negotiated = negotiate_output(&transform, &cfg)?;
        // SAFETY: 单路解码器，输出流 0 一定存在。
        let out_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| platform_error("GetOutputStreamInfo(解码)", e))?;
        let provides_samples =
            out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        let converter = Converter::new(
            &gpu,
            negotiated.coded.0,
            negotiated.coded.1,
            u32::from(cfg.fps.max(1)),
        )?;
        let allocator = if provides_samples {
            None
        } else {
            Some(create_allocator(&gpu.manager, &negotiated.media_type)?)
        };

        begin_streaming(&transform);

        Ok(Self {
            gpu,
            transform,
            media_type: negotiated.media_type,
            allocator,
            converter,
            format: negotiated.format,
            provides_samples,
            coded: negotiated.coded,
            visible: negotiated.visible,
            next_pts: 0,
            strict,
            backend: NAME_DXVA,
            gpu_checked: false,
            frames: 0,
            nv12: None,
            nv12_failed: false,
            // 共享纹理要等第一帧知道真实可见尺寸时再建（解码器偶尔分配得比协商值小）。
            gpu_out: None,
            gpu_out_failed: false,
            display: (cfg.width, cfg.height),
        })
    }

    /// 实际使用的后端，便于诊断与测试输出。
    pub fn backend(&self) -> &'static str {
        self.backend
    }

    /// 换流（分辨率变化）后重新协商输出类型，并按需重建视频处理器。
    fn renegotiate(&mut self) -> Result<(), CodecError> {
        // 规范要求：收到 MF_E_TRANSFORM_STREAM_CHANGE 后必须重新 SetOutputType。
        let mut chosen: Option<IMFMediaType> = None;
        let mut index = 0u32;
        loop {
            // SAFETY: index 递增，返回错误即结束枚举。
            let available = match unsafe { self.transform.GetOutputAvailableType(0, index) } {
                Ok(available) => available,
                Err(_) => break,
            };
            index += 1;
            if !is_nv12(&available) {
                continue;
            }
            // SAFETY: 只设置输出类型。
            if unsafe { self.transform.SetOutputType(0, &available, 0) }.is_ok() {
                chosen = Some(available);
                break;
            }
        }
        let Some(media_type) = chosen else {
            return Err(CodecError::Platform(
                "换流后 DXVA 解码器没有可用的 NV12 输出类型".into(),
            ));
        };
        // SAFETY: 只读所选输出类型的属性。
        let coded = match unsafe { media_type.GetUINT64(&MF_MT_FRAME_SIZE) } {
            Ok(size) => unpack_size(size),
            Err(_) => self.coded,
        };
        if coded.0 == 0 || coded.1 == 0 {
            return Err(CodecError::Platform("换流后解码输出尺寸为 0".into()));
        }
        let mut visible = coded;
        if let Ok(size) = unsafe { media_type.GetUINT64(&MF_MT_MINIMUM_DISPLAY_APERTURE) } {
            let (right, bottom) = unpack_size(size);
            if right > 0 && bottom > 0 && right <= coded.0 && bottom <= coded.1 {
                visible = (right, bottom);
            }
        }
        // 与 negotiate_output 同理：解码器换流后报的可见区同样按编码尺寸来。
        visible = clamp_visible(visible, coded, self.display);
        // SAFETY: 输出类型变化后流信息也可能变化。
        let out_info = unsafe { self.transform.GetOutputStreamInfo(0) }
            .map_err(|e| platform_error("GetOutputStreamInfo(换流)", e))?;

        let size_changed = coded != self.coded;
        self.coded = coded;
        self.visible = visible;
        self.media_type = media_type;
        self.provides_samples =
            out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        self.allocator = if self.provides_samples {
            None
        } else {
            Some(create_allocator(&self.gpu.manager, &self.media_type)?)
        };
        if size_changed {
            // 只有尺寸真的变了才重建转换链：驱动偶尔会发一次「假」换流（只换 SPS）。
            tracing::info!(
                width = self.coded.0,
                height = self.coded.1,
                "DXVA 解码尺寸变化，重建视频处理器"
            );
            self.converter = Converter::new(&self.gpu, self.coded.0, self.coded.1, 30)?;
        }
        Ok(())
    }

    /// 把一帧解码输出样例取成 BGRA。
    fn build_frame(&mut self, sample: &IMFSample) -> Result<DecodedFrame, CodecError> {
        let (width, height) = self.visible;
        // SAFETY: 只取样例的第 0 个缓冲区。
        let buffer = unsafe { sample.GetBufferByIndex(0) }
            .map_err(|e| platform_error("GetBufferByIndex(解码输出)", e))?;
        // 硬解的判据就是缓冲区背后存在 DXGI 表面。拿不到说明解码器还在 CPU 上干活。
        match buffer.cast::<IMFDXGIBuffer>() {
            Ok(dxgi) => {
                if !self.gpu_checked {
                    self.gpu_checked = true;
                    tracing::info!(
                        backend = self.backend,
                        frames = self.frames,
                        "DXVA: 解码器已产出 GPU 表面，硬件解码确认生效"
                    );
                }
                let mut raw: *mut core::ffi::c_void = ptr::null_mut();
                // SAFETY: 输出参数是本栈帧上的裸指针；成功后 raw 是 ID3D11Texture2D。
                unsafe { dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw) }
                    .map_err(|e| platform_error("IMFDXGIBuffer::GetResource", e))?;
                if raw.is_null() {
                    return Err(CodecError::Platform("DXGI 表面为空".into()));
                }
                // SAFETY: raw 是 GetResource 交给我们的引用（已 AddRef），接管所有权。
                let texture: ID3D11Texture2D = unsafe { Interface::from_raw(raw) };
                // SAFETY: 只查询子资源序号，失败按 0（单切片纹理）处理。
                let subresource = unsafe { dxgi.GetSubresourceIndex() }.unwrap_or(0);
                // 硬解输出的表面尺寸以纹理本身为准：解码器分配的 DXGI 表面可能比
                // 协商到的「可见尺寸」小（例如只分配了显示区），
                // 若照搬 visible 就会把底部几行未写入的填充读成黑边。
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: 只读纹理描述。
                unsafe { texture.GetDesc(&mut desc) };
                let out_w = width.min(desc.Width);
                let out_h = height.min(desc.Height);
                if !self.gpu_checked {
                    tracing::info!(
                        surface_width = desc.Width,
                        surface_height = desc.Height,
                        surface_format = desc.Format.0,
                        surface_array = desc.ArraySize,
                        visible_width = width,
                        visible_height = height,
                        "DXVA: 解码器输出的 DXGI 表面尺寸"
                    );
                }
                if out_w == 0 || out_h == 0 {
                    return Err(CodecError::Platform(format!(
                        "DXGI 表面尺寸异常: {}x{}",
                        desc.Width, desc.Height
                    )));
                }
                // 两条回读路：默认 NV12 直接回读 + CPU 并行转换；失败一次（或
                // HRAFNSPAN_HWDEC_READBACK=bgra）就固定走视频处理器，不再逐帧重试。
                let bgra = if desc.Format == DXGI_FORMAT_NV12
                    && nv12_readback_enabled()
                    && !self.nv12_failed
                {
                    match self.readback_nv12(
                        &texture,
                        subresource,
                        desc.Width,
                        desc.Height,
                        out_w,
                        out_h,
                    ) {
                        Ok(frames) => frames,
                        Err(err) => {
                            self.nv12_failed = true;
                            tracing::warn!(
                                error = %err,
                                "NV12 直接回读失败，本次会话退回视频处理器路径"
                            );
                            self.converter
                                .convert(&texture, subresource, out_w, out_h)?
                        }
                    }
                } else {
                    self.converter
                        .convert(&texture, subresource, out_w, out_h)?
                };
                self.frames = self.frames.saturating_add(1);
                // 共享纹理只是「顺带产出」：开关关掉时这里直接返回 None，不影响 bgra 输出。
                let gpu = if desc.Format == DXGI_FORMAT_NV12 {
                    self.gpu_frame(&texture, subresource, out_w, out_h, desc.Width, desc.Height)
                } else {
                    None
                };
                Ok(DecodedFrame {
                    width: out_w,
                    height: out_h,
                    bgra,
                    gpu,
                })
            }
            Err(_) => self.cpu_frame(&buffer, width, height),
        }
    }

    /// 顺带把本帧写进共享纹理（开关关闭时什么都不做，返回 None）；失败不致命（`bgra` 已拿到，`gpu` 留 None 表示这一帧没走共享纹理），但整个会话只尝试一次，避免每帧重建纹理、每帧刷同一条告警。
    fn gpu_frame(
        &mut self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        out_w: u32,
        out_h: u32,
        in_w: u32,
        in_h: u32,
    ) -> Option<GpuFrame> {
        if !shared_texture_output_enabled() || self.gpu_out_failed {
            return None;
        }
        let needs_rebuild = self
            .gpu_out
            .as_ref()
            .map(|out| {
                (out.width, out.height, out.in_width, out.in_height) != (out_w, out_h, in_w, in_h)
            })
            .unwrap_or(true);
        if needs_rebuild {
            // 共享纹理按可见尺寸建（out_*），视频处理器的输入侧按解码表面尺寸
            // （in_*）描述：两者差的就是底部那几行编码填充，靠源矩形 1:1 裁掉。
            match SharedOutput::new_cropped(
                &self.gpu,
                (in_w, in_h),
                (out_w, out_h),
                30,
                keyed_sync::keyed_mutex_enabled(),
            ) {
                Ok(output) => self.gpu_out = Some(output),
                Err(err) => {
                    self.gpu_out_failed = true;
                    self.gpu_out = None;
                    tracing::warn!(
                        event = "gpu_zerocopy",
                        width = out_w,
                        height = out_h,
                        error = %err,
                        "共享纹理输出创建失败，已回退（本会话不再尝试）"
                    );
                    return None;
                }
            }
        }
        let output = self.gpu_out.as_mut()?;
        match output.blt(texture, subresource) {
            Ok(Some(frame)) => Some(frame),
            Ok(None) => None,
            Err(err) => {
                self.gpu_out_failed = true;
                self.gpu_out = None;
                tracing::warn!(
                    event = "gpu_zerocopy",
                    error = %err,
                    "共享纹理写入失败，已回退（本会话不再尝试）"
                );
                None
            }
        }
    }

    /// 解码表面 → NV12 staging → CPU 多线程转 BGRA，返回系统内存里的 BGRA；与视频处理器路径的差别只在「谁做颜色转换、搬多少字节」——这边 GPU 只做一次 1:1 显存拷贝（NV12，12.4 MB），转换在 CPU 上按核心数并行。
    fn readback_nv12(
        &mut self,
        texture: &ID3D11Texture2D,
        subresource: u32,
        width: u32,
        height: u32,
        out_w: u32,
        out_h: u32,
    ) -> Result<Vec<u8>, CodecError> {
        if width == 0 || height == 0 || out_w == 0 || out_h == 0 || out_w > width || out_h > height
        {
            return Err(CodecError::Platform(format!(
                "NV12 回读区域 {out_w}x{out_h} 超出表面 {width}x{height}"
            )));
        }
        if self.nv12.as_ref().map(|b| (b.width, b.height)) != Some((width, height)) {
            self.nv12 = Some(Nv12Readback::new(&self.gpu.device, width, height)?);
            tracing::info!(
                event = "decoder_readback",
                path = "nv12",
                width,
                height,
                "DXVA: 启用 NV12 直接回读（GPU 只搬 12bit 平面，颜色转换交给 CPU 多线程）"
            );
        }
        let buffer = self
            .nv12
            .as_ref()
            .ok_or_else(|| CodecError::Platform("NV12 回读缓冲未建立".into()))?;

        // 子资源序号来自 IMFDXGIBuffer：硬解输出常是纹理数组，序号就是数组切片。
        let t_copy = Instant::now();
        // SAFETY: 两张纹理格式/尺寸一致；CopySubresourceRegion 把本帧切片整幅拷到
        // staging 的子资源 0，随后的 Map 会等它完成。
        unsafe {
            self.gpu.context.CopySubresourceRegion(
                &buffer.staging,
                0,
                0,
                0,
                0,
                texture,
                subresource,
                None,
            )
        };
        let us_copy = t_copy.elapsed().as_micros();

        let t_map = Instant::now();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging 带 CPU 读权限，Map/Unmap 成对。
        unsafe {
            self.gpu
                .context
                .Map(&buffer.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| platform_error("Map(NV12 回读)", e))?;
        // Map 要等 GPU 把上一帧的拷贝排完，这一段才是真正的「等回读」。
        let us_map = t_map.elapsed().as_micros();

        let total = out_w as usize * out_h as usize * 4;
        let mut raw: Vec<core::mem::MaybeUninit<u8>> = Vec::with_capacity(total);
        // SAFETY: MaybeUninit 允许未初始化，下面转换会写满整块内存。
        unsafe { raw.set_len(total) };
        let t_convert = Instant::now();
        // SAFETY: Map 成功时 pData 是 height 行、RowPitch 字节的有效内存；
        // NV12 的 UV 平面紧跟在 Y 平面之后，所以色度首行 = pData + RowPitch*height。
        // 输出缓冲长度正好是 out_w*out_h*4（上面已校验不越界）。
        unsafe {
            let luma = mapped.pData as *const u8;
            let chroma = luma.add(mapped.RowPitch as usize * height as usize);
            let out = std::slice::from_raw_parts_mut(raw.as_mut_ptr() as *mut u8, total);
            convert::nv12_to_bgra_into(
                luma,
                chroma,
                mapped.RowPitch as isize,
                out_w as usize,
                out_h as usize,
                out,
            );
        }
        let us_convert = t_convert.elapsed().as_micros();
        // SAFETY: 与上面的 Map 成对。
        unsafe { self.gpu.context.Unmap(&buffer.staging, 0) };

        if profile_enabled() {
            let index = PROFILE_FRAMES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if index < 6 || index.is_multiple_of(20) {
                eprintln!(
                    "DXVA 分段耗时 nv12 帧 {index} ({out_w}x{out_h}): 拷到 staging {us_copy} us, Map 回读 {us_map} us, CPU 转换 {us_convert} us, 合计 {} us",
                    t_copy.elapsed().as_micros()
                );
            }
        }
        // SAFETY: Vec<MaybeUninit<u8>> 与 Vec<u8> 布局相同，且整块内存已写满。
        Ok(unsafe { std::mem::transmute::<Vec<core::mem::MaybeUninit<u8>>, Vec<u8>>(raw) })
    }

    /// 解码器没走 GPU 时的兜底：把普通内存里的 YUV 转成 BGRA；严格模式下这是必须暴露的失败（用户要的就是硬解），Auto 模式下如实改掉后端名，让日志显示 mft-h264-dxva-cpu 而不是继续假装在硬解。
    fn cpu_frame(
        &mut self,
        buffer: &IMFMediaBuffer,
        width: u32,
        height: u32,
    ) -> Result<DecodedFrame, CodecError> {
        if self.strict {
            return Err(CodecError::Platform(
                "DXVA 解码器输出的不是 DXGI 表面：解码仍在 CPU 上进行（--decoder hardware 按失败处理）"
                    .into(),
            ));
        }
        if self.backend != NAME_DXVA_CPU {
            self.backend = NAME_DXVA_CPU;
            tracing::warn!(
                backend = self.backend,
                "DXVA 解码器没有产出 GPU 表面，已退回 CPU 颜色转换（硬件解码未生效）"
            );
        }
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        // 优先走 IMF2DBuffer 取真实步长。
        // SAFETY: 只查询接口，失败则退回一维锁定。
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
            let mut data: *mut u8 = ptr::null_mut();
            let mut pitch: i32 = 0;
            // SAFETY: Lock2D 成功时 data 有效直到 Unlock2D。
            if unsafe { buffer2d.Lock2D(&mut data, &mut pitch) }.is_ok() {
                if data.is_null() || pitch == 0 {
                    // SAFETY: 与上面的 Lock2D 成对。
                    let _ = unsafe { buffer2d.Unlock2D() };
                } else {
                    // SAFETY: data 指向 pitch 行距、coded 行的有效内存。
                    unsafe {
                        convert::yuv_to_bgra(
                            self.format,
                            data,
                            pitch as isize,
                            self.coded.1 as usize,
                            width as usize,
                            height as usize,
                            &mut bgra,
                        );
                    }
                    // SAFETY: 与上面的 Lock2D 成对。
                    let _ = unsafe { buffer2d.Unlock2D() };
                    self.frames = self.frames.saturating_add(1);
                    // CPU 兜底路径没有 GPU 表面，自然也没有共享纹理。
                    return Ok(DecodedFrame::cpu(width, height, bgra));
                }
            }
        }
        let mut data: *mut u8 = ptr::null_mut();
        let mut length: u32 = 0;
        // SAFETY: Lock 成功时 data 有效直到 Unlock。
        let locked = unsafe { buffer.Lock(&mut data, None, Some(&mut length)) };
        if locked.is_err() || data.is_null() {
            if locked.is_ok() {
                // SAFETY: 与上面的 Lock 成对。
                let _ = unsafe { buffer.Unlock() };
            }
            return Err(CodecError::Platform("解码缓冲无法锁定".into()));
        }
        // 一维锁定时假设紧密排列，行距等于编码宽度。
        // SAFETY: data 至少有 length 字节，coded 行紧密排列。
        unsafe {
            convert::yuv_to_bgra(
                self.format,
                data,
                self.coded.0 as isize,
                self.coded.1 as usize,
                width as usize,
                height as usize,
                &mut bgra,
            );
        }
        // SAFETY: 与上面的 Lock 成对。
        let _ = unsafe { buffer.Unlock() };
        self.frames = self.frames.saturating_add(1);
        Ok(DecodedFrame::cpu(width, height, bgra))
    }

    /// 抽干解码器输出。
    fn pump(&mut self) -> Result<Vec<DecodedFrame>, CodecError> {
        let mut frames = Vec::new();
        let mut rounds = 0usize;
        while rounds < MAX_OUTPUT_ROUNDS {
            rounds += 1;
            let mut out = MFT_OUTPUT_DATA_BUFFER::default();
            if !self.provides_samples {
                let Some(allocator) = &self.allocator else {
                    return Err(CodecError::Platform(
                        "DXVA 解码器需要调用方提供输出样例，但采样分配器未初始化".into(),
                    ));
                };
                // SAFETY: 分配器已用当前输出类型初始化，分配出的样例背后是 GPU 表面。
                let sample = unsafe { allocator.AllocateSample() }
                    .map_err(|e| platform_error("AllocateSample", e))?;
                out.pSample = ManuallyDrop::new(Some(sample));
            }
            let mut status = 0u32;
            // SAFETY: 输出数组长度为 1（单路输出），MFT 可能替换 pSample。
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status)
            };
            // SAFETY: 取回引用并在此处释放，避免 ManuallyDrop 泄漏。
            let sample = unsafe { ManuallyDrop::take(&mut out.pSample) };
            let events = unsafe { ManuallyDrop::take(&mut out.pEvents) };
            drop(events);
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        frames.push(self.build_frame(&sample)?);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate()?;
                    continue;
                }
                Err(err) => {
                    return Err(CodecError::Platform(format!(
                        "ProcessOutput(DXVA) 失败: {err} (HRESULT {:#010x})",
                        err.code().0
                    )))
                }
            }
        }
        Ok(frames)
    }
}

impl VideoDecoder for DxvaH264Decoder {
    fn codec(&self) -> hrafnspan_proto::CodecId {
        hrafnspan_proto::CodecId::H264AnnexB
    }

    fn name(&self) -> &'static str {
        // 名字是「到底是不是硬解」的唯一可见证据，必须如实反映当前状态。
        self.backend
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>, CodecError> {
        if data.is_empty() {
            return Err(CodecError::InvalidStream("空的码流".into()));
        }
        if data.len() > MAX_AU_BYTES {
            return Err(CodecError::InvalidStream(format!(
                "码流过大: {} 字节",
                data.len()
            )));
        }
        let access_unit = annexb::normalize(data)
            .ok_or_else(|| CodecError::InvalidStream("无法识别的码流格式".into()))?;
        if !annexb::is_valid(&access_unit) {
            return Err(CodecError::InvalidStream(
                "码流中缺少合法的 NAL 单元".into(),
            ));
        }
        let time = self.next_pts;
        let sample = sample_from_bytes(&access_unit, time, 0)?;
        self.next_pts = self.next_pts.saturating_add(1);

        let mut frames: Vec<DecodedFrame> = Vec::new();
        // SAFETY: 同步 MFT，单线程调用；sample 在本次调用内保持有效。
        let mut result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        if let Err(err) = &result {
            if err.code() == MF_E_NOTACCEPTING {
                // 上一帧还没取完：先抽干旧输出（一并返回给上层），再重新送入本帧。
                frames.extend(self.pump()?);
                result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
            }
        }
        result.map_err(|e| platform_error("ProcessInput(DXVA)", e))?;
        frames.extend(self.pump()?);
        Ok(frames)
    }
}

// SAFETY: 与 mft::MftH264Decoder 同理：D3D11 设备与 MFT 都有线程亲和性，这里只保证对象可以整体转移到另一个线程，创建与使用始终在同一线程上串行发生。
unsafe impl Send for DxvaH264Decoder {}

/// 诊断用：当前可用的 DXGI 适配器名字（与 mft::d3d11_adapters 同一套序号）。
pub fn adapter_names() -> Vec<String> {
    crate::mft::d3d11_adapters()
}

#[cfg(test)]
mod tests {
    /// 1080p 这类非 16 对齐尺寸：解码器报 1088，必须收紧到会话要求的 1080。
    #[test]
    fn clamp_visible_trims_macroblock_padding() {
        assert_eq!(
            clamp_visible((1920, 1088), (1920, 1088), (1920, 1080)),
            (1920, 1080)
        );
        assert_eq!(
            clamp_visible((1600, 912), (1600, 912), (1600, 900)),
            (1600, 900)
        );
        // 尺寸本就对齐（720p / 2160p）：不动。
        assert_eq!(
            clamp_visible((1280, 720), (1280, 720), (1280, 720)),
            (1280, 720)
        );
        // 解码器自己报了更小的可见区：保留更小的那个。
        assert_eq!(
            clamp_visible((1920, 1080), (1920, 1088), (1920, 1088)),
            (1920, 1080)
        );
        // 配置比码流大（异常配置）：不能放大，保留解码器的可见区。
        assert_eq!(
            clamp_visible((1280, 720), (1280, 720), (1920, 1080)),
            (1280, 720)
        );
        // 0 视为未指定。
        assert_eq!(
            clamp_visible((1920, 1088), (1920, 1088), (0, 0)),
            (1920, 1088)
        );
    }

    use super::*;
    // 只在测试里用：切上半/下半帧写同一块槽，制造确定性的半写画面。
    use crate::mft::{MftH264Decoder, MftH264Encoder};
    use crate::{DecoderBackend, VideoEncoder};
    use std::time::Instant;
    use windows::Win32::Graphics::Direct3D11::D3D11_BOX;

    /// 真 GPU 测试的进程内互斥锁：两个 GPU 测试会各自连建 D3D11 设备 + 视频处理器，并行跑时驱动会偶发 `VideoProcessorBlt: 参数错误 (0x80070057)` / `OpenSharedResource1: 参数错误`（单独跑 100% 通过），用这把锁把它们串起来。
    #[cfg(windows)]
    static GPU_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// 测试画面的色块布局：2 行 × 4 列的纯色块。用纯色块而不是渐变——色度在块内是平的，显卡的双线性上采样与 CPU 侧的最近邻取值完全一致，剩下的差异才是真正的 YUV→RGB 量化/矩阵差；采样只取块内部（离边界 1/8 块宽以上）。
    const PATCH_COLS: u32 = 4;
    const PATCH_ROWS: u32 = 2;
    const PATCH_COLORS: [[u8; 3]; 8] = [
        [0, 0, 0],
        [255, 255, 255],
        [0, 0, 255],
        [0, 255, 0],
        [255, 0, 0],
        [0, 255, 255],
        [255, 255, 0],
        [255, 0, 255],
    ];

    /// 合成一帧纯色块画面（BGRA）。
    fn patch_frame(width: u32, height: u32, phase: u32) -> hrafnspan_capture::FrameData {
        let w = width as usize;
        let h = height as usize;
        let mut bgra = vec![0u8; w * h * 4];
        let cell_w = (width / PATCH_COLS).max(1);
        let cell_h = (height / PATCH_ROWS).max(1);
        // 灰度模式：排查亮度链路时把色度清零（U=V=128），排除色度重建的干扰。
        let gray = std::env::var("HRAFNSPAN_HWDEC_GRAY").ok().as_deref() == Some("1");
        for y in 0..h {
            let row = (y as u32 / cell_h).min(PATCH_ROWS - 1);
            for x in 0..w {
                let col = (x as u32 / cell_w).min(PATCH_COLS - 1);
                let index = (row * PATCH_COLS + col) as usize;
                let color = if gray {
                    // 灰度：取该块的亮度近似值，三个通道相同。
                    let [r, g, b] = PATCH_COLORS[index];
                    let luma =
                        ((47 * u32::from(r) + 157 * u32::from(g) + 16 * u32::from(b)) >> 8) as u8;
                    [luma, luma, luma]
                } else {
                    PATCH_COLORS[index]
                };
                // 每帧整体加一点亮度抖动，保证相邻帧不同（否则 P 帧会是空帧）。
                let delta = (phase % 3) as u8;
                let i = (y * w + x) * 4;
                bgra[i] = color[0].saturating_add(delta);
                bgra[i + 1] = color[1].saturating_add(delta);
                bgra[i + 2] = color[2].saturating_add(delta);
                bgra[i + 3] = 255;
            }
        }
        hrafnspan_capture::FrameData::new(width, height, bgra)
    }
    /// diff_stats 的返回值：(最大差, 平均差, 最差点(坐标+两侧 BGRA), 差值分布)。
    type DiffStats = (i32, f64, (u32, u32, [u8; 4], [u8; 4]), [u64; 6]);

    /// 比较两帧在「色块内部」的像素差（离块边界至少 1/8 块宽，避开上采样边界）；返回 (最大差, 平均差, 最差点, [差值为 0 / 1 / 2 / 3-5 / 6-15 / >15 的采样数])。
    fn diff_stats(expected: &DecodedFrame, actual: &DecodedFrame) -> DiffStats {
        let w = expected.width.min(actual.width);
        let h = expected.height.min(actual.height);
        let cell_w = (w / PATCH_COLS).max(1);
        let cell_h = (h / PATCH_ROWS).max(1);
        let mut max_diff = 0i32;
        let mut sum = 0f64;
        let mut count = 0u64;
        let mut buckets = [0u64; 6];
        let mut worst = (0u32, 0u32, [0u8; 4], [0u8; 4]);
        for row in 0..PATCH_ROWS {
            for col in 0..PATCH_COLS {
                let x0 = col * cell_w + cell_w / 8;
                let x1 = col * cell_w + cell_w * 7 / 8;
                let y0 = row * cell_h + cell_h / 8;
                let y1 = row * cell_h + cell_h * 7 / 8;
                let mut y = y0;
                while y < y1 {
                    let mut x = x0;
                    while x < x1 {
                        let ia = (y as usize * expected.width as usize + x as usize) * 4;
                        let ib = (y as usize * actual.width as usize + x as usize) * 4;
                        let pa = &expected.bgra[ia..ia + 4];
                        let pb = &actual.bgra[ib..ib + 4];
                        for c in 0..3 {
                            let d = (i32::from(pa[c]) - i32::from(pb[c])).abs();
                            sum += f64::from(d);
                            count += 1;
                            let slot = match d {
                                0 => 0,
                                1 => 1,
                                2 => 2,
                                3..=5 => 3,
                                6..=15 => 4,
                                _ => 5,
                            };
                            buckets[slot] += 1;
                            if d > max_diff {
                                max_diff = d;
                                worst = (
                                    x,
                                    y,
                                    [pa[0], pa[1], pa[2], pa[3]],
                                    [pb[0], pb[1], pb[2], pb[3]],
                                );
                            }
                        }
                        x += 5;
                    }
                    y += 5;
                }
            }
        }
        (max_diff, sum / count.max(1) as f64, worst, buckets)
    }
    /// 诊断用：对每个通道做最小二乘拟合 hard ≈ a·soft + b，
    /// 从 (a, b) 就能看出显卡到底用了哪套矩阵/范围（偏色、过曝都是它引起的）。
    fn fit_channels(soft: &DecodedFrame, hard: &DecodedFrame) {
        let w = soft.width.min(hard.width) as usize;
        let h = soft.height.min(hard.height) as usize;
        for c in 0..3 {
            let (mut sx, mut sy, mut sxx, mut sxy, mut n) = (0f64, 0f64, 0f64, 0f64, 0f64);
            let mut y = 0usize;
            while y < h {
                let mut x = 0usize;
                while x < w {
                    let a = f64::from(soft.bgra[(y * soft.width as usize + x) * 4 + c]);
                    let b = f64::from(hard.bgra[(y * hard.width as usize + x) * 4 + c]);
                    sx += a;
                    sy += b;
                    sxx += a * a;
                    sxy += a * b;
                    n += 1.0;
                    x += 11;
                }
                y += 11;
            }
            let denom = n * sxx - sx * sx;
            if denom.abs() < f64::EPSILON {
                continue;
            }
            let slope = (n * sxy - sx * sy) / denom;
            let intercept = (sy - slope * sx) / n;
            println!(
                "  通道 {} 拟合: hard = {slope:.4}·soft {intercept:+.2}",
                ["B", "G", "R"][c]
            );
        }
    }

    /// 诊断用：逐段（每 32 行）统计平均差，并找出硬件帧里「整行都是 0」的未写入区域。
    fn row_report(soft: &DecodedFrame, hard: &DecodedFrame) {
        let w = soft.width.min(hard.width) as usize;
        let h = soft.height.min(hard.height) as usize;
        let mut zero_rows = Vec::new();
        let mut y = 0usize;
        while y < h {
            let mut all_zero = true;
            let mut x = 0usize;
            while x < w {
                let i = (y * hard.width as usize + x) * 4;
                if hard.bgra[i] != 0 || hard.bgra[i + 1] != 0 || hard.bgra[i + 2] != 0 {
                    all_zero = false;
                    break;
                }
                x += 7;
            }
            if all_zero {
                zero_rows.push(y);
            }
            y += 1;
        }
        println!(
            "诊断: 硬解帧中整行为 0 的行数 {}（首个 {}），画面 {}x{}",
            zero_rows.len(),
            zero_rows.first().copied().unwrap_or(0),
            hard.width,
            hard.height
        );
        let mut block_start = 0usize;
        while block_start < h {
            let block_end = (block_start + 32).min(h);
            let mut sum = 0f64;
            let mut count = 0f64;
            let mut peak = 0i32;
            for by in block_start..block_end {
                let mut x = 0usize;
                while x < w {
                    let ia = (by * soft.width as usize + x) * 4;
                    let ib = (by * hard.width as usize + x) * 4;
                    for c in 0..3 {
                        let d = (i32::from(soft.bgra[ia + c]) - i32::from(hard.bgra[ib + c])).abs();
                        sum += f64::from(d);
                        count += 1.0;
                        peak = peak.max(d);
                    }
                    x += 7;
                }
            }
            println!(
                "  行 {block_start:4}–{block_end:4}: 平均差 {:.2}, 峰值 {peak}",
                sum / count.max(1.0)
            );
            block_start = block_end;
        }
    }

    /// 共享纹理槽：句柄可导出、两个槽互不相同、写入后能被另一块设备读回。需要真实显卡；用一块 Y=16/UV=128 的 NV12 纹理当输入，BT.709 有限范围下这就是纯黑，所以读回的 RGB 必须接近 0——既证明句柄真的通了，也顺带校验颜色空间没被当成全范围。
    #[test]
    #[ignore = "需要真实 GPU，用 --ignored 手动运行"]
    fn shared_texture_output_exports_reusable_handles() {
        let gpu = create_gpu(None).expect("创建 D3D11 设备失败");
        let mut out = SharedOutput::new(&gpu, 64, 64, 30).expect("建共享纹理输出");
        let handles: Vec<u64> = out
            .slots
            .iter()
            .map(|slot| slot.handle.0 as usize as u64)
            .collect();
        assert_eq!(handles.len(), SHARED_SLOTS);
        assert!(handles.iter().all(|h| *h != 0), "句柄不能为空: {handles:?}");
        // 两个槽必须是两块不同的纹理，否则连续两帧互相覆盖（画面会撕裂）。
        assert_ne!(handles[0], handles[1]);

        // 1:1 的 NV12 输入：Y 平面 16、UV 平面 128。
        let mut nv12 = vec![16u8; 64 * 64 * 3 / 2];
        nv12[64 * 64..].fill(128);
        let source = create_texture(
            &gpu.device,
            D3D11_TEXTURE2D_DESC {
                Width: 64,
                Height: 64,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )
        .expect("建 NV12 输入纹理");
        // SAFETY: nv12 长度正好是 64*64*3/2，行距 64，只有一张 2D 纹理。
        unsafe {
            gpu.context.UpdateSubresource(
                &source,
                0,
                None,
                nv12.as_ptr() as *const core::ffi::c_void,
                64,
                0,
            )
        };

        let first = out
            .blt(&source, 0)
            .expect("第一帧写共享纹理")
            .expect("第一帧应拿到槽");
        let second = out
            .blt(&source, 0)
            .expect("第二帧写共享纹理")
            .expect("第二帧应拿到槽");
        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        // 槽轮转：两帧落在不同句柄上，且与建槽时导出的一致（句柄只导出一次）。
        assert_eq!(first.handle, handles[0]);
        assert_eq!(second.handle, handles[1]);

        let pixels = crate::shared_texture::read_shared_texture_bgra(first.handle, 64, 64)
            .expect("另一块设备读回共享纹理");
        assert_eq!(pixels.len(), 64 * 64 * 4);
        let max_rgb = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|p| p[..3].iter().copied())
            .max()
            .unwrap_or(0);
        assert!(
            max_rgb <= 2,
            "Y=16/UV=128 应解成黑色，实际最大通道值 {max_rgb}（颜色空间可能被当成全范围）"
        );
        // 句柄由 Drop 关闭，这里顺带验证关闭路径不 panic。
        drop(out);
    }

    /// keyed mutex 握手（顺序往返）：每一帧写完都由消费端真加锁读回；断言状态行报的 sync 就是 keyed-mutex、读回的每一帧整幅同色（没有半新半旧的撕裂）、亮度随帧号单调（读到的确实是这一帧）。需要真实显卡。
    #[test]
    #[ignore = "需要真实 GPU，用 --ignored 手动运行"]
    fn keyed_mutex_handshake_reads_whole_frames() {
        let _gpu_lock = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = create_gpu(None).expect("创建 D3D11 设备失败");
        let (w, h) = (64u32, 64u32);
        let mut out = SharedOutput::new(&gpu, w, h, 30).expect("建共享纹理输出");
        assert!(
            out.keyed,
            "本机没能建 keyed mutex（日志 gpu_zerocopy_sync 里有降级原因）"
        );

        let plane = (w * h) as usize;
        let mut nv12 = vec![16u8; plane * 3 / 2];
        nv12[plane..].fill(128);
        let source = create_texture(
            &gpu.device,
            D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )
        .expect("建 NV12 输入纹理");

        let mut means = Vec::new();
        for i in 0..8u32 {
            // 本机视频处理器在 Y 高于 ~146 时会把亮度夹到 127（驱动行为），所以单调性只在低亮度段验证；撕裂判据不受影响（整幅一致即可）。
            let level = 20u8.saturating_add((i as u8) * 10);
            nv12[..plane].fill(level);
            // SAFETY: nv12 长度正好是一帧 NV12，行距 w，只有一张 2D 纹理。
            unsafe {
                gpu.context.UpdateSubresource(
                    &source,
                    0,
                    None,
                    nv12.as_ptr() as *const core::ffi::c_void,
                    w,
                    0,
                )
            };
            let frame = out
                .blt(&source, 0)
                .expect("写共享纹理")
                .expect("顺序测试不该跳过帧");
            assert_eq!(frame.seq, u64::from(i) + 1);
            assert!(
                matches!(frame.sync, GpuSync::KeyedMutex { key } if key == keyed_sync::CONSUMER_KEY),
                "状态行必须报 keyed-mutex + 消费端 key，实际 {:?}",
                frame.sync
            );

            // 读回端（另一块设备）内部会 Acquire(1) → Copy/Map → Release(0)。
            let pixels = crate::shared_texture::read_shared_texture_bgra(frame.handle, w, h)
                .expect("另一块设备读回共享纹理");
            let (min, max) = gray_range(&pixels);
            assert!(
                max.saturating_sub(min) <= 6,
                "第 {i} 帧（level={level}）应整幅同色，实际 {min}..{max}"
            );
            means.push(min.saturating_add(max) / 2);
        }

        // 真正拿到过锁，而且没有一笔超时/释放失败（本测试每次读回都会交还）。
        assert!(out.stats.locked_frames >= 8, "{:?}", out.stats);
        assert_eq!(out.stats.timeouts, 0, "{:?}", out.stats);
        assert_eq!(out.stats.release_failures, 0, "{:?}", out.stats);
        println!(
            "keyed mutex 往返：{} 帧，acquire 平均 {} us，release 平均 {} us",
            out.stats.locked_frames,
            out.stats.acquire_avg_us(),
            out.stats.release_avg_us()
        );
        assert!(
            means.windows(2).all(|pair| pair[1] > pair[0]),
            "亮度应随 level 递增（读到的是新帧而不是旧槽）: {means:?}"
        );
    }

    /// 整帧 BGRA 的灰度极差（三通道一起算）。撕裂帧 = 同一帧里出现两种亮度。
    fn gray_range(pixels: &[u8]) -> (u8, u8) {
        let mut min = u8::MAX;
        let mut max = 0u8;
        for p in pixels.as_chunks::<4>().0 {
            for &c in &p[..3] {
                min = min.min(c);
                max = max.max(c);
            }
        }
        (min, max)
    }

    /// 整帧 FNV-1a 64 位摘要：用来确认每次读回的是一整帧（同一种亮度），
    /// 而不是两个槽/两帧拼起来的半新半旧内容。
    fn fnv1a64(bytes: &[u8]) -> u64 {
        let mut hash = 0xcbf2_9ce4_8422_2325u64;
        for &b in bytes {
            hash ^= b as u64;
            hash = hash.wrapping_mul(0x100_0000_01b3);
        }
        hash
    }

    /// 并发撕裂检测：生产端线程不停写「整幅同一亮度」的帧（每帧差 17 级），消费端主线程反复按 keyed mutex 读回，要求每一帧读回都整幅同色。
    /// 若消费端在写入期间采样，就会读到上半帧旧亮度、下半帧新亮度（极差 >= 17）；keyed mutex 生效时 Acquire(1) 必须等到 Release(1) 之后，所以 torn 必须为 0。需要真实显卡。
    #[test]
    #[ignore = "需要真实 GPU，用 --ignored 手动运行"]
    fn keyed_mutex_prevents_torn_frames_under_concurrency() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let _gpu_lock = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = create_gpu(None).expect("创建 D3D11 设备失败");
        let (w, h) = (128u32, 128u32);
        let out = SharedOutput::new(&gpu, w, h, 30).expect("建共享纹理输出");
        assert!(out.keyed, "本机没能建 keyed mutex");
        let handles: Vec<u64> = out
            .slots
            .iter()
            .map(|slot| slot.handle.0 as usize as u64)
            .collect();

        let plane = (w * h) as usize;
        let mut nv12 = vec![16u8; plane * 3 / 2];
        nv12[plane..].fill(128);
        let source = create_texture(
            &gpu.device,
            D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: 0,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )
        .expect("建 NV12 输入纹理");

        // 生产端留在主线程（SharedOutput 没有 Send：槽里存着 HANDLE），
        // 消费端（只拿 u64 句柄、自带一块设备）开线程，真并发地反复读。
        let stop = Arc::new(AtomicBool::new(false));
        let stop_consumer = Arc::clone(&stop);
        let handles_for_reader = handles.clone();
        let consumer = std::thread::spawn(move || {
            let mut reader = crate::shared_texture::SharedTextureReader::new().expect("读回设备");
            let (mut reads, mut torn, mut failed) = (0u64, 0u64, 0u64);
            // 每个读回的整帧摘要出现次数：同一帧的所有像素必须同亮度，所以半新半旧的帧会得到一个从未在干净帧里出现过的摘要。
            let mut digests: std::collections::HashMap<u64, u64> = std::collections::HashMap::new();
            while !stop_consumer.load(Ordering::Relaxed) {
                for &handle in &handles_for_reader {
                    match reader.read_bgra(handle, w, h) {
                        Ok(pixels) => {
                            reads += 1;
                            *digests.entry(fnv1a64(&pixels)).or_insert(0) += 1;
                            let (min, max) = gray_range(&pixels);
                            if max.saturating_sub(min) > 8 {
                                torn += 1;
                                if torn <= 3 {
                                    println!("疑似撕裂：极差 {}（{min}..{max}）", max - min);
                                }
                            }
                        }
                        Err(err) => {
                            failed += 1;
                            if failed <= 3 {
                                println!("读回失败：{err}");
                            }
                        }
                    }
                }
            }
            (reads, torn, failed, digests)
        });

        let mut out = out;
        let source = source;
        let mut level = 16u8;
        let mut produced = 0u64;
        while produced < 1200 {
            // 亮度在 16..232 之间跳，相邻帧差 17 级：一旦撕裂就看得出来。
            level = 16 + (level.wrapping_add(17) % 216);
            nv12[..plane].fill(level);
            // SAFETY: 同一块 NV12 纹理，行距 w。
            unsafe {
                gpu.context.UpdateSubresource(
                    &source,
                    0,
                    None,
                    nv12.as_ptr() as *const core::ffi::c_void,
                    w,
                    0,
                )
            };
            // blt 内部 claim_slot（Acquire(0)）+ 写 + Release(1)；消费端偶尔把两块槽都占着时，这一帧会被跳过（返回 None）——跳过不算失败，只要最终读到的都是完整帧。
            out.blt(&source, 0).expect("写共享纹理");
            produced += 1;
        }
        stop.store(true, Ordering::Relaxed);
        let (reads, torn, failed, digests) = consumer.join().expect("消费端线程 panic");
        let worst_repeat = digests.values().copied().max().unwrap_or(0);

        println!(
            "撕裂检测：生产 {produced} 帧 / 读回 {reads} 帧 / 撕裂 {torn} / 读失败 {failed} / \
             整帧摘要 {} 种（同种最多次 {}）/ \
             acquire 平均 {} us / release 平均 {} us / 超时 {}",
            digests.len(),
            worst_repeat,
            out.stats.acquire_avg_us(),
            out.stats.release_avg_us(),
            out.stats.timeouts
        );
        assert!(produced >= 20, "生产端只出了一帧：{produced}");
        assert!(reads >= 20, "消费端只读到 {reads} 帧");
        assert_eq!(
            torn, 0,
            "出现了 {torn} 帧半新半旧（keyed mutex 没拦住写入）"
        );
        assert_eq!(failed, 0, "有 {failed} 次读回没拿到锁");
        assert!(
            digests.len() >= 2,
            "只见到 {} 种整帧内容，双缓冲没有被交叉读到",
            digests.len()
        );
        assert_eq!(out.stats.release_failures, 0);
    }

    /// 上下半帧的平均亮度（只看 B 通道；探针写的是纯色 BGRA，三通道相同）。
    fn half_means(pixels: &[u8], width: usize) -> (u8, u8) {
        let height = pixels.len() / (width * 4);
        let rows = height / 2;
        let mut top = 0u64;
        let mut bottom = 0u64;
        for y in 0..rows {
            for x in 0..width {
                top += u64::from(pixels[(y * width + x) * 4]);
                bottom += u64::from(pixels[((y + rows) * width + x) * 4]);
            }
        }
        let n = (rows * width) as u64;
        ((top / n) as u8, (bottom / n) as u8)
    }

    /// 确定性撕裂检测 + 负向对照：同一个「半帧写」探针分别跑 keyed=true / false。生产端先写上半帧、等消费端读完之后再写下半帧，因此不依赖调度运气：无锁时消费端在两段写之间拷贝，必定读到上半新、下半旧；有锁时整段持有 keyed mutex，本次读回只能超时失败（应用里就是跳过这一帧），不会采样到半写状态。
    #[test]
    #[ignore = "需要真实 GPU，用 --ignored 手动运行"]
    fn keyed_mutex_off_exposes_torn_frames() {
        use std::sync::mpsc::{channel, RecvTimeoutError};

        struct Probe {
            reads: u64,
            torn: u64,
            blocked: u64,
            final_uniform: bool,
            worst: u32,
        }

        fn run(gpu: &GpuDevice, keyed: bool) -> Probe {
            let (w, h) = (256u32, 256u32);
            let row = (w * 4) as usize;
            let half_rows = (h / 2) as usize;
            let half = vec![0u8; half_rows * row];
            let out = SharedOutput::new_with_keyed(gpu, w, h, 30, keyed).expect("建共享输出");
            assert_eq!(out.keyed, keyed, "keyed 档位没有按请求建立");
            let handle = out.slots[0].handle.0 as usize as u64;
            let texture = out.slots[0].texture.clone();
            let mutex = out.slots[0].mutex.clone();

            let (tx_go, rx_go) = channel::<u8>();
            let (tx_done, rx_done) = channel::<()>();
            let consumer = std::thread::spawn(move || {
                let mut reader =
                    crate::shared_texture::SharedTextureReader::new().expect("读回设备");
                let mut probe = Probe {
                    reads: 0,
                    torn: 0,
                    blocked: 0,
                    final_uniform: false,
                    worst: 0,
                };
                for level in rx_go.iter() {
                    match reader.read_bgra(handle, w, h) {
                        Ok(pixels) => {
                            probe.reads += 1;
                            let (top, bottom) = half_means(&pixels, w as usize);
                            let delta = top.abs_diff(bottom);
                            if delta > 8 {
                                probe.torn += 1;
                                probe.worst = probe.worst.max(u32::from(delta));
                                println!(
                                    "半写帧被抓到：上半 {top} / 下半 {bottom}（差 {delta}，期望亮度 {level}）"
                                );
                            }
                        }
                        Err(_) => probe.blocked += 1,
                    }
                    let _ = tx_done.send(());
                }
                // 生产端已全部释放：再读一次，确认最终帧是完整的。
                if let Ok(pixels) = reader.read_bgra(handle, w, h) {
                    let (top, bottom) = half_means(&pixels, w as usize);
                    probe.final_uniform = top.abs_diff(bottom) <= 8;
                    probe.reads += 1;
                }
                probe
            });

            let mut level = 40u8;
            for _ in 0..4 {
                level = 40 + (level.wrapping_add(43) % 170);
                if let Some(m) = &mutex {
                    let hr = acquire_sync_hr(m, keyed_sync::PRODUCER_KEY, 500);
                    assert_eq!(hr, HR_S_OK, "生产端拿不到锁（0x{hr:08x}）");
                }
                // 上半帧 = 新亮度。
                let top_data = vec![level; half.len()];
                let top_box = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: w,
                    bottom: h / 2,
                    back: 1,
                };
                // SAFETY: 盒子在上半帧内，数据长度正好是半帧，行距 row。
                unsafe {
                    gpu.context.UpdateSubresource(
                        &texture,
                        0,
                        Some(&top_box),
                        top_data.as_ptr() as *const _,
                        row as u32,
                        0,
                    );
                    gpu.context.Flush();
                }
                // 给 GPU 一点时间把上半帧真正写进去（否则消费端可能读到上一整帧）。
                std::thread::sleep(std::time::Duration::from_millis(8));
                tx_go.send(level).expect("消费端已退出");
                match rx_done.recv_timeout(std::time::Duration::from_secs(2)) {
                    Ok(()) => {}
                    Err(RecvTimeoutError::Timeout) => panic!("消费端 2 秒内没有完成读回"),
                    Err(RecvTimeoutError::Disconnected) => panic!("消费端线程已退出"),
                }
                // 下半帧 = 同一个新亮度：完整帧必须整幅同色。
                let bottom_data = vec![level; half.len()];
                let bottom_box = D3D11_BOX {
                    left: 0,
                    top: h / 2,
                    front: 0,
                    right: w,
                    bottom: h,
                    back: 1,
                };
                // SAFETY: 盒子在下半帧内，数据长度正好是半帧，行距 row。
                unsafe {
                    gpu.context.UpdateSubresource(
                        &texture,
                        0,
                        Some(&bottom_box),
                        bottom_data.as_ptr() as *const _,
                        row as u32,
                        0,
                    );
                    gpu.context.Flush();
                }
                if let Some(m) = &mutex {
                    assert!(unsafe { m.ReleaseSync(keyed_sync::CONSUMER_KEY) }.is_ok());
                }
            }
            drop(tx_go);
            consumer.join().expect("消费端线程 panic")
        }

        let gpu = create_gpu(None).expect("创建 D3D11 设备失败");
        let locked = run(&gpu, true);
        let unlocked = run(&gpu, false);
        println!(
            "撕裂探针：有锁 reads={} torn={} blocked={} worst={} final_uniform={}；\
             无锁 reads={} torn={} blocked={} worst={} final_uniform={}",
            locked.reads,
            locked.torn,
            locked.blocked,
            locked.worst,
            locked.final_uniform,
            unlocked.reads,
            unlocked.torn,
            unlocked.blocked,
            unlocked.worst,
            unlocked.final_uniform
        );
        assert!(
            unlocked.reads >= 4,
            "无锁档消费端只读了 {} 帧",
            unlocked.reads
        );
        assert!(
            unlocked.torn >= 3,
            "无锁档只抓到 {}/{} 帧半写，反例不稳定（worst={}）",
            unlocked.torn,
            unlocked.reads,
            unlocked.worst
        );
        assert_eq!(unlocked.blocked, 0, "无锁纹理不该有 Acquire 阻塞");
        assert_eq!(locked.torn, 0, "有锁档仍读到 {} 帧半写", locked.torn);
        assert!(
            locked.blocked >= 3,
            "有锁档消费端居然没被拦住（blocked={}）",
            locked.blocked
        );
        assert!(locked.final_uniform, "有锁档最终帧不是整幅同色");
        assert!(unlocked.final_uniform, "无锁档的最终帧也应当是完整的");
    }

    /// 加锁本身的成本（不叠 GPU 工作量）：同一进程里按 0→1→0 反复交还，量内核级 AcquireSync/ReleaseSync 的往返耗时，作为「每帧同步开销」的下限。需要真实显卡。
    #[test]
    #[ignore = "需要真实 GPU，用 --ignored 手动运行"]
    fn keyed_mutex_lock_roundtrip_cost() {
        let _gpu_lock = GPU_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let gpu = create_gpu(None).expect("创建 D3D11 设备失败");
        let out = SharedOutput::new(&gpu, 64, 64, 30).expect("建共享纹理输出");
        assert!(out.keyed, "本机没能建 keyed mutex");
        let mutex = out.slots[0].mutex.clone().expect("槽 0 没有 keyed mutex");
        const ROUNDS: u32 = 2000;
        const WARMUP: u32 = 16;
        for _ in 0..WARMUP {
            assert_eq!(
                acquire_sync_hr(&mutex, keyed_sync::PRODUCER_KEY, 100),
                HR_S_OK,
                "AcquireSync(0)"
            );
            assert!(unsafe { mutex.ReleaseSync(keyed_sync::CONSUMER_KEY) }.is_ok());
            assert_eq!(
                acquire_sync_hr(&mutex, keyed_sync::CONSUMER_KEY, 100),
                HR_S_OK,
                "AcquireSync(1)"
            );
            assert!(unsafe { mutex.ReleaseSync(keyed_sync::PRODUCER_KEY) }.is_ok());
        }
        let started = Instant::now();
        for _ in 0..ROUNDS {
            assert_eq!(
                acquire_sync_hr(&mutex, keyed_sync::PRODUCER_KEY, 100),
                HR_S_OK,
                "AcquireSync(0)"
            );
            assert!(unsafe { mutex.ReleaseSync(keyed_sync::CONSUMER_KEY) }.is_ok());
            assert_eq!(
                acquire_sync_hr(&mutex, keyed_sync::CONSUMER_KEY, 100),
                HR_S_OK,
                "AcquireSync(1)"
            );
            assert!(unsafe { mutex.ReleaseSync(keyed_sync::PRODUCER_KEY) }.is_ok());
        }
        let per_trip = started.elapsed().as_secs_f64() * 1e6 / ROUNDS as f64;
        println!(
            "锁成本：{ROUNDS} 次 0→1→0 往返，平均 {per_trip:.1} us/往返 \
             （2 次 Acquire + 2 次 Release），单侧加锁+释放 ~{:.1} us",
            per_trip / 4.0
        );
        assert!(
            per_trip < 5000.0,
            "加锁往返 {per_trip} us 太慢，驱动可能没真用 keyed mutex"
        );
    }
    /// 量一下这块显卡的「显存 → 系统内存」回读带宽，以及 CPU 侧 NV12→BGRA 的耗时：4K BGRA 一帧 33 MB、NV12 只有 12.4 MB，如果 Map 带宽是瓶颈，唯一能把单帧压到 8 ms 以内的办法就是回读 NV12、在 CPU 上转 BGRA。
    #[test]
    #[ignore = "需要真实 GPU，用 --ignored 手动运行"]
    fn dxva_readback_bandwidth() {
        let gpu = create_gpu(None).expect("创建 D3D11 设备失败");
        let cases: [(
            &str,
            windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
            u32,
            u32,
        ); 2] = [
            ("NV12 4K", DXGI_FORMAT_NV12, 3840, 2160),
            ("BGRA 4K", DXGI_FORMAT_B8G8R8A8_UNORM, 3840, 2160),
        ];
        for (label, format, width, height) in cases {
            let sample = DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            };
            let make = |usage, bind, cpu| D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: sample,
                Usage: usage,
                BindFlags: bind,
                CPUAccessFlags: cpu,
                MiscFlags: 0,
            };
            let source = create_texture(
                &gpu.device,
                make(D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET.0 as u32, 0),
            )
            .expect("创建源纹理失败");
            let staging = create_texture(
                &gpu.device,
                make(D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32),
            )
            .expect("创建 staging 纹理失败");
            let mut best_map = u128::MAX;
            let mut best_copy = u128::MAX;
            let mut bytes = 0usize;
            for _ in 0..10 {
                let t0 = Instant::now();
                // SAFETY: 两张纹理同尺寸同格式，同队列顺序执行。
                unsafe { gpu.context.CopyResource(&staging, &source) };
                let t_copy = Instant::now();
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: staging 带 CPU 读权限，Map/Unmap 成对。
                unsafe {
                    gpu.context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                }
                .expect("Map 失败");
                let map_us = t_copy.elapsed().as_micros();
                let mut flat: Vec<u8> = Vec::new();
                bytes = mapped.RowPitch as usize * height as usize;
                // SAFETY: Map 成功时每行可读 RowPitch 字节；这里整块拷出来只为量带宽。
                unsafe {
                    flat.extend_from_slice(std::slice::from_raw_parts(
                        mapped.pData as *const u8,
                        mapped.RowPitch as usize * height as usize,
                    ))
                };
                let copy_us = t_copy.elapsed().as_micros();
                // SAFETY: 与上面的 Map 成对。
                unsafe { gpu.context.Unmap(&staging, 0) };
                best_map = best_map.min(map_us);
                best_copy = best_copy.min(copy_us);
                let _ = (t0, flat);
            }
            println!(
                "{label}: Map（等 GPU + 跨 PCIe）{:.2} ms, Map+拷进 Vec {:.2} ms, 有效 {:.2} GB/s",
                best_map as f64 / 1000.0,
                best_copy as f64 / 1000.0,
                bytes as f64 / best_copy.max(1) as f64 / 1000.0
            );
        }

        // CPU 侧 NV12 → BGRA（工程现有的 SSE2 前向路径之外，解码用的是标量实现）。
        let (width, height) = (3840usize, 2160usize);
        let nv12 = vec![128u8; width * height * 3 / 2];
        let mut bgra = vec![0u8; width * height * 4];
        let mut best = u128::MAX;
        for _ in 0..5 {
            let t0 = Instant::now();
            // SAFETY: nv12 长度覆盖 coded_height*width*3/2，bgra 长度正好是 width*height*4。
            unsafe {
                convert::yuv_to_bgra(
                    YuvFormat::Nv12,
                    nv12.as_ptr(),
                    width as isize,
                    height,
                    width,
                    height,
                    &mut bgra,
                )
            };
            best = best.min(t0.elapsed().as_micros());
        }
        // 用一下结果，否则优化器会把整段转换当成死代码删掉（上一版就量出了 0.00 ms）。
        let checksum: u64 = bgra.iter().step_by(997).map(|b| u64::from(*b)).sum();
        println!(
            "CPU NV12→BGRA 4K 标量路径: {:.2} ms/帧（校验和 {checksum}）",
            best as f64 / 1000.0
        );

        // 只走「视频处理器 + 回读」、不接解码器：用它和真实解码链路对比，
        // 差值就是「等 GPU 把这帧解完」的时间。
        let (width, height) = (3840u32, 2160u32);
        let sample = DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        };
        let nv12 = create_texture(
            &gpu.device,
            D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: sample,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            },
        )
        .expect("创建 NV12 纹理失败");
        let converter = Converter::new(&gpu, width, height, 30).expect("创建视频处理器失败");
        let mut best_convert = u128::MAX;
        for _ in 0..8 {
            let t = Instant::now();
            let frame = converter
                .convert(&nv12, 0, width, height)
                .expect("转换失败");
            best_convert = best_convert.min(t.elapsed().as_micros());
            assert_eq!(frame.len(), width as usize * height as usize * 4);
        }
        println!(
            "仅视频处理器 + 回读 4K（无解码器）: {:.2} ms/帧",
            best_convert as f64 / 1000.0
        );
    }
    /// 同一段 H.264 分别用软解与 DXVA 硬解，比较像素并打印耗时。需要真实显卡与 Media Foundation，默认不跑；设 HRAFNSPAN_HWDEC_PIXEL_TEST=1 后用 cargo test -p hrafnspan-codec -- --ignored --nocapture dxva_decode_matches 运行。
    #[test]
    #[ignore = "需要真实 GPU 与 Media Foundation，用 --ignored 手动运行"]
    fn dxva_decode_matches_software_decode() {
        if std::env::var("HRAFNSPAN_HWDEC_PIXEL_TEST").ok().as_deref() != Some("1") {
            println!("跳过：未设置 HRAFNSPAN_HWDEC_PIXEL_TEST=1");
            return;
        }
        // 用 1088 而不是 1080：H.264 会把高度补齐到 16 的倍数，直接对齐就没有 8 行填充行混进像素比较；4K 复测时用 HRAFNSPAN_HWDEC_W/H 覆盖尺寸。
        let env_u32 = |name: &str, default: u32| -> u32 {
            std::env::var(name)
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(default)
        };
        let width = env_u32("HRAFNSPAN_HWDEC_W", 1920);
        let height = env_u32("HRAFNSPAN_HWDEC_H", 1088);
        let frame_count = env_u32("HRAFNSPAN_HWDEC_FRAMES", 10).max(2);
        println!("测试尺寸 {width}x{height}, {frame_count} 帧");
        let cfg = EncoderConfig {
            width,
            height,
            fps: 30,
            bitrate_kbps: 8000,
        };

        // 用工程自己的编码器造码流：这样测的就是产品实际会遇到的那条链路。
        let mut encoder = MftH264Encoder::new(cfg).expect("创建 H.264 编码器失败");
        println!("编码器后端: {}", encoder.backend());
        let mut packets = Vec::new();
        for index in 0..frame_count {
            let frame = patch_frame(width, height, index);
            let packet = encoder.encode(&frame, index == 0).expect("编码失败");
            if !packet.data.is_empty() {
                packets.push(packet);
            }
        }
        println!(
            "码流 {} 帧, 共 {} 字节",
            packets.len(),
            packets.iter().map(|p| p.data.len()).sum::<usize>()
        );
        assert!(packets.len() >= 3, "只拿到 {} 帧码流", packets.len());

        let run = |decoder: &mut dyn crate::VideoDecoder, label: &str| {
            let mut frames: Vec<DecodedFrame> = Vec::new();
            let mut per_frame = Vec::new();
            for packet in &packets {
                let started = Instant::now();
                let decoded = decoder.decode(&packet.data).expect("解码失败");
                let us = started.elapsed().as_micros();
                if !decoded.is_empty() {
                    per_frame.push(us);
                }
                frames.extend(decoded);
            }
            let total: u128 = per_frame.iter().sum();
            println!(
                "{label}: {} 帧出画, 逐帧耗时(us) {:?}, 合计 {total} us, 平均 {:.2} ms/帧, 稳态（去掉首帧）{:.2} ms/帧",
                frames.len(),
                per_frame,
                total as f64 / per_frame.len().max(1) as f64 / 1000.0,
                per_frame.iter().skip(1).sum::<u128>() as f64 / (per_frame.len().saturating_sub(1)).max(1) as f64 / 1000.0
            );
            frames
        };

        let mut soft =
            MftH264Decoder::new_with(cfg, DecoderBackend::Software).expect("创建软件解码器失败");
        println!("软解后端: {}", soft.backend());
        let soft_frames = run(&mut soft, "软解");

        // 硬解（严格模式：不走 GPU 就直接报错，避免「以为在硬解」）
        let mut hard = DxvaH264Decoder::new(cfg, true).expect("创建 DXVA 解码器失败");
        println!("硬解后端: {}", hard.backend());
        let hard_frames = run(&mut hard, "硬解");

        println!(
            "内部状态: coded={:?} visible={:?} 转换缓冲={}x{}",
            hard.coded, hard.visible, hard.converter.width, hard.converter.height
        );
        assert_eq!(
            hard.backend(),
            NAME_DXVA,
            "硬解后端名不是 {}：解码器没走 GPU 表面",
            NAME_DXVA
        );
        assert!(!hard_frames.is_empty(), "硬解没有产出任何帧");
        assert!(!soft_frames.is_empty(), "软解没有产出任何帧");

        // 取两边都有的最后 3 帧比较（首帧可能还在等重排，跳过预热）。
        let common = soft_frames.len().min(hard_frames.len());
        let tail = common.min(3);
        assert!(tail > 0, "没有可比较的共同帧");
        let mut worst_max = 0i32;
        let mut worst_mean = 0f64;
        for k in 0..tail {
            let a = &soft_frames[soft_frames.len() - 1 - k];
            let b = &hard_frames[hard_frames.len() - 1 - k];
            let (max_diff, mean_diff, worst, buckets) = diff_stats(a, b);
            let total: u64 = buckets.iter().sum();
            println!(
                "帧 -{k}（{}x{} vs {}x{}）: 最大差 {max_diff}, 平均差 {mean_diff:.2}; 分布 0:{:.1}% 1:{:.1}% 2:{:.1}% 3-5:{:.1}% 6-15:{:.1}% >15:{:.1}%; 最差点 ({}, {}) 软解 {:?} 硬解 {:?}",
                a.width, a.height, b.width, b.height,
                buckets[0] as f64 * 100.0 / total as f64,
                buckets[1] as f64 * 100.0 / total as f64,
                buckets[2] as f64 * 100.0 / total as f64,
                buckets[3] as f64 * 100.0 / total as f64,
                buckets[4] as f64 * 100.0 / total as f64,
                buckets[5] as f64 * 100.0 / total as f64,
                worst.0, worst.1, worst.2, worst.3
            );
            worst_max = worst_max.max(max_diff);
            worst_mean = worst_mean.max(mean_diff);
        }
        fit_channels(
            &soft_frames[soft_frames.len() - 1],
            &hard_frames[hard_frames.len() - 1],
        );
        // 把最后一帧的行分布打出来：底部若整行全 0，说明视频处理器没写满输出纹理。
        row_report(
            &soft_frames[soft_frames.len() - 1],
            &hard_frames[hard_frames.len() - 1],
        );
        // 色块内部的色度是平的，两边理论上只剩 YUV→RGB 的舍入差，
        // 允许 ±2；超过就说明两边解的不是同一幅画面（色度平面错位、范围搞反等）。
        assert!(
            worst_max <= 2,
            "软硬解像素差过大：最大 {worst_max}（平均 {worst_mean:.3}）"
        );
    }
}
