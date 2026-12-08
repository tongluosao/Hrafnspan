//! Windows Media Foundation H.264 编码/解码。
//!
//! 职责：优先枚举硬件编码器、找不到回退微软软编；编码输入统一 NV12（本模块做 BGRA8888 -> NV12），输出统一 Annex-B；解码输出可能是 NV12 / I420 / YV12（统一转回 BGRA8888），输入兼容 Annex-B 与 4 字节长度前缀两种封装。
//!
//! 约束：接口同步，只使用同步 MFT（异步 MFT 解锁后按同步 API 驱动），ProcessInput/ProcessOutput 成对驱动；任何一帧失败只返回错误、不破坏对象，下一帧仍可继续。
//! 运行时输入不做 unwrap/expect，长度或结构非法的码流一律返回 InvalidStream；MFT 有线程亲和性，对象只在创建它的线程上使用，Send 仅用于线程间转移所有权。
//! 颜色：BGRA 与 NV12 的往返使用 BT.709 有限范围（16-235），见 convert 模块。

pub(crate) mod annexb;
pub(crate) mod codecapi;
// 供 nvenc 复用：NVENC 的系统内存输入同样需要 BGRA→NV12，这里的 SSE2 版本比标量实现快数倍（4K 上差十几毫秒）。
pub(crate) mod convert;
// D3D11 纹理输入只在 Windows 上有意义（整个 mft 模块本来就只在 Windows 上编译）。
pub(crate) mod d3d11;
// HEVC 解码（控制端）：必须先交 D3D11 设备管理器、序列头走 CSD，首个 AU 会收到 STREAM_CHANGE。
mod hevc;
pub use hevc::MftHevcDecoder;
/// 本机 HEVC 解码器是否实测可建（供 `decoder_supported` 用，带缓存）。
pub fn hevc_decode_available() -> bool {
    hevc::available()
}

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::OnceLock;

use hrafnspan_capture::FrameData;
use hrafnspan_proto::CodecId;
use tracing::{debug, info, warn};
use windows::core::{Interface, GUID};
use windows::Win32::Media::MediaFoundation::{
    eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_Quality, eAVEncH264VProfile_Main,
    CMSH264DecoderMFT, CMSH264EncoderMFT, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer,
    IMFActivate, IMFMediaEvent, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform,
    METransformHaveOutput, METransformNeedInput, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFNominalRange_16_235, MFStartup, MFTEnumEx,
    MFT_TRANSFORM_CLSID_Attribute, MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, MFVideoTransferMatrix_BT709, MFSTARTUP_FULL,
    MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ALL,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SYNCMFT, MFT_MESSAGE_TYPE, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MF_EVENT_FLAG_NO_WAIT, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_MPEG2_PROFILE,
    MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_SUBTYPE, MF_MT_VIDEO_NOMINAL_RANGE, MF_MT_YUV_MATRIX,
    MF_TRANSFORM_ASYNC, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};

use crate::EncoderBackend;
use crate::{CodecError, DecodedFrame, EncodedFrame, EncoderConfig, VideoDecoder, VideoEncoder};

/// 单次调用最多抽取多少轮输出，防御性上限，避免 MFT 异常导致死循环。
const MAX_OUTPUT_ROUNDS: usize = 64;

/// 异步 MFT 在「一个事件都还没收到过」时愿意等多久（毫秒）：事件由 MFT 自己的线程投递，刚 BeginStreaming 立刻 NO_WAIT 查询大概率什么也看不到。
/// 这个窗口只在还没收到过事件时生效，之后永久回到纯非阻塞；200 ms 足够覆盖驱动首次初始化，又不会让自检等太久。
const ASYNC_FIRST_EVENT_WAIT_MS: u32 = 200;
/// 事件驱动模式下最多排队多少帧等待编码器索取；超出就丢最旧的。
const MAX_PENDING_INPUT: usize = 8;
/// 单个访问单元的大小上限，超过直接判为非法码流。
const MAX_AU_BYTES: usize = 32 * 1024 * 1024;
/// 每帧时间戳单位：100ns。
const TICKS_PER_SECOND: i64 = 10_000_000;

pub(crate) fn platform_error(what: &str, err: windows::core::Error) -> CodecError {
    CodecError::Platform(format!("{what}: {err}"))
}

pub(crate) fn pack_ratio(numerator: u32, denominator: u32) -> u64 {
    (u64::from(numerator) << 32) | u64::from(denominator)
}

pub(crate) fn pack_size(width: u32, height: u32) -> u64 {
    (u64::from(width) << 32) | u64::from(height)
}

pub(crate) fn unpack_size(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, (value & 0xFFFF_FFFF) as u32)
}

/// 进程内初始化 COM（MTA）与 Media Foundation；MFStartup 是引用计数的，这里只初始化一次且不调用 MFShutdown——编解码器在会话期间可能反复重建，让平台资源常驻更简单，也避免关闭时序问题。
pub(crate) fn ensure_media_foundation() -> Result<(), CodecError> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    let state = INIT.get_or_init(|| {
        // SAFETY: 只在首次调用时初始化；CoInitializeEx 返回 RPC_E_CHANGED_MODE 说明
        // 线程已处于其它套间，忽略即可（同步 MFT 在 STA/MTA 下都能工作）。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|e| format!("MFStartup 失败: {e}"))?;
        }
        Ok(())
    });
    match state {
        Ok(()) => Ok(()),
        Err(msg) => Err(CodecError::Platform(msg.clone())),
    }
}

fn validate_encoder_config(cfg: &EncoderConfig) -> Result<(), CodecError> {
    if cfg.width == 0 || cfg.height == 0 {
        return Err(CodecError::InvalidConfig("宽高不能为 0".into()));
    }
    if !cfg.width.is_multiple_of(2) || !cfg.height.is_multiple_of(2) {
        return Err(CodecError::InvalidConfig(format!(
            "NV12 要求宽高为偶数，当前 {}x{}",
            cfg.width, cfg.height
        )));
    }
    if cfg.fps == 0 {
        return Err(CodecError::InvalidConfig("fps 不能为 0".into()));
    }
    if cfg.bitrate_kbps == 0 {
        return Err(CodecError::InvalidConfig("码率不能为 0".into()));
    }
    if cfg.width > 7680 || cfg.height > 4320 {
        return Err(CodecError::InvalidConfig(format!(
            "分辨率 {}x{} 超出支持范围",
            cfg.width, cfg.height
        )));
    }
    Ok(())
}

/// 枚举指定类别的 MFT，返回激活对象列表；MFTEnumEx 成功时返回一块 CoTaskMemAlloc 分配的数组，这里复制出引用后立即释放。
fn enumerate_mfts(
    category: &GUID,
    flags: MFT_ENUM_FLAG,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Vec<IMFActivate> {
    let mut array: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count: u32 = 0;
    // SAFETY: category 与类型信息都是有效引用；成功时 array 指向 count 个元素。
    let result = unsafe {
        MFTEnumEx(
            *category,
            flags,
            input.map(|info| info as *const MFT_REGISTER_TYPE_INFO),
            output.map(|info| info as *const MFT_REGISTER_TYPE_INFO),
            &mut array,
            &mut count,
        )
    };
    if result.is_err() || array.is_null() || count == 0 {
        if !array.is_null() {
            // SAFETY: 即使返回错误，MFTEnumEx 也可能分配了数组。
            unsafe { CoTaskMemFree(Some(array as *const core::ffi::c_void)) };
        }
        return Vec::new();
    }
    // SAFETY: MFTEnumEx 保证 array 指向 count 个已初始化的 IMFActivate 指针。
    let list = unsafe {
        std::slice::from_raw_parts(array as *const Option<IMFActivate>, count as usize).to_vec()
    };
    // SAFETY: 数组由 CoTaskMemAlloc 分配，元素引用已复制，可以释放。
    unsafe { CoTaskMemFree(Some(array as *const core::ffi::c_void)) };
    list.into_iter().flatten().collect()
}

/// MF_TRANSFORM_ASYNC_UNLOCK 的属性 GUID：windows 0.62 只导出了 MF_TRANSFORM_ASYNC，这里按 SDK 头文件 mfapi.h 的定义手写（e5666d6b-3422-4eb6-a421-da7db1f8e207）。
const MF_TRANSFORM_ASYNC_UNLOCK: windows::core::GUID =
    windows::core::GUID::from_u128(0xe5666d6b_3422_4eb6_a421_da7db1f8e207);

/// 通知 MFT 开始流式处理（BEGIN_STREAMING + START_OF_STREAM）：不走 Media Session 时这一步最容易被漏掉——微软软件 MFT 容忍缺失，硬件 MFT 会在第一次 ProcessOutput 上返回 E_UNEXPECTED（看起来像「硬件不可用」，实际只是没告诉它开工）。
pub(crate) fn begin_streaming(transform: &IMFTransform) {
    const NOTIFY_BEGIN_STREAMING: i32 = 0x1000_0000;
    const NOTIFY_START_OF_STREAM: i32 = 0x2000_0000;
    // SAFETY: 只发两条通知消息，不需要额外数据。
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_TYPE(NOTIFY_BEGIN_STREAMING), 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_TYPE(NOTIFY_START_OF_STREAM), 0);
    }
}

