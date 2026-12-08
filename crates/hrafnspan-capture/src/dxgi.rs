//! DXGI Desktop Duplication 采集后端（Windows 8+）。
//!
//! 把指定显示器当前的桌面画面取成 CPU 可见的一帧紧凑 BGRA8888，对上层只暴露 [`Capture`] 的四个方法，
//! 屏蔽 D3D11 设备、DXGI 输出复制接口与 staging 纹理的生命周期。
//!
//! # 流程
//!
//! `D3D11CreateDevice`（带 `D3D11_CREATE_DEVICE_BGRA_SUPPORT`）→ `IDXGIDevice::GetAdapter` →
//! `EnumOutputs(i)` → `IDXGIOutput1::DuplicateOutput`；每帧 `AcquireNextFrame`
//! （`DXGI_ERROR_WAIT_TIMEOUT` 视为「无新帧」而非错误），`CopyResource` 进缓存的自建 staging 纹理，
//! `Map` 后按 `RowPitch` 逐行拷成紧凑布局，`Unmap`，最后**必定** `ReleaseFrame`。
//!
//! # 已知限制
//!
//! - 不含光标：Desktop Duplication 的桌面图默认不画鼠标指针，把它合进 BGRA 属于协议层改动。
//! - 仅支持 BGRA8888：HDR 桌面在部分驱动上给出 `R16G16B16A16_FLOAT`，遇到非 BGRA 格式直接报错。
//! - 不处理旋转：`DXGI_OUTDUPL_DESC.Rotation` 非 `IDENTITY` 时按原始扫描方向输出。
//! - 建好就要马上用：`DuplicateOutput` 成功后空转 2 秒才第一次取帧，本机必定 `ACCESS_LOST`
//!   且进程内重建无效，所以「打开采集器」必须紧挨着「开始取帧」，中间不能插握手、编码器初始化之类耗时动作。
//! - 会话限制：Session 0 / 已断开的远程桌面里 `DuplicateOutput` 会失败（`E_ACCESSDENIED`、
//!   `DXGI_ERROR_NOT_CURRENTLY_AVAILABLE`），真实 HRESULT 放进错误信息，由上层决定降级或重建。
//! - 热插拔、分辨率切换、全屏独占切换、锁屏/安全桌面都会让接口失效（`DXGI_ERROR_ACCESS_LOST`）：
//!   内部先重建 `IDXGIOutputDuplication` 最多 [`REOPEN_ATTEMPTS`] 次、每次间隔 [`REOPEN_BACKOFF`]，
//!   全部失败才以 [`CaptureError::AccessLost`] 上报；HRESULT 与尝试次数见 [`DxgiCapture::last_access_lost`]。

use std::ptr;
use std::thread;
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE,
    D3D11_MAP_READ, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput,
    IDXGIOutput1, IDXGIOutput6, IDXGIOutputDuplication, IDXGIResource, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTPUT_DESC,
};

use crate::{Capture, CaptureError, FrameData};

/// 会话失效后重建复制接口的最大尝试次数。
const REOPEN_ATTEMPTS: u32 = 5;

/// 两次重建之间的间隔：给 DWM 与驱动一点恢复时间，避免锁屏期间把重建打成紧凑死循环。
const REOPEN_BACKOFF: Duration = Duration::from_millis(100);

/// DXGI Desktop Duplication 采集器。
/// 一个实例对应一个输出（显示器）的复制会话；会话失效（分辨率变化、锁屏、热插拔、全屏独占切换）后必须重建。
pub struct DxgiCapture {
    /// D3D11 设备。持有它保证上下文与复制接口底下的设备不被提前释放，
    /// 同时可在出错时查询设备是否已被移除（TDR）。
    device: ID3D11Device,
    /// 立即上下文，用于 `CopyResource` / `Map` / `Unmap`。
    context: ID3D11DeviceContext,
    /// 桌面复制接口，每帧从这里 `AcquireNextFrame`。
    duplication: IDXGIOutputDuplication,
    /// 打开的输出号，会话失效自愈时用它重新 `EnumOutputs`。
    output_index: u32,
    /// CPU 可读的 staging 纹理缓存，尺寸变化时重建。
    staging: Option<ID3D11Texture2D>,
    /// 当前 staging 纹理对应的 (宽, 高)，用来判断要不要重建。
    staging_size: (u32, u32),
    /// 最近一次从纹理描述里读到的真实尺寸（可能随分辨率变化）。
    size: (u32, u32),
    /// 最近一次自愈失败时的 (HRESULT, 尝试次数)，仅用于诊断。
    last_access_lost: Option<(i32, u32)>,
    /// 读移动矩形用的复用缓冲（每帧都要用，不能每帧分配）。
    metadata: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    /// 读脏矩形用的复用缓冲。
    rects: Vec<RECT>,
    /// 复制接口建好的时刻。用来在"建好后空转太久"时给出可执行的告警（见 next_frame）。
    created_at: std::time::Instant,
    /// 是否已经检查过「第一次取帧距创建过了多久」，只告警一次。
    first_acquire_checked: bool,
    /// 调用方在用静止跳过：桌面没变时不拷像素，直接返回空帧（省掉一帧 8 MB 的读）。
    /// 由上层通过 Capture::set_static_skip 打开，因为只有上层知道「桌面没变时能不能不发这一帧」。
    static_skip: bool,
    /// 归还回来的像素缓冲（[Capture::recycle]），下一帧直接复用，避免每帧分配 8 MB。
    spare: Option<Vec<u8>>,
    gpu_frames: bool,
    gpu_frame_ready: bool,
    spare_texture: Option<ID3D11Texture2D>,
}

pub type GpuCaptureDevice = ID3D11Device;

// SAFETY: 结构体里的 COM 对象（设备、上下文、复制接口、staging 纹理）都由本结构体独占持有，没有对外暴露的裸指针或共享引用。
// `Capture: Send` 只要求能整体移交所有权；这里刻意不实现 Sync——若要多线程共享同一个采集器，必须先加锁，并对设备调
// ID3D10Multithread::SetMultithreadProtected 打开 D3D11 的多线程保护。
unsafe impl Send for DxgiCapture {}

