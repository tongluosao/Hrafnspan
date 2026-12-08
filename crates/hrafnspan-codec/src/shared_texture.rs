//! D3D11 共享纹理探针（仅 Windows）。
//!
//! 先在本机把「一块 D3D11 纹理 + 共享句柄（NT handle）+ 另一块 D3D11 设备打开同一块纹理」这条零拷贝链证伪或证实。
//!
//! 控制端解码器用 mft_dxva 的 create_gpu 建自己的设备，外壳的 Qt Quick 用 QRhi 的 D3D11 设备，两者不是同一个对象，只有共享句柄能在它们之间传纹理；同设备打开成功说明不了问题，所以同设备与跨设备两件事都测。
//!
//! 探针只创建 64x64 的小纹理并立刻释放，不碰生产解码器，也不改任何状态。

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11Device5, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter, IDXGIDevice, IDXGIKeyedMutex, IDXGIResource1, DXGI_SHARED_RESOURCE_READ,
    DXGI_SHARED_RESOURCE_WRITE,
};

use crate::keyed_sync;
use crate::keyed_sync::{acquire_sync_hr, HR_S_OK, HR_WAIT_ABANDONED};
use crate::CodecError;

/// 探针结果。字段名与 hrafnspan-dev zerocopy-probe 的输出一一对应。
#[derive(Debug, Clone)]
pub struct SharedTextureProbe {
    /// 适配器描述（应为独显，与 NVENC/Qt 同一块）。
    pub adapter: String,
    /// 适配器 LUID（高位:低位，与其它日志里的 luid 同格式）。
    pub luid: String,
    /// 共享句柄是否导出成功（CreateSharedHandle）。
    pub shared_handle: bool,
    /// 导出句柄能否被**同一块**设备打开并读回正确像素。
    pub same_device_ok: bool,
    /// 导出句柄能否被**另一块**设备（模拟 Qt 的 RHI 设备）打开并读回正确像素。
    pub cross_device_ok: bool,
    /// 跨设备读回的像素是否与写入的逐字节一致。
    pub pixels_match: bool,
    /// 失败原因或补充说明。
    pub detail: String,
}

const PROBE_W: u32 = 64;
const PROBE_H: u32 = 64;

/// 读回端等锁的预算（毫秒）：读回是诊断/测试路径，200 ms 足够覆盖一次渲染；等不到就如实报错，宁可没有数据，也不要读回半新半旧的帧。
const READ_ACQUIRE_TIMEOUT_MS: u32 = 200;

fn perr(what: &str, e: impl std::fmt::Display) -> CodecError {
    CodecError::Platform(format!("{what}: {e}"))
}

/// 建一块 D3D11 设备。探针只需要建纹理/拷贝/回读，不需要媒体接口。
fn create_device(
    adapter: Option<&IDXGIAdapter>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), CodecError> {
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: 输出参数都在本栈帧；描述符与特征级别数组在调用期间有效。
    unsafe {
        match adapter {
            // 指定适配器时驱动类型必须是 UNKNOWN，这是 D3D11 的硬性要求。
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
                None,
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
    .map_err(|e| perr("D3D11CreateDevice", e))?;
    let device = device.ok_or_else(|| CodecError::Platform("D3D11 设备为空".into()))?;
    let context = context.ok_or_else(|| CodecError::Platform("D3D11 上下文为空".into()))?;
    Ok((device, context))
}

fn staging_desc() -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: PROBE_W,
        Height: PROBE_H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    }
}

fn create_texture(
    device: &ID3D11Device,
    desc: &D3D11_TEXTURE2D_DESC,
) -> Result<ID3D11Texture2D, CodecError> {
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 在调用期间有效，初始数据为空。
    unsafe { device.CreateTexture2D(desc, None, Some(&mut texture)) }
        .map_err(|e| perr("CreateTexture2D", e))?;
    texture.ok_or_else(|| CodecError::Platform("纹理为空".into()))
}

