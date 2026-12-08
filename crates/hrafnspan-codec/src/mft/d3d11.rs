//! D3D11 纹理输入：硬件编码器只接受显卡表面时走这条路。
//! NVIDIA NVENC MFT 用系统内存缓冲喂数据时 ProcessOutput 返回 0x8000FFFF，因为它的输入约定是 ID3D11Texture2D 表面（MF 封装会检查缓冲区是不是 DXGI 表面）；所以这里把 NV12 字节上传成纹理再包成 IMFMediaBuffer（MFCreateDXGISurfaceBuffer）。
//! 色彩转换仍留在 CPU（convert::bgra_to_nv12，1080p 只要 1~2 ms），改成 Video Processor MFT 的复杂度收益不划算。
#![cfg(windows)]

use windows::core::Interface;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_NV12;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFSample, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateSample, MFT_MESSAGE_SET_D3D_MANAGER,
};

use super::platform_error;
use crate::CodecError;

/// 一张 NV12 纹理 + 它所属的设备与上下文；每帧复用它——新建纹理要走显卡驱动分配，1080p 每帧建一次会把编码延迟抬到毫秒级。
pub struct TexturePool {
    // 设备与上下文必须比纹理活得久：纹理是设备创建的对象，设备先释放会留下悬空引用。
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    // 设备管理器：硬件 MFT 通过它共享同一个 D3D11 设备。没有它，MFT 无法确认
    // 纹理来自哪块显卡，部分驱动（本机 NVIDIA）会直接返回灾难性故障。
    manager: IMFDXGIDeviceManager,
    width: u32,
    height: u32,
}

/// 一块 DXGI 适配器的诊断信息；不能只按名字找「是不是 NVIDIA」——虚拟显示适配器会把 Description、VendorId 甚至 DeviceId 伪装成同一块卡，只有 LUID 能与 CUDA 设备一一对上。
#[derive(Clone, Debug)]
pub struct AdapterInfo {
    /// DXGI 枚举序号（与 `TexturePool::new_on_adapter`、`--encoder-adapter` 同一套编号）。
    pub index: u32,
    pub name: String,
    /// 8 字节 LUID：前 4 字节是 LowPart，后 4 字节是 HighPart（都是小端）。
    pub luid: Option<[u8; 8]>,
    pub vendor_id: u32,
    pub device_id: u32,
    /// DXGI_ADAPTER_FLAG：2 = 软件适配器（Microsoft Basic Render Driver 之类）。
    pub flags: u32,
}

/// 把 LUID 打成 `low:high` 形式（与 CUDA 的 luid 输出、adapterprobe 的打印同一格式）。
pub fn luid_string(luid: &[u8; 8]) -> String {
    let low = u32::from_le_bytes([luid[0], luid[1], luid[2], luid[3]]);
    let high = u32::from_le_bytes([luid[4], luid[5], luid[6], luid[7]]);
    format!("{low:08x}:{high:08x}")
}

/// 枚举全部 DXGI 适配器（名字、LUID、厂商号、设备号、标志）；序号与 `create_device`/`new_on_adapter` 里的 EnumAdapters1 索引完全一致，可直接把 index 传下去。
pub fn adapter_infos() -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    // SAFETY: 工厂与适配器都是普通 COM 对象，GetDesc1 只读。
    let factory = match unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        Ok(f) => f,
        Err(_) => return out,
    };
    for index in 0..16u32 {
        // SAFETY: index 递增到 EnumAdapters1 返回错误为止。
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        // SAFETY: 同上，只读取描述。GetDesc1 才带 AdapterLuid（GetDesc 的 DXGI_ADAPTER_DESC 没有）。
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(d) => d,
            Err(_) => break,
        };
        let end = desc
            .Description
            .iter()
            .position(|c| *c == 0)
            .unwrap_or(desc.Description.len());
        let mut luid = [0u8; 8];
        luid[..4].copy_from_slice(&desc.AdapterLuid.LowPart.to_le_bytes());
        luid[4..].copy_from_slice(&desc.AdapterLuid.HighPart.to_le_bytes());
        out.push(AdapterInfo {
            index,
            name: String::from_utf16_lossy(&desc.Description[..end]),
            luid: Some(luid),
            vendor_id: desc.VendorId,
            device_id: desc.DeviceId,
            flags: desc.Flags,
        });
    }
    out
}

/// 枚举 DXGI 适配器名字（日志与诊断用）。索引与 `TexturePool::new_on_adapter` 一致。
pub fn adapter_names() -> Vec<String> {
    adapter_infos().into_iter().map(|a| a.name).collect()
}