/// 是否是异步 MFT（属性缺失视为同步）。
fn is_async(transform: &IMFTransform) -> bool {
    // SAFETY: 仅查询属性；失败时按同步处理。
    match unsafe { transform.GetAttributes() } {
        Ok(attributes) => match unsafe { attributes.GetUINT32(&MF_TRANSFORM_ASYNC) } {
            Ok(value) => value != 0,
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// 把异步 MFT 解锁成「可以用同步 API 驱动」：NVENC/AMF/部分 QSV 默认要求事件的 BeginProcessInput/EndProcessOutput 模型，解锁后它们接受 ProcessInput/ProcessOutput、由 MFT 内部自己排队。
/// 必须在设置输入/输出类型之前调用：类型设定后再改这个属性，多数 MFT 会拒绝。
fn unlock_async(transform: &IMFTransform) -> bool {
    if !is_async(transform) {
        return true;
    }
    // SAFETY: 仅写属性存储；失败时调用方会跳过这个 MFT。
    unsafe {
        match transform.GetAttributes() {
            Ok(attributes) => attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).is_ok(),
            Err(_) => false,
        }
    }
}

/// 驱动一个异步 MFT 的两种方式：有的认 `MF_TRANSFORM_ASYNC_UNLOCK`（加锁后照同步 API 调用），有的（NVIDIA NVENC）根本不认、只有事件驱动才肯出流，所以两种都实现，由创建路径依次尝试。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DriveMode {
    /// 解锁异步 MFT，用同步 ProcessInput/ProcessOutput 驱动。
    Sync,
    /// 不解锁，按 METransformNeedInput / METransformHaveOutput 事件推进。
    Async,
}

pub(crate) fn mt_set_guid(mt: &IMFMediaType, key: &GUID, value: &GUID) -> Result<(), CodecError> {
    // SAFETY: mt 为有效媒体类型，key/value 均为静态 GUID。
    unsafe { mt.SetGUID(key, value) }.map_err(|e| platform_error("IMFMediaType::SetGUID", e))
}

pub(crate) fn mt_set_u32(mt: &IMFMediaType, key: &GUID, value: u32) -> Result<(), CodecError> {
    // SAFETY: mt 为有效媒体类型，key 为静态 GUID。
    unsafe { mt.SetUINT32(key, value) }.map_err(|e| platform_error("IMFMediaType::SetUINT32", e))
}

pub(crate) fn mt_set_u64(mt: &IMFMediaType, key: &GUID, value: u64) -> Result<(), CodecError> {
    // SAFETY: mt 为有效媒体类型，key 为静态 GUID。
    unsafe { mt.SetUINT64(key, value) }.map_err(|e| platform_error("IMFMediaType::SetUINT64", e))
}

/// 从样例的连续缓冲区取出全部字节。
fn sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, CodecError> {
    // SAFETY: 只读取样例持有的缓冲区。
    let buffer = unsafe { sample.ConvertToContiguousBuffer() }
        .map_err(|e| platform_error("ConvertToContiguousBuffer", e))?;
    let mut data_ptr: *mut u8 = ptr::null_mut();
    let mut max_len: u32 = 0;
    // SAFETY: Lock/Unlock 成对；只读取返回指针指向的缓冲区。
    unsafe { buffer.Lock(&mut data_ptr, Some(&mut max_len), None) }
        .map_err(|e| platform_error("IMFMediaBuffer::Lock", e))?;
    if data_ptr.is_null() {
        // SAFETY: 与上面的 Lock 配对。
        unsafe {
            let _ = buffer.Unlock();
        };
        return Err(CodecError::Platform("输出缓冲区为空".into()));
    }
    let current = match unsafe { buffer.GetCurrentLength() } {
        Ok(value) => value,
        Err(_) => max_len,
    };
    let len = current.min(max_len) as usize;
    // SAFETY: 缓冲区至少可读 len 字节，读取发生在 Unlock 之前。
    let data = unsafe { std::slice::from_raw_parts(data_ptr, len) }.to_vec();
    // SAFETY: 与上面的 Lock 配对。
    unsafe { buffer.Unlock() }.map_err(|e| platform_error("IMFMediaBuffer::Unlock", e))?;
    Ok(data)
}

/// 创建一块按 MFT 要求对齐、长度不小于 min_size 的输出缓冲区与样例。
fn create_output_sample(
    info: &MFT_OUTPUT_STREAM_INFO,
    min_size: u32,
) -> Result<IMFSample, CodecError> {
    let align = info.cbAlignment.max(1);
    let want = info.cbSize.max(min_size).max(1);
    let size = want.div_ceil(align) * align;
    // SAFETY: 创建 MF 缓冲区与样例，长度已按对齐要求放大。
    let buffer = unsafe { MFCreateMemoryBuffer(size) }
        .map_err(|e| platform_error("MFCreateMemoryBuffer", e))?;
    let sample = unsafe { MFCreateSample() }.map_err(|e| platform_error("MFCreateSample", e))?;
    // SAFETY: buffer 与 sample 都是有效 COM 对象。
    unsafe { sample.AddBuffer(&buffer) }.map_err(|e| platform_error("IMFSample::AddBuffer", e))?;
    Ok(sample)
}

/// 用一段字节创建带时间戳的输入样例。
pub(crate) fn sample_from_bytes(
    data: &[u8],
    time: i64,
    duration: i64,
) -> Result<IMFSample, CodecError> {
    let len = u32::try_from(data.len())
        .map_err(|_| CodecError::InvalidConfig("单帧数据超过 4GiB".into()))?;
    // SAFETY: 创建缓冲区并写入 len 字节，Lock/Unlock 成对。
    let buffer = unsafe { MFCreateMemoryBuffer(len) }
        .map_err(|e| platform_error("MFCreateMemoryBuffer", e))?;
    let mut dst: *mut u8 = ptr::null_mut();
    unsafe { buffer.Lock(&mut dst, None, None) }
        .map_err(|e| platform_error("IMFMediaBuffer::Lock", e))?;
    if dst.is_null() {
        // SAFETY: 与上面的 Lock 配对。
        unsafe {
            let _ = buffer.Unlock();
        };
        return Err(CodecError::Platform("输入缓冲区为空".into()));
    }
    // SAFETY: 缓冲区容量为 len，data.len() 与 len 相等。
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, data.len()) };
    // SAFETY: 与上面的 Lock 配对。
    unsafe { buffer.Unlock() }.map_err(|e| platform_error("IMFMediaBuffer::Unlock", e))?;
    // SAFETY: 设置已写入的长度，随后创建样例并挂载缓冲区。
    unsafe { buffer.SetCurrentLength(len) }
        .map_err(|e| platform_error("IMFMediaBuffer::SetCurrentLength", e))?;
    let sample = unsafe { MFCreateSample() }.map_err(|e| platform_error("MFCreateSample", e))?;
    // SAFETY: buffer 与 sample 都是有效 COM 对象。
    unsafe { sample.AddBuffer(&buffer) }.map_err(|e| platform_error("IMFSample::AddBuffer", e))?;
    // SAFETY: 时间戳单位为 100ns，数值在 i64 范围内。
    unsafe { sample.SetSampleTime(time) }.map_err(|e| platform_error("SetSampleTime", e))?;
    // SAFETY: 同上。
    unsafe { sample.SetSampleDuration(duration) }
        .map_err(|e| platform_error("SetSampleDuration", e))?;
    Ok(sample)
}
fn encoder_output_type(cfg: &EncoderConfig) -> Result<IMFMediaType, CodecError> {
    // SAFETY: 新建的空媒体类型，可写属性。
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| platform_error("MFCreateMediaType", e))?;
    mt_set_guid(&mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt_set_guid(&mt, &MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    mt_set_u32(
        &mt,
        &MF_MT_AVG_BITRATE,
        cfg.bitrate_kbps.saturating_mul(1000),
    )?;
    mt_set_u64(&mt, &MF_MT_FRAME_SIZE, pack_size(cfg.width, cfg.height))?;
    mt_set_u64(&mt, &MF_MT_FRAME_RATE, pack_ratio(u32::from(cfg.fps), 1))?;
    mt_set_u32(
        &mt,
        &MF_MT_INTERLACE_MODE,
        MFVideoInterlace_Progressive.0 as u32,
    )?;
    mt_set_u32(&mt, &MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)?;
    Ok(mt)
}

fn encoder_input_type(cfg: &EncoderConfig) -> Result<IMFMediaType, CodecError> {
    // SAFETY: 新建的空媒体类型，可写属性。
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| platform_error("MFCreateMediaType", e))?;
    mt_set_guid(&mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt_set_guid(&mt, &MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    mt_set_u64(&mt, &MF_MT_FRAME_SIZE, pack_size(cfg.width, cfg.height))?;
    mt_set_u64(&mt, &MF_MT_FRAME_RATE, pack_ratio(u32::from(cfg.fps), 1))?;
    mt_set_u32(
        &mt,
        &MF_MT_INTERLACE_MODE,
        MFVideoInterlace_Progressive.0 as u32,
    )?;
    mt_set_u32(&mt, &MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
    mt_set_u32(
        &mt,
        &MF_MT_VIDEO_NOMINAL_RANGE,
        MFNominalRange_16_235.0 as u32,
    )?;
    Ok(mt)
}

/// 先设置输出类型（H.264 + 码率/帧率/档位），失败时退回到 MFT 自己给出的可用类型。
fn set_encoder_output_type(
    transform: &IMFTransform,
    cfg: &EncoderConfig,
) -> Result<(), CodecError> {
    let mt = encoder_output_type(cfg)?;
    // SAFETY: transform 有效，mt 为完整输出类型。
    if unsafe { transform.SetOutputType(0, &mt, 0) }.is_ok() {
        return Ok(());
    }
    debug!("编码器拒绝首选输出类型，尝试其可用类型");
    let mut index = 0u32;
    loop {
        // SAFETY: index 递增，MFT 返回错误即结束枚举。
        let available = match unsafe { transform.GetOutputAvailableType(0, index) } {
            Ok(available) => available,
            Err(_) => break,
        };
        index += 1;
        let is_h264 = matches!(
            // SAFETY: 只读属性。
            unsafe { available.GetGUID(&MF_MT_SUBTYPE) },
            Ok(subtype) if subtype == MFVideoFormat_H264
        );
        if !is_h264 {
            continue;
        }
        let _ = mt_set_u32(
            &available,
            &MF_MT_AVG_BITRATE,
            cfg.bitrate_kbps.saturating_mul(1000),
        );
        let _ = mt_set_u64(
            &available,
            &MF_MT_FRAME_SIZE,
            pack_size(cfg.width, cfg.height),
        );
        let _ = mt_set_u64(
            &available,
            &MF_MT_FRAME_RATE,
            pack_ratio(u32::from(cfg.fps), 1),
        );
        let _ = mt_set_u32(
            &available,
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0 as u32,
        );
        let _ = mt_set_u32(
            &available,
            &MF_MT_MPEG2_PROFILE,
            eAVEncH264VProfile_Main.0 as u32,
        );
        // SAFETY: available 是 MFT 给出的可接受类型。
        if unsafe { transform.SetOutputType(0, &available, 0) }.is_ok() {
            return Ok(());
        }
    }
    Err(CodecError::Platform(
        "找不到可用的 H.264 编码输出类型".into(),
    ))
}

/// 再设置 NV12 输入类型；失败时退回 MFT 给出的 NV12 可用类型。
fn set_encoder_input_type(transform: &IMFTransform, cfg: &EncoderConfig) -> Result<(), CodecError> {
    let mt = encoder_input_type(cfg)?;
    // SAFETY: transform 有效，mt 为完整输入类型。
    if unsafe { transform.SetInputType(0, &mt, 0) }.is_ok() {
        return Ok(());
    }
    debug!("编码器拒绝首选输入类型，尝试其可用类型");
    let mut index = 0u32;
    loop {
        // SAFETY: index 递增，MFT 返回错误即结束枚举。
        let available = match unsafe { transform.GetInputAvailableType(0, index) } {
            Ok(available) => available,
            Err(_) => break,
        };
        index += 1;
        let is_nv12 = matches!(
            // SAFETY: 只读属性。
            unsafe { available.GetGUID(&MF_MT_SUBTYPE) },
            Ok(subtype) if subtype == MFVideoFormat_NV12
        );
        if !is_nv12 {
            continue;
        }
        let _ = mt_set_u64(
            &available,
            &MF_MT_FRAME_SIZE,
            pack_size(cfg.width, cfg.height),
        );
        let _ = mt_set_u64(
            &available,
            &MF_MT_FRAME_RATE,
            pack_ratio(u32::from(cfg.fps), 1),
        );
        // SAFETY: available 是 MFT 给出的可接受类型。
        if unsafe { transform.SetInputType(0, &available, 0) }.is_ok() {
            return Ok(());
        }
    }
    Err(CodecError::Platform("编码器不接受 NV12 输入".into()))
}

/// 通过 ICodecAPI 设置低延迟、无 B 帧、码率控制等编码参数；这些都是尽力而为，某些硬件 MFT 只支持其中一部分，失败仅影响延迟/画质。
fn configure_encoder_codec_api(api: &ICodecAPI, cfg: &EncoderConfig) {
    if let Err(err) = codecapi::set_bool(api, &CODECAPI_AVLowLatencyMode, true) {
        debug!(error = %err, "编码器不支持低延迟模式");
    }
    if let Err(err) = codecapi::set_u32(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0) {
        debug!(error = %err, "编码器不支持设置 B 帧数量");
    }
    match codecapi::set_u32(
        api,
        &CODECAPI_AVEncCommonRateControlMode,
        eAVEncCommonRateControlMode_CBR.0 as u32,
    ) {
        Ok(()) => {}
        Err(_) => {
            if let Err(err) = codecapi::set_u32(
                api,
                &CODECAPI_AVEncCommonRateControlMode,
                eAVEncCommonRateControlMode_Quality.0 as u32,
            ) {
                debug!(error = %err, "编码器不支持设置码率控制模式");
            }
        }
    }
    if let Err(err) = codecapi::set_u32(
        api,
        &CODECAPI_AVEncCommonMeanBitRate,
        cfg.bitrate_kbps.saturating_mul(1000),
    ) {
        debug!(error = %err, "编码器不支持设置平均码率");
    }
    // 画质/速度权衡（CODECAPI_AVEncCommonQualityVsSpeed）在软件 MFT 上是负收益：默认 15.6~17.3 ms/帧，设成 50 或 100 都变成 19.8 ms，设成 0 与默认逐字节相同，不要再加回来。
}

pub(crate) fn enable_mft_low_latency(transform: &IMFTransform) {
    // SAFETY: 只是设置 MFT 属性，失败无关紧要。
    if let Ok(attributes) = unsafe { transform.GetAttributes() } {
        if let Err(err) = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) } {
            debug!(error = %err, "MFT 不支持 MF_LOW_LATENCY 属性");
        }
    }
}

/// 读取输出类型上的 MF_MT_MPEG_SEQUENCE_HEADER（SPS/PPS），归一化为 Annex-B。
fn read_sequence_header(transform: &IMFTransform) -> Option<Vec<u8>> {
    // SAFETY: 只读输出类型属性，失败返回 None。
    let mt = unsafe { transform.GetOutputCurrentType(0) }.ok()?;
    let size = unsafe { mt.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) }.ok()?;
    if size == 0 || size > 4096 {
        return None;
    }
    let mut blob = vec![0u8; size as usize];
    let mut written = 0u32;
    // SAFETY: blob 容量等于 size，GetBlob 最多写 size 字节。
    unsafe { mt.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut blob, Some(&mut written)) }.ok()?;
    blob.truncate((written.min(size)) as usize);
    if blob.is_empty() {
        None
    } else {
        match annexb::normalize(&blob) {
            Some(normalized) => Some(normalized),
            None => Some(blob),
        }
    }
}