impl DxgiCapture {
    /// 打开指定输出（显示器）的采集器。output_index 从 0 开始。
    pub fn new(output_index: usize) -> Result<Self, CaptureError> {
        let output = desktop_outputs()?
            .into_iter()
            .nth(output_index)
            .ok_or(CaptureError::NoOutput)?;
        let adapter: IDXGIAdapter = output.adapter.into();

        // 1) 建 D3D11 硬件设备。桌面复制要求 BGRA 支持标志。
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let feature_levels = [
            D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_10_1,
            D3D_FEATURE_LEVEL_10_0,
        ];
        // SAFETY: 传入的输出槽位都指向有效的栈上 Option；设备/上下文由系统写入并在
        // 返回后立刻取出，调用期间不会被其他线程访问。
        let created = unsafe {
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device as *mut _),
                None,
                Some(&mut context as *mut _),
            )
        };
        created.map_err(|e| platform_err("D3D11CreateDevice", e))?;
        let device =
            device.ok_or_else(|| CaptureError::Platform("D3D11CreateDevice 未返回设备".into()))?;
        let context = context
            .ok_or_else(|| CaptureError::Platform("D3D11CreateDevice 未返回立即上下文".into()))?;

        Self::open(output.local_index, device, context, false)
    }

    pub fn new_gpu(output_index: usize, device: ID3D11Device) -> Result<Self, CaptureError> {
        let output = desktop_outputs()?
            .into_iter()
            .nth(output_index)
            .ok_or(CaptureError::NoOutput)?;
        let dxgi = device
            .cast::<IDXGIDevice>()
            .map_err(|e| platform_err("IDXGIDevice", e))?;
        let adapter = unsafe { dxgi.GetAdapter() }.map_err(|e| platform_err("GetAdapter", e))?;
        let actual = unsafe { adapter.GetDesc() }
            .map_err(|e| platform_err("GetDesc", e))?
            .AdapterLuid;
        let expected = unsafe { output.adapter.GetDesc1() }
            .map_err(|e| platform_err("GetDesc1", e))?
            .AdapterLuid;
        if (actual.HighPart, actual.LowPart) != (expected.HighPart, expected.LowPart) {
            return Err(CaptureError::Platform(
                "采集屏与 NVENC 位于不同的显卡".into(),
            ));
        }
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| platform_err("GetImmediateContext", e))?;
        let multithread = context
            .cast::<ID3D11Multithread>()
            .map_err(|e| platform_err("ID3D11Multithread", e))?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
        Self::open(output.local_index, device, context, true)
    }

    fn open(
        output_index: u32,
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        gpu_frames: bool,
    ) -> Result<Self, CaptureError> {
        // 2) 设备 -> 适配器 -> 输出 -> 输出复制接口。
        // 与自愈路径共用 open_duplication，避免两处逻辑走样。
        let duplication = open_duplication(&device, output_index)?;

        // 用复制描述里的模式尺寸作为首帧之前的初值，真正尺寸每帧再按纹理描述刷新。
        // SAFETY: duplication 有效，GetDesc 是纯只读查询且返回结构体而非指针。
        let desc = unsafe { duplication.GetDesc() };
        let size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        if size.0 % 2 == 1 || size.1 % 2 == 1 {
            tracing::warn!(
                width = size.0,
                height = size.1,
                "桌面尺寸是奇数，编码前会裁掉最后一列/行（H.264 的 NV12 要求偶数）"
            );
        }

        Ok(Self {
            device,
            context,
            duplication,
            output_index,
            staging: None,
            staging_size: (0, 0),
            size,
            last_access_lost: None,
            metadata: Vec::new(),
            rects: Vec::new(),
            created_at: std::time::Instant::now(),
            first_acquire_checked: false,
            static_skip: false,
            spare: None,
            gpu_frames,
            gpu_frame_ready: false,
            spare_texture: None,
        })
    }

    /// 按指定尺寸创建 CPU 可读的 staging 纹理。
    fn create_staging(&self, width: u32, height: u32) -> Result<ID3D11Texture2D, CaptureError> {
        let desc = D3D11_TEXTURE2D_DESC {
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
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: desc 描述合法的 2D staging 纹理（无 mip、无数组、单采样）；
        // 输出槽位是有效栈上 Option，由 D3D11 写入后立刻取出。
        unsafe {
            self.device
                .CreateTexture2D(&desc, None, Some(&mut texture as *mut _))
        }
        .map_err(|e| platform_err("ID3D11Device::CreateTexture2D", e))?;
        texture.ok_or_else(|| CaptureError::Platform("CreateTexture2D 未返回纹理".into()))
    }

    /// 把桌面纹理复制进 staging 并读回成紧凑 BGRA。
    ///
    /// 在 `Map` 成功后无论后续成败都会配对 `Unmap`。
    fn copy_texture(&mut self, texture: &ID3D11Texture2D) -> Result<FrameData, CaptureError> {
        // 先取出归还的缓冲：下面会长期借用 self.staging，届时就不能再 &mut self 了。
        // 尺寸对不上时 copy_mapped_rows 会自己丢掉它，不会用错长度的缓冲。
        let reuse = self.spare.take();
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: texture 是刚由 DXGI 返回的桌面纹理，接口有效；desc 是有效栈上输出缓冲。
        unsafe { texture.GetDesc(&mut desc) };
        let (width, height) = (desc.Width, desc.Height);
        if width == 0 || height == 0 {
            return Err(CaptureError::InvalidFrame(format!(
                "桌面纹理尺寸非法: {width}x{height}"
            )));
        }
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Err(CaptureError::Platform(format!(
                "桌面纹理格式 {} 不是 BGRA8888，HDR 或非 8 位桌面需要改用 DuplicateOutput1 并做格式转换",
                desc.Format.0
            )));
        }
        if self.gpu_frames && width % 2 == 0 && height % 2 == 0 {
            let reuse = self.spare_texture.take().filter(|t| {
                let mut old = D3D11_TEXTURE2D_DESC::default();
                unsafe {
                    t.GetDesc(&mut old);
                }
                (old.Width, old.Height) == (width, height)
            });
            let owned = match reuse {
                Some(texture) => texture,
                None => {
                    desc.Usage = D3D11_USAGE_DEFAULT;
                    desc.BindFlags = 0;
                    desc.MiscFlags = 0;
                    desc.CPUAccessFlags = 0;
                    let mut owned = None;
                    unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut owned)) }
                        .map_err(|e| platform_err("CreateTexture2D(GPU 帧)", e))?;
                    owned.ok_or_else(|| CaptureError::Platform("GPU 帧纹理为空".into()))?
                }
            };
            // Queue the copy while the duplication frame is still owned. The
            // encoder uses the same immediate context, so its copy is ordered
            // after this one, including when the texture is recycled.
            unsafe {
                self.context.CopyResource(&owned, texture);
                self.context.Flush();
            }
            self.size = (width, height);
            self.gpu_frame_ready = true;
            let mut frame = FrameData::new(width, height, Vec::new());
            frame.texture = Some(owned);
            return Ok(frame);
        }
        if self.staging.is_none() || self.staging_size != (width, height) {
            let rebuilt = self.create_staging(width, height)?;
            self.staging = Some(rebuilt);
            self.staging_size = (width, height);
            tracing::debug!(width, height, "桌面尺寸变化，已重建 staging 纹理");
        }
        self.size = (width, height);

        let staging = match self.staging.as_ref() {
            Some(staging) => staging,
            None => return Err(CaptureError::Platform("staging 纹理缺失".into())),
        };

        // SAFETY: 源纹理与 staging 同格式同尺寸，CopyResource 要求二者描述一致；staging 是
        // STAGING 用途，只有本线程使用，不存在同帧并发写入。
        unsafe { self.context.CopyResource(staging, texture) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging 带 CPU_ACCESS_READ 且用途为 STAGING，允许 Map 读；subresource 0
        // 必然存在（无 mip、无数组）。mapped 是有效栈上输出缓冲。
        let mapped_result = unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        };
        if let Err(e) = mapped_result {
            let err = platform_err("ID3D11DeviceContext::Map", e);
            return Err(self.contextualize(err));
        }

        let copied = copy_mapped_rows(&mapped, width, height, reuse);
        // SAFETY: 与上面的 Map 严格配对，subresource 相同；此时映射指针已经使用完毕
        // （copy_mapped_rows 内部已把数据拷到 owned Vec），不会在 Unmap 后再读。
        unsafe { self.context.Unmap(staging, 0) };
        copied
    }

    /// 单次获取尝试：`AcquireNextFrame` + 读回纹理。
    /// 会话失效不在这里抛错，而是以 [`Acquire::Lost`] 返回原始 HRESULT，由 [`DxgiCapture::next_frame`] 统一做自愈与计数。
    fn acquire_once(&mut self, timeout_ms: u32) -> Result<Acquire, CaptureError> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: duplication 有效；info 与 resource 都是有效栈上变量，由 DXGI 写入，
        // 调用期间无其他线程访问。
        let acquired = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        };
        match acquired {
            Ok(()) => {}
            // 超时意味着「这段时间桌面没有更新」，属于正常情况，不是错误。
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(Acquire::Timeout),
            // 会话被系统回收：交给上层循环自愈，此处只上报 HRESULT。
            Err(e)
                if e.code() == DXGI_ERROR_ACCESS_LOST
                    || e.code() == DXGI_ERROR_SESSION_DISCONNECTED =>
            {
                return Ok(Acquire::Lost(e.code().0));
            }
            Err(e) => {
                let err = platform_err("IDXGIOutputDuplication::AcquireNextFrame", e);
                return Err(self.contextualize(err));
            }
        }

        // 脏矩形必须在 ReleaseFrame 之前读：帧一释放元数据就失效，之后再调 GetFrameDirtyRects 一律返回错误（看起来像「驱动不支持」）。
        let dirty_area = self.frame_dirty_area(&info);

        // 桌面没变 + 调用方在用静止跳过：连 CopyResource/Map/8 MB 拷贝都省掉（1080p 一次 map+拷贝要 1.5~4 ms）。
        // 前提是上层自己保管上一帧做定期补刷新——空像素帧不能拿去编码。
        // A fresh duplication needs a full frame even on an unchanged desktop.
        let skip_copy = self.static_skip
            && (self.staging.is_some() || self.gpu_frames && self.gpu_frame_ready)
            && dirty_area == Some(0);

        // 从这一行起必须成对调用 ReleaseFrame。取帧逻辑收敛成一个表达式，避免中途
        // 用问号提前返回；漏掉 ReleaseFrame 会让下一次 AcquireNextFrame 直接失败。
        let frame = if skip_copy {
            let (w, h) = (self.size.0 & !1, self.size.1 & !1);
            Ok(FrameData::unchanged(w, h))
        } else {
            match resource {
                Some(resource) => resource
                    // SAFETY: resource 是 DXGI 刚返回的有效接口，cast 走 QueryInterface。
                    .cast::<ID3D11Texture2D>()
                    .map_err(|e| platform_err("IDXGIResource -> ID3D11Texture2D", e))
                    .and_then(|texture| self.copy_texture(&texture)),
                None => Err(CaptureError::InvalidFrame(
                    "AcquireNextFrame 成功但未返回桌面纹理".into(),
                )),
            }
        };
        // SAFETY: 与上面的 AcquireNextFrame 严格配对，同一帧只释放一次；duplication 有效。
        let released = unsafe { self.duplication.ReleaseFrame() };

        match (frame, released) {
            (Ok(frame), Ok(())) => Ok(Acquire::Frame(match dirty_area {
                Some(area) => frame.with_dirty(area),
                None => frame,
            })),
            // 取帧失败时优先上报真正的失败原因；下一帧会因为会话状态异常自然暴露。
            (Err(err), _) => Err(err),
            (Ok(_), Err(e)) => {
                let err = platform_err("IDXGIOutputDuplication::ReleaseFrame", e);
                tracing::warn!(%err, "取帧成功但释放失败，按错误上报以便上层重建");
                Err(err)
            }
        }
    }

    /// 读驱动报告的脏矩形与移动矩形，算出这一帧变了的像素数。
    /// None 表示拿不到可用信息（调用失败、缓冲不足），上层应退回逐字节比较；Some(0) 表示驱动明确说没有任何矩形变化——
    /// 光标位置更新不计入脏矩形（光标单独同步），所以这种情况跳过编码是正确的。
    fn frame_dirty_area(&mut self, info: &DXGI_OUTDUPL_FRAME_INFO) -> Option<u64> {
        let total = info.TotalMetadataBufferSize as usize;
        if total == 0 {
            return Some(0);
        }
        let mut area = 0u64;

        let move_capacity = total / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        self.metadata.clear();
        self.metadata
            .resize(move_capacity.max(1), DXGI_OUTDUPL_MOVE_RECT::default());
        let mut move_bytes: u32 = 0;
        // SAFETY: 缓冲区按 DXGI 要求的 TotalMetadataBufferSize 换算成元素个数；
        // Out 参数都是本栈帧上的局部变量。
        let moves = unsafe {
            self.duplication.GetFrameMoveRects(
                (self.metadata.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32,
                self.metadata.as_mut_ptr(),
                &mut move_bytes,
            )
        };
        if let Err(e) = &moves {
            // 留着这条 debug：读不到元数据时上层会退回逐字节比较，排障需要知道原因。
            tracing::debug!(
                total,
                hresult = format_args!("{:#010X}", e.code().0 as u32),
                "读取移动矩形失败"
            );
        }
        if moves.is_ok() {
            let count = (move_bytes as usize) / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
            for rect in self.metadata.iter().take(count) {
                // 移动矩形两端都变了：源位置被清空、目标位置被覆盖。
                let w = (rect.DestinationRect.right - rect.DestinationRect.left).max(0) as u64;
                let h = (rect.DestinationRect.bottom - rect.DestinationRect.top).max(0) as u64;
                area = area.saturating_add(w.saturating_mul(h).saturating_mul(2));
            }
        }

        let dirty_capacity = total / std::mem::size_of::<RECT>();
        self.rects.clear();
        self.rects.resize(dirty_capacity.max(1), RECT::default());
        let mut dirty_bytes: u32 = 0;
        // SAFETY: 同上，缓冲长度来自 DXGI 的帧信息。
        let dirty = unsafe {
            self.duplication.GetFrameDirtyRects(
                (self.rects.len() * std::mem::size_of::<RECT>()) as u32,
                self.rects.as_mut_ptr(),
                &mut dirty_bytes,
            )
        };
        if let Err(e) = &dirty {
            // 移动矩形拿到了、脏矩形没拿到：不能只用一半信息判断「没变化」。
            tracing::debug!(
                total,
                hresult = format_args!("{:#010X}", e.code().0 as u32),
                "读取脏矩形失败，本帧退回逐字节比较"
            );
            return None;
        }
        let count = (dirty_bytes as usize) / std::mem::size_of::<RECT>();
        for rect in self.rects.iter().take(count) {
            area = area.saturating_add(rect_area(rect));
        }
        Some(area)
    }

    /// 会话失效后的自愈：在当前 D3D11 设备上重新打开同一个输出的复制接口。
    /// 只重建 `IDXGIOutputDuplication`（设备与上下文不动）并丢弃旧 staging 纹理——分辨率可能已变，下次 `copy_texture` 按新尺寸重建。
    fn reopen_duplication(&mut self) -> Result<(), CaptureError> {
        let duplication = open_duplication(&self.device, self.output_index)?;
        // SAFETY: duplication 是刚创建的有效接口，GetDesc 只读且返回结构体。
        let desc = unsafe { duplication.GetDesc() };
        self.duplication = duplication;
        self.staging = None;
        self.gpu_frame_ready = false;
        self.spare_texture = None;
        self.staging_size = (0, 0);
        self.size = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        tracing::info!(
            width = self.size.0,
            height = self.size.1,
            "桌面复制接口已重建"
        );
        Ok(())
    }

    /// 最近一次自愈失败时的 (HRESULT, 尝试次数)；自愈成功或从未失效时为 None。
    /// `CaptureError::AccessLost` 是无字段变体（接口固定），需要 HRESULT 与尝试次数的诊断工具用这个访问器取。
    pub fn last_access_lost(&self) -> Option<(i32, u32)> {
        self.last_access_lost
    }

    /// 给平台错误补充设备状态，便于区分"API 用法错误"与"设备被移除/TDR"。
    fn contextualize(&self, err: CaptureError) -> CaptureError {
        match err {
            CaptureError::Platform(msg) => {
                CaptureError::Platform(format!("{msg}{}", self.device_note()))
            }
            other => other,
        }
    }

    /// 查询 D3D11 设备健康状态，仅在出错路径调用。
    fn device_note(&self) -> String {
        // SAFETY: device 在构造期成功创建，本结构体存活期间接口有效；该调用是只读查询。
        match unsafe { self.device.GetDeviceRemovedReason() } {
            Ok(()) => String::new(),
            Err(e) => format!("；D3D11 设备不可用，HRESULT {:#010X}", e.code().0 as u32),
        }
    }
}

