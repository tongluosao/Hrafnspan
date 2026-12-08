//! Media Foundation H.265/HEVC 解码器（控制端）。
//! 前提一：必须先交 D3D11 设备管理器（`MFT_MESSAGE_SET_D3D_MANAGER`）再碰任何流信息/类型协商——带 hardware 标记的解码器在没拿到设备管理器时调用 `GetInputStreamInfo`/`GetOutputStreamInfo` 会触发 0xc0000005，因此这里从不查询流信息，输出样例先按「解码器自带分配」喂空 pSample。
//! 前提二：序列头（VPS+SPS+PPS 的 Annex-B）要作为 CSD 挂在输入类型上（`MF_MT_MPEG_SEQUENCE_HEADER`）；首帧缺参数集时返回 InvalidStream 让上层要关键帧。
//! 前提三：首个访问单元会返回 `MF_E_TRANSFORM_STREAM_CHANGE`，必须重设输出类型后在同一 AU 上继续抽帧。喂帧粒度是一个完整访问单元，绝不拆成逐 NAL。

#![cfg(windows)]

use std::mem::ManuallyDrop;

use hrafnspan_proto::CodecId;
use tracing::debug;
use windows::core::Interface;
use windows::Win32::Foundation::E_INVALIDARG;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample, IMFTransform,
    MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFVideoFormat_HEVC, MFVideoInterlace_Progressive,
    MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ALL, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER, MFT_REGISTER_TYPE_INFO, MF_E_NOTACCEPTING,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER,
    MF_MT_SUBTYPE,
};

use super::{
    begin_streaming, convert, enumerate_mfts, mt_set_guid, mt_set_u32, mt_set_u64,
    negotiate_decoder_output, pack_ratio, pack_size, platform_error, sample_from_bytes,
    DecoderOutputInfo,
};
use crate::nal::{self, NalFormat};
use crate::{CodecError, DecodedFrame, EncoderConfig, VideoDecoder};

/// 一次 `decode` 里最多抽多少轮输出。HEVC 有重排序，一个 AU 可能吐出多帧。
const MAX_OUTPUT_ROUNDS: usize = 16;

/// 解码器名字（进日志与统计行，勿随意改：验收脚本按它匹配 "mft-hevc"）。
const DECODER_NAME: &str = "mft-hevc-hw";