/// 把 opened 拷进 staging、Map 回读，并与期望像素逐字节比对。
fn read_back_matches(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    opened: &ID3D11Texture2D,
    expected: &[u8],
) -> Result<bool, CodecError> {
    let staging = create_texture(device, &staging_desc())?;
    // SAFETY: 两块纹理格式/尺寸一致；随后的 Map 会等拷贝完成。
    unsafe { context.CopyResource(&staging, opened) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: staging 带 CPU 读权限，Map/Unmap 成对。
    unsafe { context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }
        .map_err(|e| perr("Map(回读)", e))?;
    let row_bytes = PROBE_W as usize * 4;
    let mut ok = true;
    // SAFETY: Map 成功时 pData 指向 PROBE_H 行、每行 RowPitch 字节的有效内存。
    unsafe {
        let base = mapped.pData as *const u8;
        for y in 0..PROBE_H as usize {
            let src = std::slice::from_raw_parts(base.add(y * mapped.RowPitch as usize), row_bytes);
            let want = &expected[y * row_bytes..(y + 1) * row_bytes];
            if src != want {
                ok = false;
                break;
            }
        }
    }
    // SAFETY: 与上面的 Map 成对。
    unsafe { context.Unmap(&staging, 0) };
    Ok(ok)
}

/// 跑一遍共享纹理探针（默认适配器，通常是核显）；Err 表示前置条件就没成立（建设备、建纹理失败），Ok 时再看 shared_handle / same_device_ok / cross_device_ok / pixels_match。
pub fn shared_texture_probe() -> Result<SharedTextureProbe, CodecError> {
    probe_with(None)
}

/// 按 DXGI 序号探测（0 起）。序号来自 [`probe_adapters`]；`auto` 选卡由调用方决定。
pub fn shared_texture_probe_on(index: u32) -> Result<SharedTextureProbe, CodecError> {
    let factory = dxgi_factory()?;
    // SAFETY: 只读枚举；序号越界返回错误而不是 UB。
    let adapter1 = unsafe { factory.EnumAdapters1(index) }.map_err(|e| perr("EnumAdapters1", e))?;
    let adapter = adapter1
        .cast::<IDXGIAdapter>()
        .map_err(|e| perr("cast IDXGIAdapter", e))?;
    probe_with(Some(&adapter))
}

/// 枚举 DXGI 适配器：序号、描述、LUID。诊断用它把 `auto` 展开成具体序号。
pub fn probe_adapters() -> Result<Vec<(u32, String, String)>, CodecError> {
    let factory = dxgi_factory()?;
    let mut out = Vec::new();
    for index in 0..16u32 {
        // SAFETY: 枚举是只读的；越界返回错误即视为结束。
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        // SAFETY: 只读适配器描述。
        let desc = unsafe { adapter.GetDesc() }.map_err(|e| perr("GetDesc", e))?;
        let name = String::from_utf16_lossy(&desc.Description)
            .trim_end_matches('\u{0}')
            .to_string();
        // 与 mft::d3d11::luid_string 同格式（low:high），否则和 agent 日志对不上。
        let luid = format!(
            "{:08x}:{:08x}",
            desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart
        );
        out.push((index, name, luid));
    }
    Ok(out)
}

fn dxgi_factory() -> Result<windows::Win32::Graphics::Dxgi::IDXGIFactory1, CodecError> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    // SAFETY: 只创建工厂对象，不改变显示状态。
    unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.map_err(|e| perr("CreateDXGIFactory1", e))
}

