//! NVIDIA NVENC 硬件 H.264 / HEVC 编码器（直接调 nvEncodeAPI64.dll）。
//!
//! Media Foundation 的 NVENC 封装（NVIDIA H.264 Encoder MFT）在同步与事件驱动两种方式下都出不了码流，唯一能真正用上显卡的办法是 LoadLibrary + 按偏移写结构体 + CUDA/D3D11 上传 NV12；结构体一律用「不透明字节缓冲 + 生成的偏移常量」表示（见 layout 模块），偏移由 C 编译器 offsetof 生成，不重抄带大量保留字段的 C 结构体。
//!
//! 三条输入路线：Host（CPU 转 NV12 直接写进 nvEncCreateInputBuffer 锁定的缓冲，不经过 register/map，作为基准与兜底）、Cuda（CPU 转 NV12 → cuMemcpyHtoD → 注册 CUDA 设备指针）、D3d11（显卡用 VideoProcessor 转 NV12 纹理 → 注册 DIRECTX 资源，生产默认）。三条路线都从 `select_adapter` 选出的同一块显卡出发，CUDA 上下文与 D3D11 设备按 LUID 对齐，避免「会话建在 A 卡、输入建在 B 卡」。
//!
//! 注册句柄必须写进 NV_ENC_MAP_INPUT_RESOURCE 的 registeredResource（偏移 16）；偏移 8 的 inputResource 已废弃，写那里会让所有路线 map 失败（CUDA 回 8、DIRECTX 回 20）。
//!
//! 双缓冲重叠（`--encode-overlap`，默认 off）：两槽位轮转 + enableEncodeAsync，让本帧的上传/Blt 与上一帧的编码并行；代价是输出晚一帧（第 N 次 encode 拿到第 N-1 帧的码流），帧号写在纹理与码流记录上，取码流前核对，槽位错乱时报错而不是串帧。

pub mod cuda;
pub mod gpu;
pub mod layout;

use gpu::GpuConverter;

use std::ffi::{c_char, c_void, CStr};

use hrafnspan_capture::FrameData;
use hrafnspan_proto::CodecId;

use crate::{CodecError, EncodedFrame, EncoderConfig, VideoEncoder};

// ---- 不透明结构体缓冲 -------------------------------------------------------

/// 与 C 结构体等长、按 16 字节对齐的字节缓冲；16 字节对齐一定满足结构体最严格的 8 字节指针成员。
#[repr(C, align(16))]
struct Aligned<const N: usize>([u8; N]);

impl<const N: usize> Aligned<N> {
    fn zeroed() -> Self {
        Self([0u8; N])
    }

    fn put_u32(&mut self, off: usize, v: u32) {
        debug_assert!(off + 4 <= N, "写越界: {off}+4 > {N}");
        // SAFETY: 调用方用生成的偏移常量，且 debug 断言保证在缓冲区内。
        unsafe { std::ptr::write_unaligned(self.0.as_mut_ptr().add(off) as *mut u32, v) }
    }

    fn put_i32(&mut self, off: usize, v: i32) {
        self.put_u32(off, v as u32);
    }

    fn put_u64(&mut self, off: usize, v: u64) {
        debug_assert!(off + 8 <= N, "写越界: {off}+8 > {N}");
        // SAFETY: 同上。
        unsafe { std::ptr::write_unaligned(self.0.as_mut_ptr().add(off) as *mut u64, v) }
    }

    fn put_ptr(&mut self, off: usize, v: *mut c_void) {
        self.put_u64(off, v as u64);
    }

    fn put_bytes(&mut self, off: usize, bytes: &[u8]) {
        debug_assert!(off + bytes.len() <= N, "写越界");
        self.0[off..off + bytes.len()].copy_from_slice(bytes);
    }

    fn get_u32(&self, off: usize) -> u32 {
        // SAFETY: 读的是同一块缓冲区内的 4 字节。
        unsafe { std::ptr::read_unaligned(self.0.as_ptr().add(off) as *const u32) }
    }

    fn get_u64(&self, off: usize) -> u64 {
        // SAFETY: 读的是同一块缓冲区内的 8 字节。
        unsafe { std::ptr::read_unaligned(self.0.as_ptr().add(off) as *const u64) }
    }

    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr() as *mut c_void
    }

    /// 整块内容（重配置时要原样拷贝一份 NV_ENC_INITIALIZE_PARAMS）。
    fn bytes(&self) -> &[u8] {
        &self.0
    }
}

type OpenSessionParams = Aligned<{ layout::SIZE_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS }>;
type InitParams = Aligned<{ layout::SIZE_NV_ENC_INITIALIZE_PARAMS }>;
type CodecConfig = Aligned<{ layout::SIZE_NV_ENC_CONFIG }>;
type PresetConfig = Aligned<{ layout::SIZE_NV_ENC_PRESET_CONFIG }>;
type CapsParam = Aligned<{ layout::SIZE_NV_ENC_CAPS_PARAM }>;
type ReconfigureParams = Aligned<{ layout::SIZE_NV_ENC_RECONFIGURE_PARAMS }>;
type PicParams = Aligned<{ layout::SIZE_NV_ENC_PIC_PARAMS }>;
type RegisterResource = Aligned<{ layout::SIZE_NV_ENC_REGISTER_RESOURCE }>;
type MapInput = Aligned<{ layout::SIZE_NV_ENC_MAP_INPUT_RESOURCE }>;
type CreateBitstream = Aligned<{ layout::SIZE_NV_ENC_CREATE_BITSTREAM_BUFFER }>;
type EventParams = Aligned<{ layout::SIZE_NV_ENC_EVENT_PARAMS }>;
type LockBitstream = Aligned<{ layout::SIZE_NV_ENC_LOCK_BITSTREAM }>;
type CreateInputBuffer = Aligned<{ layout::SIZE_NV_ENC_CREATE_INPUT_BUFFER }>;
type LockInputBuffer = Aligned<{ layout::SIZE_NV_ENC_LOCK_INPUT_BUFFER }>;
type ApiFunctionList = Aligned<{ layout::SIZE_NV_ENCODE_API_FUNCTION_LIST }>;

// ---- 状态码与函数签名 -------------------------------------------------------

type Status = u32;
const STATUS_OK: Status = 0;

type EncoderHandle = *mut c_void;
type RegisteredPtr = *mut c_void;
type MappedInputPtr = *mut c_void;
type BitstreamPtr = *mut c_void;
type InputBufferPtr = *mut c_void;

type FnOpenEncodeSessionEx = unsafe extern "system" fn(*mut c_void, *mut EncoderHandle) -> Status;
type FnGetEncodeGUIDs = unsafe extern "system" fn(EncoderHandle, *mut u8, u32, *mut u32) -> Status;
type FnInitializeEncoder = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnReconfigureEncoder = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnRegisterResource = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnUnregisterResource = unsafe extern "system" fn(EncoderHandle, RegisteredPtr) -> Status;
type FnMapInputResource = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnUnmapInputResource = unsafe extern "system" fn(EncoderHandle, MappedInputPtr) -> Status;
type FnCreateBitstreamBuffer = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnDestroyBitstreamBuffer = unsafe extern "system" fn(EncoderHandle, BitstreamPtr) -> Status;
type FnEncodePicture = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnLockBitstream = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnUnlockBitstream = unsafe extern "system" fn(EncoderHandle, BitstreamPtr) -> Status;
type FnDestroyEncoder = unsafe extern "system" fn(EncoderHandle) -> Status;
type FnGetLastErrorString = unsafe extern "system" fn(EncoderHandle) -> *const c_char;
type FnCreateInstance = unsafe extern "system" fn(*mut c_void) -> Status;
type FnGetMaxSupportedVersion = unsafe extern "system" fn(*mut u32) -> Status;
type FnGetPresetConfig =
    unsafe extern "system" fn(EncoderHandle, *const u8, *const u8, u32, *mut c_void) -> Status;
type FnGetEncodeCaps =
    unsafe extern "system" fn(EncoderHandle, *const u8, *mut c_void, *mut i32) -> Status;
type FnCreateInputBuffer = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnDestroyInputBuffer = unsafe extern "system" fn(EncoderHandle, InputBufferPtr) -> Status;
type FnLockInputBuffer = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnUnlockInputBuffer = unsafe extern "system" fn(EncoderHandle, InputBufferPtr) -> Status;
type FnRegisterAsyncEvent = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;
type FnUnregisterAsyncEvent = unsafe extern "system" fn(EncoderHandle, *mut c_void) -> Status;

/// nvEncodeAPI64.dll 与它的函数表。
struct Api {
    lib: windows::Win32::Foundation::HMODULE,
    table: Box<ApiFunctionList>,
}

impl Api {
    fn load() -> Result<Self, CodecError> {
        use windows::core::w;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        // 固定从 System32 加载：机器上可能同时存在 CUDA toolkit 带的同名 DLL，驱动自带的那个才与本机显卡/驱动匹配。
        // SAFETY: 静态宽字符串，句柄由 Drop 释放。
        let lib = unsafe { LoadLibraryW(w!("nvEncodeAPI64.dll")) }.map_err(|e| {
            CodecError::Platform(format!(
                "加载 nvEncodeAPI64.dll 失败（未装 NVIDIA 驱动？）: {e}"
            ))
        })?;
        // SAFETY: 导出名是 ASCII。
        let create = unsafe {
            GetProcAddress(
                lib,
                windows::core::PCSTR(c"NvEncodeAPICreateInstance".as_ptr().cast()),
            )
        }
        .ok_or_else(|| {
            CodecError::Platform("nvEncodeAPI64.dll 缺少 NvEncodeAPICreateInstance".into())
        })?;
        // SAFETY: 该导出的签名就是 NvEncodeAPICreateInstance（填函数表）。
        let create: FnCreateInstance = unsafe { std::mem::transmute_copy(&create) };

        let mut table = Box::new(ApiFunctionList::zeroed());
        // 函数表版本必须由调用方先写进去，驱动会校验。
        table.put_u32(0, layout::VER_FUNCTION_LIST);
        // SAFETY: create 接收的就是这个结构体指针，缓冲区尺寸与 C 结构体一致。
        let st = unsafe { create(table.ptr()) };
        if st != STATUS_OK {
            return Err(CodecError::Platform(format!(
                "NvEncodeAPICreateInstance 失败: 状态码 {st}（nvEncodeAPI 版本 {}.{}）",
                layout::VERSION_MAJOR,
                layout::VERSION_MINOR
            )));
        }
        let api = Self { lib, table };
        // 驱动支持的 API 版本低于头文件时，后面的结构体版本校验必然失败；先记进日志，排障时一眼能看出是「头文件比驱动新」。
        if let Ok(version) = api.max_supported_version() {
            // 编码方式见 nvEncodeAPI.h：低 4 位是次版本，其余位是主版本。
            let major = version >> 4;
            let minor = version & 0xf;
            if (major, minor) < (layout::VERSION_MAJOR, layout::VERSION_MINOR) {
                tracing::warn!(
                    event = "nvenc_api_old",
                    driver_major = major,
                    driver_minor = minor,
                    header_major = layout::VERSION_MAJOR,
                    header_minor = layout::VERSION_MINOR,
                    "驱动的 NVENC API 比编译时头文件旧，初始化会返回 INVALID_VERSION（升级显卡驱动）"
                );
            }
        }
        Ok(api)
    }

    fn max_supported_version(&self) -> Result<u32, CodecError> {
        use windows::Win32::System::LibraryLoader::GetProcAddress;
        // SAFETY: 导出名是 ASCII。
        let f = unsafe {
            GetProcAddress(
                self.lib,
                windows::core::PCSTR(c"NvEncodeAPIGetMaxSupportedVersion".as_ptr().cast()),
            )
        }
        .ok_or_else(|| CodecError::Platform("缺少 NvEncodeAPIGetMaxSupportedVersion".into()))?;
        // SAFETY: 该导出只写一个 u32。
        let f: FnGetMaxSupportedVersion = unsafe { std::mem::transmute_copy(&f) };
        let mut version = 0u32;
        // SAFETY: 出参是本地 u32。
        let st = unsafe { f(&mut version) };
        if st != STATUS_OK {
            return Err(CodecError::Platform(format!(
                "NvEncodeAPIGetMaxSupportedVersion 失败: {st}"
            )));
        }
        Ok(version)
    }

    fn raw(&self, off: usize) -> usize {
        self.table.get_u64(off) as usize
    }

    unsafe fn open_session_ex(&self, params: *mut c_void, enc: *mut EncoderHandle) -> Status {
        let f: FnOpenEncodeSessionEx = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncOpenEncodeSessionEx),
            )
        };
        unsafe { f(params, enc) }
    }

    unsafe fn get_encode_guids(
        &self,
        enc: EncoderHandle,
        guids: *mut u8,
        capacity: u32,
        count: *mut u32,
    ) -> Status {
        let f: FnGetEncodeGUIDs = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetEncodeGUIDs),
            )
        };
        unsafe { f(enc, guids, capacity, count) }
    }

    unsafe fn get_preset_config(
        &self,
        enc: EncoderHandle,
        encode_guid: *const u8,
        preset_guid: *const u8,
        tuning: u32,
        out: *mut c_void,
    ) -> Status {
        let f: FnGetPresetConfig = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetEncodePresetConfigEx),
            )
        };
        unsafe { f(enc, encode_guid, preset_guid, tuning, out) }
    }

    /// 查询一项编码能力（数值由 NVENC 定义，越大越「新」的功能）；必须带上编码格式 GUID——同一块卡对 H.264 与 HEVC 的能力可以不同。
    fn encode_cap(&self, enc: EncoderHandle, codec: NvencCodec, cap: u32) -> Option<i32> {
        let f: FnGetEncodeCaps = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetEncodeCaps),
            )
        };
        let mut params = CapsParam::zeroed();
        params.put_u32(0, layout::VER_CAPS_PARAM);
        params.put_u32(layout::OFF_NV_ENC_CAPS_PARAM_capsToQuery, cap);
        let mut value = 0i32;
        // SAFETY: GUID 常量 16 字节；params 与出参都是本地缓冲。
        let guid = codec.guid();
        let st = unsafe { f(enc, guid.as_ptr(), params.ptr(), &mut value) };
        (st == STATUS_OK).then_some(value)
    }

    unsafe fn initialize_encoder(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnInitializeEncoder = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncInitializeEncoder),
            )
        };
        unsafe { f(enc, params) }
    }

    /// 会话内改参数（本项目只用来改码率）。
    unsafe fn reconfigure_encoder(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnReconfigureEncoder = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncReconfigureEncoder),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn register_resource(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnRegisterResource = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncRegisterResource),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn unregister_resource(&self, enc: EncoderHandle, res: RegisteredPtr) -> Status {
        let f: FnUnregisterResource = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnregisterResource),
            )
        };
        unsafe { f(enc, res) }
    }

    unsafe fn map_input(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnMapInputResource = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncMapInputResource),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn unmap_input(&self, enc: EncoderHandle, mapped: MappedInputPtr) -> Status {
        let f: FnUnmapInputResource = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnmapInputResource),
            )
        };
        unsafe { f(enc, mapped) }
    }

    unsafe fn create_input_buffer(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnCreateInputBuffer = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncCreateInputBuffer),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn destroy_input_buffer(&self, enc: EncoderHandle, buf: InputBufferPtr) -> Status {
        let f: FnDestroyInputBuffer = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncDestroyInputBuffer),
            )
        };
        unsafe { f(enc, buf) }
    }

    unsafe fn lock_input_buffer(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnLockInputBuffer = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncLockInputBuffer),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn unlock_input_buffer(&self, enc: EncoderHandle, buf: InputBufferPtr) -> Status {
        let f: FnUnlockInputBuffer = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnlockInputBuffer),
            )
        };
        unsafe { f(enc, buf) }
    }

    unsafe fn create_bitstream(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnCreateBitstreamBuffer = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncCreateBitstreamBuffer),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn destroy_bitstream(&self, enc: EncoderHandle, buf: BitstreamPtr) -> Status {
        let f: FnDestroyBitstreamBuffer = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncDestroyBitstreamBuffer),
            )
        };
        unsafe { f(enc, buf) }
    }

    unsafe fn encode_picture(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnEncodePicture = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncEncodePicture),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn lock_bitstream(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnLockBitstream = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncLockBitstream),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn unlock_bitstream(&self, enc: EncoderHandle, buf: BitstreamPtr) -> Status {
        let f: FnUnlockBitstream = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnlockBitstream),
            )
        };
        unsafe { f(enc, buf) }
    }

    /// 注册/注销「这一帧编完了」的完成事件（异步模式必需）。
    unsafe fn register_async_event(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnRegisterAsyncEvent = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncRegisterAsyncEvent),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn unregister_async_event(&self, enc: EncoderHandle, params: *mut c_void) -> Status {
        let f: FnUnregisterAsyncEvent = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnregisterAsyncEvent),
            )
        };
        unsafe { f(enc, params) }
    }

    unsafe fn destroy_encoder(&self, enc: EncoderHandle) -> Status {
        let f: FnDestroyEncoder = unsafe {
            std::mem::transmute(
                self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncDestroyEncoder),
            )
        };
        unsafe { f(enc) }
    }

    fn last_error(&self, enc: EncoderHandle) -> String {
        if enc.is_null() {
            return "（无编码器句柄）".to_string();
        }
        let f: FnGetLastErrorString = match std::panic::catch_unwind(|| {
            self.raw(layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncGetLastErrorString)
        }) {
            Ok(v) => unsafe { std::mem::transmute::<usize, FnGetLastErrorString>(v) },
            Err(_) => return "（取错误串失败）".to_string(),
        };
        // SAFETY: 传的是本模块创建的编码器句柄；返回静态字符串。
        let p = unsafe { f(enc) };
        if p.is_null() {
            return "（未知错误）".to_string();
        }
        // SAFETY: 驱动保证返回 NUL 结尾字符串。
        unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        if !self.lib.is_invalid() {
            // SAFETY: 句柄来自 LoadLibraryW，只释放一次。
            unsafe {
                let _ = windows::Win32::Foundation::FreeLibrary(self.lib);
            }
        }
    }
}