/// 抽干编码器的所有可用输出，拼成 Annex-B 并检测关键帧。
fn pump_encoder_output(
    transform: &IMFTransform,
    cfg: &EncoderConfig,
    provides_samples: bool,
    info: &MFT_OUTPUT_STREAM_INFO,
) -> Result<(Vec<u8>, bool), CodecError> {
    let mut data: Vec<u8> = Vec::new();
    let mut keyframe = false;
    let mut rounds = 0usize;
    while rounds < MAX_OUTPUT_ROUNDS {
        rounds += 1;
        let mut out = MFT_OUTPUT_DATA_BUFFER::default();
        if !provides_samples {
            let min_size = cfg.width.saturating_mul(cfg.height).max(64 * 1024);
            out.pSample = ManuallyDrop::new(Some(create_output_sample(info, min_size)?));
        }
        let mut status = 0u32;
        // SAFETY: 输出数组长度为 1（单路输出），MFT 可能替换 pSample。
        let result =
            unsafe { transform.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status) };
        // SAFETY: 取回引用并在此处释放，避免 ManuallyDrop 泄漏。
        let sample = unsafe { ManuallyDrop::take(&mut out.pSample) };
        let events = unsafe { ManuallyDrop::take(&mut out.pEvents) };
        drop(events);
        match result {
            Ok(()) => {
                if let Some(sample) = sample {
                    let bytes = sample_bytes(&sample)?;
                    if !bytes.is_empty() {
                        let access_unit = annexb::normalize(&bytes).ok_or_else(|| {
                            CodecError::Platform("编码器输出了无法识别的码流".into())
                        })?;
                        let is_key = annexb::contains_idr(&access_unit);
                        if is_key && !annexb::contains_nal_type(&access_unit, 7) {
                            if let Some(header) = read_sequence_header(transform) {
                                data.extend_from_slice(&header);
                            }
                        }
                        keyframe |= is_key;
                        data.extend_from_slice(&access_unit);
                    }
                }
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                set_encoder_output_type(transform, cfg)?;
                continue;
            }
            Err(err) => return Err(platform_error("ProcessOutput(编码)", err)),
        }
    }
    Ok((data, keyframe))
}

/// Media Foundation H.264 编码器。
pub struct MftH264Encoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    cfg: EncoderConfig,
    frame_duration: i64,
    frame_index: i64,
    out_info: MFT_OUTPUT_STREAM_INFO,
    provides_samples: bool,
    /// 复用的 NV12 缓冲区，避免每帧分配。
    nv12: Vec<u8>,
    pending_keyframe: bool,
    /// 编码器是否支持 CODECAPI_AVEncVideoForceKeyFrame（首次失败后置 false）。
    force_keyframe_api: bool,
    backend: &'static str,
    /// 是否是异步 MFT。仅用于诊断输出。
    async_mft: bool,
    /// 事件驱动模式：true 时输入输出都必须由事件推进（NVENC 这类只认这条路）。
    async_driver: bool,
    /// 事件驱动模式下的事件源；同步驱动时为 None。
    event_source: Option<IMFMediaEventGenerator>,
    /// 事件驱动模式下"已拷贝好、还没被 MFT 索取"的帧。正常只有 1~2 帧。
    pending_samples: VecDeque<IMFSample>,
    /// 诊断计数：收到多少次 NeedInput / HaveOutput 事件（自检失败时打印）。
    ev_need_input: u32,
    ev_have_output: u32,
    /// 事件从头到尾一个都没出现过（等完窗口期也没有）：之后不再等待，直接按「出不了流」处理，免得每帧都白等一轮把采集线程拖慢。
    async_eventless: bool,
    /// 硬件编码器的 D3D11 纹理输入通道。None 表示走系统内存缓冲（软编与部分硬编）。
    textures: Option<d3d11::TexturePool>,
}