/// 读出某个 D3D11 设备实际落在哪块适配器上（LUID）：D3D11CreateDevice 传错参数时会静默回退到默认适配器，只看入参发现不了。
pub fn device_luid(device: &ID3D11Device) -> Option<[u8; 8]> {
    // cast 是安全的接口查询；GetAdapter/GetDesc 是只读查询，device 由调用方保证存活。
    let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast().ok()?;
    // SAFETY: 只读查询，设备与适配器在调用期间有效。
    let adapter = unsafe { dxgi_device.GetAdapter() }.ok()?;
    let desc = unsafe { adapter.GetDesc() }.ok()?;
    let mut luid = [0u8; 8];
    luid[..4].copy_from_slice(&desc.AdapterLuid.LowPart.to_le_bytes());
    luid[4..].copy_from_slice(&desc.AdapterLuid.HighPart.to_le_bytes());
    Some(luid)
}

/// 在指定 DXGI 适配器上建带视频支持的硬件 D3D11 设备；指定适配器时必须用 `D3D_DRIVER_TYPE_UNKNOWN`（D3D11 的硬性要求），否则报参数错误。
pub(crate) fn create_device(
    adapter_index: Option<u32>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), CodecError> {
    let adapter = match adapter_index {
        Some(index) => {
            // SAFETY: 只做只读枚举与接口转换。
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
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: 全部输出参数都是本栈帧上的 Option；特征级别数组在调用期间有效。
    unsafe {
        match &adapter {
            Some(a) => D3D11CreateDevice(
                a,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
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
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            ),
        }
    }
    .map_err(|e| platform_error("D3D11CreateDevice", e))?;
    let device = device.ok_or_else(|| CodecError::Platform("D3D11 设备为空".into()))?;
    let context = context.ok_or_else(|| CodecError::Platform("D3D11 上下文为空".into()))?;
    Ok((device, context))
}

impl TexturePool {
    /// 在指定 DXGI 适配器上建硬件 D3D11 设备与一张 NV12 纹理：双显卡机器上默认设备常是集显，而硬件编码器只认自己那块卡上的纹理，收到别的设备表面会在 ProcessOutput 上灾难性故障。
    pub fn new_on_adapter(
        adapter_index: Option<u32>,
        width: u32,
        height: u32,
    ) -> Result<Self, CodecError> {
        let (device, context) = create_device(adapter_index)?;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // 编码器会以「着色器资源」或「渲染目标」两种身份读取表面，两个都允许最稳。
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // 设备管理器必须在设置媒体类型之前交给 MFT：它决定编码器内部用哪个设备分配表面。
        let mut token: u32 = 0;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        // SAFETY: 输出参数是本栈帧上的 Option，token 由系统填写。
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
            .map_err(|e| platform_error("MFCreateDXGIDeviceManager", e))?;
        let manager = manager.ok_or_else(|| CodecError::Platform("D3D11 设备管理器为空".into()))?;
        // SAFETY: device 是本对象持有并保证存活到 manager 之前释放的设备。
        unsafe { manager.ResetDevice(&device, token) }
            .map_err(|e| platform_error("ResetDevice(D3D11)", e))?;

        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: desc 在调用期间有效，初始数据为空（马上会被整帧覆盖）。
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| platform_error("CreateTexture2D(NV12)", e))?;
        let texture = texture.ok_or_else(|| CodecError::Platform("NV12 纹理为空".into()))?;

        Ok(Self {
            device,
            context,
            texture,
            manager,
            width,
            height,
        })
    }

    /// 把一帧 NV12 上传进纹理并包成 IMFMediaBuffer 的采样；NV12 只有一个子资源（亮度平面与交错 UV 平面同在一个子资源），行宽等于画面宽度。
    pub fn sample(
        &mut self,
        nv12: &[u8],
        time: i64,
        duration: i64,
    ) -> Result<IMFSample, CodecError> {
        let need = (self.width as usize * self.height as usize * 3) / 2;
        if nv12.len() < need {
            return Err(CodecError::InvalidConfig(format!(
                "NV12 数据 {} 字节，纹理需要 {} 字节",
                nv12.len(),
                need
            )));
        }
        // SAFETY: nv12 至少有 need 字节（上面已校验），行宽按纹理宽度传入。
        unsafe {
            self.context.UpdateSubresource(
                &self.texture,
                0,
                None,
                nv12.as_ptr() as *const core::ffi::c_void,
                self.width,
                0,
            );
        }
        let buffer: IMFMediaBuffer =
            unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &self.texture, 0, false) }
                .map_err(|e| platform_error("MFCreateDXGISurfaceBuffer", e))?;
        let sample: IMFSample =
            unsafe { MFCreateSample() }.map_err(|e| platform_error("MFCreateSample(纹理)", e))?;
        // SAFETY: buffer 刚创建、只属于这个采样。
        unsafe { sample.AddBuffer(&buffer) }.map_err(|e| platform_error("AddBuffer(纹理)", e))?;
        unsafe {
            sample
                .SetSampleTime(time)
                .map_err(|e| platform_error("SetSampleTime(纹理)", e))?;
            sample
                .SetSampleDuration(duration)
                .map_err(|e| platform_error("SetSampleDuration(纹理)", e))?;
        }
        Ok(sample)
    }

    /// 把设备管理器交给编码器（MFT_MESSAGE_SET_D3D_MANAGER）；必须在 SetOutputType/SetInputType 之前调用——类型一旦设定，多数硬件 MFT 会拒绝再换设备。
    pub fn attach(
        &self,
        transform: &windows::Win32::Media::MediaFoundation::IMFTransform,
    ) -> Result<(), CodecError> {
        // SAFETY: manager 由本对象持有，调用期间保持有效；MFT 只借用它。
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, self.manager.as_raw() as usize)
        }
        .map_err(|e| platform_error("MFT_MESSAGE_SET_D3D_MANAGER", e))
    }

    /// 便于日志：纹理属于哪块设备（调试时能看出跑在核显还是独显上）。
    pub fn device_ptr(&self) -> usize {
        self.device.as_raw() as usize
    }
}