impl Capture for DxgiCapture {
    fn size(&self) -> (u32, u32) {
        // 向上层报告偶数尺寸：帧本身会被 crop_to_even 裁到偶数，
        // 若这里仍报奇数，握手/StartStream 声明的尺寸就和真实帧头不一致了。
        (self.size.0 & !1, self.size.1 & !1)
    }

    fn next_frame(&mut self, timeout_ms: u32) -> Result<Option<FrameData>, CaptureError> {
        // 复制接口建好后必须马上开始取帧：空转 2 秒后第一次 AcquireNextFrame 必定返回 0x887A0026（ACCESS_LOST），
        // 且这个进程里重建多次全部失败——看上去像显示器睡着，其实是复制会话在空闲时被系统回收。
        if !self.first_acquire_checked {
            self.first_acquire_checked = true;
            let idle = self.created_at.elapsed();
            if idle > FIRST_ACQUIRE_WARN {
                tracing::warn!(
                    idle_ms = idle.as_millis() as u64,
                    "复制接口建好后空转太久，第一次取帧很可能直接 ACCESS_LOST；建接口应紧挨着取帧"
                );
            }
        }
        let mut attempts = 0u32;
        loop {
            // 只有 Lost 分支会走到下面的自愈逻辑，因此把 HRESULT 直接解构出来。
            let lost_hresult: i32 = match self.acquire_once(timeout_ms)? {
                Acquire::Frame(frame) => {
                    // 本轮自愈成功，清掉上一次失败留下的诊断信息。
                    self.last_access_lost = None;
                    return Ok(Some(frame));
                }
                Acquire::Timeout => return Ok(None),
                Acquire::Lost(hresult) => hresult,
            };

            // 走到这里说明会话已失效（锁屏切安全桌面、分辨率变化、热插拔、全屏独占
            // 切换、远程会话断连等）。先自愈：重建复制接口后继续取帧，只有全部失败
            // 才把 AccessLost 抛给上层。
            if attempts >= REOPEN_ATTEMPTS {
                self.last_access_lost = Some((lost_hresult, attempts));
                // 显示器休眠/锁屏时这条会每 2~3 秒重复一次，整夜无人值守会刷爆日志。
                // 只保留首次与每 20 次一条：排查要看的是「第一次什么时候坏的」，
                // 而不是「坏了多少次」。
                let n = FAILURE_LOGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if n == 1 || n.is_multiple_of(20) {
                    tracing::error!(
                        hresult = format_args!("{:#010X}", lost_hresult as u32),
                        attempts,
                        consecutive_failures = n,
                        "桌面复制会话失效且自愈失败，需要上层重建采集器"
                    );
                }
                return Err(CaptureError::AccessLost);
            }
            attempts += 1;
            // 退避后再重建：不加间隔的话，锁屏状态下会以每秒上千次的频率重建。
            thread::sleep(REOPEN_BACKOFF);
            if let Err(err) = self.reopen_duplication() {
                // 重建本身失败（例如显示器已拔掉）不立即上报，留给下一轮统一计数；
                // 5 轮都失败时仍然返回 AccessLost，避免把"会话没了"误报成 Platform。
                tracing::warn!(%err, attempts, "重建桌面复制接口失败，准备重试");
            }
        }
    }