impl MftH264Encoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        Self::with_backend(cfg, EncoderBackend::Auto)
    }

    /// 按后端偏好创建编码器；Hardware 偏好下拿不到硬件就报错而不是静默降级——用户显式要求硬件时「悄悄用软件跑」会让性能对照和花屏排查都失去意义。
    pub fn with_backend(cfg: EncoderConfig, backend: EncoderBackend) -> Result<Self, CodecError> {
        Self::with_backend_and_adapter(cfg, backend, None)
    }

    /// 带「指定编码显卡」的创建入口：`adapter` 是 DXGI 适配器序号（`hrafnspan-dev adapters` / 端到端日志里能看到），`None` 表示自动（按适配器顺序逐个试，最后再让系统挑默认设备）。
    /// 手动指定时只试这一块卡——双显卡机器上「自动」可能挑到集显，而编码器拿到别家设备的表面会直接灾难性故障。
    pub fn with_backend_and_adapter(
        cfg: EncoderConfig,
        backend: EncoderBackend,
        adapter: Option<u32>,
    ) -> Result<Self, CodecError> {
        validate_encoder_config(&cfg)?;
        ensure_media_foundation()?;
        if backend == EncoderBackend::Software {
            return Self::create_software(cfg);
        }

        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        let mut last_error: Option<CodecError> = None;
        // 两趟：先只用同步 MFT，全都不可行才尝试解锁异步 MFT——同一台机器上可能同时存在两种硬件编码器，同步的调用模型最简单、验证最充分，异步只作为「没有同步实现时」的备选，保证已工作的路径不会被顶掉。
        // 硬件编码器只认自己那块显卡上的纹理：双显卡机器上默认适配器常是集显，编码器收到别的设备上的表面会在 ProcessOutput 上返回灾难性故障（0x8000FFFF）；所以对每个 DXGI 适配器各试一遍，每个适配器用全新的 MFT 实例（设备管理器绑定在实例上）。
        let adapters: Vec<Option<u32>> = match adapter {
            Some(index) => {
                let count = d3d11::adapter_names().len() as u32;
                if index >= count {
                    return Err(CodecError::InvalidConfig(format!(
                        "指定的编码显卡序号 {index} 超出范围（本机 {count} 个 DXGI 适配器，用 hrafnspan-dev adapters 查看）"
                    )));
                }
                vec![Some(index)]
            }
            None => {
                // 同名适配器只试一次：笔记本/远端会话里 DXGI 常把同一块卡报成好几条（每条对接一个输出），每条都要建设备、开编码会话、等事件，逐个自检会把会话启动拖掉好几秒。
                let names = d3d11::adapter_names();
                let mut seen: Vec<String> = Vec::new();
                let mut list: Vec<Option<u32>> = Vec::new();
                for (index, name) in names.iter().enumerate() {
                    if seen.iter().any(|n| n == name) {
                        continue;
                    }
                    seen.push(name.clone());
                    list.push(Some(index as u32));
                }
                // 最后再试一次"让系统挑默认设备"，覆盖虚拟适配器等无法显式指定的情况。
                list.push(None);
                list
            }
        };
        // 两趟驱动方式：先按「解锁后同步调用」（简单、验证充分），再按「事件驱动」——NVIDIA NVENC MFT 不接受 unlock，会一直返回 E_UNEXPECTED，只认 METransformNeedInput/HaveOutput。
        // 排障开关 HRAFNSPAN_ENCODER_DRIVE=sync|async 可以只留一趟：确认某块卡只认事件驱动后，就不必每次都先陪它失败一次（启动能快几百毫秒）。
        let drives: Vec<DriveMode> = match std::env::var("HRAFNSPAN_ENCODER_DRIVE").as_deref() {
            Ok("sync") => vec![DriveMode::Sync],
            Ok("async") => vec![DriveMode::Async],
            _ => vec![DriveMode::Sync, DriveMode::Async],
        };
        // 只枚举一次：HARDWARE|SYNCMFT 已能同时列出同步与异步硬件 MFT，重复枚举只会让自检翻倍。
        let activations = enumerate_mfts(
            &MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT,
            Some(&input_info),
            Some(&output_info),
        );
        // 自检总时限：一块卡要几百毫秒到一秒，多卡多组合会把启动拖到几秒，表现为「第一帧迟迟不来」；超过时限就当作「本机没有可用硬件编码器」立刻回退软编——产品路径上启动延迟比榨干硬件更重要。
        let budget = match backend {
            EncoderBackend::Hardware => std::time::Duration::from_secs(8),
            _ => std::time::Duration::from_secs(3),
        };
        let probe_start = std::time::Instant::now();
        let mut timed_out = false;
        for drive in drives {
            {
                for activate in &activations {
                    if probe_start.elapsed() > budget {
                        timed_out = true;
                        break;
                    }
                    // 带硬件标记的枚举结果里会混进微软的软件编码器（CMSH264EncoderMFT）：不排掉它，「硬件编码」其实一直是 CPU 在跑，两者输出字节完全相同。
                    let clsid = unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }.ok();
                    if clsid == Some(CMSH264EncoderMFT) {
                        debug!("枚举到微软软件编码器（带硬件标记），留给软件回退路径");
                        continue;
                    }

                    for adapter in &adapters {
                        if probe_start.elapsed() > budget {
                            timed_out = true;
                            break;
                        }
                        // 每个适配器都要一份全新的 MFT：设备管理器一旦绑定就不能换设备。
                        // SAFETY: activate 来自 MFTEnumEx，是有效的激活对象。
                        let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                            Ok(transform) => transform,
                            Err(err) => {
                                last_error = Some(platform_error("ActivateObject(编码)", err));
                                break;
                            }
                        };
                        // 同步 MFT 不需要第二趟；异步 MFT 两趟都要试。
                        if !is_async(&transform) && drive == DriveMode::Async {
                            continue;
                        }
                        match Self::from_transform(
                            transform,
                            cfg,
                            "mft-h264-hw",
                            backend,
                            *adapter,
                            drive,
                        ) {
                            Ok(mut encoder) => {
                                // 能配置不等于能出流：硬件 MFT 可能在 ProcessOutput 上直接失败，这里先编两帧验证，通不过就换下一个，绝不让它进产品路径。
                                if let Err(err) = encoder.self_test() {
                                    debug!(error = %err, adapter = ?adapter, drive = ?drive, "硬件编码器自检失败，跳过");
                                    last_error = Some(err);
                                    continue;
                                }
                                info!(backend = encoder.backend, adapter = ?adapter, drive = ?drive, "H.264 编码器就绪");
                                return Ok(encoder);
                            }
                            Err(err) => {
                                debug!(error = %err, adapter = ?adapter, "硬件编码器配置失败，尝试下一个");
                                last_error = Some(err);
                            }
                        }
                    }
                }
                if timed_out {
                    break;
                }
            }
        }
        if timed_out {
            warn!(
                budget_ms = budget.as_millis(),
                "硬件编码器自检超出时限，回退软件编码"
            );
        }

        if backend == EncoderBackend::Hardware {
            // 把最后一条底层错误带出来：用户要求硬件时最需要知道"为什么没有可用硬件"。
            let detail = match last_error {
                Some(err) => err.to_string(),
                None => "没有枚举到任何硬件编码器".to_string(),
            };
            return Err(CodecError::Platform(format!(
                "没有可用的硬件 H.264 编码器（可用 --encoder software 强制软编）：{detail}"
            )));
        }

        match Self::create_software(cfg) {
            Ok(encoder) => {
                info!(backend = encoder.backend, "H.264 编码器就绪");
                Ok(encoder)
            }
            Err(err) => Err(match last_error {
                Some(previous) => previous,
                None => err,
            }),
        }
    }

    /// 微软自带的软件 H.264 编码器，永远可用（保证产品不会因为显卡驱动问题彻底不可用）。
    fn create_software(cfg: EncoderConfig) -> Result<Self, CodecError> {
        // SAFETY: CLSID 为系统注册的微软软件编码器。
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| platform_error("CoCreateInstance(CMSH264EncoderMFT)", e))?;
        let encoder = Self::from_transform(
            transform,
            cfg,
            "mft-h264-sw",
            EncoderBackend::Software,
            None,
            DriveMode::Sync,
        )?;
        info!(backend = encoder.backend, "H.264 编码器就绪");
        Ok(encoder)
    }

    /// 编两帧纯黑画面做自检，确认这个编码器真的能出流：硬件 MFT 能枚举、能配置，ProcessOutput 却可能直接返回 E_UNEXPECTED（没有 D3D11 表面时如此）。
    /// 不在这里发现的话，用户看到的是「连上了但画面全黑」，而日志还写着走了硬编——排障方向会被彻底带偏。
    pub fn textured(&self) -> bool {
        self.textures.is_some()
    }

    fn self_test(&mut self) -> Result<(), CodecError> {
        let width = self.cfg.width;
        let height = self.cfg.height;
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        for px in bgra.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        let frame = FrameData::new(width, height, bgra);
        // 事件驱动的硬件 MFT 有自己的流水线：喂一帧不等于马上出一帧，所以自检按驱动方式给不同帧预算——同步驱动 2 帧足够，事件驱动给 8 帧。
        let budget = if self.async_driver { 8 } else { 2 };
        for index in 0..budget {
            let encoded = self.encode(&frame, index == 0)?;
            if !encoded.data.is_empty() {
                return Ok(());
            }
            if self.async_driver {
                // 硬件 MFT 是慢启动的（要建 D3D 设备、开 NVENC 会话、由内部线程把 NeedInput 排进事件队列），紧循环里一次 NO_WAIT 很可能什么都看不到，所以每帧给它一点真实时间而不是连着空转。
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        }
        // 事件驱动还有最后一段“排空”：最后一帧喂进去之后，输出可能晚几十毫秒才出现。
        if self.async_driver {
            for _ in 0..10 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                let (data, _) = self.pump_async()?;
                if !data.is_empty() {
                    return Ok(());
                }
            }
        }
        Err(CodecError::Platform(format!(
            "编码器自检失败：喂了 {budget} 帧都没有输出码流（drive={}，NeedInput={} HaveOutput={} 积压={}）",
            if self.async_driver { "Async" } else { "Sync" },
            self.ev_need_input,
            self.ev_have_output,
            self.pending_samples.len()
        )))
    }

    fn from_transform(
        transform: IMFTransform,
        cfg: EncoderConfig,
        backend: &'static str,
        preferred: EncoderBackend,
        adapter: Option<u32>,
        drive: DriveMode,
    ) -> Result<Self, CodecError> {
        // 解锁/取事件源都必须在设置媒体类型之前：类型设定后再改属性，多数 MFT 会拒绝。
        let async_mft = is_async(&transform);
        let async_driver = async_mft && drive == DriveMode::Async;
        if async_mft && !async_driver {
            if !unlock_async(&transform) {
                return Err(CodecError::Platform(format!(
                    "{backend}: 异步 MFT 解锁失败（无法用同步 API 驱动）"
                )));
            }
            debug!(backend, "异步 MFT 已解锁，改用同步调用驱动");
        }
        let event_source = if async_driver {
            // cast 只做 COM 接口查询，不改变 MFT 状态，也不需要 unsafe。
            match transform.cast::<IMFMediaEventGenerator>() {
                Ok(source) => {
                    debug!(
                        backend,
                        "异步 MFT 走事件驱动（不解锁，等 NeedInput/HaveOutput）"
                    );
                    Some(source)
                }
                Err(err) => {
                    return Err(CodecError::Platform(format!(
                        "{backend}: 异步 MFT 没有事件源，无法驱动: {err}"
                    )))
                }
            }
        } else {
            None
        };
        if preferred == EncoderBackend::Software && backend != "mft-h264-sw" {
            return Err(CodecError::InvalidConfig(
                "指定了软件后端，却拿到了硬件 MFT".to_string(),
            ));
        }
        // 低延迟与无 B 帧必须在设置媒体类型之前写入：之后再设，编码器仍会保留十几帧前瞻缓冲，首帧输出要等很久（640x480 要攒 14 帧）。
        let codec_api = transform.cast::<ICodecAPI>().ok();
        if let Some(api) = &codec_api {
            configure_encoder_codec_api(api, &cfg);
        }
        enable_mft_low_latency(&transform);

        // 硬件编码器优先走 D3D11 纹理输入：NVENC 只接受显卡表面，喂系统内存会在 ProcessOutput 上返回灾难性故障；设备管理器必须在设置媒体类型之前交给 MFT。
        // HRAFNSPAN_HW_TEX=off 强制退回系统内存输入，排障时用来区分「编码器不吃内存样本」与「把 D3D11 设备交给它之后它就不出声了」。
        let want_textures = backend == "mft-h264-hw"
            && std::env::var("HRAFNSPAN_HW_TEX")
                .map(|v| v != "off")
                .unwrap_or(true);
        let textures = if want_textures {
            match d3d11::TexturePool::new_on_adapter(adapter, cfg.width, cfg.height) {
                Ok(pool) => match pool.attach(&transform) {
                    Ok(()) => {
                        debug!(
                            device = pool.device_ptr(),
                            "硬件编码器改用 D3D11 纹理输入（设备管理器已交给 MFT）"
                        );
                        Some(pool)
                    }
                    Err(err) => {
                        debug!(error = %err, "把 D3D11 设备管理器交给 MFT 失败，硬件编码器退回内存输入");
                        None
                    }
                },
                Err(err) => {
                    debug!(error = %err, "建 D3D11 纹理失败，硬件编码器退回内存输入");
                    None
                }
            }
        } else {
            None
        };

        // 编码器要求先设置输出类型，再设置输入类型。
        set_encoder_output_type(&transform, &cfg)?;
        set_encoder_input_type(&transform, &cfg)?;
        begin_streaming(&transform);

        // SAFETY: 单路编码器，输出流 0 一定存在。
        let out_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| platform_error("GetOutputStreamInfo(编码)", e))?;
        let provides_samples =
            out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

        let nv12_len = (cfg.width as usize * cfg.height as usize * 3) / 2;
        Ok(Self {
            transform,
            codec_api,
            cfg,
            frame_duration: TICKS_PER_SECOND / i64::from(cfg.fps),
            frame_index: 0,
            out_info,
            provides_samples,
            nv12: vec![0u8; nv12_len],
            pending_keyframe: true,
            force_keyframe_api: true,
            backend,
            async_mft,
            async_driver,
            event_source,
            pending_samples: VecDeque::new(),
            ev_need_input: 0,
            ev_have_output: 0,
            async_eventless: false,
            textures,
        })
    }

    /// 实际使用的后端，便于诊断与测试输出。
    pub fn backend(&self) -> &'static str {
        self.backend
    }

    /// 是否走了异步 MFT（解锁后用同步 API 驱动）。硬件独显编码器多为 true。
    pub fn async_mft(&self) -> bool {
        self.async_mft
    }

    /// 事件驱动地推进一帧：把排队的样例在 NeedInput 时喂进去，在 HaveOutput 时取流。
    /// 只能「等 MFT 要」才 ProcessInput（主动喂会拿到 E_UNEXPECTED）；没有事件时立即返回（NO_WAIT），不能阻塞采集线程；一帧输入可能对应零帧输出，返回空数据由上层等下一帧。
    fn pump_async(&mut self) -> Result<(Vec<u8>, bool), CodecError> {
        let mut data: Vec<u8> = Vec::new();
        let mut keyframe = false;
        let mut handled = self.drain_async_events(&mut data, &mut keyframe)?;

        // 事件是异步投递的：刚 BeginStreaming 就抢着 NO_WAIT 查询，第一次很容易一个都看不到（实测 NVENC MFT 自检因此误判成「硬件不可用」）。
        // 所以只在一次都还没收到过事件时给一个很短的等待窗口，之后一律不阻塞——采集线程不能被编码器拖住。
        if handled == 0
            && self.ev_need_input == 0
            && self.ev_have_output == 0
            && !self.async_eventless
        {
            let mut waited = 0;
            while waited < ASYNC_FIRST_EVENT_WAIT_MS {
                std::thread::sleep(std::time::Duration::from_millis(1));
                waited += 1;
                handled = self.drain_async_events(&mut data, &mut keyframe)?;
                if handled > 0 {
                    break;
                }
            }
            if handled == 0 {
                self.async_eventless = true;
                warn!(
                    waited_ms = waited,
                    "异步编码器 {} ms 内没有发出任何 NeedInput/HaveOutput 事件：这个 MFT 的事件驱动不可用",
                    waited
                );
            } else {
                debug!(waited_ms = waited, "首个编码事件在等待窗口内到达");
            }
        }

        // 一次 NeedInput 之后往往紧跟着 HaveOutput：继续清空事件队列，直到没有事件为止。
        while handled > 0 {
            handled = self.drain_async_events(&mut data, &mut keyframe)?;
        }
        Ok((data, keyframe))
    }

    /// 把当前排队的事件一次处理完（非阻塞），返回处理了多少个事件。
    fn drain_async_events(
        &mut self,
        data: &mut Vec<u8>,
        keyframe: &mut bool,
    ) -> Result<usize, CodecError> {
        let Some(source) = self.event_source.clone() else {
            return Err(CodecError::Platform("异步编码器缺少事件源".into()));
        };
        let mut handled = 0usize;
        for _ in 0..MAX_OUTPUT_ROUNDS {
            // SAFETY: source 来自有效 MFT；NO_WAIT 只是查询待处理事件。
            let event: IMFMediaEvent = match unsafe { source.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => return Err(platform_error("GetEvent(编码)", err)),
            };
            // SAFETY: 事件对象由 MFT 产生，只读取类型与状态。
            let status = unsafe { event.GetStatus() }
                .map_err(|e| platform_error("MediaEvent::GetStatus", e))?;
            let kind =
                unsafe { event.GetType() }.map_err(|e| platform_error("MediaEvent::GetType", e))?;
            if status.is_err() {
                return Err(CodecError::Platform(format!(
                    "编码器事件失败（{}）: {status:?}",
                    if kind == METransformNeedInput.0 as u32 {
                        "NeedInput"
                    } else {
                        "HaveOutput"
                    }
                )));
            }
            if kind == METransformNeedInput.0 as u32 {
                self.ev_need_input += 1;
                if let Some(sample) = self.pending_samples.pop_front() {
                    // SAFETY: 单路输入流 0；sample 在本轮内保持有效。
                    unsafe { self.transform.ProcessInput(0, &sample, 0) }
                        .map_err(|e| platform_error("ProcessInput(编码/事件)", e))?;
                }
            } else if kind == METransformHaveOutput.0 as u32 {
                self.ev_have_output += 1;
                let (chunk, key) = pump_encoder_output(
                    &self.transform,
                    &self.cfg,
                    self.provides_samples,
                    &self.out_info,
                )?;
                data.extend_from_slice(&chunk);
                *keyframe |= key;
            }
            handled += 1;
        }
        Ok(handled)
    }

    fn force_keyframe(&mut self) {
        if !self.force_keyframe_api {
            return;
        }
        let Some(api) = self.codec_api.clone() else {
            self.force_keyframe_api = false;
            return;
        };
        if let Err(err) = codecapi::set_u32(&api, &CODECAPI_AVEncVideoForceKeyFrame, 1) {
            debug!(error = %err, "编码器不支持强制关键帧，改为依赖默认 GOP");
            self.force_keyframe_api = false;
        }
    }
}