// ---- 输入缓冲拷贝 ------------------------------------------------------------

/// 把紧凑 NV12 按目标行跨距拷到驱动给的输入缓冲里；跨距等于宽度时就是一次大拷贝，否则按行拷（Y 平面 height 行、UV 平面 height/2 行）。
///
/// # Safety
/// `dst` 必须能放下 `dst_pitch * height * 3 / 2` 字节，且不与 `src` 重叠。
unsafe fn copy_nv12_pitched(
    src: &[u8],
    width: usize,
    height: usize,
    dst: *mut u8,
    dst_pitch: usize,
) {
    let y_len = width * height;
    if dst_pitch == width {
        // SAFETY: 调用方保证 dst 有 need 字节；两块缓冲不重叠。
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, y_len + y_len / 2) };
        return;
    }
    for y in 0..height {
        // SAFETY: 每行都落在 dst 的 Y 平面内（dst_pitch*height 字节）。
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.as_ptr().add(y * width),
                dst.add(y * dst_pitch),
                width,
            )
        };
    }
    let uv_plane = dst_pitch * height;
    for y in 0..height / 2 {
        // SAFETY: UV 平面同样按 dst_pitch 排，行数 height/2。
        unsafe {
            std::ptr::copy_nonoverlapping(
                src.as_ptr().add(y_len + y * width),
                dst.add(uv_plane + y * dst_pitch),
                width,
            )
        };
    }
}

// ---- 编码器 -----------------------------------------------------------------

/// 列出本机可用于 NVENC 的显卡（CUDA 视角），诊断工具与选卡逻辑共用。
pub fn devices() -> Result<Vec<cuda::CudaDevice>, CodecError> {
    let cuda = cuda::Cuda::load()?;
    Ok(cuda.devices())
}

/// 一块在 DXGI 里可见的适配器，以及它和 CUDA 设备的对应关系。
#[derive(Clone, Debug)]
pub struct AdapterEntry {
    /// DXGI 枚举序号（与 `--encoder-adapter`、`Nv12Texture::new_on_adapter` 同一套编号）。
    pub index: u32,
    pub name: String,
    pub luid: Option<[u8; 8]>,
    pub vendor_id: u32,
    pub device_id: u32,
    /// DXGI_ADAPTER_FLAG：2 表示软件适配器（如 Microsoft Basic Render Driver）。
    pub flags: u32,
    /// CUDA 设备号；None 表示这块适配器在 CUDA 里找不到同 LUID 的设备——本机那几块虚拟显示适配器就是这样（Description / VendorId / DeviceId 全伪装成同一张卡，CUDA 里却只有一块真卡）。
    pub cuda_index: Option<i32>,
}

impl AdapterEntry {
    /// 诊断用的单行描述（日志与探针命令共用）。
    pub fn describe(&self) -> String {
        format!(
            "DXGI {} {} luid={} vendor=0x{:04x} device=0x{:04x} flags={} cuda={}",
            self.index,
            self.name,
            luid_text(&self.luid),
            self.vendor_id,
            self.device_id,
            self.flags,
            self.cuda_index
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".to_string())
        )
    }
}

/// LUID 的日志文本：没有时打 unknown，避免日志里出现 000000:00000000 这种误导值。
pub fn luid_text(luid: &Option<[u8; 8]>) -> String {
    match luid {
        Some(l) => super::mft::d3d11::luid_string(l),
        None => "unknown".to_string(),
    }
}

/// 枚举本机所有 DXGI 适配器，并按 LUID 标注每个适配器对应的 CUDA 设备号；这是选卡的唯一数据源（序号给 D3D11 用，LUID→CUDA 设备号给 CUDA 会话用），CUDA 不可用时只是所有 cuda_index 都是 None。
pub fn adapters() -> Vec<AdapterEntry> {
    let cuda_devices = cuda::Cuda::load().map(|c| c.devices()).unwrap_or_default();
    super::mft::d3d11::adapter_infos()
        .into_iter()
        .map(|info| AdapterEntry {
            index: info.index,
            name: info.name,
            luid: info.luid,
            vendor_id: info.vendor_id,
            device_id: info.device_id,
            flags: info.flags,
            cuda_index: info.luid.and_then(|l| {
                cuda_devices
                    .iter()
                    .find(|d| d.luid == Some(l))
                    .map(|d| d.index)
            }),
        })
        .collect()
}

/// 选中的硬件编码适配器：三条输入路线都从这一份结果出发，保证会话与输入在同一块卡上。
#[derive(Clone, Debug)]
pub struct EncoderAdapter {
    /// DXGI 序号（建 D3D11 设备用）。
    pub dxgi_index: u32,
    pub name: String,
    pub luid: Option<[u8; 8]>,
    /// CUDA 设备号（开 CUDA 会话用）；None 表示这块卡在 CUDA 里没有对应设备。
    pub cuda_index: Option<i32>,
    /// 是用户显式指定（--encoder-adapter）还是自动挑的。
    pub explicit: bool,
}

/// 选择 NVENC 要用的那块显卡：`None`（auto）按 LUID 找「在 CUDA 里也有对应设备」的适配器，这才等价于真的 NVIDIA 卡——不能按名字找，虚拟显示适配器会把描述和厂商号都伪装成同一张卡。
pub fn select_adapter(adapter: Option<u32>) -> Result<EncoderAdapter, CodecError> {
    let list = adapters();
    if list.is_empty() {
        return Err(CodecError::Platform("DXGI 没有报告任何显示适配器".into()));
    }
    let picked = match adapter {
        Some(index) => {
            let found = list.iter().find(|a| a.index == index).cloned();
            let found = found.ok_or_else(|| {
                CodecError::InvalidConfig(format!(
                    "显卡序号 {index} 不存在（本机 DXGI 适配器：{}）",
                    list.iter()
                        .map(|a| a.describe())
                        .collect::<Vec<_>>()
                        .join("；")
                ))
            })?;
            if found.cuda_index.is_none() {
                tracing::warn!(
                    event = "encoder_adapter_no_cuda",
                    dxgi = found.index,
                    name = %found.name,
                    luid = %luid_text(&found.luid),
                    "选中的适配器在 CUDA 里没有对应设备，CUDA/系统内存路线会建不起会话"
                );
            }
            found
        }
        None => {
            let by_luid = list.iter().find(|a| a.cuda_index.is_some()).cloned();
            by_luid
                .or_else(|| {
                    // 退化：CUDA 驱动不可用时至少挑一块 NVIDIA 厂商号的卡。
                    list.iter().find(|a| a.vendor_id == 0x10DE).cloned()
                })
                .ok_or_else(|| {
                    CodecError::Platform(format!(
                        "没找到可用于 NVENC 的 NVIDIA 显卡（本机 DXGI 适配器：{}）",
                        list.iter()
                            .map(|a| a.describe())
                            .collect::<Vec<_>>()
                            .join("；")
                    ))
                })?
        }
    };
    tracing::info!(
        event = "encoder_adapter",
        dxgi = picked.index,
        name = %picked.name,
        luid = %luid_text(&picked.luid),
        cuda = ?picked.cuda_index,
        explicit = adapter.is_some(),
        "已选定硬件编码适配器"
    );
    Ok(EncoderAdapter {
        dxgi_index: picked.index,
        name: picked.name,
        luid: picked.luid,
        cuda_index: picked.cuda_index,
        explicit: adapter.is_some(),
    })
}

/// 进程级的「BGRA→NV12 在哪算」开关：默认搬到显卡（4K 上更快、1080p 相近但能把 CPU 时间让出来）；用进程级静态量而不是 EncoderConfig，因为它是部署策略，同一台机器所有会话该用同一种做法。
static GPU_CONVERT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// 设置是否把 BGRA→NV12 放到显卡上（命令行 `--gpu-convert on|off`）。
pub fn set_gpu_convert(enabled: bool) {
    GPU_CONVERT.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// 当前这条进程是否用显卡做色彩转换。
pub fn gpu_convert_enabled() -> bool {
    GPU_CONVERT.load(std::sync::atomic::Ordering::Relaxed)
}

/// 进程级「双缓冲重叠」开关（`--encode-overlap on|off`，默认 off）；与 GPU_CONVERT 同理，重建编码器（改分辨率、降级软编）时也要沿用同一个值。
static ENCODE_OVERLAP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 设置是否让「上传 + 色彩转换」与 NVENC 编码重叠（命令行 `--encode-overlap`）。
pub fn set_encode_overlap(enabled: bool) {
    ENCODE_OVERLAP.store(enabled, std::sync::atomic::Ordering::Relaxed);
}

/// 当前这条进程是否启用了双缓冲重叠。
pub fn encode_overlap_enabled() -> bool {
    ENCODE_OVERLAP.load(std::sync::atomic::Ordering::Relaxed)
}

/// 双缓冲重叠用的槽位数：2 就够（一帧在编、一帧在写）；3 只多一帧延迟，本机 4K 的瓶颈是「上传+Blt 与编码取大」而不是排队深度。
const OVERLAP_SLOTS: usize = 2;

/// D3D11 路线的输入资源：两种做法产出一张 NV12 纹理。都保留——显卡路线在部分驱动上建不出视频处理通路（或 `VideoProcessorBlt` 失败），那时要能退回「CPU 转换 + 上传」而不是让整条编码路消失。
enum D3d11Input {
    /// CPU 转 NV12，再整帧上传纹理。
    Upload(super::mft::d3d11::Nv12Texture),
    /// 显卡用 VideoProcessor 直接转成 NV12 纹理。
    Gpu(GpuConverter),
}

impl D3d11Input {
    /// 交给 NVENC 注册的 NV12 纹理，按槽位排列（重叠时两张，串行时一张）。
    fn texture_ptrs(&self) -> Vec<usize> {
        match self {
            // CPU 上传路线每条纹理自带一个 D3D11 设备，两张纹理分属两个设备时 NVENC 会话只认其中一个，所以这条回退路线不做多槽位。
            Self::Upload(t) => vec![t.texture_ptr()],
            Self::Gpu(g) => (0..g.slot_count()).map(|i| g.texture_ptr(i)).collect(),
        }
    }

    /// 纹理所在设备（会话必须用同一个设备打开）。
    fn device_ptr(&self) -> *mut c_void {
        let raw = match self {
            Self::Upload(t) => t.device_ptr(),
            Self::Gpu(g) => g.device_ptr(),
        };
        raw as *mut c_void
    }

    /// 设备实际落在哪块适配器上。
    fn luid(&self) -> Option<[u8; 8]> {
        match self {
            Self::Upload(t) => t.luid(),
            Self::Gpu(g) => g.luid(),
        }
    }
}

/// 输入资源的种类：决定会话用哪个设备打开、准备什么资源、每帧怎么喂数据。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputMode {
    /// 系统内存输入缓冲（默认）：CPU 转 NV12 直接写进 nvEncCreateInputBuffer 的缓冲，不经过 register/map 互操作。
    Host,
    /// CUDA 显存指针：CPU 转 NV12 → 上传显存 → 注册成 CUDA 设备指针。
    Cuda,
    /// D3D11 纹理：CPU 把 NV12 上传纹理 → 注册 DIRECTX 资源。
    D3d11,
}

impl InputMode {
    /// 日志里的短名字（Debug 输出是驼峰，日志里统一用这个）。
    fn as_str(self) -> &'static str {
        match self {
            InputMode::Host => "host",
            InputMode::Cuda => "cuda",
            InputMode::D3d11 => "d3d11",
        }
    }
}

/// 一帧要用的驱动侧资源：一张 NV12 纹理的注册句柄 + 一个输出码流缓冲；双缓冲重叠时按槽位各来一份，串行路径只有一份。
struct Slot {
    /// 纹理注册后的句柄（Host 路线不做注册，留空）。
    registered: RegisteredPtr,
    /// 提交期间由 nvEncMapInputResource 映射出来的输入句柄；取完码流后清空。
    mapped: MappedInputPtr,
    /// 输出码流缓冲（一次建好、本槽位复用）。
    bitstream: BitstreamPtr,
    /// 最近一次提交到本槽位的帧号（从 1 开始，0 表示还没提交过）；取码流前与待取记录核对，不一致说明槽位被后来的帧覆盖过（串帧），必须报错而不是把画面错位一帧发出去。
    frame_seq: u64,
}

impl Slot {
    fn new() -> Self {
        Self {
            registered: std::ptr::null_mut(),
            mapped: std::ptr::null_mut(),
            bitstream: std::ptr::null_mut(),
            frame_seq: 0,
        }
    }
}

/// 已提交、还没取走码流的一帧。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Pending {
    /// 提交到哪个槽位。
    slot: usize,
    /// 提交时的帧号（从 1 开始）。
    frame_seq: u64,
}

/// 双缓冲轮转的纯逻辑：本帧写哪个槽、上一帧在哪个槽、帧号怎么走。抽成独立类型是为了在没有 GPU 的单测里钉住「槽位错乱 / 串帧」——真机上串帧只表现成画面偶尔闪一下，看不出原因。
#[derive(Clone, Debug, PartialEq, Eq)]
struct OverlapPlan {
    /// 槽位数（至少 1）。
    slots: usize,
    /// 已经成功提交的帧数。
    submitted: u64,
    /// 已提交、还没取走码流的那一帧。
    pending: Option<Pending>,
}

impl OverlapPlan {
    fn new(slots: usize) -> Self {
        Self {
            slots: slots.max(1),
            submitted: 0,
            pending: None,
        }
    }

    /// 下一次提交要写的槽位。
    fn next_slot(&self) -> usize {
        (self.submitted as usize) % self.slots
    }

    /// 取出上一帧的待取记录，并核对它不是本帧要写的那张纹理。
    ///
    /// 返回 Ok(None) 表示流水线还没热（第一次调用）：调用方只提交、不取码流。
    fn take_pending(&mut self, cur_slot: usize) -> Result<Option<Pending>, String> {
        let Some(pending) = self.pending.take() else {
            return Ok(None);
        };
        if pending.slot == cur_slot {
            return Err(format!(
                "双缓冲槽位冲突：上一帧还在 {cur_slot} 号槽，本帧又要写同一张纹理"
            ));
        }
        Ok(Some(pending))
    }

    /// 记录本帧已提交到 slot，返回它的待取记录。
    fn commit(&mut self, slot: usize) -> Pending {
        self.submitted += 1;
        let pending = Pending {
            slot,
            frame_seq: self.submitted,
        };
        self.pending = Some(pending);
        pending
    }

    /// 流水线出错后的复位：丢掉待取记录，回到「只提交不取」的初始状态。
    fn reset(&mut self) {
        self.pending = None;
    }
}