    fn backend(&self) -> &'static str {
        if self.gpu_frames {
            "dxgi-gpu"
        } else {
            "dxgi"
        }
    }

    fn outputs_gpu_frames(&self) -> bool {
        self.gpu_frames
    }

    fn supports_static_skip(&self) -> bool {
        true
    }

    fn set_static_skip(&mut self, on: bool) {
        self.static_skip = on;
        tracing::debug!(static_skip = on, "DXGI 静止跳过设置已更新");
    }

    fn recycle(&mut self, frame: FrameData) {
        // 只留一块，且必须长度正好是当前帧大小：桌面改分辨率后旧缓冲会被丢掉。
        // 空帧（静止占位）没有缓冲，直接忽略。
        let (w, h) = (frame.width as usize, frame.height as usize);
        if self.gpu_frames && (frame.width, frame.height) == self.size {
            if let Some(texture) = frame.texture {
                if unsafe { texture.GetDevice() }.is_ok_and(|device| device == self.device) {
                    self.spare_texture = Some(texture);
                }
                return;
            }
        }
        if !frame.bgra.is_empty() && frame.bgra.len() == w * 4 * h {
            self.spare = Some(frame.bgra);
        }
    }
}

/// 复制接口建好后到第一次取帧的容忍间隔；超过它就告警（实测 2 秒即稳定失败，1.5 秒留余量）。
const FIRST_ACQUIRE_WARN: std::time::Duration = std::time::Duration::from_millis(1500);