impl VideoEncoder for MftH264Encoder {
    fn codec(&self) -> CodecId {
        CodecId::H264AnnexB
    }

    fn name(&self) -> &'static str {
        "mft-h264"
    }

    // 硬件与软件 MFT 是两条完全不同的性能路径（4K 下差一个数量级），会话日志必须写清到底哪条在跑。
    fn backend_label(&self) -> &'static str {
        self.backend
    }

    fn encode(
        &mut self,
        frame: &FrameData,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CodecError> {
        if frame.width != self.cfg.width || frame.height != self.cfg.height {
            return Err(CodecError::InvalidConfig(format!(
                "帧尺寸 {}x{} 与编码器 {}x{} 不一致",
                frame.width, frame.height, self.cfg.width, self.cfg.height
            )));
        }
        frame
            .validate()
            .map_err(|e| CodecError::InvalidConfig(format!("帧数据非法: {e}")))?;
        if frame.stride < self.cfg.width as usize * 4 {
            return Err(CodecError::InvalidConfig("stride 小于行宽".into()));
        }

        convert::bgra_to_nv12(
            &frame.bgra,
            frame.stride,
            self.cfg.width as usize,
            self.cfg.height as usize,
            &mut self.nv12,
        );

        let time = self.frame_index.saturating_mul(self.frame_duration);
        // 有纹理通道就走纹理：这里换的不是"传输方式"，而是编码器愿意接受的输入类型。
        let sample = match self.textures.as_mut() {
            Some(pool) => pool.sample(&self.nv12, time, self.frame_duration)?,
            None => sample_from_bytes(&self.nv12, time, self.frame_duration)?,
        };
        let want_key = force_keyframe || self.pending_keyframe || self.frame_index == 0;
        if want_key {
            self.force_keyframe();
        }

        // 事件驱动模式：样例先入队，等 MFT 发出 NeedInput 再喂，谁也不能抢跑。
        if self.async_driver {
            if self.pending_samples.len() >= MAX_PENDING_INPUT {
                // 采集快过编码时不能无限堆样例：丢最旧的，与上层"有界队列、延迟优先"一致。
                self.pending_samples.pop_front();
                debug!("异步编码器积压，丢弃最旧的一帧");
            }
            self.pending_samples.push_back(sample);
            let (data, keyframe) = self.pump_async()?;
            self.frame_index += 1;
            if want_key {
                self.pending_keyframe = false;
            }
            if data.is_empty() {
                debug!("编码器尚未产出（事件驱动延迟帧），本次返回空数据");
            }
            return Ok(EncodedFrame { data, keyframe });
        }

        let transform = self.transform.clone();
        let mut data: Vec<u8> = Vec::new();
        let mut keyframe = false;

        // SAFETY: 同步 MFT，单线程调用；sample 在本次调用内保持有效。
        let mut result = unsafe { transform.ProcessInput(0, &sample, 0) };
        if let Err(err) = &result {
            if err.code() == MF_E_NOTACCEPTING {
                // 编码器还在处理上一帧：先把已有输出取出并入本帧，然后重试输入。
                let (pending, pending_key) = pump_encoder_output(
                    &transform,
                    &self.cfg,
                    self.provides_samples,
                    &self.out_info,
                )?;
                data.extend_from_slice(&pending);
                keyframe |= pending_key;
                result = unsafe { transform.ProcessInput(0, &sample, 0) };
            }
        }
        result.map_err(|e| platform_error("ProcessInput(编码)", e))?;

        let (output, output_key) =
            pump_encoder_output(&transform, &self.cfg, self.provides_samples, &self.out_info)?;
        data.extend_from_slice(&output);
        keyframe |= output_key;

        self.frame_index += 1;
        if want_key {
            self.pending_keyframe = false;
        }
        if data.is_empty() {
            debug!("编码器尚未产出（延迟帧），本次返回空数据");
        }
        Ok(EncodedFrame { data, keyframe })
    }

    fn request_keyframe(&mut self) {
        self.pending_keyframe = true;
    }

    fn set_bitrate(&mut self, kbps: u32) -> bool {
        // 有些硬件 MFT 只允许在 StartStream 之前设码率，运行中调用会返回错误：这里如实返回 false，让上层日志能看出「没生效」，而不是以为调过了。
        let Some(api) = &self.codec_api else {
            return false;
        };
        codecapi::set_u32(
            api,
            &CODECAPI_AVEncCommonMeanBitRate,
            kbps.saturating_mul(1000),
        )
        .is_ok()
    }
}