/// 核对「待取码流的帧号」与槽位里记的帧号：不一致就不能取，否则会串帧。
fn verify_slot_frame(slot_seq: u64, pending: Pending) -> Result<(), String> {
    if slot_seq != pending.frame_seq {
        return Err(format!(
            "槽位 {} 的帧号 {} 与待取的 {} 不一致（码流已被后来的帧覆盖）",
            pending.slot, slot_seq, pending.frame_seq
        ));
    }
    Ok(())
}

/// NVENC 编码器（H.264 / HEVC 共用一套会话、资源与重配置逻辑）；类型名保留 `NvencH264Encoder` 是为了不动调用方，实际格式由 `codec` 字段决定。
pub struct NvencH264Encoder {
    api: Api,
    // 本次会话的编码格式：初始化配置、能力查询、日志标签都必须从这里取，不允许在别处写死 H.264（否则会出现「会话是 HEVC、标签写 h264」）。
    codec: NvencCodec,
    mode: InputMode,
    /// 选中的显卡（日志、诊断与"同一块卡"核对都用它）。
    adapter: EncoderAdapter,
    /// CUDA 上下文：Host 与 Cuda 路线都要（会话按 CUDA 设备类型打开）。
    cuda: Option<cuda::Cuda>,
    /// 只有 D3D11 路线需要它：要么是「CPU 转换 + 上传」，要么是「显卡自己转」。
    d3d11: Option<D3d11Input>,
    enc: EncoderHandle,
    cfg: EncoderConfig,
    /// CUDA 路线的显存缓冲（register 进 NVENC 的那块）；Host 路线恒为 0。
    device_ptr: u64,
    /// Host 路线：nvEncCreateInputBuffer 建出来的系统内存输入缓冲句柄。
    host_input: InputBufferPtr,
    /// Host 路线：该缓冲的行跨距（驱动给的，可能大于宽度）。
    host_pitch: u32,
    /// 按槽位排列的驱动侧资源：串行时 1 个，双缓冲重叠时 2 个。
    slots: Vec<Slot>,
    /// 双缓冲轮转状态；未启用重叠时 slots 只有 1 个、pending 恒为 None。
    plan: OverlapPlan,
    /// 是否真的在跑双缓冲重叠（D3D11 显卡换算路线 + 开关打开 + 建出两套资源）。
    overlap: bool,
    /// 交给驱动的完成事件句柄（HANDLE 原值，0 = 未注册）：异步模式下 NV_ENC_PIC_PARAMS.completionEvent 不能为空，否则 EncodePicture 直接回 INVALID_PARAM（状态码 8）；等待统一在 nvEncLockBitstream 上做，注册只是满足驱动校验。
    async_event: isize,
    /// 上一帧里「上传 + 色彩转换」与「等码流」各花了多少微秒；重叠是否真的生效，看的就是这两段都不为 0 且之和不再等于 enc 总耗时。
    stage_us: Option<(u64, u64)>,
    /// CPU 转好的 NV12（Host 路线直接用锁定的驱动缓冲，这里不分配）。
    nv12: Vec<u8>,
    frame_index: u64,
    force_key: bool,
    bitrate_kbps: u32,
    device_name: String,
    /// 初始化时交出去的那份 NV_ENC_INITIALIZE_PARAMS：重配置要原样回传。
    init_params: InitParams,
    // 初始化时交出去的那份 NV_ENC_CONFIG：改码率只动它的 rcParams，其余（GOP、profile、H.264 位标志）必须与初始化时一致，否则驱动会拒绝。
    nvenc_config: CodecConfig,
}

// SAFETY: 句柄本身与线程无关；CUDA 上下文在每次 encode 前用 cuCtxSetCurrent 重新绑定，因此这个编码器可以被采集线程使用。
unsafe impl Send for NvencH264Encoder {}

// ---------------------------------------------------------------------------
// 编码格式能力查询（H.264 / H.265(HEVC) / AV1 共用同一份事实来源）
// ---------------------------------------------------------------------------

/// nvEncodeAPI.h 里的编码格式 GUID，字节序与 [`layout::GUID_CODEC_H264`] 一致（前 4 字节小端、接着两个 2 字节小端、最后 8 字节原序）。
/// 取值抄自 ffnvcodec nvEncodeAPI.h（NVENCAPI 13.0）：HEVC {790CDC88-4522-4D7B-9425-BDA9975F7603}、AV1 {0A352289-0AA7-4759-862D-5D15CD16D254}；错一位驱动只回报「不支持」，看起来像显卡能力问题。
const GUID_CODEC_HEVC: [u8; 16] = [
    0x88, 0xdc, 0x0c, 0x79, 0x22, 0x45, 0x7b, 0x4d, 0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03,
];
const GUID_CODEC_AV1: [u8; 16] = [
    0x89, 0x22, 0x35, 0x0a, 0xa7, 0x0a, 0x59, 0x47, 0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54,
];

/// HEVC 的 NV_ENC_CONFIG_HEVC 位标志（结构体偏移 184，LSB 起）：AUD 在 bit4、重复 VPS/SPS/PPS 在 bit7、色度格式在 bits9-10（4:2:0 = 1）。与 H.264 的 0x1040 不是一套位图，照搬会打开别的位且色度格式仍为 0 → 驱动报 Unsupported color format。
const HEVC_FLAGS_LOW_LATENCY: u32 = (1 << 4) | (1 << 7) | (1 << 9);

/// NVENC 能编的格式；能力查询与选路都从这里取 GUID，不允许别处再写一份格式判断（那正是「诊断说不行、生产却在用」的来源）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvencCodec {
    H264,
    Hevc,
    Av1,
}

impl NvencCodec {
    /// 固定顺序，诊断输出的行序就是它。
    pub const ALL: [NvencCodec; 3] = [Self::H264, Self::Hevc, Self::Av1];

    /// 日志/诊断里的短名（与协议层 `CodecId` 的说法区分开：这里只说编码格式，不涉及封装）。
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }

    /// 对应 NvEncCodec GUID（见 nvEncodeAPI.h）。
    pub fn guid(self) -> [u8; 16] {
        match self {
            Self::H264 => layout::GUID_CODEC_H264,
            Self::Hevc => GUID_CODEC_HEVC,
            Self::Av1 => GUID_CODEC_AV1,
        }
    }

    /// 把驱动枚举回来的 16 字节 GUID 映射回格式。
    pub fn from_guid(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 16 {
            return None;
        }
        Self::ALL.into_iter().find(|codec| codec.guid() == bytes)
    }
}

/// 一种格式在这块卡上的 NVENC 支持情况（含证据）。
#[derive(Debug, Clone)]
pub struct CodecSupport {
    pub codec: NvencCodec,
    pub supported: bool,
    /// 证据：枚举到的格式列表，或查询失败的原因。
    pub detail: String,
}

/// 开一个只用于能力查询的 Host（CUDA 设备类型）会话：DIRECTX 会话那条路线的 `nvEncGetEncodeGUIDs` 返回成功但列表全零，问出来的「支持」是假的。
fn open_capability_session(
    adapter: Option<u32>,
) -> Result<(Api, EncoderHandle, cuda::Cuda), CodecError> {
    let api = Api::load()?;
    let chosen = select_adapter(adapter)?;
    let Some(index) = chosen.cuda_index else {
        return Err(CodecError::InvalidConfig(format!(
            "适配器 {}（{}）在 CUDA 里没有对应设备，无法查询 NVENC 能力",
            chosen.dxgi_index, chosen.name
        )));
    };
    let mut ctx = cuda::Cuda::load()?;
    ctx.create_context(index)?;
    ctx.set_current()?;
    let mut open = OpenSessionParams::zeroed();
    open.put_u32(
        layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_version,
        layout::VER_OPEN_ENCODE_SESSION_EX_PARAMS,
    );
    open.put_u32(
        layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_deviceType,
        layout::DEVICE_TYPE_CUDA,
    );
    open.put_ptr(
        layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_device,
        ctx.context_ptr(),
    );
    open.put_u32(
        layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_apiVersion,
        layout::VERSION_MAJOR | (layout::VERSION_MINOR << 24),
    );
    let mut enc: EncoderHandle = std::ptr::null_mut();
    // SAFETY: 参数结构体已按生成偏移填好；出参是本地句柄。
    let st = unsafe { api.open_session_ex(open.ptr(), &mut enc) };
    if st != STATUS_OK {
        return Err(CodecError::Platform(format!(
            "nvEncOpenEncodeSessionEx（能力查询）失败: 状态码 {st}（显卡 {}）",
            chosen.name
        )));
    }
    Ok((api, enc, ctx))
}

/// 问驱动这块卡能编哪些格式：一次会话把 H.264 / HEVC / AV1 全问完再关掉；失败不 panic，返回三条 supported=false 且 detail 写着原因（没有 N 卡、驱动没装、CUDA 不可用都走这里）。
pub fn codec_support(adapter: Option<u32>) -> Vec<CodecSupport> {
    let all_failed = |detail: String| -> Vec<CodecSupport> {
        NvencCodec::ALL
            .iter()
            .map(|codec| CodecSupport {
                codec: *codec,
                supported: false,
                detail: detail.clone(),
            })
            .collect()
    };
    let (api, enc, _ctx) = match open_capability_session(adapter) {
        Ok(session) => session,
        Err(err) => return all_failed(err.to_string()),
    };
    let mut guids = [0u8; 16 * 16];
    let mut count = 0u32;
    // SAFETY: 缓冲区按 16 个 GUID 申请，驱动最多写这么多。
    let st = unsafe { api.get_encode_guids(enc, guids.as_mut_ptr(), 16, &mut count) };
    if st != STATUS_OK {
        // SAFETY: 句柄有效，尚未初始化。
        unsafe {
            let _ = api.destroy_encoder(enc);
        }
        return all_failed(format!("nvEncGetEncodeGUIDs 失败: 状态码 {st}"));
    }
    let mut listed: Vec<NvencCodec> = Vec::new();
    for i in 0..(count as usize).min(16) {
        if let Some(codec) = NvencCodec::from_guid(&guids[i * 16..i * 16 + 16]) {
            listed.push(codec);
        }
    }
    // SAFETY: 句柄有效，尚未初始化。
    unsafe {
        let _ = api.destroy_encoder(enc);
    }
    let listed_text = if listed.is_empty() {
        "无".to_string()
    } else {
        listed
            .iter()
            .map(|codec| codec.label())
            .collect::<Vec<_>>()
            .join(",")
    };
    NvencCodec::ALL
        .iter()
        .map(|codec| {
            let supported = listed.contains(codec);
            CodecSupport {
                codec: *codec,
                supported,
                detail: if supported {
                    format!("NVENC 枚举到 {listed_text}")
                } else {
                    format!("NVENC 枚举里没有（枚举到 {listed_text}）")
                },
            }
        })
        .collect()
}

impl NvencH264Encoder {
    /// 在指定显卡上建一个「系统内存输入」的 NVENC 会话（adapter 是 DXGI 序号，None = 按 LUID 自动选 NVIDIA 卡）；这条路线不注册任何 GPU 资源，是基准路线。
    pub fn new_host(cfg: EncoderConfig, adapter: Option<u32>) -> Result<Self, CodecError> {
        Self::new_host_for(cfg, adapter, NvencCodec::H264)
    }

    /// 与 [`Self::new_host`] 相同，但显式指定编码格式（HEVC 走这里）。
    pub fn new_host_for(
        cfg: EncoderConfig,
        adapter: Option<u32>,
        codec: NvencCodec,
    ) -> Result<Self, CodecError> {
        Self::validate_size(&cfg)?;
        Self::with_mode(cfg, adapter, InputMode::Host, codec)
    }

    /// 用 CUDA 显存指针作为输入（`NV_ENC_INPUT_RESOURCE_TYPE_CUDA_DEVICE_PTR`）；保留它是为了对照与兼容——色彩转换仍在 CPU，多一次 H2D 拷贝。
    pub fn new(cfg: EncoderConfig, adapter: Option<u32>) -> Result<Self, CodecError> {
        Self::new_for(cfg, adapter, NvencCodec::H264)
    }

    /// 与 [`Self::new`] 相同，但显式指定编码格式（HEVC 走这里）。
    pub fn new_for(
        cfg: EncoderConfig,
        adapter: Option<u32>,
        codec: NvencCodec,
    ) -> Result<Self, CodecError> {
        Self::validate_size(&cfg)?;
        Self::with_mode(cfg, adapter, InputMode::Cuda, codec)
    }

    /// 用 D3D11 纹理作为输入（`NV_ENC_INPUT_RESOURCE_TYPE_DIRECTX`），生产路线：BGRA→NV12 默认在显卡上做（`gpu::GpuConverter`），换算不出来的驱动退回 CPU 转换后上传，只降级不失败。
    pub fn new_directx(cfg: EncoderConfig, adapter: Option<u32>) -> Result<Self, CodecError> {
        Self::new_directx_for(cfg, adapter, NvencCodec::H264)
    }

    /// 与 [`Self::new_directx`] 相同，但显式指定编码格式（HEVC 走这里）。
    pub fn new_directx_for(
        cfg: EncoderConfig,
        adapter: Option<u32>,
        codec: NvencCodec,
    ) -> Result<Self, CodecError> {
        Self::validate_size(&cfg)?;
        Self::with_mode(cfg, adapter, InputMode::D3d11, codec)
    }

    /// 建「CPU 转换 + 上传」那条回退路线的 NV12 纹理。
    fn upload_input(
        chosen: &EncoderAdapter,
        cfg: &EncoderConfig,
    ) -> Result<D3d11Input, CodecError> {
        Ok(D3d11Input::Upload(
            super::mft::d3d11::Nv12Texture::new_on_adapter(
                Some(chosen.dxgi_index),
                cfg.width,
                cfg.height,
            )?,
        ))
    }

    /// 尺寸校验：0 与奇数在 4:2:0 下都不合法，早点报比让驱动报"不支持的格式"清楚。
    fn validate_size(cfg: &EncoderConfig) -> Result<(), CodecError> {
        if cfg.width == 0 || cfg.height == 0 {
            return Err(CodecError::InvalidConfig("编码尺寸不能为 0".into()));
        }
        if !cfg.width.is_multiple_of(2) || !cfg.height.is_multiple_of(2) {
            return Err(CodecError::InvalidConfig(format!(
                "NVENC 的 4:2:0 编码要求宽高为偶数，收到 {}x{}",
                cfg.width, cfg.height
            )));
        }
        Ok(())
    }