/// 连续「自愈失败」的计数，仅用于限制日志频率（成功取到帧时不重置：
/// 这个数字表达的是「这台机器上采集坏了多少次」，与单次会话无关）。
static FAILURE_LOGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 一次取帧尝试的结果。
enum Acquire {
    /// 成功拿到一帧（已从 staging 读回）。
    Frame(FrameData),
    /// `DXGI_ERROR_WAIT_TIMEOUT`：超时窗口内桌面没有更新。
    Timeout,
    /// 复制会话已被系统回收，携带原始 HRESULT。
    Lost(i32),
}

/// 在给定设备上打开指定输出的桌面复制接口（`new` 与自愈路径共用）。
/// 设备 -> `IDXGIDevice` -> `GetAdapter` -> `EnumOutputs(output_index)` -> `IDXGIOutput1` -> `DuplicateOutput`。
/// 一个可采集的显示器：`index` 就是 [`DxgiCapture::new`] 的参数，也是控制端 `SetOutput` 里发的编号。
/// 两端必须用同一次枚举的顺序，所以这里只暴露 DXGI 的顺序，不做「按坐标排序」之类的加工。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputInfo {
    pub index: u32,
    /// DXGI 设备名，形如 `\\.\DISPLAY1`；只用于日志，不参与协议。
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    /// 在虚拟桌面中的左上角坐标（多显示器拼接时非零）。
    pub left: i32,
    pub top: i32,
    /// 主显示器（虚拟桌面原点所在的输出）。
    pub primary: bool,
}

impl OutputInfo {
    /// 一行人类可读描述，日志与 `--list-outputs` 共用。
    pub fn describe(&self) -> String {
        format!(
            "[{}]{} {}x{} @({}, {}){}",
            self.index,
            if self.primary { " 主" } else { "" },
            self.width,
            self.height,
            self.left,
            self.top,
            if self.device_name.is_empty() {
                String::new()
            } else {
                format!(" {}", self.device_name)
            }
        )
    }
}

struct DesktopOutput {
    adapter: IDXGIAdapter1,
    local_index: u32,
    output: IDXGIOutput,
    desc: DXGI_OUTPUT_DESC,
}

fn desktop_outputs() -> Result<Vec<DesktopOutput>, CaptureError> {
    // SAFETY: DXGI returns owned interfaces and writes no caller-provided buffers.
    let factory: IDXGIFactory1 =
        unsafe { CreateDXGIFactory1() }.map_err(|e| platform_err("CreateDXGIFactory1", e))?;
    let mut outputs = Vec::new();
    for adapter_index in 0.. {
        let adapter = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(platform_err("IDXGIFactory1::EnumAdapters1", e)),
        };
        for local_index in 0.. {
            let output = match unsafe { adapter.EnumOutputs(local_index) } {
                Ok(output) => output,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(platform_err("IDXGIAdapter::EnumOutputs", e)),
            };
            let desc =
                unsafe { output.GetDesc() }.map_err(|e| platform_err("IDXGIOutput::GetDesc", e))?;
            if desc.AttachedToDesktop.as_bool() {
                outputs.push(DesktopOutput {
                    adapter: adapter.clone(),
                    local_index,
                    output,
                    desc,
                });
            }
        }
    }
    Ok(outputs)
}

/// 枚举各适配器上的活动显示器。虚拟屏（MTT VDD）可能挂在独立适配器上，不会被当成物理显卡。
/// 与 [`DxgiCapture`] 使用同一桌面输出顺序；锁屏、Session 0 下仍能枚举（只是复制会失败），可用于「先看看有几块屏」的诊断。
pub fn list_outputs() -> Result<Vec<OutputInfo>, CaptureError> {
    let mut outputs = Vec::new();
    for (index, DesktopOutput { desc, .. }) in desktop_outputs()?.into_iter().enumerate() {
        let rect = desc.DesktopCoordinates;
        outputs.push(OutputInfo {
            index: index as u32,
            device_name: String::from_utf16_lossy(
                &desc.DeviceName[..desc
                    .DeviceName
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(desc.DeviceName.len())],
            ),
            width: (rect.right - rect.left).max(0) as u32,
            height: (rect.bottom - rect.top).max(0) as u32,
            left: rect.left,
            top: rect.top,
            primary: rect.left == 0 && rect.top == 0,
        });
    }
    Ok(outputs)
}

/// 一块显示输出的色彩能力（只读探测，不参与采集与协议）。
/// 字段来自 `IDXGIOutput6::GetDesc1` 的 `DXGI_OUTPUT_DESC1`：只用来回答「这台机器能不能验 HDR」，不能据此改变采集格式（仍只导出 BGRA8888）。
#[derive(Clone, Debug)]
pub struct ColorInfo {
    /// 与 `list_outputs` 的顺序一致，可直接喂给 `DxgiCapture::new`。
    pub index: u32,
    /// 显示器设备名（与 [`list_outputs`] 同源，形如 DISPLAY1 的设备路径）。
    pub device_name: String,
    pub width: u32,
    pub height: u32,
    /// 每通道位数：8 = 传统 SDR，10 = HDR 常见位深。
    pub bits_per_color: u32,
    /// `DXGI_COLOR_SPACE_TYPE` 的原始值，便于和微软文档对照。
    pub color_space: i32,
    /// 显示器峰值亮度（尼特）。
    pub max_luminance: f32,
    /// 全屏白色时的持续亮度（尼特）。
    pub max_full_frame_luminance: f32,
}

