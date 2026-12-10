//! D3D11 VideoProcessor 做 BGRA→NV12：把色彩转换从 CPU 搬到显卡。
//!
//! 4K 下 CPU 转换是每帧 830 万像素、多线程 SSE2 也要 3~4 ms 墙钟，还会和采集线程抢核心；搬到显卡后 CPU 只做一次整帧上传（memcpy），换算/色度抽样/BT.709 矩阵交给固定功能单元。
//!
//! 用 VideoProcessor 而不是 compute shader：不用写 shader、不用关心 NV12 的 UV 平面交错，且输出的 YCbCr 范围/矩阵可用一个结构体显式指定，保证与 mft::convert 的 CPU 结果一致（compute shader 手写抽样一旦矩阵不一致，观感就对不上）。
//!
//! 多槽位：一套通路只对应一张 NV12 纹理，要让「第 N+1 帧的上传+Blt」与「第 N 帧的 NVENC 编码」同时在显卡上跑，NVENC 正在读的那张就不能被 Blt 覆盖，所以按槽位建好几套资源由 nvenc 侧轮转；槽位数为 1 时行为与单槽位一致。
//!
//! 色彩约定（必须和 CPU 转换一致）：输入按 RGB 全范围解释，输出按 YCbCr 有限范围（16-235）+ BT.709；不指定的话驱动默认可能是 BT.601，肤色会整体偏暖。
#![cfg(windows)]

use windows::core::Interface;
use windows::Win32::Foundation::{RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};

use super::super::mft::d3d11::{create_device, device_luid};
use crate::CodecError;

/// D3D11_VIDEO_PROCESSOR_COLOR_SPACE 在头文件里是五个位域，windows-rs 只给了一个 _bitfield；位布局（低位在前）：Usage(1) | RGB_Range(1) | YCbCr_Matrix(1) | YCbCr_xvYCC(1) | Nominal_Range(2) | Reserved(26)。
const fn color_space(
    usage: u32,
    rgb_range: u32,
    ycbcr_matrix: u32,
    nominal_range: u32,
) -> D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
        _bitfield: usage | (rgb_range << 1) | (ycbcr_matrix << 2) | (nominal_range << 4),
    }
}

/// 输入：桌面内容是 sRGB 全范围，按「播放」用途解释。
const INPUT_COLOR_SPACE: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = color_space(
    0, // Usage = playback
    0, // RGB_Range = 0（全范围 0-255）
    0, // 输入是 RGB，矩阵位无意义
    1, // Nominal_Range = 0-255
);

/// 输出：NV12 按 BT.709 有限范围（16-235）——与 mft::convert 的 CPU 实现一致。
const OUTPUT_COLOR_SPACE: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = color_space(
    0, // Usage = playback
    0, 1, // YCbCr_Matrix = 1（BT.709）
    2, // Nominal_Range = 16-235
);

fn ffi(what: &'static str, e: windows::core::Error) -> CodecError {
    CodecError::Platform(format!("{what} 失败: {e}"))
}

/// 一个槽位的一整套资源：CPU 上传目标（BGRA）、视频处理输入视图、NV12 输出纹理、输出视图；视图绑定的是具体子资源，不能跨纹理共用。
struct ConvSlot {
    input_texture: ID3D11Texture2D,
    input_view: ID3D11VideoProcessorInputView,
    nv12: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

/// BGRA 纹理进、NV12 纹理出的一整套 D3D11 视频处理对象。
pub struct GpuConverter {
    // 设备与上下文必须最后释放（其它对象都是它们创建的子对象），声明顺序放在最前。
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    /// 枚举器只在建处理器时用得到，但 Windows 要求它比处理器活得久，所以留着。
    #[allow(dead_code)]
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    video_context: ID3D11VideoContext,
    /// 按槽位排列的纹理与视图；槽位 0 是「本帧要写」的那套，1 号留给「上一帧还在编码」。
    slots: Vec<ConvSlot>,
    width: u32,
    height: u32,
    luid: Option<[u8; 8]>,
}

impl GpuConverter {
    /// 在指定 DXGI 适配器上建好一整条 BGRA→NV12 通路（单槽位）。
    pub fn new_on_adapter(
        adapter_index: Option<u32>,
        width: u32,
        height: u32,
    ) -> Result<Self, CodecError> {
        Self::new_on_adapter_slots(adapter_index, width, height, 1)
    }