    fn with_mode(
        cfg: EncoderConfig,
        adapter: Option<u32>,
        mode: InputMode,
        codec: NvencCodec,
    ) -> Result<Self, CodecError> {
        // AV1 的配置结构（NV_ENC_CONFIG_AV1）与 H.264/HEVC 又不同，还没生成偏移：明确拒绝，避免带着 H.264/HEVC 的配置去初始化 AV1 会话。
        if codec == NvencCodec::Av1 {
            return Err(CodecError::Unimplemented(
                "NVENC AV1 编码尚未接入（NV_ENC_CONFIG_AV1 偏移未生成）",
            ));
        }
        let api = Api::load()?;
        // 选卡只在这里做一次：三条路线都拿同一份结果，杜绝"会话建在 A 卡、输入建在 B 卡"。
        let chosen = select_adapter(adapter)?;
        let mut cuda = None;
        let mut d3d11 = None;
        // 只有 D3D11 显卡换算分支会把它置真（见下）。
        let mut overlap = false;
        let (device_name, device_ptr) = match mode {
            InputMode::Host | InputMode::Cuda => {
                // 会话必须按 CUDA 设备类型打开，而设备号只能来自 LUID 对上的那块真卡。
                let Some(index) = chosen.cuda_index else {
                    return Err(CodecError::InvalidConfig(format!(
                        "适配器 {}（{}，LUID {}）在 CUDA 里没有对应设备，NVENC 会话无法绑定这块卡",
                        chosen.dxgi_index,
                        chosen.name,
                        luid_text(&chosen.luid)
                    )));
                };
                let mut ctx = cuda::Cuda::load()?;
                ctx.create_context(index)?;
                ctx.set_current()?;
                let ptr = ctx.context_ptr();
                cuda = Some(ctx);
                (chosen.name.clone(), ptr)
            }
            InputMode::D3d11 => {
                // 这里传 DXGI 序号（不是 CUDA 设备号）：多卡机器上两者不同序。
                let want_gpu = gpu_convert_enabled();
                // 重叠只在显卡换算路线上做：CPU 上传那条回退路线每条纹理自带一个 D3D11 设备，两张纹理分属两个设备时 NVENC 会话只认其中一个。
                let want_overlap = want_gpu && encode_overlap_enabled();
                // 显卡换算建不起来（老驱动没有视频处理通路、只支持 YUV 输入等）时不能连累整条编码路：退回「CPU 转换 + 上传」，只降级不失败。
                let input = match want_gpu {
                    true => match GpuConverter::new_on_adapter_slots(
                        Some(chosen.dxgi_index),
                        cfg.width,
                        cfg.height,
                        if want_overlap { OVERLAP_SLOTS } else { 1 },
                    ) {
                        Ok(gpu) => D3d11Input::Gpu(gpu),
                        Err(err) => {
                            tracing::warn!(
                                event = "nvenc_gpu_convert_unavailable",
                                adapter = chosen.dxgi_index,
                                error = %err,
                                "显卡色彩转换不可用，退回 CPU 转换后上传纹理"
                            );
                            Self::upload_input(&chosen, &cfg)?
                        }
                    },
                    false => Self::upload_input(&chosen, &cfg)?,
                };
                // 真跑重叠的前提是「两套纹理都建出来了」：退回上传路线时只有一张，这时按串行跑并留一条日志说明开关为什么没生效。
                overlap = matches!(&input, D3d11Input::Gpu(g) if g.slot_count() >= 2);
                if encode_overlap_enabled() && !overlap {
                    tracing::warn!(
                        event = "nvenc_overlap_unavailable",
                        gpu_convert = want_gpu,
                        "双缓冲重叠需要显卡色彩转换的两套纹理，本次按串行编码运行"
                    );
                }
                // 纹理真的建在选中的卡上了吗？D3D11CreateDevice 参数不对时会静默回退到默认适配器，所以拿设备自己的 LUID 核对一次。
                if input.luid() != chosen.luid {
                    tracing::warn!(
                        event = "nvenc_adapter_mismatch",
                        want = %luid_text(&chosen.luid),
                        got = %luid_text(&input.luid()),
                        "D3D11 设备没有落在选中的适配器上（驱动回退到了默认设备）"
                    );
                }
                let ptr = input.device_ptr();
                d3d11 = Some(input);
                (chosen.name.clone(), ptr)
            }
        };
        // 1) 打开编码会话：设备类型与上一步建的设备必须一致。
        let mut open = OpenSessionParams::zeroed();
        open.put_u32(
            layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_version,
            layout::VER_OPEN_ENCODE_SESSION_EX_PARAMS,
        );
        open.put_u32(
            layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_deviceType,
            match mode {
                // Host 路线的输入是系统内存，但会话本身仍按 CUDA 设备打开：
                // 驱动只允许 CUDA / DIRECTX 两种设备类型，系统内存输入属于 CUDA 会话的能力。
                InputMode::Host | InputMode::Cuda => layout::DEVICE_TYPE_CUDA,
                InputMode::D3d11 => layout::DEVICE_TYPE_DIRECTX,
            },
        );
        open.put_ptr(
            layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_device,
            device_ptr,
        );
        // apiVersion 的编码方式：低 8 位主版本，次 8 位（左移 24）次版本。
        open.put_u32(
            layout::OFF_NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_apiVersion,
            layout::VERSION_MAJOR | (layout::VERSION_MINOR << 24),
        );
        let mut enc: EncoderHandle = std::ptr::null_mut();
        // SAFETY: 参数结构体已按生成偏移填好；出参是本地句柄。
        let st = unsafe { api.open_session_ex(open.ptr(), &mut enc) };
        if st != STATUS_OK {
            return Err(CodecError::Platform(format!(
                "nvEncOpenEncodeSessionEx 失败: 状态码 {st}（显卡 {device_name}，LUID {}，输入模式 {}）",
                luid_text(&chosen.luid),
                mode.as_str()
            )));
        }

        // 2) 确认这块卡真的支持本次要用的编码格式（有些低端卡只有解码）。DIRECTX 会话的 nvEncGetEncodeGUIDs 会返回成功但列表全是零，所以这条路线跳过枚举，直接让 InitializeEncoder 去判。
        if mode == InputMode::D3d11 {
            tracing::debug!(
                event = "nvenc_skip_codec_enum",
                "DIRECTX 会话跳过编码器枚举（该路线枚举报全零，改由初始化判支持性）"
            );
        }
        let support = if matches!(mode, InputMode::Host | InputMode::Cuda) {
            Self::check_codec_support(&api, enc, codec)
        } else {
            Ok(())
        };
        if let Err(e) = support {
            // SAFETY: 句柄有效，尚未初始化。
            unsafe {
                let _ = api.destroy_encoder(enc);
            }
            return Err(e);
        }
        let width = cfg.width as usize;
        let height = cfg.height as usize;
        let mut encoder = Self {
            api,
            codec,
            mode,
            adapter: chosen.clone(),
            cuda,
            d3d11,
            enc,
            cfg,
            device_ptr: 0,
            host_input: std::ptr::null_mut(),
            host_pitch: 0,
            // 真正的槽位在 initialize_session 里按「注册几张纹理」建。
            slots: vec![Slot::new()],
            plan: OverlapPlan::new(1),
            overlap,
            async_event: 0,
            stage_us: None,
            // 三条路线都先转成紧凑 NV12 放在这里，再各自拷贝到目标内存。
            nv12: vec![0u8; width * height * 3 / 2],
            frame_index: 0,
            force_key: true,
            bitrate_kbps: cfg.bitrate_kbps.max(200),
            device_name,
            init_params: InitParams::zeroed(),
            nvenc_config: CodecConfig::zeroed(),
        };
        if let Err(e) = encoder.initialize_session() {
            // 初始化失败时把自己清干净，避免半初始化状态泄漏显存与句柄。
            encoder.release();
            return Err(e);
        }
        Ok(encoder)
    }

    /// 确认这块卡支持某种编码格式。能力查询与选路共用 [`NvencCodec`]，
    /// 不再各写一套 GUID 判断（否则诊断说支持、选路说失败，又是一次结论相反）。
    fn check_codec_support(
        api: &Api,
        enc: EncoderHandle,
        want: NvencCodec,
    ) -> Result<(), CodecError> {
        let mut guids = [0u8; 16 * 16];
        let mut count = 0u32;
        // SAFETY: 缓冲区按 16 个 GUID 申请，驱动最多写这么多。
        let st = unsafe { api.get_encode_guids(enc, guids.as_mut_ptr(), 16, &mut count) };
        if st != STATUS_OK {
            return Err(CodecError::Platform(format!(
                "nvEncGetEncodeGUIDs 失败: {st}"
            )));
        }
        let want_guid = want.guid();
        for i in 0..(count as usize).min(16) {
            if guids[i * 16..i * 16 + 16] == want_guid {
                return Ok(());
            }
        }
        // 把枚举到的编码器一起报出来：笔记本上常见「会话建在核显上」，
        // 这时驱动会正常返回但列表里只有 HEVC/AV1 或者干脆是空的。
        let listed = (0..(count as usize).min(16))
            .map(|i| {
                u32::from_le_bytes([
                    guids[i * 16],
                    guids[i * 16 + 1],
                    guids[i * 16 + 2],
                    guids[i * 16 + 3],
                ])
                .to_string()
            })
            .collect::<Vec<_>>()
            .join(",");
        Err(CodecError::Platform(format!(
            "这块显卡的 NVENC 不支持 {} 编码（枚举到 {} 个编码器：{listed}）",
            want.label(),
            count
        )))
    }

    /// 本会话用的 NVENC 预设：4K 级大画面走 P1（最快），其余走 P3（质量优先）——4K 上光 NVENC 就要 14 ms，已贴住 33 ms 帧预算；1080p 上 P3 只多几毫秒、画质更划算。
    fn preset_guid(&self) -> [u8; 16] {
        if self.cfg.height >= 1440 {
            layout::GUID_PRESET_P1
        } else {
            layout::GUID_PRESET_P3
        }
    }

    /// 向驱动要一份该预设对应的完整 NV_ENC_CONFIG；失败（老驱动常见 INVALID_VERSION）返回 None，由调用方退回手填配置。
    fn preset_config(&self) -> Option<CodecConfig> {
        let mut preset = PresetConfig::zeroed();
        preset.put_u32(
            layout::OFF_NV_ENC_PRESET_CONFIG_version,
            layout::VER_PRESET_CONFIG,
        );
        // 内嵌的 NV_ENC_CONFIG 也必须带版本号：驱动会校验它，留 0 时整个调用返回 INVALID_PARAM。
        preset.put_u32(
            layout::OFF_NV_ENC_PRESET_CONFIG_presetCfg_version,
            layout::VER_CONFIG,
        );
        let preset_guid = self.preset_guid();
        // SAFETY: GUID 常量是 16 字节数组，结构体按生成尺寸分配。
        let guid = self.codec.guid();
        let st = unsafe {
            self.api.get_preset_config(
                self.enc,
                guid.as_ptr(),
                preset_guid.as_ptr(),
                layout::TUNING_ULTRA_LOW_LATENCY,
                preset.ptr(),
            )
        };
        if st != STATUS_OK {
            return None;
        }
        let mut config = CodecConfig::zeroed();
        config.0[..layout::SIZE_NV_ENC_CONFIG].copy_from_slice(
            &preset.0[layout::OFF_NV_ENC_PRESET_CONFIG_presetCfg..][..layout::SIZE_NV_ENC_CONFIG],
        );
        Some(config)
    }