// SAFETY: MFT 有线程亲和性，这里只保证对象可以被整体转移到另一个线程（例如移交给采集线程），创建与使用始终在同一个线程上串行进行，不会并发访问。
unsafe impl Send for MftH264Encoder {}
/// 解码器输入类型：H.264 Annex-B，带帧尺寸提示可提高协商成功率。
fn decoder_input_type(cfg: &EncoderConfig) -> Result<IMFMediaType, CodecError> {
    // SAFETY: 新建的空媒体类型，可写属性。
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| platform_error("MFCreateMediaType", e))?;
    mt_set_guid(&mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt_set_guid(&mt, &MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    mt_set_u64(&mt, &MF_MT_FRAME_SIZE, pack_size(cfg.width, cfg.height))?;
    mt_set_u64(
        &mt,
        &MF_MT_FRAME_RATE,
        pack_ratio(u32::from(cfg.fps.max(1)), 1),
    )?;
    mt_set_u32(
        &mt,
        &MF_MT_INTERLACE_MODE,
        MFVideoInterlace_Progressive.0 as u32,
    )?;
    Ok(mt)
}

pub(crate) fn set_decoder_input_type(
    transform: &IMFTransform,
    cfg: &EncoderConfig,
) -> Result<(), CodecError> {
    let mt = decoder_input_type(cfg)?;
    // SAFETY: transform 有效，mt 为完整输入类型。
    if unsafe { transform.SetInputType(0, &mt, 0) }.is_ok() {
        return Ok(());
    }
    // 部分解码器不接受带帧尺寸的输入类型，只给 subtype 再试一次。
    // SAFETY: 新建空媒体类型并设置属性。
    let minimal =
        unsafe { MFCreateMediaType() }.map_err(|e| platform_error("MFCreateMediaType", e))?;
    mt_set_guid(&minimal, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt_set_guid(&minimal, &MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    // SAFETY: 只设输入类型，不启动数据流。
    unsafe { transform.SetInputType(0, &minimal, 0) }
        .map_err(|e| platform_error("SetInputType(解码)", e))
}

/// 解码器输出可能不是 NV12，这里统一映射到支持的 YUV 布局。
fn decoder_yuv_format(mt: &IMFMediaType) -> Option<convert::YuvFormat> {
    // SAFETY: 只读 subtype 属性。
    let subtype = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) }.ok()?;
    convert::YuvFormat::from_subtype(&subtype)
}

/// 协商解码输出为可转换的 YUV（优先 NV12），并记录编码尺寸与显示尺寸。
struct DecoderOutputInfo {
    format: convert::YuvFormat,
    coded_width: u32,
    coded_height: u32,
    visible_width: u32,
    visible_height: u32,
}

fn negotiate_decoder_output(
    transform: &IMFTransform,
    cfg: &EncoderConfig,
) -> Result<DecoderOutputInfo, CodecError> {
    // 首选 NV12，并要求编码尺寸与配置一致。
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
    mt_set_u32(&preferred, &MF_MT_DEFAULT_STRIDE, cfg.width)?;

    let chosen = match unsafe { transform.SetOutputType(0, &preferred, 0) } {
        Ok(()) => preferred,
        Err(err) => {
            debug!(error = %err, "解码器不接受首选 NV12 输出，改为枚举可用类型");
            let mut found: Option<IMFMediaType> = None;
            let mut index = 0u32;
            loop {
                // SAFETY: index 递增，返回错误即结束枚举。
                let available = match unsafe { transform.GetOutputAvailableType(0, index) } {
                    Ok(available) => available,
                    Err(_) => break,
                };
                index += 1;
                if decoder_yuv_format(&available).is_none() {
                    continue;
                }
                if let Ok(size) = unsafe { available.GetUINT64(&MF_MT_FRAME_SIZE) } {
                    let (w, h) = unpack_size(size);
                    let _ = mt_set_u64(&available, &MF_MT_FRAME_SIZE, pack_size(w, h));
                    let _ = mt_set_u32(&available, &MF_MT_DEFAULT_STRIDE, w);
                }
                // SAFETY: 只设输出类型，尚未开始解码。
                if unsafe { transform.SetOutputType(0, &available, 0) }.is_ok() {
                    found = Some(available);
                    break;
                }
            }
            found.ok_or_else(|| CodecError::Platform("找不到可用的 H.264 解码输出类型".into()))?
        }
    };

    let format = decoder_yuv_format(&chosen)
        .ok_or_else(|| CodecError::Platform("解码输出颜色空间不受支持".into()))?;
    let (coded_width, coded_height) = match unsafe { chosen.GetUINT64(&MF_MT_FRAME_SIZE) } {
        Ok(size) => unpack_size(size),
        Err(_) => (cfg.width, cfg.height),
    };
    if coded_width == 0 || coded_height == 0 {
        return Err(CodecError::Platform("解码输出尺寸为 0".into()));
    }
    let (mut visible_width, mut visible_height) = (coded_width, coded_height);
    // 少数解码器会在裁剪信息里给出真实显示尺寸（H.264 编码高度补齐到宏块边界）。
    if let Ok(size) = unsafe { chosen.GetUINT64(&MF_MT_MINIMUM_DISPLAY_APERTURE) } {
        let (right, bottom) = unpack_size(size);
        if right > 0 && bottom > 0 && right <= coded_width && bottom <= coded_height {
            visible_width = right;
            visible_height = bottom;
        }
    }
    debug!(
        format = format.name(),
        coded_width, coded_height, visible_width, visible_height, "解码输出已协商"
    );
    Ok(DecoderOutputInfo {
        format,
        coded_width,
        coded_height,
        visible_width,
        visible_height,
    })
}

/// Media Foundation H.264 解码器。
pub struct MftH264Decoder {
    transform: IMFTransform,
    output: DecoderOutputInfo,
    out_info: MFT_OUTPUT_STREAM_INFO,
    provides_samples: bool,
    /// 已传递给解码器的时间戳计数，仅用于输出样本的时间戳递增。
    next_pts: i64,
    backend: &'static str,
}

impl MftH264Decoder {
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        Self::new_with(cfg, crate::DecoderBackend::Auto)
    }

    /// 按后端偏好创建解码器；`Hardware` 时枚举不到硬件解码器就报错，绝不静默退回软解——「以为在硬解、其实 CPU 在跑」正是要查的问题。
    pub fn new_with(
        cfg: EncoderConfig,
        backend: crate::DecoderBackend,
    ) -> Result<Self, CodecError> {
        ensure_media_foundation()?;

        let input_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };

        // 只用软解时直接跳到微软软解，连硬件枚举都不做（枚举本身会拉起驱动）。
        if backend == crate::DecoderBackend::Software {
            let transform: IMFTransform =
                unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                    .map_err(|e| platform_error("CoCreateInstance(CMSH264DecoderMFT)", e))?;
            let decoder = Self::from_transform(transform, cfg, "mft-h264-sw")?;
            info!(backend = decoder.backend, "H.264 解码器就绪（强制软解）");
            return Ok(decoder);
        }

        let mut last_error: Option<CodecError> = None;
        // Hardware 只走硬件枚举；Auto 在硬件全失败后再退回软解。
        let mut rounds = vec![
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT,
            MFT_ENUM_FLAG_HARDWARE,
        ];
        if backend == crate::DecoderBackend::Auto {
            rounds.push(MFT_ENUM_FLAG_SYNCMFT);
        }
        for flags in rounds {
            for activate in
                enumerate_mfts(&MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input_info), None)
            {
                // SAFETY: activate 来自 MFTEnumEx，是有效的激活对象。
                let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                    Ok(transform) => transform,
                    Err(err) => {
                        last_error = Some(platform_error("ActivateObject(解码)", err));
                        continue;
                    }
                };
                if is_async(&transform) && !unlock_async(&transform) {
                    debug!("异步硬件解码器解锁失败，跳过");
                    continue;
                }
                let name = if backend == crate::DecoderBackend::Hardware {
                    "mft-h264-hw-only"
                } else {
                    "mft-h264-hw"
                };
                match Self::from_transform(transform, cfg, name) {
                    Ok(decoder) => {
                        info!(
                            backend = decoder.backend,
                            forced = backend.as_str(),
                            "H.264 解码器就绪"
                        );
                        return Ok(decoder);
                    }
                    Err(err) => {
                        debug!(error = %err, "硬件解码器配置失败，尝试下一个");
                        last_error = Some(err);
                    }
                }
            }
        }

        // 要求只用硬件却一个都没配起来：明确失败，不偷偷降级。
        if backend == crate::DecoderBackend::Hardware {
            return Err(last_error
                .unwrap_or_else(|| CodecError::Platform("没有可用的硬件 H.264 解码器".into())));
        }

        // SAFETY: CLSID 为系统注册的微软软件解码器。
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
                .map_err(|e| platform_error("CoCreateInstance(CMSH264DecoderMFT)", e))?;
        match Self::from_transform(transform, cfg, "mft-h264-sw") {
            Ok(decoder) => {
                info!(backend = decoder.backend, "H.264 解码器就绪");
                Ok(decoder)
            }
            Err(err) => Err(match last_error {
                Some(previous) => previous,
                None => err,
            }),
        }
    }

    fn from_transform(
        transform: IMFTransform,
        cfg: EncoderConfig,
        backend: &'static str,
    ) -> Result<Self, CodecError> {
        // 解码器默认会缓存多帧做输出重排，未开低延迟时 ProcessOutput 在流结束前一直返回 NEED_MORE_INPUT（要缓存十几帧）；和编码器一样，这个开关必须在设置媒体类型之前写入才生效。
        if let Ok(api) = transform.cast::<ICodecAPI>() {
            if let Err(err) = codecapi::set_bool(&api, &CODECAPI_AVLowLatencyMode, true) {
                debug!(error = %err, "解码器不支持低延迟模式");
            }
        }
        enable_mft_low_latency(&transform);

        // 解码器要求先设置输入类型，再设置输出类型。
        set_decoder_input_type(&transform, &cfg)?;
        let output = negotiate_decoder_output(&transform, &cfg)?;
        // SAFETY: 单路解码器，输出流 0 一定存在。
        let out_info = unsafe { transform.GetOutputStreamInfo(0) }
            .map_err(|e| platform_error("GetOutputStreamInfo(解码)", e))?;
        let provides_samples =
            out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        Ok(Self {
            transform,
            output,
            out_info,
            provides_samples,
            next_pts: 0,
            backend,
        })
    }

    /// 实际使用的后端，便于诊断与测试输出。
    pub fn backend(&self) -> &'static str {
        self.backend
    }

    fn renegotiate(&mut self) -> Result<(), CodecError> {
        let cfg = EncoderConfig {
            width: self.output.coded_width,
            height: self.output.coded_height,
            fps: 30,
            bitrate_kbps: 0,
        };
        self.output = negotiate_decoder_output(&self.transform, &cfg)?;
        // SAFETY: 输出类型变化后流信息也可能变化。
        self.out_info = unsafe { self.transform.GetOutputStreamInfo(0) }
            .map_err(|e| platform_error("GetOutputStreamInfo(解码)", e))?;
        self.provides_samples =
            self.out_info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        Ok(())
    }

    /// 把一个输出样本转换成 BGRA，按显示尺寸裁剪。
    fn convert_sample(&self, sample: &IMFSample) -> Result<DecodedFrame, CodecError> {
        // SAFETY: 样本存在，转换失败时返回错误。
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| platform_error("ConvertToContiguousBuffer", e))?;

        let info = &self.output;
        let (width, height) = (info.visible_width, info.visible_height);
        let mut bgra = vec![0u8; width as usize * height as usize * 4];

        // 优先走 IMF2DBuffer 取得真实步长；有的缓冲只支持一维 Lock。
        // SAFETY: 只查询接口，失败则退回一维锁定。
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            // SAFETY: Lock2D 成功时 data 有效直到 Unlock2D，data 长度由编码尺寸与 pitch 决定。
            let locked = unsafe { buffer2d.Lock2D(&mut data, &mut pitch) };
            if locked.is_ok() {
                if data.is_null() || pitch == 0 {
                    // SAFETY: 与上面的 Lock2D 成对解锁。
                    let _ = unsafe { buffer2d.Unlock2D() };
                } else {
                    // SAFETY: data 指向 pitch 行距、coded_height 行的有效内存。
                    unsafe {
                        convert::yuv_to_bgra(
                            info.format,
                            data,
                            pitch as isize,
                            info.coded_height as usize,
                            width as usize,
                            height as usize,
                            &mut bgra,
                        );
                    }
                    // SAFETY: 与上面的 Lock2D 成对解锁。
                    let _ = unsafe { buffer2d.Unlock2D() };
                    return Ok(DecodedFrame::cpu(width, height, bgra));
                }
            }
        }

        let mut data: *mut u8 = std::ptr::null_mut();
        let mut length: u32 = 0;
        // SAFETY: Lock 成功时 data 有效直到 Unlock。
        let locked = unsafe { buffer.Lock(&mut data, None, Some(&mut length)) };
        if locked.is_err() || data.is_null() {
            if locked.is_ok() {
                // SAFETY: 与上面的 Lock 成对解锁。
                let _ = unsafe { buffer.Unlock() };
            }
            return Err(CodecError::Platform("解码缓冲无法锁定".into()));
        }
        // 一维锁定时假设紧密排列，行距等于编码宽度。
        let pitch = info.coded_width as isize;
        // SAFETY: data 至少有 length 字节，coded_height 行紧密排列。
        unsafe {
            convert::yuv_to_bgra(
                info.format,
                data,
                pitch,
                info.coded_height as usize,
                width as usize,
                height as usize,
                &mut bgra,
            );
        }
        // SAFETY: 与上面的 Lock 成对解锁。
        let _ = unsafe { buffer.Unlock() };
        Ok(DecodedFrame::cpu(width, height, bgra))
    }

    /// 抽干解码器输出，返回所有已解码帧。
    fn pump(&mut self) -> Result<Vec<DecodedFrame>, CodecError> {
        let mut frames = Vec::new();
        let mut rounds = 0usize;
        while rounds < MAX_OUTPUT_ROUNDS {
            rounds += 1;
            let mut out = MFT_OUTPUT_DATA_BUFFER::default();
            if !self.provides_samples {
                // NV12 需要 1.5 倍像素字节数，留足余量避免 MFT 因缓冲区过小失败。
                let pixels = self
                    .output
                    .coded_width
                    .saturating_mul(self.output.coded_height);
                let min_size = pixels.saturating_add(pixels / 2).max(64 * 1024);
                let sample = create_output_sample(&self.out_info, min_size)?;
                out.pSample = ManuallyDrop::new(Some(sample));
            }
            let mut status = 0u32;
            // SAFETY: 输出数组长度为 1（单路输出），MFT 可能替换 pSample。
            let result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status)
            };
            // SAFETY: 取回引用并在此处释放。
            let sample = unsafe { ManuallyDrop::take(&mut out.pSample) };
            let events = unsafe { ManuallyDrop::take(&mut out.pEvents) };
            drop(events);
            match result {
                Ok(()) => {
                    if let Some(sample) = sample {
                        frames.push(self.convert_sample(&sample)?);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate()?;
                    continue;
                }
                Err(err) => return Err(platform_error("ProcessOutput(解码)", err)),
            }
        }
        Ok(frames)
    }
}