impl ColorInfo {
    /// 桌面是否以 HDR 呈现。
    /// 判据取保守一侧：位深超过 8，且色彩空间是 PQ/HLG 传输函数（G2084 / GHLG）或 P2020 广色域；仅 G10（线性 10 bit）算 SDR 高精度模式而非 HDR。
    pub fn hdr_capable(&self) -> bool {
        self.bits_per_color > 8
            && matches!(
                self.color_space,
                // RGB/YCbCr 的 PQ（G2084）与 HLG 系列
                12 | 13 | 14 | 16 | 18 | 19 | 21 | 23 | 24
            )
    }

    /// 色彩空间的官方枚举名，日志与 `hdr-probe` 共用。
    pub fn color_space_name(&self) -> &'static str {
        match self.color_space {
            -1 => "CUSTOM",
            0 => "RGB_FULL_G22_NONE_P709",
            1 => "RGB_FULL_G10_NONE_P709",
            2 => "RGB_STUDIO_G22_NONE_P709",
            3 => "RGB_STUDIO_G22_NONE_P2020",
            4 => "RESERVED",
            5 => "YCBCR_FULL_G22_NONE_P709_X601",
            6 => "YCBCR_STUDIO_G22_LEFT_P601",
            7 => "YCBCR_FULL_G22_LEFT_P601",
            8 => "YCBCR_STUDIO_G22_LEFT_P709",
            9 => "YCBCR_FULL_G22_LEFT_P709",
            10 => "YCBCR_STUDIO_G22_LEFT_P2020",
            11 => "YCBCR_FULL_G22_LEFT_P2020",
            12 => "RGB_FULL_G2084_NONE_P2020",
            13 => "YCBCR_STUDIO_G2084_LEFT_P2020",
            14 => "RGB_STUDIO_G2084_NONE_P2020",
            15 => "YCBCR_STUDIO_G22_TOPLEFT_P2020",
            16 => "YCBCR_STUDIO_G2084_TOPLEFT_P2020",
            17 => "RGB_FULL_G22_NONE_P2020",
            18 => "YCBCR_STUDIO_GHLG_TOPLEFT_P2020",
            19 => "YCBCR_FULL_GHLG_TOPLEFT_P2020",
            20 => "RGB_STUDIO_G24_NONE_P709",
            21 => "RGB_STUDIO_G24_NONE_P2020",
            22 => "YCBCR_STUDIO_G24_LEFT_P709",
            23 => "YCBCR_STUDIO_G24_LEFT_P2020",
            24 => "YCBCR_STUDIO_G24_TOPLEFT_P2020",
            _ => "UNKNOWN",
        }
    }

    /// 一行人类可读描述，`hdr-probe` 与验证脚本共用。
    pub fn describe(&self) -> String {
        format!(
            "[{}]{} {}x{} bits={} colorspace={}({}) max_lum={:.0} hdr={}",
            self.index,
            if self.device_name.is_empty() {
                String::new()
            } else {
                format!(" {}", self.device_name)
            },
            self.width,
            self.height,
            self.bits_per_color,
            self.color_space,
            self.color_space_name(),
            self.max_luminance,
            if self.hdr_capable() { "true" } else { "false" }
        )
    }
}

/// 枚举活动显示器的色彩能力（HDR 探测）。
/// 索引语义与 [`list_outputs`] 一致；`IDXGIOutput6` 需要 Windows 10（1607+），更老的系统 `QueryInterface` 失败时返回平台错误而不是猜默认值。
pub fn list_color_info() -> Result<Vec<ColorInfo>, CaptureError> {
    let mut outputs = Vec::new();
    for (index, DesktopOutput { output, .. }) in desktop_outputs()?.into_iter().enumerate() {
        // cast 只做 QueryInterface（Win10 1607+ 有 IDXGIOutput6），失败即返回错误。
        let output6: IDXGIOutput6 = output
            .cast()
            .map_err(|e| platform_err("IDXGIOutput -> IDXGIOutput6", e))?;
        // SAFETY: output6 有效；GetDesc1 是只读查询，返回按值结构体，无需释放。
        let desc =
            unsafe { output6.GetDesc1() }.map_err(|e| platform_err("IDXGIOutput6::GetDesc1", e))?;
        let rect = desc.DesktopCoordinates;
        outputs.push(ColorInfo {
            index: index as u32,
            device_name: String::from_utf16_lossy(
                &desc.DeviceName[..desc
                    .DeviceName
                    .iter()
                    .position(|c| *c == 0)
                    .unwrap_or(desc.DeviceName.len())],
            ),
            width: (rect.right - rect.left).max(0) as u32,
            height: (rect.bottom - rect.top).max(0) as u32,
            bits_per_color: desc.BitsPerColor,
            color_space: desc.ColorSpace.0,
            max_luminance: desc.MaxLuminance,
            max_full_frame_luminance: desc.MaxFullFrameLuminance,
        });
    }
    Ok(outputs)
}

fn open_duplication(
    device: &ID3D11Device,
    output_index: u32,
) -> Result<IDXGIOutputDuplication, CaptureError> {
    // cast 是安全方法，内部走 QueryInterface；失败只返回错误，不会解引用空指针。
    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|e| platform_err("ID3D11Device -> IDXGIDevice", e))?;
    // SAFETY: dxgi_device 有效，GetAdapter 是只读查询。
    let adapter = unsafe { dxgi_device.GetAdapter() }
        .map_err(|e| platform_err("IDXGIDevice::GetAdapter", e))?;
    // SAFETY: adapter 有效，output_index 由调用方做过范围检查；越界时 DXGI 返回错误而不是
    // 写出界。这里把 DXGI_ERROR_NOT_FOUND 翻译成 NoOutput。
    let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_index) } {
        Ok(output) => output,
        Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => return Err(CaptureError::NoOutput),
        Err(e) => return Err(platform_err("IDXGIAdapter::EnumOutputs", e)),
    };
    // cast 只做 QueryInterface（Win7+ 都有 IDXGIOutput1），是安全方法。
    let output1: IDXGIOutput1 = output
        .cast()
        .map_err(|e| platform_err("IDXGIOutput -> IDXGIOutput1", e))?;
    // SAFETY: output1 与 device 都有效，且二者属于同一适配器语义；DuplicateOutput 只
    // 读取设备指针，不会取得所有权。
    unsafe { output1.DuplicateOutput(device) }
        .map_err(|e| platform_err("IDXGIOutput1::DuplicateOutput", e))
}