    fn initialize_session(&mut self) -> Result<(), CodecError> {
        let w = self.cfg.width;
        let h = self.cfg.height;
        let fps = self.cfg.fps.max(1) as u32;
        let bitrate = self.bitrate_kbps.max(200).saturating_mul(1000);
        // CBR + 单帧 VBV：VBV 取一帧的量，缓冲越小延迟越低，太小则复杂画面掉质量，所以至少给 64 KB。
        let vbv = (bitrate / fps).max(64 * 1024);
        // GOP 两秒一个 IDR：配合 repeatSPSPPS，任何新加入的控制端两秒内就能开始解码。
        let gop = (fps * 2).max(2);

        // 3) 编码配置：优先向驱动要一份 P3（低延迟）预设、再只改我们关心的字段，拿不到时退回手填的最小配置——手填容易漏字段（漏 bufferFormat 就报 Unsupported color format），但驱动预设并非所有版本都可用，所以两条路都要有。
        let mut config = self.preset_config().unwrap_or_else(|| {
            tracing::debug!(
                event = "nvenc_preset_unavailable",
                "取不到驱动预设配置，改用手填基线"
            );
            CodecConfig::zeroed()
        });
        config.put_u32(layout::OFF_NV_ENC_CONFIG_version, layout::VER_CONFIG);
        config.put_bytes(
            layout::OFF_NV_ENC_CONFIG_profileGUID,
            &layout::GUID_PROFILE_AUTOSELECT,
        );
        config.put_u32(layout::OFF_NV_ENC_CONFIG_gopLength, gop);
        config.put_i32(layout::OFF_NV_ENC_CONFIG_frameIntervalP, 1);
        config.put_u32(
            layout::OFF_NV_ENC_CONFIG_frameFieldMode,
            layout::FIELD_MODE_FRAME,
        );
        let rc = layout::OFF_NV_ENC_CONFIG_rcParams;
        config.put_u32(
            rc + layout::OFF_NV_ENC_RC_PARAMS_rateControlMode,
            layout::RC_MODE_VBR,
        );
        // Keep simple frames small and let detailed frames use the link budget.
        config.put_bytes(rc + layout::OFF_NV_ENC_RC_PARAMS_targetQuality, &[20, 0]);
        config.put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_averageBitRate, bitrate);
        config.put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_maxBitRate, bitrate);
        config.put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_vbvBufferSize, vbv);
        config.put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_vbvInitialDelay, vbv);
        config.put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_multiPass, 0);
        // 按格式写 encodeCodecConfig：H.264 与 HEVC 的位图、字段偏移都不同，绝不能共用一份；两者共同点是「每个关键帧都重复序列头」，新解码器从任何 IDR/IRAP 开始都能解。
        match self.codec {
            NvencCodec::H264 => {
                // bit6 = 写 AUD，bit12 = 每个 IDR 都重复 SPS/PPS。
                let h264_flags: u32 = (1 << 6) | (1 << 12);
                config.put_u32(layout::OFF_NV_ENC_CONFIG_encodeCodecConfig, h264_flags);
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_idrPeriod,
                    gop,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_entropyCodingMode,
                    1,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_disableDeblockingFilterIDC,
                    0,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_sliceMode,
                    0,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_sliceModeData,
                    0,
                );
                // 色度格式必须写 4:2:0（NV12 输入就是 4:2:0）：留 0 时驱动报的 "Unsupported color format" 看起来像 bufferFormat 填错，实际是这个字段没填。
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_chromaFormatIDC,
                    1,
                );
                // 级别交给驱动按分辨率/帧率选，手写死会在换分辨率后变得不合法。
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_level,
                    0,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_h264Config_separateColourPlaneFlag,
                    0,
                );
            }
            NvencCodec::Hevc => {
                // bit4 = 写 AUD，bit7 = 每个 IRAP 重复 VPS/SPS/PPS，bits9-10 = 4:2:0。
                // 与 H.264 的 0x1040 对照：位号完全错位，不能照抄。
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_flags,
                    HEVC_FLAGS_LOW_LATENCY,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_idrPeriod,
                    gop,
                );
                // 级别/tier 交给驱动按分辨率与帧率选；写死会在换分辨率后不合法。
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_level,
                    0,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_tier,
                    0,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_sliceMode,
                    0,
                );
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_sliceModeData,
                    0,
                );
                // IPPP（frameIntervalP=1）只需要 1 帧参考；DPB 越小解码延迟越低。
                config.put_u32(
                    layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_maxNumRefFramesInDPB,
                    1,
                );
            }
            NvencCodec::Av1 => {
                return Err(CodecError::Unimplemented(
                    "NVENC AV1 编码尚未接入（NV_ENC_CONFIG_AV1 偏移未生成）",
                ));
            }
        }

        // 4) 初始化参数。
        let mut init = InitParams::zeroed();
        init.put_u32(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_version,
            layout::VER_INITIALIZE_PARAMS,
        );
        let encode_guid = self.codec.guid();
        init.put_bytes(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_encodeGUID,
            &encode_guid,
        );
        let preset_guid = self.preset_guid();
        init.put_bytes(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_presetGUID,
            &preset_guid,
        );
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_encodeWidth, w);
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_encodeHeight, h);
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_frameRateNum, fps);
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_frameRateDen, 1);
        // 默认同步模式（一帧一调、当场取码流，延迟可预测）；双缓冲重叠要反过来：异步提交让 EncodePicture 立刻返回，取码流时由 LockBitstream 等到那一帧编完，所以不需要额外事件对象，也没有跨线程同步的问题。
        init.put_u32(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_enableEncodeAsync,
            u32::from(self.overlap),
        );
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_enablePTD, 1);
        init.put_ptr(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_encodeConfig,
            config.ptr(),
        );
        // 允许动态改分辨率：会话内改尺寸要重建编码器，但保留上限能让驱动提前分配。
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_maxEncodeWidth, w);
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_maxEncodeHeight, h);
        init.put_u32(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_tuningInfo,
            layout::TUNING_ULTRA_LOW_LATENCY,
        );
        // 输入缓冲格式必须在这里声明，否则驱动按 UNDEFINED 处理并报 Unsupported color format；必须与注册资源时的格式一致（DIRECTX 纹理是 BGRA，CUDA 显存是 NV12），不一致的表现是初始化成功、nvEncMapInputResource 报 20。
        init.put_u32(
            layout::OFF_NV_ENC_INITIALIZE_PARAMS_bufferFormat,
            layout::BUFFER_FMT_NV12,
        );
        // 显示宽高比跟编码尺寸一致（部分播放器按 DAR 拉伸画面）。
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_darWidth, w);
        init.put_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_darHeight, h);
        // 初始化前先问一次能力表：失败时这几个数字能直接区分「显卡不支持」与「参数填错」（编码器引擎数为 0 就是这块卡根本不给 NVENC 会话）。
        let engines = self
            .api
            .encode_cap(self.enc, self.codec, layout::CAPS_NUM_ENCODER_ENGINES);
        let ten_bit = self
            .api
            .encode_cap(self.enc, self.codec, layout::CAPS_SUPPORT_10BIT_ENCODE);
        let yuv444 = self
            .api
            .encode_cap(self.enc, self.codec, layout::CAPS_SUPPORT_YUV444_ENCODE);
        // SAFETY: 两个结构体都已按生成偏移填好，生命周期覆盖调用。
        let st = unsafe { self.api.initialize_encoder(self.enc, init.ptr()) };
        if st != STATUS_OK {
            // 把关键入参和能力一起打出来：NVENC 的错误串往往只说「不支持的格式」，真正的问题常是某个字段没填（例如 bufferFormat 留 0）。
            return Err(CodecError::Platform(format!(
                "nvEncInitializeEncoder 失败: 状态码 {st}: {}（codec={} w={w} h={h} fps={fps} \
                 bufferFormat={} gop={gop} rcMode={} bitrate={bitrate} vbv={vbv} preset={} \
                 引擎数={engines:?} 10bit={ten_bit:?} yuv444={yuv444:?}）",
                self.api.last_error(self.enc),
                self.codec.label(),
                init.get_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_bufferFormat),
                config.get_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_rateControlMode),
                init.get_u32(layout::OFF_NV_ENC_INITIALIZE_PARAMS_tuningInfo),
            )));
        }

        // 记下这次初始化用的结构体：set_bitrate 要把同一份参数原样交回驱动、只替换 rcParams 里的码率与 VBV；encodeConfig 是指针字段，重配置时会重新指向 self.nvenc_config，所以按值保存不会留下悬垂指针。
        self.init_params = init;
        self.nvenc_config = config;

        // 异步模式必须先把完成事件注册给驱动，否则第一次 EncodePicture 就回 INVALID_PARAM（状态码 8）；放在资源注册之前，失败的会话不该继续占资源。
        if self.overlap {
            self.open_async_event()?;
        }

        // 5) 准备输入资源，三条路完全不同：Host 建系统内存输入缓冲；D3D11 把纹理注册成 DIRECTX 资源（类型必须是 DIRECTX=0，写成 2 会被当成 CUDA Array、驱动回 GENERIC(20)）；CUDA 把显存缓冲注册成 CUDA 设备指针。
        if self.mode == InputMode::Host {
            let mut ci = CreateInputBuffer::zeroed();
            ci.put_u32(
                layout::OFF_NV_ENC_CREATE_INPUT_BUFFER_version,
                layout::VER_NV_ENC_CREATE_INPUT_BUFFER,
            );
            ci.put_u32(layout::OFF_NV_ENC_CREATE_INPUT_BUFFER_width, w);
            ci.put_u32(layout::OFF_NV_ENC_CREATE_INPUT_BUFFER_height, h);
            ci.put_u32(
                layout::OFF_NV_ENC_CREATE_INPUT_BUFFER_memoryHeap,
                layout::MEMORY_HEAP_DEFAULT,
            );
            ci.put_u32(
                layout::OFF_NV_ENC_CREATE_INPUT_BUFFER_bufferFmt,
                layout::BUFFER_FMT_NV12,
            );
            // SAFETY: 结构体已按生成偏移填好，出参写回同一结构体。
            let st = unsafe { self.api.create_input_buffer(self.enc, ci.ptr()) };
            if st != STATUS_OK {
                return Err(CodecError::Platform(format!(
                    "nvEncCreateInputBuffer 失败: 状态码 {st}: {}",
                    self.api.last_error(self.enc)
                )));
            }
            self.host_input =
                ci.get_u64(layout::OFF_NV_ENC_CREATE_INPUT_BUFFER_inputBuffer) as InputBufferPtr;
            if self.host_input.is_null() {
                return Err(CodecError::Platform(
                    "nvEncCreateInputBuffer 返回了空句柄".into(),
                ));
            }
            // 行跨距只有 lock 之后才看得到（4K 上驱动常按 256 对齐），这里先探一次。
            let (ptr, pitch) = unsafe { self.lock_host_input()? };
            self.host_pitch = pitch;
            if ptr.is_null() || pitch < w {
                // 异常也要先解锁：缓冲留在锁定状态会让后续所有 lock 失败。
                unsafe {
                    let _ = self.api.unlock_input_buffer(self.enc, self.host_input);
                }
                return Err(CodecError::Platform(format!(
                    "NVENC 输入缓冲异常：数据指针空或 pitch={pitch} 小于宽度 {w}"
                )));
            }
            // SAFETY: 缓冲句柄由本结构体持有，上面已 lock 成功。
            let st = unsafe { self.api.unlock_input_buffer(self.enc, self.host_input) };
            if st != STATUS_OK {
                return Err(CodecError::Platform(format!(
                    "nvEncUnlockInputBuffer 失败: 状态码 {st}: {}",
                    self.api.last_error(self.enc)
                )));
            }
        } else {
            // 先把要注册的资源取出来，避免同时借用 self 的多个字段。
            enum Res {
                Texture(usize),
                Cuda,
            }
            let targets: Vec<Res> = match &self.d3d11 {
                Some(input) => input.texture_ptrs().into_iter().map(Res::Texture).collect(),
                None => vec![Res::Cuda],
            };
            // 一张纹理一个槽位：双缓冲重叠时两张，串行时一张。
            if targets.len() > 1 {
                self.slots = (0..targets.len()).map(|_| Slot::new()).collect();
                self.plan = OverlapPlan::new(targets.len());
            }
            for (slot, target) in targets.iter().enumerate() {
                let mut reg = RegisterResource::zeroed();
                reg.put_u32(
                    layout::OFF_NV_ENC_REGISTER_RESOURCE_version,
                    layout::VER_REGISTER_RESOURCE,
                );
                match target {
                    Res::Texture(ptr) => {
                        reg.put_u32(
                            layout::OFF_NV_ENC_REGISTER_RESOURCE_resourceType,
                            layout::RESOURCE_TYPE_DIRECTX,
                        );
                        reg.put_u32(layout::OFF_NV_ENC_REGISTER_RESOURCE_width, w);
                        reg.put_u32(layout::OFF_NV_ENC_REGISTER_RESOURCE_height, h);
                        // DIRECTX 资源的 pitch 由驱动从纹理本身取，填 0。
                        reg.put_u32(layout::OFF_NV_ENC_REGISTER_RESOURCE_pitch, 0);
                        reg.put_u64(
                            layout::OFF_NV_ENC_REGISTER_RESOURCE_resourceToRegister,
                            *ptr as u64,
                        );
                        reg.put_u32(
                            layout::OFF_NV_ENC_REGISTER_RESOURCE_bufferFormat,
                            layout::BUFFER_FMT_NV12,
                        );
                    }
                    Res::Cuda => {
                        let len = self.nv12.len();
                        let Some(ctx) = &self.cuda else {
                            return Err(CodecError::Platform("CUDA 上下文缺失".into()));
                        };
                        let ptr = ctx.alloc(len)?;
                        self.device_ptr = ptr;
                        reg.put_u32(
                            layout::OFF_NV_ENC_REGISTER_RESOURCE_resourceType,
                            layout::RESOURCE_TYPE_CUDA_DEVICE_PTR,
                        );
                        reg.put_u32(layout::OFF_NV_ENC_REGISTER_RESOURCE_width, w);
                        reg.put_u32(layout::OFF_NV_ENC_REGISTER_RESOURCE_height, h);
                        // CUDA 路径的行跨距就是宽度：NV12 的 Y/UV 平面都按 width 排。
                        reg.put_u32(layout::OFF_NV_ENC_REGISTER_RESOURCE_pitch, w);
                        reg.put_u64(layout::OFF_NV_ENC_REGISTER_RESOURCE_resourceToRegister, ptr);
                        reg.put_u32(
                            layout::OFF_NV_ENC_REGISTER_RESOURCE_bufferFormat,
                            layout::BUFFER_FMT_NV12,
                        );
                    }
                }
                reg.put_u32(
                    layout::OFF_NV_ENC_REGISTER_RESOURCE_bufferUsage,
                    layout::BUFFER_USAGE_ANY,
                );
                // SAFETY: 结构体已填好；成功后句柄写回 registeredResource 字段。
                let st = unsafe { self.api.register_resource(self.enc, reg.ptr()) };
                if st != STATUS_OK {
                    return Err(CodecError::Platform(format!(
                        "nvEncRegisterResource 失败（槽位 {slot}）: 状态码 {st}: {}",
                        self.api.last_error(self.enc)
                    )));
                }
                let registered = reg
                    .get_u64(layout::OFF_NV_ENC_REGISTER_RESOURCE_registeredResource)
                    as RegisteredPtr;
                if registered.is_null() {
                    // 注册返回成功却没有句柄：后面的 map 只会报一个含糊的状态码，在这里断掉能直接指出是驱动没给出注册句柄。
                    return Err(CodecError::Platform(
                        "nvEncRegisterResource 返回成功但注册句柄为空".into(),
                    ));
                }
                self.slots[slot].registered = registered;
            }
        }

        // 6) 输出码流缓冲：每个槽位一个、一次建好并复用；双缓冲重叠时必须两个——异步模式下一帧还在编时共用同一个码流缓冲，驱动会因为「这个缓冲还没被取走」拒绝提交。
        for slot in 0..self.slots.len() {
            let mut bits = CreateBitstream::zeroed();
            bits.put_u32(
                layout::OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_version,
                layout::VER_CREATE_BITSTREAM_BUFFER,
            );
            // SAFETY: 结构体已填好。
            let st = unsafe { self.api.create_bitstream(self.enc, bits.ptr()) };
            if st != STATUS_OK {
                return Err(CodecError::Platform(format!(
                    "nvEncCreateBitstreamBuffer 失败（槽位 {slot}）: 状态码 {st}: {}",
                    self.api.last_error(self.enc)
                )));
            }
            self.slots[slot].bitstream = bits
                .get_u64(layout::OFF_NV_ENC_CREATE_BITSTREAM_BUFFER_bitstreamBuffer)
                as BitstreamPtr;
        }

        tracing::info!(
            event = "nvenc_ready",
            device = %self.device_name,
            input = self.mode.as_str(),
            adapter = self.adapter.dxgi_index,
            adapter_name = %self.adapter.name,
            luid = %luid_text(&self.adapter.luid),
            cuda_device = ?self.adapter.cuda_index,
            width = w,
            height = h,
            fps = fps,
            kbps = self.bitrate_kbps,
            gop = gop,
            // 预设按分辨率自动切：4K 及以上用 P1（最快），其余用 P3（质量优先）。
            preset = if self.preset_guid() == layout::GUID_PRESET_P1 {
                "p1"
            } else {
                "p3"
            },
            pitch = self.host_pitch,
            // 重叠是否真的在跑：off 时下面两个字段分别是 0 / 1，on 时是 2 / 2。
            // 报告里「开了重叠但没生效」就是靠这两列一眼看出来的。
            overlap = self.overlap,
            slots = self.slots.len(),
            "NVENC 会话已建立"
        );
        Ok(())
    }

    /// 锁定 Host 路线的输入缓冲，返回（可写数据指针，行跨距）；跨距是驱动说了算的（4K 上常按 256 对齐），必须用返回值而不是宽度。
    ///
    /// # Safety
    /// 调用方在写入期间独占这块内存，并且必须在编码前调用 nvEncUnlockInputBuffer。
    unsafe fn lock_host_input(&self) -> Result<(*mut u8, u32), CodecError> {
        if self.host_input.is_null() {
            return Err(CodecError::Platform("Host 输入缓冲尚未创建".into()));
        }
        let mut lk = LockInputBuffer::zeroed();
        lk.put_u32(
            layout::OFF_NV_ENC_LOCK_INPUT_BUFFER_version,
            layout::VER_NV_ENC_LOCK_INPUT_BUFFER,
        );
        lk.put_ptr(
            layout::OFF_NV_ENC_LOCK_INPUT_BUFFER_inputBuffer,
            self.host_input,
        );
        // SAFETY: 结构体已填好；缓冲句柄由本结构体持有。
        let st = unsafe { self.api.lock_input_buffer(self.enc, lk.ptr()) };
        if st != STATUS_OK {
            return Err(CodecError::Platform(format!(
                "nvEncLockInputBuffer 失败: 状态码 {st}: {}",
                self.api.last_error(self.enc)
            )));
        }
        let ptr = lk.get_u64(layout::OFF_NV_ENC_LOCK_INPUT_BUFFER_bufferDataPtr) as *mut u8;
        let pitch = lk.get_u32(layout::OFF_NV_ENC_LOCK_INPUT_BUFFER_pitch);
        Ok((ptr, pitch))
    }

    /// 建一个事件并注册给 NVENC（只有异步/重叠模式需要）：异步模式下 NV_ENC_PIC_PARAMS.completionEvent 必须指向已注册的事件，留空时 nvEncEncodePicture 直接返回 INVALID_PARAM（状态码 8）。
    /// 我们不读它——等编码完成统一靠 nvEncLockBitstream——注册只是满足驱动校验。
    fn open_async_event(&mut self) -> Result<(), CodecError> {
        use windows::Win32::System::Threading::CreateEventW;
        // 手动复位：我们从不等待它，选手动复位只是避免自动复位事件被驱动反复 signal 时产生无意义的唤醒。
        // SAFETY: 三个入参都是值/空指针，返回句柄由本结构体持有并在 release 关闭。
        let handle = unsafe { CreateEventW(None, true, false, windows::core::PCWSTR::null()) }
            .map_err(|e| CodecError::Platform(format!("创建 NVENC 完成事件失败: {e}")))?;
        let mut params = EventParams::zeroed();
        params.put_u32(
            layout::OFF_NV_ENC_EVENT_PARAMS_version,
            layout::VER_EVENT_PARAMS,
        );
        params.put_ptr(layout::OFF_NV_ENC_EVENT_PARAMS_completionEvent, handle.0);
        // SAFETY: 事件句柄有效，params 的生命周期覆盖这次调用。
        let st = unsafe { self.api.register_async_event(self.enc, params.ptr()) };
        if st != STATUS_OK {
            // SAFETY: 句柄刚创建、还没交给驱动，失败路径上由我们关闭。
            let _ = unsafe { windows::Win32::Foundation::CloseHandle(handle) };
            return Err(CodecError::Platform(format!(
                "nvEncRegisterAsyncEvent 失败: 状态码 {st}: {}",
                self.api.last_error(self.enc)
            )));
        }
        self.async_event = handle.0 as isize;
        Ok(())
    }

    /// 解除某槽位的输入映射（取完码流、或提交失败后调用）。
    fn unmap_slot(&mut self, slot: usize) {
        let mapped = std::mem::replace(&mut self.slots[slot].mapped, std::ptr::null_mut());
        if !mapped.is_null() {
            // SAFETY: 句柄由 submit_slot 映射出来，只在这里消费一次。
            unsafe {
                let _ = self.api.unmap_input(self.enc, mapped);
            }
        }
    }

    /// 把一帧写进 slot 号槽位的 NV12 纹理：两条 D3D11 路线共用（显卡换算走 VideoProcessor，回退路线走 CPU 转换 + 上传）；重叠时它是被重叠的那一半，耗时单独计（convert_us）。
    fn prepare_slot(&mut self, slot: usize, frame: &FrameData) -> Result<(), CodecError> {
        let width = self.cfg.width as usize;
        let height = self.cfg.height as usize;
        let stride = frame.stride.max(width * 4);
        match &self.d3d11 {
            // 显卡换算：CPU 只做一次整帧上传，换算与色度抽样交给固定功能单元；上传接口要 u32 跨距（画面宽度远小于 4 GiB）。
            Some(D3d11Input::Gpu(gpu)) => match frame.texture.as_ref() {
                Some(texture) => gpu.convert_texture(slot, texture),
                None => gpu.convert(slot, &frame.bgra, stride as u32),
            },
            // 回退路线：CPU 转 NV12 再整帧上传。
            Some(D3d11Input::Upload(texture)) => {
                super::mft::convert::bgra_to_nv12(
                    &frame.bgra,
                    stride,
                    width,
                    height,
                    &mut self.nv12,
                );
                texture.upload(&self.nv12)
            }
            None => Err(CodecError::Platform("D3D11 纹理缺失".into())),
        }
    }

    /// 把 slot 号槽位里已经写好的一帧提交给 NVENC：同步模式下会一直等到编码完成，异步模式（重叠）下只把帧排进队列；frame_seq 写进 frameIdx / inputTimeStamp 供驱动与统计对齐。
    fn submit_slot(
        &mut self,
        slot: usize,
        want_key: bool,
        frame_seq: u64,
    ) -> Result<(), CodecError> {
        // 1) 取本次要交给驱动的输入句柄。
        //    Host 路线的输入缓冲句柄本身就能直接用；另两条路线要先 map 出驱动内部资源。
        if self.mode != InputMode::Host {
            let mut map = MapInput::zeroed();
            map.put_u32(
                layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_version,
                layout::VER_MAP_INPUT_RESOURCE,
            );
            map.put_u32(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_subResourceIndex, 0);
            // 必须写 registeredResource（偏移 16）。偏移 8 的 inputResource 在 API 13.0 头文件里已标废弃：写那里等于让驱动收到空句柄，DIRECTX 纹理回 GENERIC(20)、CUDA 指针回 INVALID_PARAM(8)。
            map.put_ptr(
                layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_registeredResource,
                self.slots[slot].registered,
            );
            let st = unsafe { self.api.map_input(self.enc, map.ptr()) };
            if st != STATUS_OK {
                return Err(CodecError::Platform(format!(
                    "nvEncMapInputResource 失败（槽位 {slot}）: 状态码 {st}: {}",
                    self.api.last_error(self.enc)
                )));
            }
            self.slots[slot].mapped =
                map.get_u64(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_mappedResource) as MappedInputPtr;
        }
        // 2) 组 PIC_PARAMS 并提交。
        let mut pic = PicParams::zeroed();
        pic.put_u32(
            layout::OFF_NV_ENC_PIC_PARAMS_version,
            layout::VER_PIC_PARAMS,
        );
        pic.put_u32(layout::OFF_NV_ENC_PIC_PARAMS_inputWidth, self.cfg.width);
        pic.put_u32(layout::OFF_NV_ENC_PIC_PARAMS_inputHeight, self.cfg.height);
        // Host 路线必须用驱动给的跨距（4K 上可能按 256 对齐），另两条路线取画面宽度。
        let (input_buffer, input_pitch) = if self.mode == InputMode::Host {
            (self.host_input, self.host_pitch)
        } else {
            (self.slots[slot].mapped, self.cfg.width)
        };
        pic.put_u32(layout::OFF_NV_ENC_PIC_PARAMS_inputPitch, input_pitch);
        pic.put_u32(
            layout::OFF_NV_ENC_PIC_PARAMS_encodePicFlags,
            if want_key {
                layout::PIC_FLAG_FORCEIDR
            } else {
                0
            },
        );
        pic.put_u32(
            layout::OFF_NV_ENC_PIC_PARAMS_frameIdx,
            (frame_seq.saturating_sub(1) & 0xffff_ffff) as u32,
        );
        let fps = self.cfg.fps.max(1) as u64;
        pic.put_u64(
            layout::OFF_NV_ENC_PIC_PARAMS_inputTimeStamp,
            frame_seq.saturating_sub(1) * 1_000_000 / fps,
        );
        pic.put_ptr(layout::OFF_NV_ENC_PIC_PARAMS_inputBuffer, input_buffer);
        pic.put_ptr(
            layout::OFF_NV_ENC_PIC_PARAMS_outputBitstream,
            self.slots[slot].bitstream,
        );
        // 异步模式下这一项不能为空（见 open_async_event 的注释）。
        if self.overlap {
            pic.put_ptr(
                layout::OFF_NV_ENC_PIC_PARAMS_completionEvent,
                self.async_event as *mut c_void,
            );
        }
        pic.put_u32(
            layout::OFF_NV_ENC_PIC_PARAMS_bufferFmt,
            layout::BUFFER_FMT_NV12,
        );
        pic.put_u32(
            layout::OFF_NV_ENC_PIC_PARAMS_pictureStruct,
            layout::PIC_STRUCT_FRAME,
        );
        let st = unsafe { self.api.encode_picture(self.enc, pic.ptr()) };
        if st != STATUS_OK {
            let msg = format!(
                "nvEncEncodePicture 失败（槽位 {slot}）: 状态码 {st}: {}",
                self.api.last_error(self.enc)
            );
            // 漏解映射会让下一次 map 直接失败，所以失败路径也要解。
            self.unmap_slot(slot);
            return Err(CodecError::Platform(msg));
        }
        Ok(())
    }

    /// 等并取走 slot 号槽位的码流：同步模式下调用时数据已就绪，异步模式（重叠）下这里才是真正的等待点，等多久取决于另一帧的转换花了多久——这就是 enc_wait_us 的来源。
    fn collect_slot(&mut self, slot: usize) -> Result<EncodedFrame, CodecError> {
        let bitstream = self.slots[slot].bitstream;
        let mut lock = LockBitstream::zeroed();
        lock.put_u32(
            layout::OFF_NV_ENC_LOCK_BITSTREAM_version,
            layout::VER_LOCK_BITSTREAM,
        );
        lock.put_ptr(layout::OFF_NV_ENC_LOCK_BITSTREAM_outputBitstream, bitstream);
        let st = unsafe { self.api.lock_bitstream(self.enc, lock.ptr()) };
        if st != STATUS_OK {
            let msg = format!(
                "nvEncLockBitstream 失败（槽位 {slot}）: 状态码 {st}: {}",
                self.api.last_error(self.enc)
            );
            self.unmap_slot(slot);
            return Err(CodecError::Platform(msg));
        }
        let data_ptr =
            lock.get_u64(layout::OFF_NV_ENC_LOCK_BITSTREAM_bitstreamBufferPtr) as *const u8;
        let size = lock.get_u32(layout::OFF_NV_ENC_LOCK_BITSTREAM_bitstreamSizeInBytes) as usize;
        let picture_type = lock.get_u32(layout::OFF_NV_ENC_LOCK_BITSTREAM_pictureType);
        let mut data = Vec::with_capacity(size);
        if !data_ptr.is_null() && size > 0 {
            // SAFETY: 驱动保证该指针在解锁前有效，长度由同一结构体的 size 给出。
            data.extend_from_slice(unsafe { std::slice::from_raw_parts(data_ptr, size) });
        }
        // SAFETY: 锁由本函数持有，立即解锁。
        let _ = unsafe { self.api.unlock_bitstream(self.enc, bitstream) };
        // 取完码流才解映射：驱动这时才保证不再读这张纹理。
        self.unmap_slot(slot);
        // NV_ENC_PIC_TYPE：0=P、1=B、2=I、3=IDR。I/IDR 才算关键帧。
        let keyframe = picture_type >= layout::PIC_TYPE_I;
        Ok(EncodedFrame { data, keyframe })
    }

    /// 双缓冲重叠路径：写本帧 → 取上一帧的码流 → 异步提交本帧。输出比输入晚一帧（第 N 次调用返回第 N-1 帧的码流，第一次调用只提交、返回空码流），换来的是「上传 + Blt」与上一帧的编码真正并行——串行时两段相加，重叠后取大。
    fn encode_overlapped(
        &mut self,
        frame: &FrameData,
        want_key: bool,
    ) -> Result<EncodedFrame, CodecError> {
        let slot = self.plan.next_slot();
        // 1) 写本帧。上一帧还在 NVENC 里编（用的是另一个槽位），这一段与它并行。
        let t_convert = std::time::Instant::now();
        if let Err(err) = self.prepare_slot(slot, frame) {
            // 纹理可能只写了一半，流水线状态不再可信：复位，下一帧当预热帧重新开始。
            self.plan.reset();
            return Err(err);
        }
        let convert_us = t_convert.elapsed().as_micros() as u64;

        // 2) 取上一帧的码流。LockBitstream 会等到它编完——重叠掉的就是这段等待。
        let t_wait = std::time::Instant::now();
        let pending = match self.plan.take_pending(slot) {
            Ok(pending) => pending,
            Err(msg) => {
                // 槽位错乱：宁可丢掉这一帧，也不能把两帧的码流混在一起发出去。
                self.plan.reset();
                return Err(CodecError::Platform(msg));
            }
        };
        let previous = match pending {
            Some(pending) => {
                if let Err(msg) = verify_slot_frame(self.slots[pending.slot].frame_seq, pending) {
                    self.plan.reset();
                    return Err(CodecError::Platform(msg));
                }
                Some(self.collect_slot(pending.slot)?)
            }
            None => None,
        };
        let wait_us = t_wait.elapsed().as_micros() as u64;

        // 3) 提交本帧（异步，调用立即返回）。
        let seq = self.plan.submitted + 1;
        self.slots[slot].frame_seq = seq;
        if let Err(err) = self.submit_slot(slot, want_key, seq) {
            self.slots[slot].frame_seq = 0;
            self.plan.reset();
            return Err(err);
        }
        self.plan.commit(slot);
        if want_key {
            self.force_key = false;
        }
        self.stage_us = Some((convert_us, wait_us));
        // 预热帧没有码流可发：返回空 data，上层据此跳过这一帧。
        Ok(previous.unwrap_or(EncodedFrame {
            data: Vec::new(),
            keyframe: false,
        }))
    }

    /// 释放驱动侧资源。可重复调用（Drop 与初始化失败共用）。
    fn release(&mut self) {
        if !self.enc.is_null() {
            // SAFETY: 下面每个句柄都只在这里释放一次。
            unsafe {
                for slot in self.slots.iter_mut() {
                    if !slot.bitstream.is_null() {
                        let _ = self.api.destroy_bitstream(self.enc, slot.bitstream);
                        slot.bitstream = std::ptr::null_mut();
                    }
                    // 映射先解除，再注销资源：注销一个还处于映射状态的资源是未定义行为。
                    if !slot.mapped.is_null() {
                        let _ = self.api.unmap_input(self.enc, slot.mapped);
                        slot.mapped = std::ptr::null_mut();
                    }
                    if !slot.registered.is_null() {
                        let _ = self.api.unregister_resource(self.enc, slot.registered);
                        slot.registered = std::ptr::null_mut();
                    }
                }
                // 完成事件要在编码器之前注销，事件句柄最后关闭。
                if self.async_event != 0 {
                    let mut params = EventParams::zeroed();
                    params.put_u32(
                        layout::OFF_NV_ENC_EVENT_PARAMS_version,
                        layout::VER_EVENT_PARAMS,
                    );
                    params.put_ptr(
                        layout::OFF_NV_ENC_EVENT_PARAMS_completionEvent,
                        self.async_event as *mut c_void,
                    );
                    // 注销失败（会话已死）没有补救手段，也不该掩盖真正的初始化错误。
                    let _ = self.api.unregister_async_event(self.enc, params.ptr());
                    // SAFETY: 句柄由 open_async_event 创建，只在这里关闭一次。
                    let _ = windows::Win32::Foundation::CloseHandle(
                        windows::Win32::Foundation::HANDLE(self.async_event as *mut c_void),
                    );
                    self.async_event = 0;
                }
                // 输入缓冲要先于编码器销毁：它是编码器分配的对象。
                if !self.host_input.is_null() {
                    let _ = self.api.destroy_input_buffer(self.enc, self.host_input);
                    self.host_input = std::ptr::null_mut();
                }
                let _ = self.api.destroy_encoder(self.enc);
                self.enc = std::ptr::null_mut();
            }
        }
        if self.device_ptr != 0 {
            // Host / D3D11 路线不分配 CUDA 显存，这里为 0；只有 CUDA 路线有指针要还回去。
            if let Some(cuda) = &self.cuda {
                cuda.free(self.device_ptr);
            }
            self.device_ptr = 0;
        }
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }
}