impl VideoDecoder for MftH264Decoder {
    fn codec(&self) -> CodecId {
        CodecId::H264AnnexB
    }

    fn name(&self) -> &'static str {
        // 带上 -hw/-sw：主控端日志、状态栏与「到底是不是硬解」的排查全靠这个名字。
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
        result.map_err(|e| platform_error("ProcessInput(解码)", e))?;

        frames.extend(self.pump()?);
        Ok(frames)
    }
}

// SAFETY: 与编码器同理，MFT 有线程亲和性，Send 只保证对象可以在线程间整体转移，实际调用始终在单一线程上串行发生。
unsafe impl Send for MftH264Decoder {}

/// 当前系统的 DXGI 适配器名字（诊断用：看纹理会被建在哪块显卡上）。
pub fn d3d11_adapters() -> Vec<String> {
    d3d11::adapter_names()
}

/// 单个（编码器 × 适配器）组合的诊断结果。
#[derive(Debug, Clone)]
pub struct HardwareEncoderProbe {
    /// 编码器 CLSID（同类型硬件编码器可能有多个实例）。
    pub clsid: String,
    /// 该 MFT 是否声明为异步（异步的必须解锁才能同步驱动）。
    pub async_mft: bool,
    /// 是否成功把 D3D11 设备管理器交给它（硬件编码器通常要求这一步）。
    pub d3d11_attached: bool,
    /// 适配器序号与名字（None 表示让系统挑默认设备）。
    pub adapter: Option<u32>,
    pub adapter_name: String,
    /// 哪种驱动方式出的流："Sync"（解锁后同步调用）或 "Async"（事件驱动）。
    pub drive: String,
    /// 自检是否真的编出了码流。
    pub encode_ok: bool,
    /// 失败原因（成功时为 None）。
    pub error: Option<String>,
}