/// 建一个带视频支持、打开多线程保护的 D3D11 设备，并造出设备管理器；`D3D11_CREATE_DEVICE_VIDEO_SUPPORT` + `SetMultithreadProtected(TRUE)` 缺一不可——解码器在自己的线程上访问设备，不打开多线程保护会随机花屏/崩溃。
fn create_gpu() -> Result<(ID3D11Device, IMFDXGIDeviceManager), CodecError> {
    let flags = D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT;
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    // SAFETY: 输出参数都在本栈帧上，特征级别数组在调用期间有效。
    unsafe {
        D3D11CreateDevice(
            None::<&IDXGIAdapter>,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            flags,
            Some(&[windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    }
    .map_err(|e| platform_error("D3D11CreateDevice(HEVC)", e))?;
    let device = device.ok_or_else(|| CodecError::Platform("D3D11 设备为空".into()))?;
    let context = context.ok_or_else(|| CodecError::Platform("D3D11 上下文为空".into()))?;
    // SAFETY: 只查询适配器信息（失败不影响后续）。
    if let Ok(dxgi_device) = device.cast::<IDXGIDevice>() {
        if let Ok(adapter) = unsafe { dxgi_device.GetAdapter() } {
            if let Ok(desc) = unsafe { adapter.GetDesc() } {
                debug!(
                    adapter = %String::from_utf16_lossy(&desc.Description).trim_end_matches('\u{0}'),
                    "HEVC 解码: 选中的 D3D11 适配器"
                );
            }
        }
    }
    // SAFETY: 只打开上下文的多线程保护；老驱动不支持时继续。
    if let Ok(multithread) = context.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt_set_protected(&multithread);
        }
    }
    let mut token: u32 = 0;
    let mut manager: Option<IMFDXGIDeviceManager> = None;
    // SAFETY: 输出参数是本栈帧上的 Option，token 由系统填写。
    unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
        .map_err(|e| platform_error("MFCreateDXGIDeviceManager", e))?;
    let manager = manager.ok_or_else(|| CodecError::Platform("D3D11 设备管理器为空".into()))?;
    // SAFETY: device 与 manager 有效，token 来自 MFCreateDXGIDeviceManager。
    unsafe { manager.ResetDevice(&device, token) }
        .map_err(|e| platform_error("IMFDXGIDeviceManager::ResetDevice", e))?;
    Ok((device, manager))
}

/// SAFETY: 只调用 SetMultithreadProtected，返回值是"此前是否已打开"，不用。
unsafe fn mt_set_protected(multithread: &ID3D11Multithread) -> bool {
    multithread.SetMultithreadProtected(true).as_bool()
}

/// 从访问单元里取出 VPS(32)/SPS(33)/PPS(34)，拼成 Annex-B 的 CSD。
fn collect_csd(au: &[u8]) -> Vec<u8> {
    let mut csd = Vec::new();
    for unit in nal::split(au, NalFormat::Hevc) {
        if matches!(unit.nal_type, 32..=34) {
            csd.extend_from_slice(&[0, 0, 0, 1]);
            csd.extend_from_slice(unit.data);
        }
    }
    csd
}

/// 建 HEVC 输入类型，并把序列头作为 CSD 写进去。
fn hevc_input_type(cfg: &EncoderConfig, csd: &[u8]) -> Result<IMFMediaType, CodecError> {
    // SAFETY: 新建空媒体类型，可写属性。
    let mt = unsafe { MFCreateMediaType() }.map_err(|e| platform_error("MFCreateMediaType", e))?;
    mt_set_guid(&mt, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    mt_set_guid(&mt, &MF_MT_SUBTYPE, &MFVideoFormat_HEVC)?;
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
    // SAFETY: csd 在调用期间有效；属性复制字节。
    unsafe { mt.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, csd) }
        .map_err(|e| platform_error("SetBlob(MPEG_SEQUENCE_HEADER)", e))?;
    Ok(mt)
}

/// 找到并激活本机的 HEVC 解码器 MFT，同时把 D3D11 设备管理器交给它。
fn activate_decoder() -> Result<(IMFTransform, ID3D11Device, IMFDXGIDeviceManager), CodecError> {
    super::ensure_media_foundation()?;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    // ALL 与 HARDWARE 各试一次：不同 Windows 版本对 HARDWARE 位的处理不一样，两个都试才不会漏。
    let mut last_err: Option<CodecError> = None;
    for flags in [MFT_ENUM_FLAG_ALL, MFT_ENUM_FLAG(0x0)] {
        let activations = enumerate_mfts(&MFT_CATEGORY_VIDEO_DECODER, flags, Some(&input), None);
        for activation in activations {
            // SAFETY: activation 来自 MFTEnumEx，ActivateObject 失败就试下一个。
            let transform: Result<IMFTransform, _> = unsafe { activation.ActivateObject() };
            match transform {
                Ok(transform) => {
                    let (device, manager) = create_gpu()?;
                    // SAFETY: manager 有效；必须在任何流信息/类型协商之前交出。
                    unsafe {
                        transform
                            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
                    }
                    .map_err(|e| platform_error("MFT_MESSAGE_SET_D3D_MANAGER(HEVC)", e))?;
                    return Ok((transform, device, manager));
                }
                Err(err) => last_err = Some(platform_error("ActivateObject(HEVC)", err)),
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        CodecError::Platform(
            "本机没有可用的 HEVC 解码器 MFT（MFTEnumEx 找不到 input=HEVC 的 video decoder）".into(),
        )
    }))
}

/// 本机能否建起 HEVC 解码器（只验「能激活 + 能交设备管理器」）；之后的失败都会在 `decode` 里以 `CodecError` 返回，上层照常回落 H.264。
pub fn available() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| match activate_decoder() {
        Ok(_) => {
            debug!("HEVC 解码器实测可建（mft-hevc-hw）");
            true
        }
        Err(err) => {
            debug!(error = %err, "HEVC 解码器实测不可用");
            false
        }
    })
}

/// Media Foundation HEVC 解码器。
pub struct MftHevcDecoder {
    transform: IMFTransform,
    /// 设备与管理器必须活到解码器析构：管理器里的设备被提前释放会崩。
    _device: ID3D11Device,
    _manager: IMFDXGIDeviceManager,
    output: Option<DecoderOutputInfo>,
    cfg: EncoderConfig,
    next_pts: i64,
    started: bool,
    /// 解码器是否自带输出样例分配（首次 ProcessOutput 用空 pSample 探出来）。
    provides_samples: Option<bool>,
}

impl MftHevcDecoder {
    /// 建解码器。真正的类型协商推迟到首个访问单元（那时才有 VPS/SPS/PPS）。
    pub fn new(cfg: EncoderConfig) -> Result<Self, CodecError> {
        let (transform, device, manager) = activate_decoder()?;
        debug!(
            backend = DECODER_NAME,
            width = cfg.width,
            height = cfg.height,
            "HEVC 解码器已建立（D3D11 管理器已交付）"
        );
        Ok(Self {
            transform,
            _device: device,
            _manager: manager,
            output: None,
            cfg,
            next_pts: 0,
            started: false,
            provides_samples: None,
        })
    }