fn probe_with(forced: Option<&IDXGIAdapter>) -> Result<SharedTextureProbe, CodecError> {
    let (dev_a, ctx_a) = create_device(forced)?;
    let dxgi_dev = dev_a
        .cast::<IDXGIDevice>()
        .map_err(|e| perr("cast IDXGIDevice", e))?;
    // SAFETY: 只读查询设备所属适配器。
    let adapter = unsafe { dxgi_dev.GetAdapter() }.map_err(|e| perr("GetAdapter", e))?;
    // SAFETY: 只读适配器描述。
    let desc = unsafe { adapter.GetDesc() }.map_err(|e| perr("GetDesc", e))?;
    let adapter_name = String::from_utf16_lossy(&desc.Description)
        .trim_end_matches('\u{0}')
        .to_string();
    // 与 mft::d3d11::luid_string 同格式（low:high），否则和 agent 日志对不上。
    let luid = format!(
        "{:08x}:{:08x}",
        desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart
    );

    let desc = D3D11_TEXTURE2D_DESC {
        Width: PROBE_W,
        Height: PROBE_H,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: 0,
        CPUAccessFlags: 0,
        // 共享 NT 句柄必须与 SHARED 同时给，只给 NTHANDLE 会 CreateTexture2D 失败。
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
    };
    let source = create_texture(&dev_a, &desc)?;

    // 写一块可识别的图案：逐字节递增并混入行号，避免「全 0 / 全 255」掩盖错位。
    let mut pattern = vec![0u8; PROBE_W as usize * PROBE_H as usize * 4];
    for (i, b) in pattern.iter_mut().enumerate() {
        *b = (i * 7 + 0x31) as u8;
    }
    // SAFETY: pattern 长度正好是 W×H×4，行距 W×4。
    unsafe {
        ctx_a.UpdateSubresource(
            &source,
            0,
            None,
            pattern.as_ptr() as *const std::ffi::c_void,
            PROBE_W * 4,
            0,
        )
    };

    let mut result = SharedTextureProbe {
        adapter: adapter_name,
        luid,
        shared_handle: false,
        same_device_ok: false,
        cross_device_ok: false,
        pixels_match: false,
        detail: String::new(),
    };

    let resource = source
        .cast::<IDXGIResource1>()
        .map_err(|e| perr("cast IDXGIResource1", e))?;
    // SAFETY: 共享句柄由系统分配；access 只要求读写，跟实际用法一致。
    let handle = unsafe {
        resource.CreateSharedHandle(
            None,
            DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
            None,
        )
    }
    .map_err(|e| perr("CreateSharedHandle", e))?;
    result.shared_handle = true;

    // 1) 同一块设备打开自己的共享句柄：只证明句柄本身有效。
    let opened = {
        let dev5 = dev_a
            .cast::<ID3D11Device5>()
            .map_err(|e| perr("cast ID3D11Device5(A)", e))?;
        // SAFETY: handle 是刚导出的共享句柄，设备有效。
        unsafe { dev5.OpenSharedResource1::<ID3D11Texture2D>(handle) }
            .map_err(|e| perr("OpenSharedResource1(A)", e))?
    };
    result.same_device_ok = read_back_matches(&dev_a, &ctx_a, &opened, &pattern)?;
    drop(opened);

    // 2) 另一块设备打开同一句柄：这才是解码器 → Qt 的真实形状。
    let (dev_b, ctx_b) = create_device(Some(&adapter))?;
    let dev5_b = dev_b
        .cast::<ID3D11Device5>()
        .map_err(|e| perr("cast ID3D11Device5(B)", e))?;
    // SAFETY: 同一个共享句柄，另一块设备；句柄在关闭前一直有效。
    let opened_b = unsafe { dev5_b.OpenSharedResource1::<ID3D11Texture2D>(handle) }
        .map_err(|e| perr("OpenSharedResource1(B)", e))?;
    result.cross_device_ok = true;
    result.pixels_match = read_back_matches(&dev_b, &ctx_b, &opened_b, &pattern)?;
    drop(opened_b);
    drop(dev_b);

    // SAFETY: 句柄由本函数导出，转交给系统关闭。
    unsafe {
        let _ = CloseHandle(handle);
    }
    Ok(result)
}

/// 共享纹理读回端：一块独立 D3D11 设备 + 一块随尺寸重建的 staging 纹理。
pub struct SharedTextureReader {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    staging: Option<(u32, u32, ID3D11Texture2D)>,
}