/// 把 `Map` 出来的 staging 纹理逐行拷成紧凑 BGRA（丢弃 RowPitch 行填充）。
fn copy_mapped_rows(
    mapped: &D3D11_MAPPED_SUBRESOURCE,
    width: u32,
    height: u32,
    reuse: Option<Vec<u8>>,
) -> Result<FrameData, CaptureError> {
    if mapped.pData.is_null() {
        return Err(CaptureError::Platform("Map 返回空指针".into()));
    }
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| CaptureError::InvalidFrame(format!("行字节数溢出: 宽 {width}")))?;
    let len = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| CaptureError::InvalidFrame(format!("帧字节数溢出: {width}x{height}")))?;
    let pitch = mapped.RowPitch as usize;
    if pitch < row_bytes {
        return Err(CaptureError::InvalidFrame(format!(
            "RowPitch {pitch} 小于行字节数 {row_bytes}"
        )));
    }

    // 复用上层归还的缓冲：1080p 一帧 8 MB，30 fps 下每秒分配 240 MB 会让分配器
    // 一直在 mmap/munmap 之间打转。长度必须正好相等（stride 是紧凑的），不足就重分配。
    let mut bgra = match reuse {
        Some(buf) if buf.len() == len => buf,
        _ => vec![0u8; len],
    };
    let mut src = mapped.pData.cast::<u8>();
    let mut dst = bgra.as_mut_ptr();
    for _ in 0..height {
        // SAFETY: src 指向 Map 得到的缓冲，第 y 行至少可读 row_bytes 字节（RowPitch 已校验
        // 不小于 row_bytes，高度由纹理描述保证）；dst 指向 len = row_bytes * height 的
        // 独占 Vec，逐行前进 row_bytes，不会越过末尾。
        unsafe {
            ptr::copy_nonoverlapping(src, dst, row_bytes);
            src = src.add(pitch);
            dst = dst.add(row_bytes);
        }
    }

    // 桌面复制偶尔给出奇数尺寸（显示器热插拔/休眠恢复后的降级模式），
    // 而 H.264 的 NV12 输入要求偶数，不裁就会在编码器初始化时直接失败。
    Ok(FrameData {
        width,
        height,
        stride: row_bytes,
        bgra,
        texture: None,
        dirty: None,
    }
    .crop_to_even())
}

/// 矩形覆盖的像素数（负宽/负高按 0 处理：脏矩形理论上不会出现，但驱动不保证）。
fn rect_area(rect: &RECT) -> u64 {
    let w = (rect.right - rect.left).max(0) as u64;
    let h = (rect.bottom - rect.top).max(0) as u64;
    w.saturating_mul(h)
}