impl Drop for NvencH264Encoder {
    fn drop(&mut self) {
        self.release();
    }
}

impl VideoEncoder for NvencH264Encoder {
    fn codec(&self) -> CodecId {
        match self.codec {
            NvencCodec::H264 => CodecId::H264AnnexB,
            NvencCodec::Hevc => CodecId::H265AnnexB,
            // 构造器已拒绝 AV1；走到这里说明有人绕过了 with_mode。
            NvencCodec::Av1 => unreachable!("AV1 编码会话不会被构造出来"),
        }
    }

    fn name(&self) -> &'static str {
        match self.codec {
            NvencCodec::H264 => "nvenc-h264",
            NvencCodec::Hevc => "nvenc-hevc",
            NvencCodec::Av1 => unreachable!("AV1 编码会话不会被构造出来"),
        }
    }

    /// 三条输入路线的标签分开报（本机只有 host 路线能出码流，cuda/d3d11 会在映射阶段失败），编码格式也进标签：同一个 `nvenc-d3d11-gpu` 可能编 H.264 也可能编 HEVC。
    fn backend_label(&self) -> &'static str {
        match (self.codec, self.mode) {
            (NvencCodec::H264, InputMode::Host) => "nvenc-h264",
            (NvencCodec::H264, InputMode::Cuda) => "nvenc-h264-cuda",
            (NvencCodec::Hevc, InputMode::Host) => "nvenc-hevc",
            (NvencCodec::Hevc, InputMode::Cuda) => "nvenc-hevc-cuda",
            (NvencCodec::Av1, _) => unreachable!("AV1 编码会话不会被构造出来"),
            (NvencCodec::H264, InputMode::D3d11) => match &self.d3d11 {
                // 同样是 DIRECTX 会话，换算在显卡还是 CPU 上对性能影响很大，标签必须分开。
                Some(D3d11Input::Gpu(_)) => "nvenc-h264-d3d11-gpu",
                _ => "nvenc-h264-d3d11",
            },
            (NvencCodec::Hevc, InputMode::D3d11) => match &self.d3d11 {
                Some(D3d11Input::Gpu(_)) => "nvenc-hevc-d3d11-gpu",
                _ => "nvenc-hevc-d3d11",
            },
        }
    }

    fn request_keyframe(&mut self) {
        self.force_key = true;
    }

    /// 取走上一帧的 (convert_us, enc_wait_us)，取完即清空；串行路径 enc_wait_us 恒≈0（EncodePicture 同步阻塞），重叠路径它是「等另一帧编完」的真实等待。
    fn take_stage_timings(&mut self) -> Option<(u64, u64)> {
        self.stage_us.take()
    }

    fn has_content_adaptive_bitrate(&self) -> bool {
        true
    }

    /// 会话内改 VBR 上限，走 nvEncReconfigureEncoder 不重建会话：4K 下 ABR 降码率时重建编码器要等新 IDR、控制端会黑一下；不重建的话编码器仍按旧码率吐大帧 → 发送背压 → 丢帧 → 请求关键帧 → 又一轮掉帧。重配置只改 rcParams，画面不断。
    fn set_bitrate(&mut self, kbps: u32) -> bool {
        let kbps = kbps.max(200);
        if kbps == self.bitrate_kbps {
            return true;
        }
        let fps = self.cfg.fps.max(1) as u32;
        let bitrate = kbps.saturating_mul(1000);
        // VBV 与初始化时同口径：一帧的量，至少 64 KB。
        let vbv = (bitrate / fps).max(64 * 1024);
        let rc = layout::OFF_NV_ENC_CONFIG_rcParams;
        self.nvenc_config
            .put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_averageBitRate, bitrate);
        self.nvenc_config
            .put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_maxBitRate, bitrate);
        self.nvenc_config
            .put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_vbvBufferSize, vbv);
        self.nvenc_config
            .put_u32(rc + layout::OFF_NV_ENC_RC_PARAMS_vbvInitialDelay, vbv);

        let mut re = ReconfigureParams::zeroed();
        re.put_u32(
            layout::OFF_NV_ENC_RECONFIGURE_PARAMS_version,
            layout::VER_RECONFIGURE_PARAMS,
        );
        // 初始化参数整块拷进去（宽高/帧率/GUID/预设/调优等一律沿用），
        // 再把 encodeConfig 指针指向刚改过的那份 config。
        let re_init = layout::OFF_NV_ENC_RECONFIGURE_PARAMS_reInitEncodeParams;
        re.put_bytes(re_init, self.init_params.bytes());
        re.put_ptr(
            re_init + layout::OFF_NV_ENC_INITIALIZE_PARAMS_encodeConfig,
            self.nvenc_config.ptr(),
        );
        // flags 全零：不重置编码器、不强制 IDR（强制的话每次调码率都多一个关键帧）。
        re.put_u32(layout::OFF_NV_ENC_RECONFIGURE_PARAMS_flags, 0);

        // SAFETY: re 已按生成偏移填好，encodeConfig 指向的结构体在调用期间存活。
        let st = unsafe { self.api.reconfigure_encoder(self.enc, re.ptr()) };
        if st != STATUS_OK {
            tracing::warn!(
                event = "nvenc_reconfigure_failed",
                kbps,
                status = st,
                message = %self.api.last_error(self.enc),
                "nvEncReconfigureEncoder 失败，码率保持不变"
            );
            return false;
        }
        self.bitrate_kbps = kbps;
        self.cfg.bitrate_kbps = kbps;
        tracing::debug!(event = "nvenc_bitrate", kbps, vbv, "NVENC 会话内码率已更新");
        true
    }

    fn capture_device(&self) -> Option<hrafnspan_capture::dxgi::GpuCaptureDevice> {
        match self.d3d11.as_ref()? {
            D3d11Input::Gpu(gpu) => Some(gpu.device()),
            D3d11Input::Upload(_) => None,
        }
    }

    fn encode(
        &mut self,
        frame: &FrameData,
        force_keyframe: bool,
    ) -> Result<EncodedFrame, CodecError> {
        if frame.width != self.cfg.width || frame.height != self.cfg.height {
            return Err(CodecError::InvalidConfig(format!(
                "帧尺寸 {}x{} 与编码器 {}x{} 不一致（需要重建编码器）",
                frame.width, frame.height, self.cfg.width, self.cfg.height
            )));
        }
        let want_key = force_keyframe || self.force_key;
        // SAFETY 说明：下面所有 FFI 调用都使用本结构体自己建的结构体缓冲与句柄，
        // 缓冲区尺寸由 C 编译器的 sizeof 生成，偏移由 offsetof 生成。
        if let Some(cuda) = &self.cuda {
            cuda.set_current()?;
        }

        let width = self.cfg.width as usize;
        let height = self.cfg.height as usize;
        let stride = frame.stride.max(width * 4);
        if frame.bgra.len() < stride * height
            && !(frame.is_gpu() && matches!(&self.d3d11, Some(D3d11Input::Gpu(_))))
        {
            return Err(CodecError::InvalidConfig(format!(
                "帧数据不足：期望至少 {} 字节，收到 {}",
                stride * height,
                frame.bgra.len()
            )));
        }
        // 双缓冲重叠走另一条编排：它每次调用「写本帧 + 收上一帧」，输出晚一帧。
        if self.overlap {
            return self.encode_overlapped(frame, want_key);
        }

        // ---- 串行路径：上传/转换 -> 提交 -> 取码流，依次执行 ----
        // NVENC 的系统内存/显存输入都只认 NV12，三条路都要先做色彩转换（复用 mft::convert 的多线程 SSE2 实现，4K 单线程要 12 ms 以上）；区别只在转好之后写到哪：驱动锁定的系统内存、显存指针、还是 D3D11 纹理。
        let t_convert = std::time::Instant::now();
        match self.mode {
            InputMode::Host => {
                // 写进驱动锁定的系统内存缓冲：不经过 register/map 互操作（那两条路分别返回 8/23 与 20），是唯一能出码流的路线。
                let (dst, pitch) = unsafe { self.lock_host_input()? };
                if dst.is_null() || (pitch as usize) < width {
                    // SAFETY: 上面刚 lock 成功，这里立刻解锁，避免缓冲一直处于锁定状态。
                    unsafe {
                        let _ = self.api.unlock_input_buffer(self.enc, self.host_input);
                    }
                    return Err(CodecError::Platform(format!(
                        "NVENC 输入缓冲不可用：数据指针空或 pitch={pitch} 小于宽度 {width}"
                    )));
                }
                if pitch as usize == width {
                    // 跨距正好等于宽度（本机 1080p/4K 都是这样）：直接转进驱动缓冲，省掉一次整帧中转拷贝——4K 下那是 12 MB 的无谓内存流量。
                    // SAFETY: lock 保证这块内存有 height 行、每行 pitch 字节且当前由本线程独占。
                    let out =
                        unsafe { std::slice::from_raw_parts_mut(dst, width * height * 3 / 2) };
                    super::mft::convert::bgra_to_nv12_into(&frame.bgra, stride, width, height, out);
                } else {
                    super::mft::convert::bgra_to_nv12(
                        &frame.bgra,
                        stride,
                        width,
                        height,
                        &mut self.nv12,
                    );
                    // SAFETY: 同上；self.nv12 是紧凑 NV12，按行拷进驱动缓冲。
                    unsafe { copy_nv12_pitched(&self.nv12, width, height, dst, pitch as usize) };
                }
                self.host_pitch = pitch;
                // SAFETY: 缓冲句柄由本结构体持有，上面已 lock 成功。
                let st = unsafe { self.api.unlock_input_buffer(self.enc, self.host_input) };
                if st != STATUS_OK {
                    return Err(CodecError::Platform(format!(
                        "nvEncUnlockInputBuffer 失败: 状态码 {st}: {}",
                        self.api.last_error(self.enc)
                    )));
                }
            }
            InputMode::Cuda => {
                let Some(cuda) = &self.cuda else {
                    return Err(CodecError::Platform("CUDA 上下文缺失".into()));
                };
                super::mft::convert::bgra_to_nv12(
                    &frame.bgra,
                    stride,
                    width,
                    height,
                    &mut self.nv12,
                );
                cuda.upload(self.device_ptr, &self.nv12)?;
            }
            // 显卡换算或回退的「CPU 转换 + 上传」都在 prepare_slot 里，重叠路径共用它。
            InputMode::D3d11 => self.prepare_slot(0, frame)?,
        }
        let convert_us = t_convert.elapsed().as_micros() as u64;

        // 串行路径只用一个槽位：提交之后才能取码流，没有可以重叠的对象。
        let seq = self.frame_index + 1;
        let t_wait = std::time::Instant::now();
        self.submit_slot(0, want_key, seq)?;
        // 同步模式下 EncodePicture 返回时数据已就绪，LockBitstream 不会阻塞，所以这一项要等 0——它正是「重叠开没开」最直接的对照。
        let out = self.collect_slot(0)?;
        let wait_us = t_wait.elapsed().as_micros() as u64;

        self.frame_index = seq;
        if want_key {
            self.force_key = false;
        }
        self.stage_us = Some((convert_us, wait_us));
        Ok(out)
    }
}