    /// 用首个 AU 的参数集建输入类型并协商输出类型。
    fn start(&mut self, au: &[u8]) -> Result<(), CodecError> {
        let csd = collect_csd(au);
        if csd.is_empty() {
            return Err(CodecError::InvalidStream(
                "HEVC 首个访问单元缺少 VPS/SPS/PPS 参数集（需要关键帧）".into(),
            ));
        }
        let mt = hevc_input_type(&self.cfg, &csd)?;
        // SAFETY: transform 有效，mt 为完整输入类型（含 CSD）。
        if let Err(err) = unsafe { self.transform.SetInputType(0, &mt, 0) } {
            // 少数解码器不接受带帧尺寸的输入类型：只留 major/subtype/CSD 再试一次。
            debug!(error = %err, "HEVC SetInputType(完整) 失败，改用最小类型");
            // SAFETY: 新建空媒体类型并设置必要属性。
            let minimal = unsafe { MFCreateMediaType() }
                .map_err(|e| platform_error("MFCreateMediaType", e))?;
            mt_set_guid(&minimal, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            mt_set_guid(&minimal, &MF_MT_SUBTYPE, &MFVideoFormat_HEVC)?;
            // SAFETY: csd 有效。
            unsafe { minimal.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &csd) }
                .map_err(|e| platform_error("SetBlob(MPEG_SEQUENCE_HEADER)", e))?;
            // SAFETY: 只设输入类型。
            unsafe { self.transform.SetInputType(0, &minimal, 0) }
                .map_err(|e| platform_error("SetInputType(HEVC,最小)", e))?;
        }
        self.output = Some(negotiate_decoder_output(&self.transform, &self.cfg)?);
        begin_streaming(&self.transform);
        self.started = true;
        Ok(())
    }

    /// 换流后重新协商输出类型（解码器发现真实输出格式时）。
    fn renegotiate(&mut self) -> Result<(), CodecError> {
        debug!("HEVC 解码器报 STREAM_CHANGE，重新协商输出类型");
        self.output = Some(negotiate_decoder_output(&self.transform, &self.cfg)?);
        Ok(())
    }