/// 一张 NV12 纹理：给 NVENC 的「DIRECTX 输入」用。
/// NVENC 的 DXGI 输入只认 NV12 纹理：直接喂 `B8G8R8A8_UNORM` 时 `nvEncMapInputResource` 返回 20（NV_ENC_ERR_GENERIC），所以 CPU 仍要做一次 BGRA→NV12，但编码本身搬到了显卡上。
pub struct Nv12Texture {
    // 设备与上下文必须比纹理活得久（纹理是设备创建的对象）。
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
    /// 设备实际所在的适配器 LUID：用来核对"纹理和 NVENC 会话是不是同一块卡"。
    luid: Option<[u8; 8]>,
}

impl Nv12Texture {
    /// 在指定 DXGI 适配器上建一张 NV12 纹理。
    pub fn new_on_adapter(
        adapter_index: Option<u32>,
        width: u32,
        height: u32,
    ) -> Result<Self, CodecError> {
        if width == 0 || height == 0 {
            return Err(CodecError::InvalidConfig("纹理尺寸不能为 0".into()));
        }
        let (device, context) = create_device(adapter_index)?;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            // NVENC 的 DIRECTX 输入按「着色器资源」读取；渲染目标也留着，
            // 将来把解码帧直接渲染进纹理时不用重建。
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: desc 在调用期间有效；初始数据为空（马上整帧覆盖）。
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .map_err(|e| platform_error("CreateTexture2D(NV12)", e))?;
        let texture = texture.ok_or_else(|| CodecError::Platform("NV12 纹理为空".into()))?;
        let luid = device_luid(&device);
        Ok(Self {
            device,
            context,
            texture,
            width,
            height,
            luid,
        })
    }

    /// 把一帧 NV12 上传进纹理（Y 平面 + 交错 UV 平面，一个子资源，行宽 = 画面宽度）。
    pub fn upload(&self, nv12: &[u8]) -> Result<(), CodecError> {
        let need = (self.width as usize * self.height as usize * 3) / 2;
        if nv12.len() < need {
            return Err(CodecError::InvalidConfig(format!(
                "NV12 数据 {} 字节，纹理需要 {need} 字节",
                nv12.len()
            )));
        }
        // SAFETY: nv12 至少有 need 字节（上面已校验）；整张纹理一个子资源。
        unsafe {
            self.context.UpdateSubresource(
                &self.texture,
                0,
                None,
                nv12.as_ptr() as *const core::ffi::c_void,
                self.width,
                0,
            );
        }
        Ok(())
    }

    /// 纹理的 `ID3D11Texture2D*`（注册给 NVENC 的就是这个指针）。
    pub fn texture_ptr(&self) -> usize {
        self.texture.as_raw() as usize
    }

    /// 这张纹理实际落在哪块适配器上（LUID）。日志用，也是"同一块卡"的核对依据。
    pub fn luid(&self) -> Option<[u8; 8]> {
        self.luid
    }

    /// 纹理所属的 `ID3D11Device*`（打开 NVENC 会话时要传它）。
    pub fn device_ptr(&self) -> usize {
        self.device.as_raw() as usize
    }
}