/// 自检：建会话 + 编 30 帧渐变图，返回耗时统计与码流长度；诊断工具与测试共用，不依赖屏幕是否存在（虚拟显示器/黑屏环境下也要能判断硬件编码能不能用）。
pub fn self_test(
    width: u32,
    height: u32,
    adapter: Option<u32>,
) -> Result<SelfTestReport, CodecError> {
    self_test_with(width, height, adapter, InputMode::Host, NvencCodec::H264)
}

/// 与 `self_test` 相同，但强制走 CUDA 显存指针输入（诊断用）。
pub fn self_test_cuda(
    width: u32,
    height: u32,
    adapter: Option<u32>,
) -> Result<SelfTestReport, CodecError> {
    self_test_with(width, height, adapter, InputMode::Cuda, NvencCodec::H264)
}

/// 与 `self_test` 相同，但强制走 D3D11 纹理输入（诊断用）。
pub fn self_test_directx(
    width: u32,
    height: u32,
    adapter: Option<u32>,
) -> Result<SelfTestReport, CodecError> {
    self_test_with(width, height, adapter, InputMode::D3d11, NvencCodec::H264)
}

/// HEVC 自检（系统内存输入）。诊断与 agent 能力探针共用。
pub fn self_test_hevc(
    width: u32,
    height: u32,
    adapter: Option<u32>,
) -> Result<SelfTestReport, CodecError> {
    self_test_with(width, height, adapter, InputMode::Host, NvencCodec::Hevc)
}

/// HEVC 自检：CUDA 显存指针输入。
pub fn self_test_hevc_cuda(
    width: u32,
    height: u32,
    adapter: Option<u32>,
) -> Result<SelfTestReport, CodecError> {
    self_test_with(width, height, adapter, InputMode::Cuda, NvencCodec::Hevc)
}

/// HEVC 自检：D3D11 纹理输入。
pub fn self_test_hevc_directx(
    width: u32,
    height: u32,
    adapter: Option<u32>,
) -> Result<SelfTestReport, CodecError> {
    self_test_with(width, height, adapter, InputMode::D3d11, NvencCodec::Hevc)
}

/// 编码格式对应的 Annex-B 解析规则（AV1 不走这条路径）。
fn nal_format(codec: NvencCodec) -> crate::nal::NalFormat {
    match codec {
        NvencCodec::Hevc => crate::nal::NalFormat::Hevc,
        _ => crate::nal::NalFormat::H264,
    }
}

/// 探测本机能不能建起 HEVC 编码会话并真正出码流（agent 能力位的唯一依据）：按生产选路的顺序把三条输入路线都试一遍，只有「会话建起来 + 编出 30 帧 + 首个关键帧带齐 VPS/SPS/PPS」才算通过，全失败时汇总每条的错误原文。
/// 必须真编：nvEncGetEncodeGUIDs 说支持、InitializeEncoder 也能成功，但输入资源映射可能每次都失败（CUDA/D3D11 路线就是 8/20），只查能力列表会把这种卡误判成可用。
pub fn probe_hevc(adapter: Option<u32>) -> Result<crate::HevcProbe, CodecError> {
    // 720p 足够建起真实会话，又不至于让 HelloAck 前的探针拖太久。
    let width = 1280u32;
    let height = 720u32;
    let modes: [InputMode; 3] = if gpu_convert_enabled() {
        [InputMode::D3d11, InputMode::Host, InputMode::Cuda]
    } else {
        [InputMode::Host, InputMode::Cuda, InputMode::D3d11]
    };
    let mut failures = Vec::new();
    for mode in modes {
        match self_test_with(width, height, adapter, mode, NvencCodec::Hevc) {
            Ok(report) => {
                tracing::info!(
                    event = "nvenc_hevc_probe_ok",
                    backend = report.backend,
                    device = %report.device,
                    adapter = report.adapter,
                    frames = report.frames,
                    bytes = report.bytes,
                    kbps = report.measured_kbps,
                    "HEVC 编码会话实测通过"
                );
                return Ok(crate::HevcProbe {
                    backend: report.backend,
                    device: report.device,
                    adapter: report.adapter,
                    luid: report.luid,
                    width: report.width,
                    height: report.height,
                    fps: report.fps,
                    frames: report.frames,
                    bytes: report.bytes,
                    keyframes: report.keyframes,
                    measured_kbps: report.measured_kbps,
                    avg_us: report.avg_us,
                    worst_us: report.worst_us,
                    parameter_sets: report.parameter_sets,
                    nal_types: report.nal_types,
                });
            }
            Err(err) => {
                tracing::debug!(
                    event = "nvenc_hevc_probe_route_failed",
                    input = mode.as_str(),
                    error = %err,
                    "HEVC 这条输入路线不可用，试下一条"
                );
                failures.push(format!("{}: {err}", mode.as_str()));
            }
        }
    }
    Err(CodecError::Platform(format!(
        "HEVC 编码会话实测失败（三条输入路线都不可用）: {}",
        failures.join("; ")
    )))
}

fn self_test_with(
    width: u32,
    height: u32,
    adapter: Option<u32>,
    mode: InputMode,
    codec: NvencCodec,
) -> Result<SelfTestReport, CodecError> {
    let cfg = EncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_kbps: 4000,
    };
    let mut encoder = NvencH264Encoder::with_mode(cfg, adapter, mode, codec)?;
    let backend = encoder.backend_label();
    let mut frame = FrameData {
        width,
        height,
        stride: (width * 4) as usize,
        bgra: vec![0u8; (width * height * 4) as usize],
        texture: None,
        dirty: None,
    };
    // 渐变 + 移动方块：纯色图在编码出错时也会"看着正常"，渐变能暴露色度采样错误。
    for y in 0..height as usize {
        for x in 0..width as usize {
            let off = y * frame.stride + x * 4;
            frame.bgra[off] = (x % 256) as u8;
            frame.bgra[off + 1] = (y % 256) as u8;
            frame.bgra[off + 2] = ((x + y) % 256) as u8;
            frame.bgra[off + 3] = 255;
        }
    }
    let mut bytes = 0usize;
    let mut keyframes = 0usize;
    let mut worst_us = 0u128;
    let mut total_us = 0u128;
    let mut nal_types: Vec<(u8, usize)> = Vec::new();
    let mut parameter_sets = false;
    let mut first_key = true;
    let frames: u32 = 30;
    let fmt = nal_format(codec);
    for i in 0..frames as usize {
        let start = std::time::Instant::now();
        let out = encoder.encode(&frame, i == 0)?;
        let us = start.elapsed().as_micros();
        total_us += us;
        worst_us = worst_us.max(us);
        bytes += out.data.len();
        // 逐帧统计 NAL 类型：这是"驱动真的吐了 HEVC"最直接的证据，
        // 光看编码器名字与码流长度无法区分 H.264/HEVC。
        for (nal_type, count) in crate::nal::nal_type_counts(&out.data, fmt) {
            match nal_types.iter_mut().find(|(seen, _)| *seen == nal_type) {
                Some((_, total)) => *total += count,
                None => nal_types.push((nal_type, count)),
            }
        }
        if out.keyframe {
            keyframes += 1;
            if first_key {
                first_key = false;
                let missing = crate::nal::missing_parameter_sets(&out.data, fmt);
                parameter_sets = missing.is_empty();
                // HEVC 的 VPS/SPS/PPS 是三组，缺任何一组对端都无法从这一帧起解；既然 repeatSPSPPS 已置位，缺了就是驱动/配置的问题，必须当场报错而不是把不可解的码流交给上层（那会表现成控制端一直黑屏）。
                if codec == NvencCodec::Hevc && !parameter_sets {
                    return Err(CodecError::Platform(format!(
                        "HEVC 首个关键帧缺少序列头参数集：{}（backend={backend} device={} \
                         input={}；已置 repeatSPSPPS 仍拿不到完整 VPS/SPS/PPS）",
                        missing.join(" + "),
                        encoder.device_name(),
                        mode.as_str()
                    )));
                }
            }
        }
        // 让画面动起来：静止画面下所有帧都是 skip，编码器耗时会异常低，测不出真实速度。
        let shift = (i * 8) % width.max(1) as usize * 4;
        for y in 0..height as usize / 4 {
            let off = y * frame.stride + shift;
            if off + 4 <= frame.bgra.len() {
                frame.bgra[off] = 250;
                frame.bgra[off + 1] = 40;
                frame.bgra[off + 2] = 40;
            }
        }
    }
    if bytes == 0 {
        return Err(CodecError::Platform("编码器没有输出任何码流".into()));
    }
    if keyframes == 0 {
        return Err(CodecError::Platform(
            "30 帧里没有关键帧，码流无法从头解码".into(),
        ));
    }
    // 30 帧 / 30 fps 正好 1 秒，所以 bit/1000 就是平均码率（kbps）。
    let measured_kbps = bytes as f64 * 8.0 * cfg.fps as f64 / frames as f64 / 1000.0;
    Ok(SelfTestReport {
        device: encoder.device_name().to_string(),
        input: mode.as_str(),
        adapter: encoder.adapter.dxgi_index,
        luid: luid_text(&encoder.adapter.luid),
        codec: codec.label(),
        backend,
        width,
        height,
        fps: cfg.fps,
        frames,
        bytes,
        keyframes,
        measured_kbps,
        avg_us: (total_us / frames as u128) as u64,
        worst_us: worst_us as u64,
        parameter_sets,
        nal_types,
    })
}

/// 自检结果。
#[derive(Clone, Debug)]
pub struct SelfTestReport {
    pub device: String,
    /// 输入路线：host / cuda / d3d11。
    pub input: &'static str,
    /// 实际使用的 DXGI 适配器序号。
    pub adapter: u32,
    /// 该适配器的 LUID（日志里与 CUDA 设备对齐用）。
    pub luid: String,
    /// 编码格式：h264 / hevc。
    pub codec: &'static str,
    /// 实际在跑的编码后端标签（与日志 `backend=` 同一口径）。
    pub backend: &'static str,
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
    /// 首个关键帧是否带齐参数集（H.264: SPS+PPS；HEVC: VPS+SPS+PPS）。
    pub parameter_sets: bool,
    /// 整段码流过 NAL 的类型与次数（按首次出现顺序）。
    pub nal_types: Vec<(u8, usize)>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NV_ENC_MAP_INPUT_RESOURCE 的字段偏移：把注册句柄写进偏移 8 的废弃字段（inputResource）会让 CUDA 路线 map 回 8、DIRECTX 路线回 20；这个测试把正确位置钉住，layout.rs 重新生成也不会再错位。
    #[test]
    fn map_input_resource_writes_registered_handle() {
        assert_eq!(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_version, 0);
        assert_eq!(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_subResourceIndex, 4);
        assert_eq!(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_inputResource, 8);
        assert_eq!(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_registeredResource, 16);
        assert_eq!(layout::OFF_NV_ENC_MAP_INPUT_RESOURCE_mappedResource, 24);
        // 结构体至少要能装下 mappedBufferFmt(32)：用 const 断言，运行期没有意义。
        const _: () = assert!(
            layout::SIZE_NV_ENC_MAP_INPUT_RESOURCE >= 40,
            "结构体至少要能装下 mappedBufferFmt(32)"
        );
    }