    /// 自建输出样例（解码器不自带分配时用）。
    fn make_output_sample(&self) -> Result<IMFSample, CodecError> {
        let info = self
            .output
            .as_ref()
            .ok_or_else(|| CodecError::Platform("HEVC 输出类型尚未协商".into()))?;
        let pixels = info.coded_width.saturating_mul(info.coded_height);
        // NV12 需要 1.5 倍像素字节；留 8KB 余量给对齐后的行距。
        let size = pixels.saturating_add(pixels / 2).saturating_add(8 * 1024);
        // SAFETY: 新建缓冲区与样例，AddBuffer 后由样例持有引用。
        let buffer = unsafe { MFCreateMemoryBuffer(size) }
            .map_err(|e| platform_error("MFCreateMemoryBuffer", e))?;
        let sample =
            unsafe { MFCreateSample() }.map_err(|e| platform_error("MFCreateSample", e))?;
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|e| platform_error("IMFSample::AddBuffer", e))?;
        Ok(sample)
    }

    /// 把输出样本转成 BGRA 的 DecodedFrame。
    fn convert_sample(&self, sample: &IMFSample) -> Result<DecodedFrame, CodecError> {
        let info = self
            .output
            .as_ref()
            .ok_or_else(|| CodecError::Platform("HEVC 输出类型尚未协商".into()))?;
        let (width, height) = (info.visible_width, info.visible_height);
        let mut bgra = vec![0u8; width as usize * height as usize * 4];
        // SAFETY: 样本有效，失败时返回错误。
        let buffer = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| platform_error("ConvertToContiguousBuffer", e))?;

        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>() {
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut pitch: i32 = 0;
            // SAFETY: Lock2D 成功时 data 有效直到 Unlock2D。
            if unsafe { buffer2d.Lock2D(&mut data, &mut pitch) }.is_ok() {
                if data.is_null() || pitch <= 0 {
                    // SAFETY: 与 Lock2D 成对。
                    let _ = unsafe { buffer2d.Unlock2D() };
                } else {
                    // 编码高度从缓冲区长度反推：解码器会把高度补齐到 CTU 边界（640x360 出来 640x384），按显示高度算会算错色度平面偏移。
                    let len = unsafe { buffer.GetCurrentLength() }.unwrap_or(0) as usize;
                    let coded_height = coded_height_from_len(len, pitch as usize, height);
                    // SAFETY: data 指向 pitch 行距、coded_height 行的有效内存。
                    unsafe {
                        convert::yuv_to_bgra(
                            info.format,
                            data,
                            pitch as isize,
                            coded_height,
                            width as usize,
                            height as usize,
                            &mut bgra,
                        );
                    }
                    // SAFETY: 与 Lock2D 成对。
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
                // SAFETY: 与 Lock 成对。
                let _ = unsafe { buffer.Unlock() };
            }
            return Err(CodecError::Platform("HEVC 解码缓冲无法锁定".into()));
        }
        let pitch = info.coded_width as usize;
        let coded_height = coded_height_from_len(length as usize, pitch, height);
        // SAFETY: data 至少有 length 字节。
        unsafe {
            convert::yuv_to_bgra(
                info.format,
                data,
                pitch as isize,
                coded_height,
                width as usize,
                height as usize,
                &mut bgra,
            );
        }
        // SAFETY: 与 Lock 成对。
        let _ = unsafe { buffer.Unlock() };
        Ok(DecodedFrame::cpu(width, height, bgra))
    }

    /// 抽干解码器输出。STREAM_CHANGE 时重设输出类型并继续（不丢本 AU）。
    fn pump(&mut self) -> Result<Vec<DecodedFrame>, CodecError> {
        let mut frames = Vec::new();
        let mut rounds = 0usize;
        while rounds < MAX_OUTPUT_ROUNDS {
            rounds += 1;
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            // 先按"解码器自带样例分配"喂空 pSample；报 E_INVALIDARG 再自建。
            let mut result = unsafe {
                self.transform
                    .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status)
            };
            if let Err(ref err) = result {
                if err.code() == E_INVALIDARG && out.pSample.is_none() {
                    self.provides_samples = Some(false);
                    out.pSample = ManuallyDrop::new(Some(self.make_output_sample()?));
                    result = unsafe {
                        self.transform
                            .ProcessOutput(0, std::slice::from_mut(&mut out), &mut status)
                    };
                }
            }
            let sample = unsafe { ManuallyDrop::take(&mut out.pSample) };
            let events = unsafe { ManuallyDrop::take(&mut out.pEvents) };
            drop(events);
            match result {
                Ok(()) => {
                    if self.provides_samples.is_none() {
                        self.provides_samples = Some(true);
                    }
                    if let Some(sample) = sample {
                        frames.push(self.convert_sample(&sample)?);
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.renegotiate()?;
                    continue;
                }
                Err(err) => return Err(platform_error("HEVC ProcessOutput", err)),
            }
        }
        Ok(frames)
    }
}

/// 由缓冲区字节数与行距反推编码高度（取整到偶数），并保证不小于显示高度。
fn coded_height_from_len(len: usize, pitch: usize, visible_height: u32) -> usize {
    if pitch == 0 || len == 0 {
        return visible_height as usize;
    }
    // NV12: len = pitch * h * 1.5
    let h = (len.saturating_mul(2) / 3) / pitch;
    let h = h.max(visible_height as usize) | 1usize.wrapping_sub(1); // 至少 1
    h
}

unsafe impl Send for MftHevcDecoder {}

impl VideoDecoder for MftHevcDecoder {
    fn codec(&self) -> CodecId {
        CodecId::H265AnnexB
    }

    fn name(&self) -> &'static str {
        DECODER_NAME
    }

    fn decode(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>, CodecError> {
        // 允许上层传 Annex-B，也容忍 AVCC（normalize 会转换）。
        let au = super::annexb::normalize(data).ok_or_else(|| {
            CodecError::InvalidStream("HEVC 帧数据不是合法的 Annex-B/AVCC".into())
        })?;
        if !self.started {
            self.start(&au)?;
        }
        let duration = 10_000_000i64 / i64::from(self.cfg.fps.max(1));
        let sample = sample_from_bytes(&au, self.next_pts, duration)?;
        self.next_pts = self.next_pts.saturating_add(duration);
        // SAFETY: transform 与 sample 有效。
        let mut result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        if let Err(ref err) = result {
            if err.code() == MF_E_NOTACCEPTING {
                // 解码器还堵着：先抽干再重喂这一帧（不丢帧）。
                let mut frames = self.pump()?;
                result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
                frames.extend(self.pump()?);
                result.map_err(|e| platform_error("HEVC ProcessInput", e))?;
                return Ok(frames);
            }
        }
        result.map_err(|e| platform_error("HEVC ProcessInput", e))?;
        self.pump()
    }
}