impl SharedTextureReader {
    /// 在默认适配器上建读回设备（与解码器同一块显卡；跨卡打开会 E_INVALIDARG）。
    pub fn new() -> Result<Self, CodecError> {
        let (device, context) = create_device(None)?;
        Ok(Self {
            device,
            context,
            staging: None,
        })
    }

    /// 打开共享纹理并把 BGRA 逐像素读回系统内存（行距压紧为 width*4）。
    pub fn read_bgra(
        &mut self,
        handle: u64,
        width: u32,
        height: u32,
    ) -> Result<Vec<u8>, CodecError> {
        if width == 0 || height == 0 {
            return Err(CodecError::Platform(format!(
                "共享纹理尺寸为 0: {width}x{height}"
            )));
        }
        let dev5 = self
            .device
            .cast::<ID3D11Device5>()
            .map_err(|e| perr("cast ID3D11Device5(读回)", e))?;
        // SAFETY: handle 是调用方持有的有效 NT 共享句柄，设备有效。
        let opened = unsafe {
            dev5.OpenSharedResource1::<ID3D11Texture2D>(HANDLE(handle as usize as *mut _))
        }
        .map_err(|e| perr("OpenSharedResource1(读回)", e))?;

        // 带 keyed mutex 的纹理必须先拿到消费者 key 才能读，否则读回的可能正是生产端写到一半的那一帧（撕裂）；老的无锁纹理 cast 会失败，走原来的路。
        let mutex = opened.cast::<IDXGIKeyedMutex>().ok();
        if let Some(m) = &mutex {
            let hr = acquire_sync_hr(m, keyed_sync::CONSUMER_KEY, READ_ACQUIRE_TIMEOUT_MS);
            if hr != HR_S_OK && hr != HR_WAIT_ABANDONED {
                return Err(CodecError::Platform(format!(
                    "AcquireSync(共享纹理回读) 没拿到锁 hr=0x{hr:08x}"
                )));
            }
        }
        // 用闭包包住真正的读回：无论哪一步出错，下面的 Release 都会执行，不会把槽永远锁在「消费端」手里。
        let result = (|| -> Result<Vec<u8>, CodecError> {
            let rebuilt = match &self.staging {
                Some((w, h, _)) => *w != width || *h != height,
                None => true,
            };
            if rebuilt {
                let mut texture: Option<ID3D11Texture2D> = None;
                // SAFETY: desc 在调用期间有效，不提供初始数据。
                unsafe {
                    self.device.CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: width,
                            Height: height,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            SampleDesc: DXGI_SAMPLE_DESC {
                                Count: 1,
                                Quality: 0,
                            },
                            Usage: D3D11_USAGE_STAGING,
                            BindFlags: 0,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            MiscFlags: 0,
                        },
                        None,
                        Some(&mut texture),
                    )
                }
                .map_err(|e| perr("CreateTexture2D(读回 staging)", e))?;
                let texture =
                    texture.ok_or_else(|| CodecError::Platform("读回 staging 纹理为空".into()))?;
                self.staging = Some((width, height, texture));
            }
            let staging = &self
                .staging
                .as_ref()
                .ok_or_else(|| CodecError::Platform("读回 staging 纹理未建立".into()))?
                .2;
            // SAFETY: 两块纹理格式/尺寸一致；随后的 Map 会等拷贝完成。
            unsafe { self.context.CopyResource(staging, &opened) };
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: staging 带 CPU 读权限，Map/Unmap 成对。
            unsafe {
                self.context
                    .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            }
            .map_err(|e| perr("Map(共享纹理回读)", e))?;
            let row_bytes = width as usize * 4;
            let mut out: Vec<u8> = Vec::with_capacity(row_bytes * height as usize);
            // SAFETY: Map 成功时 pData 指向 height 行、每行 RowPitch 字节的有效内存。
            unsafe {
                let base = mapped.pData as *const u8;
                for y in 0..height as usize {
                    out.extend_from_slice(std::slice::from_raw_parts(
                        base.add(y * mapped.RowPitch as usize),
                        row_bytes,
                    ));
                }
            }
            // SAFETY: 与上面的 Map 成对。
            unsafe { self.context.Unmap(staging, 0) };
            Ok(out)
        })();
        if let Some(m) = &mutex {
            // SAFETY: 上面已经在同一块槽上 Acquire 成功，这里成对归还给生产端。
            unsafe {
                let _ = m.ReleaseSync(keyed_sync::PRODUCER_KEY);
            }
        }
        result
    }
}