    /// 异步编码要用的那几个偏移：错了不会在编译期报，只会在 EncodePicture 上回 8。
    #[test]
    fn async_event_layout_is_pinned() {
        // 由 nvenc-probe 的 offsetof 探针从 nvEncodeAPI.h 13.0 打印确认。
        assert_eq!(layout::OFF_NV_ENC_PIC_PARAMS_completionEvent, 56);
        assert_eq!(layout::OFF_NV_ENC_EVENT_PARAMS_version, 0);
        assert_eq!(layout::OFF_NV_ENC_EVENT_PARAMS_completionEvent, 8);
        assert_eq!(layout::VER_EVENT_PARAMS, 0x7002_000d);
        assert_eq!(
            layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncRegisterAsyncEvent,
            192
        );
        assert_eq!(
            layout::OFF_NV_ENCODE_API_FUNCTION_LIST_nvEncUnregisterAsyncEvent,
            200
        );
        // 事件结构体必须装得下 openclEvent(偏移 16 那一档)：太小会写越界。
        const _: () = assert!(layout::SIZE_NV_ENC_EVENT_PARAMS >= 24);
        // completionEvent 必须落在 bufferFmt(64) 之前、outputBitstream(48) 之后。
        const _: () = assert!(
            layout::OFF_NV_ENC_PIC_PARAMS_completionEvent
                > layout::OFF_NV_ENC_PIC_PARAMS_outputBitstream
                && layout::OFF_NV_ENC_PIC_PARAMS_completionEvent
                    < layout::OFF_NV_ENC_PIC_PARAMS_bufferFmt
        );
    }

    #[test]
    fn nv12_conversion_keeps_geometry() {
        // 4x2 的纯红帧：Y 应该接近 BT.709 的红、U/V 落在红的色度上。
        let width = 4usize;
        let height = 2usize;
        let mut src = vec![0u8; width * height * 4];
        for pixel in src.chunks_mut(4) {
            pixel[0] = 0; // B
            pixel[1] = 0; // G
            pixel[2] = 255; // R
            pixel[3] = 255;
        }
        // 转换复用 mft::convert 的 SSE2 实现（nvenc 不再维护自己的一份）。
        let mut dst = Vec::new();
        crate::mft::convert::bgra_to_nv12(&src, width * 4, width, height, &mut dst);
        let y = dst[0];
        assert!((60..=70).contains(&y), "红色的 Y 应约为 63，实际 {y}");
        let u = dst[width * height];
        let v = dst[width * height + 1];
        assert!(u < 128, "红色 U 应小于 128，实际 {u}");
        assert!(v > 128, "红色 V 应大于 128，实际 {v}");
    }

    /// HEVC 配置结构体布局与位标志（由 nvEncodeAPI.h 13.0 的 offsetof 打印得到）；写错时的症状是驱动报 "Unsupported color format" 或把 GOP 当位标志读，不会指向这里。
    #[test]
    fn hevc_config_layout_is_pinned() {
        assert_eq!(layout::SIZE_NV_ENC_CONFIG, 3584);
        assert_eq!(layout::SIZE_NV_ENC_CONFIG_HEVC, 1560);
        assert_eq!(layout::OFF_NV_ENC_CONFIG_encodeCodecConfig, 168);
        // HEVC 以 level 开头、H.264 以位标志开头：同名字段相差 4 字节。
        assert_eq!(
            layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_level,
            168
        );
        assert_eq!(
            layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_flags,
            184
        );
        assert_eq!(
            layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_idrPeriod,
            188
        );
        assert_eq!(
            layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_maxNumRefFramesInDPB,
            200
        );
        assert_eq!(
            layout::OFF_NV_ENC_CONFIG_encodeCodecConfig_hevcConfig_sliceMode,
            220
        );
        // bit4=AUD、bit7=repeatSPSPPS、bit9=chromaFormatIDC(4:2:0)。
        assert_eq!(HEVC_FLAGS_LOW_LATENCY, 656);
        assert_eq!(HEVC_FLAGS_LOW_LATENCY, (1 << 4) | (1 << 7) | (1 << 9));
        // 同一个数值在 H.264 位图里语义完全不同：证实两套位标志不能共用。
        assert_ne!(HEVC_FLAGS_LOW_LATENCY, (1 << 6) | (1 << 12));
        // HEVC 的 NAL 头规则：VPS 32 / SPS 33 / PPS 34 必须被认出来。
        assert_eq!(
            crate::nal::nal_type(&[0x40, 0x01], crate::nal::NalFormat::Hevc),
            Some(32)
        );
        assert_eq!(
            crate::nal::nal_type(&[0x42, 0x01], crate::nal::NalFormat::Hevc),
            Some(33)
        );
        assert_eq!(
            crate::nal::nal_type(&[0x44, 0x01], crate::nal::NalFormat::Hevc),
            Some(34)
        );
        // 同一个 0x40 用 H.264 规则读会得到类型 0：不能共用。
        assert_eq!(
            crate::nal::nal_type(&[0x40, 0x01], crate::nal::NalFormat::H264),
            Some(0)
        );
    }

    /// 真机自检：需要 NVIDIA 显卡。cargo test -p hrafnspan-codec nvenc -- --ignored --nocapture
    #[test]
    #[ignore = "需要 NVIDIA 显卡（NVENC）"]
    fn nvenc_self_test_works() {
        let report = self_test(1280, 720, None).expect("NVENC 自检失败");
        println!(
            "nvenc: device={} input={} adapter={} luid={} frames={} bytes={} keyframes={} avg={}us worst={}us",
            report.device,
            report.input,
            report.adapter,
            report.luid,
            report.frames,
            report.bytes,
            report.keyframes,
            report.avg_us,
            report.worst_us
        );
        assert!(report.bytes > 1000);
        assert!(
            report.avg_us < 30_000,
            "平均编码耗时过长: {}us",
            report.avg_us
        );
    }
    /// HEVC 真机探针：需要 NVIDIA 显卡。agent 的 codec_hevc_ready() 与 dev 诊断
    /// 都以同一条路径为准，所以这里也直接验证 probe_hevc 而不是只测 self_test。
    #[test]
    #[ignore = "需要 NVIDIA 显卡（NVENC HEVC）"]
    fn nvenc_hevc_probe_works() {
        let probe = probe_hevc(None).expect("HEVC 探针失败");
        println!(
            "hevc-probe: backend={} device={} adapter={} luid={} {}x{}@{}fps frames={} bytes={} kbps={:.1} keyframes={} parameter_sets={} nal_types={:?} avg={}us worst={}us",
            probe.backend,
            probe.device,
            probe.adapter,
            probe.luid,
            probe.width,
            probe.height,
            probe.fps,
            probe.frames,
            probe.bytes,
            probe.measured_kbps,
            probe.keyframes,
            probe.parameter_sets,
            probe.nal_types,
            probe.avg_us,
            probe.worst_us
        );
        assert!(
            probe.backend.starts_with("nvenc-hevc"),
            "后端标签不是 HEVC: {}",
            probe.backend
        );
        assert_eq!(probe.frames, 30);
        assert!(probe.parameter_sets, "首个关键帧缺 VPS/SPS/PPS");
        assert!(
            probe.nal_types.iter().any(|(t, _)| *t == 32),
            "码流里没有 VPS(32): {:?}",
            probe.nal_types
        );
        assert!(
            probe.nal_types.iter().any(|(t, _)| *t == 33),
            "码流里没有 SPS(33): {:?}",
            probe.nal_types
        );
        assert!(
            probe.nal_types.iter().any(|(t, _)| *t == 34),
            "码流里没有 PPS(34): {:?}",
            probe.nal_types
        );
    }

    /// 真机验证「会话内改码率」：判据 ①重配置返回 true；②改完还能继续出码流；③同内容下把码率砍到 1/4，后续平均帧大小明显变小——只看返回值可能被驱动的宽容行为骗过。
    #[test]
    #[ignore = "需要 NVIDIA 显卡（NVENC）"]
    fn nvenc_bitrate_reconfigure_works() {
        let width = 1280u32;
        let height = 720u32;
        let cfg = EncoderConfig {
            width,
            height,
            fps: 30,
            bitrate_kbps: 8000,
        };
        let mut encoder = NvencH264Encoder::new_host(cfg, None).expect("NVENC 建会话失败");
        let mut frame = FrameData {
            width,
            height,
            stride: (width * 4) as usize,
            bgra: vec![0u8; (width * height * 4) as usize],
            texture: None,
            dirty: None,
        };
        // 每帧都换内容的噪声块：静止画面下 CBR 会只发 skip 帧，测不出码率差异。
        let fill = |frame: &mut FrameData, seed: usize| {
            for (i, px) in frame.bgra.chunks_mut(4).enumerate() {
                let v = ((i * 7 + seed * 13) % 251) as u8;
                px[0] = v;
                px[1] = v.wrapping_mul(3);
                px[2] = v.wrapping_add(91);
                px[3] = 255;
            }
        };
        let encode_n = |enc: &mut NvencH264Encoder, frame: &mut FrameData, n: usize| {
            let mut bytes = 0usize;
            for i in 0..n {
                fill(frame, i);
                // 第一帧强制关键帧，后面按编码器自己的节奏。
                let out = enc.encode(frame, i == 0).expect("编码失败");
                bytes += out.data.len();
            }
            bytes / n
        };
        let before = encode_n(&mut encoder, &mut frame, 30);
        assert!(encoder.set_bitrate(2000), "会话内改码率被驱动拒绝");
        assert_eq!(encoder.bitrate_kbps, 2000);
        let after = encode_n(&mut encoder, &mut frame, 30);
        println!("nvenc: bitrate 8000->2000 平均帧 {before} -> {after} 字节");
        assert!(after > 0, "重配置后编码器不再出码流");
        assert!(
            after < before,
            "改小码率后平均帧没有变小（{before} -> {after}），驱动可能忽略了新参数"
        );
    }

    #[test]
    #[ignore = "需要 NVIDIA 显卡（NVENC HEVC）"]
    fn nvenc_hevc_bitrate_tracks_content_without_skipping_frames() {
        let (width, height) = (1280, 720);
        let cfg = EncoderConfig {
            width,
            height,
            fps: 60,
            bitrate_kbps: 12_000,
        };
        let mut encoder = NvencH264Encoder::new_host_for(cfg, None, NvencCodec::Hevc).unwrap();
        let mut frame = FrameData::new(width, height, vec![128; (width * height * 4) as usize]);
        let mut seed = 1u32;
        let mut measure = |changed_width: usize, changed_height: usize| {
            let mut bytes = 0;
            for i in 0..60 {
                for row in frame
                    .bgra
                    .chunks_exact_mut(width as usize * 4)
                    .take(changed_height)
                {
                    let (pixels, _) = row[..changed_width * 4].as_chunks_mut::<4>();
                    for pixel in pixels {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        pixel.copy_from_slice(&seed.to_le_bytes());
                    }
                }
                let out = encoder.encode(&frame, i == 0).unwrap();
                assert!(
                    !out.data.is_empty(),
                    "encoder must return every submitted frame"
                );
                if i >= 10 {
                    bytes += out.data.len();
                }
            }
            bytes * 8 * 60 / 50 / 1000
        };
        let still = measure(0, 0);
        let small = measure(96, 24);
        let active = measure(width as usize, height as usize);
        println!("HEVC CQ bitrate at 60 fps: still={still} small={small} active={active} kbps");
        assert!(still < small && small < active);
        assert!((6_000..=13_200).contains(&active), "active={active} kbps");
    }

    // ---- 双缓冲轮转的纯逻辑 ----
    // 这几条不需要 GPU：真机上「串帧」只表现成画面偶尔错位一帧，既难复现也难取证，所以把槽位/帧号的规则单独钉死在单测里。

    #[test]
    fn overlap_plan_rotates_slots_and_bumps_frame_seq() {
        let mut plan = OverlapPlan::new(2);
        // 第 1 帧：写 0 号槽，提交后帧号 1。
        assert_eq!(plan.next_slot(), 0);
        assert_eq!(
            plan.commit(0),
            Pending {
                slot: 0,
                frame_seq: 1
            }
        );
        // 第 2 帧：轮转到 1 号槽，同时取走第 1 帧。
        assert_eq!(plan.next_slot(), 1);
        assert_eq!(
            plan.take_pending(1).expect("不该冲突"),
            Some(Pending {
                slot: 0,
                frame_seq: 1
            })
        );
        assert_eq!(
            plan.commit(1),
            Pending {
                slot: 1,
                frame_seq: 2
            }
        );
        // 第 3 帧：回到 0 号槽（上一帧在 1 号），帧号继续递增。
        assert_eq!(plan.next_slot(), 0);
        assert_eq!(
            plan.take_pending(0).expect("不该冲突"),
            Some(Pending {
                slot: 1,
                frame_seq: 2
            })
        );
        assert_eq!(
            plan.commit(0),
            Pending {
                slot: 0,
                frame_seq: 3
            }
        );
        assert_eq!(plan.submitted, 3);
    }

    #[test]
    fn overlap_plan_first_call_has_nothing_to_collect() {
        let mut plan = OverlapPlan::new(2);
        // 流水线还没热：第一次调用只提交、没有码流可取（返回 Ok(None) 而不是报错）。
        assert_eq!(plan.take_pending(0), Ok(None));
        assert_eq!(plan.next_slot(), 0);
    }

    #[test]
    fn overlap_plan_rejects_writing_the_pending_slot() {
        let mut plan = OverlapPlan::new(2);
        plan.commit(0);
        // 上一帧还在 0 号槽等着取码流，本帧又要写同一张纹理：必须报错，
        // 否则就是在驱动还在读的纹理上覆盖像素（画面错乱且不会报错）。
        let err = plan.take_pending(0).expect_err("同槽位必须被拒绝");
        assert!(err.contains("槽位冲突"), "错误信息应说明冲突: {err}");
    }

    #[test]
    fn single_slot_plan_cannot_overlap() {
        // 单槽（串行/回退路线）上「先提交再写另一张」并不存在：下一次提交必然
        // 撞上还没取走的那个槽位。这正是重叠必须 >=2 槽的原因。
        let mut plan = OverlapPlan::new(1);
        plan.commit(0);
        assert_eq!(plan.next_slot(), 0);
        assert!(plan.take_pending(0).is_err());
    }

    #[test]
    fn verify_slot_frame_catches_mismatch() {
        let pending = Pending {
            slot: 1,
            frame_seq: 7,
        };
        assert!(verify_slot_frame(7, pending).is_ok());
        // 槽位里记的帧号与待取的不一致 = 码流已被后来的帧覆盖，绝不能当成功取走。
        let err = verify_slot_frame(6, pending).expect_err("帧号不一致必须报错");
        assert!(err.contains("不一致"), "错误信息应说明串帧: {err}");
        let err = verify_slot_frame(0, pending).expect_err("未提交过的槽位也必须报错");
        assert!(err.contains('7'), "错误信息应带上待取的帧号: {err}");
    }

    #[test]
    fn overlap_plan_reset_drops_pending() {
        let mut plan = OverlapPlan::new(2);
        plan.commit(0);
        plan.reset();
        // 复位后回到冷状态：下一帧当预热帧重新开始，不会去取一张已经不可信的码流。
        assert_eq!(plan.pending, None);
        assert_eq!(plan.take_pending(0), Ok(None));
        // submitted 不清零（帧号在会话内保持单调，便于日志对齐），槽位会接着轮转。
        assert_eq!(plan.submitted, 1);
        assert_eq!(plan.next_slot(), 1);
    }
}