/// 一种编码格式在本机注册的编码器 MFT 情况。
#[derive(Debug, Clone)]
pub struct EncoderCodecProbe {
    /// `h264` / `hevc` / `av1`（与 NVENC 侧的 `NvencCodec::label` 同一套说法）。
    pub codec: &'static str,
    /// 注册为硬件的编码器 MFT 数量。
    pub hardware: usize,
    /// 全部编码器 MFT 数量（含软件）。硬件与它的差就是软编 MFT 的数量。
    pub total: usize,
    /// 证据或失败原因。
    pub detail: String,
}

/// 逐个格式枚举注册表里的编码器 MFT：H.264 / H.265(HEVC) / AV1 各自有没有、是不是硬件。
/// 与 [`probe_hardware_encoders`] 分工：那个是「同一格式逐实例真编一帧」的深度自检（慢，只做 H.264），这个只问注册表；两者都走 MFTEnumEx，不存在「诊断一套枚举、选路另一套」的偏差。
pub fn probe_encoder_codecs() -> Vec<EncoderCodecProbe> {
    if ensure_media_foundation().is_err() {
        return vec![EncoderCodecProbe {
            codec: "all",
            hardware: 0,
            total: 0,
            detail: "Media Foundation 初始化失败，无法枚举编码器 MFT".to_string(),
        }];
    }
    let input_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let specs: [(&'static str, &GUID); 3] = [
        ("h264", &MFVideoFormat_H264),
        ("hevc", &MFVideoFormat_HEVC),
        ("av1", &MFVideoFormat_AV1),
    ];
    let mut out = Vec::new();
    for (label, subtype) in specs {
        let output_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: *subtype,
        };
        let hardware = enumerate_mfts(
            &MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_HARDWARE,
            Some(&input_info),
            Some(&output_info),
        )
        .len();
        let total = enumerate_mfts(
            &MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_ALL,
            Some(&input_info),
            Some(&output_info),
        )
        .len();
        let detail = if total == 0 {
            format!("注册表里没有 {label} 编码器 MFT（系统未安装对应编码器组件）")
        } else {
            format!("注册表：硬件 {hardware} 个 / 全部 {total} 个")
        };
        out.push(EncoderCodecProbe {
            codec: label,
            hardware,
            total,
            detail,
        });
    }
    out
}

/// 逐个硬件编码器 × 逐个 DXGI 适配器做一次真实自检，返回完整诊断表：显卡厂商的 MFT 封装差异极大（有的只吃 D3D11 表面，有的必须异步事件模型），这里把「卡在哪一步」摊开。
pub fn probe_hardware_encoders(cfg: EncoderConfig) -> Vec<HardwareEncoderProbe> {
    let mut results = Vec::new();
    if ensure_media_foundation().is_err() || validate_encoder_config(&cfg).is_err() {
        return results;
    }
    let input_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output_info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let activations = enumerate_mfts(
        &MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG_HARDWARE,
        Some(&input_info),
        Some(&output_info),
    );
    let adapters = d3d11::adapter_names();
    for activate in &activations {
        // SAFETY: activate 来自 MFTEnumEx，是有效的激活对象。
        let clsid = unsafe { activate.GetGUID(&MFT_TRANSFORM_CLSID_Attribute) }
            .map(|guid| format!("{guid:?}"))
            .unwrap_or_else(|_| "unknown".to_string());
        // SAFETY: 同上。
        let Ok(peek): Result<IMFTransform, _> = (unsafe { activate.ActivateObject() }) else {
            continue;
        };
        let async_mft = is_async(&peek);
        drop(peek);
        let mut candidates: Vec<Option<u32>> = (0..adapters.len() as u32).map(Some).collect();
        // 最后再试默认设备：某些虚拟适配器不能显式指定。
        candidates.push(None);
        for adapter in candidates {
            let adapter_name = adapter
                .and_then(|index| adapters.get(index as usize).cloned())
                .unwrap_or_else(|| "default".to_string());
            let mut probe = HardwareEncoderProbe {
                clsid: clsid.clone(),
                async_mft,
                d3d11_attached: false,
                adapter,
                adapter_name,
                drive: String::new(),
                encode_ok: false,
                error: None,
            };
            // 两种驱动方式都试：解锁同步对多数 MFT 可用，NVENC 只认事件驱动——排障时最需要知道的就是「卡在哪一种驱动上」，逐种尝试并保留最后一次错误。
            let mut last_error: Option<String> = None;
            for drive in [DriveMode::Sync, DriveMode::Async] {
                // SAFETY: activate 仍有效，为每个组合取一个全新 MFT（设备管理器绑定实例）。
                let transform: IMFTransform = match unsafe { activate.ActivateObject() } {
                    Ok(transform) => transform,
                    Err(err) => {
                        last_error = Some(format!("激活失败: {err}"));
                        break;
                    }
                };
                if !is_async(&transform) && drive == DriveMode::Async {
                    continue;
                }
                match MftH264Encoder::from_transform(
                    transform,
                    cfg,
                    "mft-h264-hw",
                    EncoderBackend::Hardware,
                    adapter,
                    drive,
                ) {
                    Ok(mut encoder) => {
                        probe.d3d11_attached |= encoder.textured();
                        match encoder.self_test() {
                            Ok(()) => {
                                probe.encode_ok = true;
                                probe.drive = format!("{drive:?}");
                                last_error = None;
                                break;
                            }
                            Err(err) => last_error = Some(format!("{drive:?}: {err}")),
                        }
                    }
                    Err(err) => last_error = Some(format!("{drive:?}: {err}")),
                }
            }
            probe.error = last_error;
            results.push(probe);
        }
    }
    results
}
