//! CUDA 驱动 API 的最小绑定（只为把 NV12 帧送进显存）。
//!
//! 用 CUDA 而不是 D3D11：NVENC 的 CUDA 设备类型接受显存指针，每帧只要一次 cuMemcpyHtoD；而 NV12 纹理在 D3D11 里既不能 Map 也不能 UpdateSubresource，只能走视频处理器或暂存纹理往返。
//! 只在运行时 LoadLibrary 加载 nvcuda.dll：没有 NVIDIA 驱动的机器上这个模块不该让程序起不来；所有函数指针用 GetProcAddress 取，缺一个就报错。

use std::ffi::{c_char, c_void, CStr};

use super::CodecError;

type CudaResult = i32;

const CUDA_SUCCESS: CudaResult = 0;

// 用 v2 后缀的导出名：从 CUDA 4 起一直是稳定 ABI。
type FnInit = unsafe extern "system" fn(u32) -> CudaResult;
type FnDeviceGetCount = unsafe extern "system" fn(*mut i32) -> CudaResult;
type FnDeviceGet = unsafe extern "system" fn(*mut i32, i32) -> CudaResult;
type FnDeviceGetName = unsafe extern "system" fn(*mut c_char, i32, i32) -> CudaResult;
type FnDeviceGetLuid = unsafe extern "system" fn(*mut c_char, *mut u32, i32) -> CudaResult;
type FnCtxCreate = unsafe extern "system" fn(*mut *mut c_void, u32, i32) -> CudaResult;
type FnCtxDestroy = unsafe extern "system" fn(*mut c_void) -> CudaResult;
type FnCtxSetCurrent = unsafe extern "system" fn(*mut c_void) -> CudaResult;
type FnMemAlloc = unsafe extern "system" fn(*mut u64, usize) -> CudaResult;
type FnMemFree = unsafe extern "system" fn(u64) -> CudaResult;
type FnMemcpyHtoD = unsafe extern "system" fn(u64, *const c_void, usize) -> CudaResult;
type FnGetErrorName = unsafe extern "system" fn(CudaResult, *mut *const c_char) -> CudaResult;

/// 一台 CUDA 设备（显卡）。
#[derive(Clone, Debug)]
pub struct CudaDevice {
    pub index: i32,
    pub name: String,
    /// 8 字节 LUID：与 DXGI 适配器 LUID 一一对应，用来把用户选的显卡序号翻译成 CUDA 设备号（多卡机器上两边排列顺序不保证一致）。
    pub luid: Option<[u8; 8]>,
}

pub struct Cuda {
    lib: windows::Win32::Foundation::HMODULE,
    init: FnInit,
    device_get_count: FnDeviceGetCount,
    device_get: FnDeviceGet,
    device_get_name: FnDeviceGetName,
    device_get_luid: Option<FnDeviceGetLuid>,
    ctx_create: FnCtxCreate,
    ctx_destroy: FnCtxDestroy,
    ctx_set_current: FnCtxSetCurrent,
    mem_alloc: FnMemAlloc,
    mem_free: FnMemFree,
    memcpy_htod: FnMemcpyHtoD,
    get_error_name: Option<FnGetErrorName>,
    ctx: *mut c_void,
    ready: bool,
}

// SAFETY: Cuda 只持有 CUDA 上下文与函数指针；上下文是线程绑定的，所以每次使用前都调用 cuCtxSetCurrent 重新绑定，而不是假设谁创建谁使用。
unsafe impl Send for Cuda {}