/// 打开一块共享纹理并读回 BGRA（同进程：句柄由本进程导出）。
pub fn read_shared_texture_bgra(
    handle: u64,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, CodecError> {
    SharedTextureReader::new()?.read_bgra(handle, width, height)
}

/// 跨进程读回：OpenProcess(PROCESS_DUP_HANDLE) → DuplicateHandle → 打开。解码器进程导出的句柄在对方进程里只是一串数字，必须复制到本进程再 OpenSharedResource1；权限要求同一用户/会话，服务化或被保护进程会失败，调用方必须能回退。
pub fn read_shared_texture_bgra_from_process(
    pid: u32,
    handle: u64,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, CodecError> {
    use windows::Win32::Foundation::{DuplicateHandle, DUPLICATE_SAME_ACCESS};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};

    // SAFETY: 只请求复制句柄的最小权限；失败返回错误而不是 UB。
    let process = unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }
        .map_err(|e| perr("OpenProcess(PROCESS_DUP_HANDLE)", e))?;
    let mut duplicated = HANDLE::default();
    // SAFETY: 源进程句柄有效，目标句柄是栈上输出参数。
    let dup = unsafe {
        DuplicateHandle(
            process,
            HANDLE(handle as usize as *mut _),
            GetCurrentProcess(),
            &mut duplicated,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    };
    // SAFETY: process 由本函数打开，用完即关。
    unsafe {
        let _ = CloseHandle(process);
    }
    dup.map_err(|e| perr("DuplicateHandle", e))?;

    let value = duplicated.0 as usize as u64;
    let result = SharedTextureReader::new()?.read_bgra(value, width, height);
    // SAFETY: 复制出来的句柄归本进程所有，读回后立即关闭（纹理引用计数由 reader 归还）。
    unsafe {
        let _ = CloseHandle(duplicated);
    }
    result
}

/// 两帧 BGRA 的逐字节比对结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BgraDiff {
    /// 所有通道（含 alpha）完全一致。
    pub identical: bool,
    /// 平均绝对误差（所有通道的 |a-b| 之和 / 通道数）。
    pub mean_abs_diff_x1000: u64,
    /// 最大单通道绝对差。
    pub max_abs_diff: u32,
    /// 至少有一个通道不同的像素数。
    pub mismatched_pixels: u64,
    /// 比对的像素数。
    pub compared_pixels: u64,
}

impl BgraDiff {
    /// 平均绝对误差（浮点，便于打印）。
    pub fn mean_abs_diff(&self) -> f64 {
        self.mean_abs_diff_x1000 as f64 / 1000.0
    }
}