/// 把 windows 错误转成采集错误，保留 HRESULT 便于现场定位。
fn platform_err(op: &str, err: windows::core::Error) -> CaptureError {
    if err.code() == DXGI_ERROR_ACCESS_LOST || err.code() == DXGI_ERROR_SESSION_DISCONNECTED {
        return CaptureError::AccessLost;
    }
    CaptureError::Platform(format!(
        "{op} 失败，HRESULT {:#010X}: {}",
        err.code().0 as u32,
        err.message()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 脏矩形面积只是矩形并集的近似（重叠不扣），但绝不能为负或溢出。
    #[test]
    fn rect_area_counts_pixels_and_clamps_negative() {
        let normal = RECT {
            left: 0,
            top: 0,
            right: 10,
            bottom: 4,
        };
        assert_eq!(rect_area(&normal), 40);
        let empty = RECT {
            left: 5,
            top: 5,
            right: 5,
            bottom: 9,
        };
        assert_eq!(rect_area(&empty), 0);
        // 驱动理论上不会给反的矩形，但真给了也不能算出一个巨大值。
        let inverted = RECT {
            left: 10,
            top: 0,
            right: 0,
            bottom: 10,
        };
        assert_eq!(rect_area(&inverted), 0);
    }
    use std::time::{Duration, Instant};

    /// 测试侧整体重建的次上限，避免锁屏期间无限重试。
    const MAX_TEST_REBUILDS: usize = 10;

    /// 真机集成测试：打开 0 号输出连取 5 帧，校验尺寸与缓冲，打印每帧耗时。
    /// 需要真实桌面会话、唤醒的显示器，且不能锁屏（锁屏时显示 LogonUI 静态画面、桌面长期不更新，AcquireNextFrame 只会超时），因此默认 #[ignore]。
    #[test]
    #[ignore = "需要未锁屏的真实桌面会话与 GPU，手动运行: cargo test -p hrafnspan-capture -- --ignored --nocapture"]
    fn capture_five_frames_from_output_zero() {
        let mut capture = DxgiCapture::new(0).expect("打开 0 号输出失败");
        let (width, height) = capture.size();
        println!(
            "后端={} 输出={width}x{height} 缓冲期望={} 字节",
            capture.backend(),
            width as usize * height as usize * 4
        );
        assert!(width > 0 && height > 0, "输出尺寸必须非零");

        let mut frames = 0usize;
        let mut timeouts = 0usize;
        let mut rebuilds = 0usize;
        // 空闲桌面上两次更新之间可能很久没有变化，给一个总预算，超时不算失败。
        let deadline = Instant::now() + Duration::from_secs(60);
        while frames < 5 && Instant::now() < deadline {
            let start = Instant::now();
            match capture.next_frame(1000) {
                Ok(Some(frame)) => {
                    check_frame(&frame, width, height, frames + 1, start.elapsed());
                    frames += 1;
                }
                Ok(None) => {
                    timeouts += 1;
                    println!("第 {timeouts} 次超时：桌面无更新，继续等待");
                }
                // 采集器内部已经自愈过 5 次，走到这里说明锁屏/安全桌面这类环境级
                // 失效仍在持续。按上层流程整体重建，但必须退避并限次数，否则会在
                // 锁屏期间把重建打成紧凑死循环。
                Err(CaptureError::AccessLost) => {
                    rebuilds += 1;
                    if rebuilds > MAX_TEST_REBUILDS {
                        println!(
                            "连续 {MAX_TEST_REBUILDS} 次 AccessLost，放弃等待（工作站很可能处于锁屏/安全桌面）"
                        );
                        break;
                    }
                    if let Some((hresult, attempts)) = capture.last_access_lost() {
                        println!(
                            "第 {rebuilds} 次 AccessLost（HRESULT {hresult:#010X}，内部已重建 {attempts} 次），退避后整体重建"
                        );
                    } else {
                        println!("第 {rebuilds} 次 AccessLost，退避后整体重建");
                    }
                    std::thread::sleep(Duration::from_millis(300));
                    capture = DxgiCapture::new(0).expect("AccessLost 后重建失败");
                }
                Err(err) => panic!("取帧失败: {err:?}"),
            }
        }

        println!("实际取到 {frames} 帧，超时 {timeouts} 次，重建 {rebuilds} 次");
        assert!(frames > 0, "60 秒内一帧都没取到，采集链路不可用");
        assert_eq!(
            frames, 5,
            "未能在预算内取满 5 帧：超时 {timeouts} 次、重建 {rebuilds} 次，桌面可能已锁屏或显示器休眠"
        );
    }

    /// 单帧校验：尺寸、紧凑 stride、缓冲长度、自校验与非全零。
    fn check_frame(frame: &FrameData, width: u32, height: u32, index: usize, elapsed: Duration) {
        println!(
            "第 {index} 帧: {}x{} stride={} bytes={} 耗时={:?}",
            frame.width,
            frame.height,
            frame.stride,
            frame.bytes(),
            elapsed
        );
        assert_eq!(
            (frame.width, frame.height),
            (width, height),
            "帧尺寸必须与输出一致"
        );
        assert_eq!(frame.stride, width as usize * 4, "stride 必须是紧凑行宽");
        assert_eq!(
            frame.bgra.len(),
            frame.stride * height as usize,
            "缓冲长度必须是 stride * height"
        );
        frame.validate().expect("帧数据自校验失败");
        // 非全零校验：证明拿到的是真实桌面像素，不是未写入的缓冲。
        let non_zero = frame.bgra.iter().filter(|b| **b != 0).count();
        println!(
            "  非零字节={} ({:.1}%) 首个像素 BGRA=[{}, {}, {}, {}]",
            non_zero,
            non_zero as f64 * 100.0 / frame.bgra.len() as f64,
            frame.bgra[0],
            frame.bgra[1],
            frame.bgra[2],
            frame.bgra[3]
        );
        assert!(
            non_zero > frame.bgra.len() / 100,
            "帧内容几乎全零（{non_zero} 字节非零），没有读到真正的桌面像素"
        );
    }

    /// 超时必须被识别成「无新帧」（`Ok(None)`）而不是错误。
    /// 刚消费掉一帧后立刻用 0 毫秒超时探测，此刻 DWM 还没有新的合成结果，应返回 `DXGI_ERROR_WAIT_TIMEOUT`；多试几轮以免偶发抖动。
    #[test]
    #[ignore = "需要真实桌面会话，手动运行: cargo test -p hrafnspan-capture -- --ignored --nocapture"]
    fn zero_timeout_returns_none_when_no_new_frame() {
        let mut capture = DxgiCapture::new(0).expect("打开 0 号输出失败");
        // 先尝试把积压的更新消费掉；桌面静止时这里可能一直超时，因此只试有限次。
        for _ in 0..8 {
            if matches!(capture.next_frame(200), Ok(Some(_))) {
                break;
            }
        }
        let mut saw_none = false;
        for attempt in 1..=20 {
            match capture.next_frame(0) {
                Ok(None) => {
                    println!("第 {attempt} 次 0 毫秒探测返回 Ok(None)，超时路径正确");
                    saw_none = true;
                    break;
                }
                Ok(Some(_)) => println!("第 {attempt} 次 0 毫秒探测仍取到帧，继续"),
                // 锁屏/安全桌面下会话会被系统回收，这属于环境限制而不是实现缺陷：
                // 这里如实打印 HRESULT 后结束，不把环境问题伪装成通过。
                Err(CaptureError::AccessLost) => {
                    println!(
                        "会话已失效（诊断: {:?}），无法验证超时路径；工作站可能处于锁屏/安全桌面",
                        capture.last_access_lost()
                    );
                    return;
                }
                Err(err) => panic!("0 超时探测返回了非预期错误: {err:?}"),
            }
        }
        assert!(saw_none, "20 次 0 毫秒探测都取到了帧，无法确认超时路径");
    }

    /// 枚举结果必须自洽：编号连续、尺寸非零、只有一块主屏。
    ///
    /// 锁屏下也能跑（枚举不需要捕获权限），但机器可能没有显示器，因此默认 ignore。
    #[test]
    #[ignore = "需要真实桌面会话，手动运行: cargo test -p hrafnspan-capture -- --ignored --nocapture"]
    fn list_outputs_is_consistent() {
        let list = list_outputs().expect("枚举显示器失败");
        assert!(!list.is_empty(), "至少应有一块显示器");
        for (i, item) in list.iter().enumerate() {
            assert_eq!(item.index as usize, i, "编号必须连续且从 0 开始");
            assert!(item.width > 0 && item.height > 0, "尺寸必须非零");
            assert!(!item.describe().is_empty());
        }
        assert_eq!(
            list.iter().filter(|o| o.primary).count(),
            1,
            "主屏必须恰好一块"
        );
        println!(
            "{}",
            list.iter()
                .map(|o| o.describe())
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }

    /// 越界输出号必须映射成 NoOutput，而不是 Platform 错误或 panic。
    #[test]
    #[ignore = "依赖本机 D3D11 设备，手动运行: cargo test -p hrafnspan-capture -- --ignored --nocapture"]
    fn out_of_range_output_reports_no_output() {
        match DxgiCapture::new(99) {
            Err(CaptureError::NoOutput) => println!("output 99 正确返回 NoOutput"),
            Err(other) => panic!("越界输出号应返回 NoOutput，实际: {other:?}"),
            Ok(_) => panic!("越界输出号不应成功打开"),
        }
    }

    /// HDR 判据是纯逻辑，用构造值覆盖边界：8 bit 的 P2020 仍是 SDR，
    /// 10 bit 的 G22 P709 也不算 HDR（那是 SDR 高精度），只有 10 bit + PQ/HLG 才算。
    #[test]
    fn hdr_capable_requires_depth_and_transfer() {
        let mut info = ColorInfo {
            index: 0,
            device_name: "DISPLAY1".into(),
            width: 2560,
            height: 1600,
            bits_per_color: 8,
            color_space: 0,
            max_luminance: 270.0,
            max_full_frame_luminance: 240.0,
        };
        assert!(!info.hdr_capable(), "8 bit SDR 不应判成 HDR");
        info.color_space = 12;
        assert!(!info.hdr_capable(), "8 bit 的 PQ 色彩空间仍需位深支撑");
        info.bits_per_color = 10;
        assert!(info.hdr_capable(), "10 bit + PQ(P2020) 必须判成 HDR");
        info.color_space = 17;
        assert!(!info.hdr_capable(), "10 bit 的 G22 P2020 不是 HDR 传输函数");
        info.color_space = 18;
        assert!(info.hdr_capable(), "HLG 也算 HDR");
        assert_eq!(info.color_space_name(), "YCBCR_STUDIO_GHLG_TOPLEFT_P2020");
        info.color_space = 12;
        assert_eq!(info.color_space_name(), "RGB_FULL_G2084_NONE_P2020");
        let line = info.describe();
        assert!(line.contains("hdr=true"), "描述里要能直接看出结论: {line}");
        assert!(line.contains("2560x1600"), "描述里要带分辨率: {line}");
    }
}