impl Cuda {
    /// 加载 nvcuda.dll 并完成 cuInit。没有 NVIDIA 驱动时返回错误。
    pub fn load() -> Result<Self, CodecError> {
        use windows::core::w;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

        // SAFETY: LoadLibraryW 只读这个静态宽字符串；句柄由 Drop 释放。
        let lib = unsafe { LoadLibraryW(w!("nvcuda.dll")) }.map_err(|e| {
            CodecError::Platform(format!("加载 nvcuda.dll 失败（无 NVIDIA 驱动？）: {e}"))
        })?;

        // SAFETY: 每个 GetProcAddress 都用 ASCII 名字；返回的函数签名与 CUDA 头一致。
        unsafe fn sym(lib: HMODULE, name: &[u8]) -> Option<*const c_void> {
            unsafe { GetProcAddress(lib, windows::core::PCSTR(name.as_ptr())) }
                .map(|f| f as *const c_void)
        }
        unsafe fn need<T: Copy>(lib: HMODULE, name: &str, bytes: &[u8]) -> Result<T, CodecError> {
            match unsafe { sym(lib, bytes) } {
                Some(p) => Ok(unsafe { std::mem::transmute_copy::<*const c_void, T>(&p) }),
                None => Err(CodecError::Platform(format!("nvcuda.dll 缺少导出 {name}"))),
            }
        }
        let init: FnInit = unsafe { need(lib, "cuInit", b"cuInit\0") }?;
        let device_get_count: FnDeviceGetCount =
            unsafe { need(lib, "cuDeviceGetCount", b"cuDeviceGetCount\0") }?;
        let device_get: FnDeviceGet = unsafe { need(lib, "cuDeviceGet", b"cuDeviceGet\0") }?;
        let device_get_name: FnDeviceGetName =
            unsafe { need(lib, "cuDeviceGetName", b"cuDeviceGetName\0") }?;
        let ctx_create: FnCtxCreate = unsafe { need(lib, "cuCtxCreate_v2", b"cuCtxCreate_v2\0") }?;
        let ctx_destroy: FnCtxDestroy =
            unsafe { need(lib, "cuCtxDestroy_v2", b"cuCtxDestroy_v2\0") }?;
        let ctx_set_current: FnCtxSetCurrent =
            unsafe { need(lib, "cuCtxSetCurrent", b"cuCtxSetCurrent\0") }?;
        let mem_alloc: FnMemAlloc = unsafe { need(lib, "cuMemAlloc_v2", b"cuMemAlloc_v2\0") }?;
        let mem_free: FnMemFree = unsafe { need(lib, "cuMemFree_v2", b"cuMemFree_v2\0") }?;
        let memcpy_htod: FnMemcpyHtoD =
            unsafe { need(lib, "cuMemcpyHtoD_v2", b"cuMemcpyHtoD_v2\0") }?;
        let device_get_luid: Option<FnDeviceGetLuid> = unsafe { sym(lib, b"cuDeviceGetLuid\0") }
            .map(|p| unsafe { std::mem::transmute_copy(&p) });
        let get_error_name: Option<FnGetErrorName> = unsafe { sym(lib, b"cuGetErrorName\0") }
            .map(|p| unsafe { std::mem::transmute_copy(&p) });

        let mut cuda = Self {
            lib,
            init,
            device_get_count,
            device_get,
            device_get_name,
            device_get_luid,
            ctx_create,
            ctx_destroy,
            ctx_set_current,
            mem_alloc,
            mem_free,
            memcpy_htod,
            get_error_name,
            ctx: std::ptr::null_mut(),
            ready: false,
        };
        // SAFETY: cuInit(0) 是幂等的全局初始化。
        let st = unsafe { (cuda.init)(0) };
        cuda.check(st, "cuInit")?;
        cuda.ready = true;
        Ok(cuda)
    }

    /// CUDA 报告的显卡列表：名字 + LUID，用于把 DXGI 适配器序号映射到 CUDA 设备。
    pub fn devices(&self) -> Vec<CudaDevice> {
        if !self.ready {
            return Vec::new();
        }
        let mut count = 0i32;
        // SAFETY: 出参是本地 i32。
        if unsafe { (self.device_get_count)(&mut count) } != CUDA_SUCCESS || count <= 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for index in 0..count {
            let mut ord = index;
            // SAFETY: 出参是本地 i32。
            if unsafe { (self.device_get)(&mut ord, index) } != CUDA_SUCCESS {
                continue;
            }
            let mut buf = [0i8; 128];
            let name =
                if unsafe { (self.device_get_name)(buf.as_mut_ptr(), 128, ord) } == CUDA_SUCCESS {
                    // SAFETY: 驱动写入 NUL 结尾字符串，长度不超过 128。
                    unsafe { CStr::from_ptr(buf.as_ptr()) }
                        .to_string_lossy()
                        .into_owned()
                } else {
                    format!("CUDA device {ord}")
                };
            let luid = self.device_luid(ord);
            out.push(CudaDevice {
                index: ord,
                name,
                luid,
            });
        }
        out
    }