/// 把 CPU 路径的 BGRA 与共享纹理读回的 BGRA 逐字节比对；用 min 宽高比对而不是要求完全相等，真的不一致时也要给出数字而不是直接失败。
pub fn compare_bgra(
    expected: &[u8],
    expected_stride: usize,
    actual: &[u8],
    actual_stride: usize,
    width: u32,
    height: u32,
) -> BgraDiff {
    let mut sum: u64 = 0;
    let mut max = 0u32;
    let mut mismatched = 0u64;
    let mut compared = 0u64;
    for y in 0..height as usize {
        let Some(exp) = expected.get(y * expected_stride..y * expected_stride + width as usize * 4)
        else {
            break;
        };
        let Some(act) = actual.get(y * actual_stride..y * actual_stride + width as usize * 4)
        else {
            break;
        };
        if exp == act {
            compared += width as u64;
            continue;
        }
        for x in 0..width as usize {
            let a = &exp[x * 4..x * 4 + 4];
            let b = &act[x * 4..x * 4 + 4];
            let mut pixel_diff = false;
            for c in 0..4 {
                let d = a[c].abs_diff(b[c]);
                if d != 0 {
                    pixel_diff = true;
                    sum += u64::from(d);
                    max = max.max(u32::from(d));
                }
            }
            if pixel_diff {
                mismatched += 1;
            }
            compared += 1;
        }
    }
    let channels = compared.max(1) * 4;
    BgraDiff {
        identical: mismatched == 0,
        mean_abs_diff_x1000: (sum * 1000 + channels / 2) / channels,
        max_abs_diff: max,
        mismatched_pixels: mismatched,
        compared_pixels: compared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 比对逻辑本身是纯 CPU 的：验证 identical 判定、MAE 口径与逐像素统计——这条测试保护的是零拷贝验收的判据，算错了会把不一致读成一致。
    #[test]
    fn compare_bgra_reports_identical_and_mae() {
        // 4x2 像素、行距 16 字节；像素值刻意不重复，避免「全 0 也相等」。
        let expected: Vec<u8> = (0..4 * 2 * 4u32).map(|i| (i * 3 % 251) as u8).collect();
        let same = compare_bgra(&expected, 16, &expected, 16, 4, 2);
        assert!(same.identical);
        assert_eq!(same.mean_abs_diff_x1000, 0);
        assert_eq!(same.max_abs_diff, 0);
        assert_eq!(same.mismatched_pixels, 0);
        assert_eq!(same.compared_pixels, 8);

        // 两个像素各差 10 与 20（都在同一通道），其它不动。
        let mut actual = expected.clone();
        actual[0] = actual[0].wrapping_add(10);
        actual[8] = actual[8].wrapping_add(20);
        let diff = compare_bgra(&expected, 16, &actual, 16, 4, 2);
        assert!(!diff.identical);
        assert_eq!(diff.mismatched_pixels, 2);
        assert_eq!(diff.max_abs_diff, 20);
        assert_eq!(diff.compared_pixels, 8);
        // 分母是通道数：8 个像素 × 4 通道 = 32；(10+20)*1000/32 = 937.5 → 938。
        assert_eq!(diff.mean_abs_diff_x1000, 938);

        // alpha 参与比对：只有 alpha 变了也算不一致（透明处发黑正是这种漏检）。
        let mut alpha_only = expected.clone();
        alpha_only[3] = alpha_only[3].wrapping_add(1);
        let diff = compare_bgra(&expected, 16, &alpha_only, 16, 4, 2);
        assert!(!diff.identical);
        assert_eq!(diff.mismatched_pixels, 1);
    }

    /// 需要真实 D3D11 设备，CI 默认忽略：cargo test -p hrafnspan-codec -- --ignored。
    #[test]
    #[ignore]
    fn shared_texture_probe_on_this_machine() {
        let r = shared_texture_probe().expect("探针前置条件失败");
        assert!(r.shared_handle);
        assert!(r.same_device_ok);
        assert!(r.cross_device_ok, "跨设备打开共享纹理失败");
        assert!(r.pixels_match);
    }

    /// 逐块适配器验证：本机应有 NVIDIA 一块能跨设备打开共享纹理（CI 忽略）。
    #[test]
    #[ignore]
    fn shared_texture_probe_adapters_on_this_machine() {
        let adapters = probe_adapters().expect("枚举适配器失败");
        assert!(!adapters.is_empty());
        let mut ok = 0;
        for (index, name, luid) in &adapters {
            println!("adapter {index} {name} luid={luid}");
            match shared_texture_probe_on(*index) {
                Ok(r) => {
                    println!(
                        "probe {index} shared={} same={} cross={} match={}",
                        r.shared_handle, r.same_device_ok, r.cross_device_ok, r.pixels_match
                    );
                    if r.shared_handle && r.same_device_ok && r.cross_device_ok && r.pixels_match {
                        ok += 1;
                    }
                }
                Err(e) => println!("probe {index} {name} failed: {e}"),
            }
        }
        assert!(ok > 0, "没有任何适配器通过共享纹理探针");
    }
}