    /// 与 new_on_adapter 相同，但建 slot_count 套纹理与视图；双缓冲重叠要 2 套（一套给 NVENC 正在读的上一帧，一套给正在写的下一帧），每套 4K 约 45 MB。
    pub fn new_on_adapter_slots(
        adapter_index: Option<u32>,
        width: u32,
        height: u32,
        slot_count: usize,
    ) -> Result<Self, CodecError> {
        if width == 0 || height == 0 {
            return Err(CodecError::InvalidConfig("转换纹理尺寸不能为 0".into()));
        }
        let slot_count = slot_count.max(1);
        let (device, context) = create_device(adapter_index)?;
        // 设备必须带 D3D11_CREATE_DEVICE_VIDEO_SUPPORT，否则下面这两个接口查询会失败。
        let video_device: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| ffi("查询 ID3D11VideoDevice", e))?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .map_err(|e| ffi("查询 ID3D11VideoContext", e))?;

        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: width,
            InputHeight: height,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: width,
            OutputHeight: height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: desc 在调用期间有效；返回的是 COM 对象，失败即错误。
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&desc) }
            .map_err(|e| ffi("CreateVideoProcessorEnumerator", e))?;

        // 显卡不一定同时支持两种格式（部分驱动只支持 YUV 输入不支持 NV12 输出），所以逐项检查，免得后面 Blt 只回一个笼统的失败。
        for (format, what) in [
            (DXGI_FORMAT_B8G8R8A8_UNORM, "B8G8R8A8_UNORM 输入"),
            (DXGI_FORMAT_NV12, "NV12 输出"),
        ] {
            // SAFETY: 只读查询。
            let flags = unsafe { enumerator.CheckVideoProcessorFormat(format) }
                .map_err(|e| ffi("CheckVideoProcessorFormat", e))?;
            // 返回的是 D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT 位标志，0 表示完全不支持。
            if flags == 0 {
                return Err(CodecError::Platform(format!(
                    "显卡不支持视频处理格式：{what}（CheckVideoProcessorFormat=0）"
                )));
            }
        }

        // SAFETY: 枚举器由上面创建并保活；0 = 不做帧率转换。
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| ffi("CreateVideoProcessor", e))?;

        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let input_texture = create_texture(&device, width, height, DXGI_FORMAT_B8G8R8A8_UNORM)
                .map_err(|e| ffi("CreateTexture2D(BGRA)", e))?;
            let nv12 = create_texture(&device, width, height, DXGI_FORMAT_NV12)
                .map_err(|e| ffi("CreateTexture2D(NV12)", e))?;

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            // SAFETY: in_desc 有效；输出参数是本栈帧上的 Option。
            unsafe {
                video_device.CreateVideoProcessorInputView(
                    &input_texture,
                    &enumerator,
                    &in_desc,
                    Some(&mut input_view),
                )
            }
            .map_err(|e| ffi("CreateVideoProcessorInputView", e))?;
            let input_view =
                input_view.ok_or_else(|| CodecError::Platform("视频处理输入视图为空".into()))?;

            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: 同上。
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &nv12,
                    &enumerator,
                    &out_desc,
                    Some(&mut output_view),
                )
            }
            .map_err(|e| ffi("CreateVideoProcessorOutputView", e))?;
            let output_view =
                output_view.ok_or_else(|| CodecError::Platform("视频处理输出视图为空".into()))?;

            slots.push(ConvSlot {
                input_texture,
                input_view,
                nv12,
                output_view,
            });
        }

        let full = RECT {
            left: 0,
            top: 0,
            right: width as i32,
            bottom: height as i32,
        };
        // SAFETY: 处理器/上下文都保活；矩形是栈上值，调用期间有效。
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            // 源、目标矩形都显式给满帧：个别驱动在「未设置」时会按小尺寸输出。
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&full));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&full));
            video_context.VideoProcessorSetOutputTargetRect(&processor, false, None);
            video_context.VideoProcessorSetStreamColorSpace(&processor, 0, &INPUT_COLOR_SPACE);
            video_context.VideoProcessorSetOutputColorSpace(&processor, &OUTPUT_COLOR_SPACE);
        }

        let luid = device_luid(&device);
        Ok(Self {
            device,
            context,
            enumerator,
            processor,
            video_context,
            slots,
            width,
            height,
            luid,
        })
    }

    /// 把一帧 BGRA 转成 NV12 写进 slot 号纹理。stride 是源数据的行跨距（字节）。槽位互不相干是重叠的前提：NVENC 正在读另一张时，这里写这一张不需要任何同步。
    pub fn convert(&self, slot: usize, bgra: &[u8], stride: u32) -> Result<(), CodecError> {
        let Some(target) = self.slots.get(slot) else {
            return Err(CodecError::InvalidConfig(format!(
                "色彩转换槽位 {slot} 不存在（共 {} 个）",
                self.slots.len()
            )));
        };
        let need = stride as usize * self.height as usize;
        if bgra.len() < need {
            return Err(CodecError::InvalidConfig(format!(
                "BGRA 数据 {} 字节，按跨距 {stride} 与高度 {} 需要 {need} 字节",
                bgra.len(),
                self.height
            )));
        }
        // SAFETY: 上面已确认 bgra 至少有 stride*height 字节；输入纹理只有一个子资源。
        //
        // 用 UpdateSubresource 而不是「动态纹理 + Map」：D3D11 直接拒绝为 BGRA 建动态纹理（CreateTexture2D 回 E_INVALIDARG 0x80070057），而默认纹理的这条上传与一次 memcpy 同量级。
        unsafe {
            self.context.UpdateSubresource(
                &target.input_texture,
                0,
                None,
                bgra.as_ptr() as *const core::ffi::c_void,
                stride,
                0,
            );
        }
        self.blit(target)
    }

    pub fn convert_texture(
        &self,
        slot: usize,
        texture: &ID3D11Texture2D,
    ) -> Result<(), CodecError> {
        let target = self
            .slots
            .get(slot)
            .ok_or_else(|| CodecError::InvalidConfig(format!("色彩转换槽位 {slot} 不存在")))?;
        let device = unsafe { texture.GetDevice() }.map_err(|e| ffi("GetDevice(桌面纹理)", e))?;
        if device != self.device {
            return Err(CodecError::InvalidConfig(
                "桌面纹理与编码器不在同一个 D3D11 设备".into(),
            ));
        }
        unsafe {
            self.context.CopyResource(&target.input_texture, texture);
        }
        self.blit(target)
    }

    pub fn device(&self) -> ID3D11Device {
        self.device.clone()
    }

    fn blit(&self, target: &ConvSlot) -> Result<(), CodecError> {
        // pInputSurface 在 windows-rs 里是 ManuallyDrop（C 侧只是借用），所以这里克隆一份引用包进 ManuallyDrop，调用结束后再真正释放，不泄漏 COM 引用。
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            OutputIndex: 0,
            InputFrameOrField: 0,
            pInputSurface: core::mem::ManuallyDrop::new(Some(target.input_view.clone())),
            ..Default::default()
        };
        // SAFETY: 处理器与两个视图都保活；stream 在调用期间有效。
        let result = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &target.output_view,
                0,
                core::slice::from_ref(&stream),
            )
        };
        // SAFETY: stream 刚构造完，ManuallyDrop 里的引用还没有被释放过。
        unsafe { core::mem::ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.map_err(|e| ffi("VideoProcessorBlt", e))?;
        // Submit the conversion before NVENC maps its output, including on a
        // static desktop where no subsequent capture will flush the context.
        unsafe { self.context.Flush() };
        Ok(())
    }

    /// 转换结果纹理的 ID3D11Texture2D*（注册给 NVENC 的就是它）。
    pub fn texture_ptr(&self, slot: usize) -> usize {
        self.slots
            .get(slot)
            .map(|s| s.nv12.as_raw() as usize)
            .unwrap_or(0)
    }

    /// 建了几套纹理（重叠时是 2）。
    pub fn slot_count(&self) -> usize {
        self.slots.len()
    }

    /// 纹理所在的设备（NVENC 会话要用同一个设备打开）。
    pub fn device_ptr(&self) -> usize {
        self.device.as_raw() as usize
    }

    /// 设备实际落在哪块适配器上；用来核对「会话与纹理同一块卡」。
    pub fn luid(&self) -> Option<[u8; 8]> {
        self.luid
    }

    /// 画面尺寸（自检/日志用）。
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

/// 建一张默认用途的二维纹理。视频处理的输入/输出视图都要求它带渲染目标能力。
fn create_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> Result<ID3D11Texture2D, windows::core::Error> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: desc 在调用期间有效；初始数据为空（第一帧就会整帧覆盖）。
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }?;
    texture.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_POINTER))
}