    fn device_luid(&self, ord: i32) -> Option<[u8; 8]> {
        let f = self.device_get_luid?;
        let mut raw = [0i8; 8];
        let mut node_mask = 0u32;
        // SAFETY: 出参是两个本地缓冲，LUID 固定 8 字节。
        if unsafe { f(raw.as_mut_ptr(), &mut node_mask, ord) } != CUDA_SUCCESS {
            return None;
        }
        let mut luid = [0u8; 8];
        for (i, b) in raw.iter().enumerate() {
            luid[i] = *b as u8;
        }
        Some(luid)
    }

    /// 建主上下文。ord 必须是 devices() 里给出的设备号。
    pub fn create_context(&mut self, ord: i32) -> Result<(), CodecError> {
        let mut ctx: *mut c_void = std::ptr::null_mut();
        // CU_CTX_SCHED_AUTO = 0：让驱动决定是否让出 CPU，低延迟场景下这一档最稳。
        // SAFETY: 出参是本地指针，ord 来自 devices()。
        let st = unsafe { (self.ctx_create)(&mut ctx, 0, ord) };
        self.check(st, "cuCtxCreate")?;
        self.ctx = ctx;
        Ok(())
    }

    /// 把上下文绑定到当前线程：CUDA 上下文是线程局部的，而编码器可能在另一个线程上被调用（会话线程与采集线程分离），所以每次进编码器都先绑一次。
    pub fn set_current(&self) -> Result<(), CodecError> {
        if self.ctx.is_null() {
            return Err(CodecError::Platform("CUDA 上下文未创建".into()));
        }
        // SAFETY: 句柄由 create_context 创建，生命周期覆盖整个编码器。
        let st = unsafe { (self.ctx_set_current)(self.ctx) };
        self.check(st, "cuCtxSetCurrent")
    }

    pub fn context_ptr(&self) -> *mut c_void {
        self.ctx
    }

    pub fn alloc(&self, bytes: usize) -> Result<u64, CodecError> {
        let mut ptr = 0u64;
        // SAFETY: 出参是本地 u64；显存不足会返回错误码。
        let st = unsafe { (self.mem_alloc)(&mut ptr, bytes) };
        self.check(st, "cuMemAlloc")?;
        Ok(ptr)
    }

    pub fn free(&self, ptr: u64) {
        if ptr != 0 {
            // SAFETY: 指针来自 alloc，只释放一次（由 Drop 保证）。
            unsafe {
                let _ = (self.mem_free)(ptr);
            }
        }
    }

    pub fn upload(&self, dst: u64, src: &[u8]) -> Result<(), CodecError> {
        // SAFETY: dst 是 alloc 得到的显存，长度按 NV12 尺寸申请，src 至少同样长。
        let st = unsafe { (self.memcpy_htod)(dst, src.as_ptr() as *const c_void, src.len()) };
        self.check(st, "cuMemcpyHtoD")
    }

    fn check(&self, st: CudaResult, what: &str) -> Result<(), CodecError> {
        if st == CUDA_SUCCESS {
            return Ok(());
        }
        Err(CodecError::Platform(format!(
            "{what} 失败: {}",
            self.error_name(st)
        )))
    }

    fn error_name(&self, st: CudaResult) -> String {
        if let Some(f) = self.get_error_name {
            let mut p: *const c_char = std::ptr::null();
            // SAFETY: 出参是本地指针，失败时保持空指针。
            if unsafe { f(st, &mut p) } == CUDA_SUCCESS && !p.is_null() {
                // SAFETY: 驱动返回的是静态 NUL 结尾字符串。
                return unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned();
            }
        }
        format!("CUDA 错误码 {st}")
    }
}

impl Drop for Cuda {
    fn drop(&mut self) {
        if !self.ctx.is_null() {
            // SAFETY: 上下文由本结构体独占创建，只在这里销毁一次。
            unsafe {
                let _ = (self.ctx_destroy)(self.ctx);
            }
            self.ctx = std::ptr::null_mut();
        }
        if !self.lib.is_invalid() {
            // SAFETY: 句柄来自 LoadLibraryW，只释放一次。
            unsafe {
                let _ = windows::Win32::Foundation::FreeLibrary(self.lib);
            }
        }
    }
}
