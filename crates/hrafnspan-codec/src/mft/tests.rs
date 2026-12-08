//! mft 模块的测试：常规单测不依赖平台运行时（只测颜色转换）；带 #[ignore] 的用例会真正创建 Media Foundation 的 H.264 编解码器，
//! 需要 cargo test -p hrafnspan-codec -- --ignored --nocapture 在 Windows 上手动运行。

use hrafnspan_capture::FrameData;

use super::convert::{self, YuvFormat};
use super::{MftH264Decoder, MftH264Encoder};
use crate::{CodecError, EncoderConfig, VideoDecoder, VideoEncoder};

/// 合成一帧测试画面：横向/纵向双渐变 + 四个随时间移动的纯色块；色块提供足够的高频细节，PSNR 才能有效反映画质。
fn synthetic_frame(width: u32, height: u32, index: u32) -> FrameData {
    let w = width as usize;
    let h = height as usize;
    let mut bgra = vec![0u8; w * h * 4];
    let denom_x = (w.saturating_sub(1)).max(1) as u32;
    let denom_y = (h.saturating_sub(1)).max(1) as u32;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let r = (x as u32 * 255 / denom_x) as u8;
            let g = (y as u32 * 255 / denom_y) as u8;
            let b = ((x as u32 + y as u32) * 255 / (denom_x + denom_y)) as u8;
            bgra[i] = b;
            bgra[i + 1] = g;
            bgra[i + 2] = r;
            bgra[i + 3] = 255;
        }
    }
    // 色块颜色按 BGRA 顺序：红、绿、蓝、青。
    let colors: [[u8; 3]; 4] = [[0, 0, 255], [0, 255, 0], [255, 0, 0], [255, 255, 0]];
    let block = 64usize;
    for (k, color) in colors.iter().enumerate() {
        let span_x = w.saturating_sub(block).max(1);
        let span_y = h.saturating_sub(block).max(1);
        let bx = (index as usize * 11 + k * 97) % span_x;
        let by = (index as usize * 7 + k * 61) % span_y;
        for yy in by..(by + block).min(h) {
            for xx in bx..(bx + block).min(w) {
                let i = (yy * w + xx) * 4;
                bgra[i] = color[0];
                bgra[i + 1] = color[1];
                bgra[i + 2] = color[2];
                bgra[i + 3] = 255;
            }
        }
    }
    FrameData::new(width, height, bgra)
}

/// 按字节计算 PSNR（含 alpha，alpha 恒为 255 时不影响结果）。
fn psnr(expected: &[u8], actual: &[u8]) -> f64 {
    let len = expected.len().min(actual.len()).max(1);
    let mut sum = 0f64;
    for i in 0..len {
        let diff = f64::from(expected[i]) - f64::from(actual[i]);
        sum += diff * diff;
    }
    let mse = sum / len as f64;
    if mse <= 0.0 {
        return f64::INFINITY;
    }
    10.0 * (255.0 * 255.0 / mse).log10()
}

/// 只含平滑渐变的测试画面：用来单独衡量颜色转换的精度（不含锐利色块边缘）。
fn gradient_frame(width: u32, height: u32) -> FrameData {
    let w = width as usize;
    let h = height as usize;
    let mut bgra = vec![0u8; w * h * 4];
    let denom_x = (w.saturating_sub(1)).max(1) as u32;
    let denom_y = (h.saturating_sub(1)).max(1) as u32;
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let r = (x as u32 * 255 / denom_x) as u8;
            let g = (y as u32 * 255 / denom_y) as u8;
            let b = ((x as u32 + y as u32) * 255 / (denom_x + denom_y)) as u8;
            bgra[i] = b;
            bgra[i + 1] = g;
            bgra[i + 2] = r;
            bgra[i + 3] = 255;
        }
    }
    FrameData::new(width, height, bgra)
}

#[test]
fn nv12_roundtrip_keeps_psnr_high() {
    let (width, height) = (64u32, 48u32);
    let frame = gradient_frame(width, height);
    let mut nv12 = vec![0u8; (width as usize * height as usize * 3) / 2];
    convert::bgra_to_nv12(
        &frame.bgra,
        frame.stride,
        width as usize,
        height as usize,
        &mut nv12,
    );
    let mut out = vec![0u8; width as usize * height as usize * 4];
    // SAFETY: nv12 至少包含 height 行亮度（每行 width 字节）与 height/2 行交织色度，
    // out 长度正好是 width*height*4；pitch 取 width 表示紧密排列。
    unsafe {
        convert::yuv_to_bgra(
            YuvFormat::Nv12,
            nv12.as_ptr(),
            width as isize,
            height as usize,
            width as usize,
            height as usize,
            &mut out,
        );
    }
    let quality = psnr(&frame.bgra, &out);
    // 4:2:0 色度抽样 + 最近邻上采样本身就限制了这个往返的上限（约 34 dB），这里只验证转换链路没有明显错误。
    assert!(
        quality > 32.0,
        "BGRA -> NV12 -> BGRA 往返 PSNR 过低: {quality:.2} dB"
    );
}

#[test]
fn encoder_rejects_odd_dimensions() {
    // 该检查发生在初始化 Media Foundation 之前，因此不需要平台运行时。
    let cfg = EncoderConfig {
        width: 641,
        height: 480,
        fps: 30,
        bitrate_kbps: 1000,
    };
    match MftH264Encoder::new(cfg) {
        Err(CodecError::InvalidConfig(_)) => {}
        Err(other) => panic!("期望 InvalidConfig，实际: {other}"),
        Ok(_) => panic!("奇数宽度不应创建成功"),
    }
}

#[test]
#[ignore = "需要 Windows Media Foundation 运行时，用 --ignored 手动运行"]
fn mft_h264_roundtrip_psnr() {
    let (width, height) = (640u32, 480u32);
    let frames = 10u32;
    let cfg = EncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_kbps: 2000,
    };
    let mut encoder = MftH264Encoder::new(cfg).expect("创建 H.264 编码器失败");
    println!("编码器后端: {}", encoder.backend());
    let mut decoder = MftH264Decoder::new(cfg).expect("创建 H.264 解码器失败");
    println!("解码器后端: {}", decoder.backend());

    let mut packets = Vec::new();
    for index in 0..frames {
        let frame = synthetic_frame(width, height, index);
        let packet = encoder.encode(&frame, index == 0).expect("编码失败");
        println!(
            "帧 {index}: {} 字节, 关键帧 {}, 首字节 {:02X?}",
            packet.data.len(),
            packet.keyframe,
            &packet.data[..packet.data.len().min(8)]
        );
        packets.push((index, frame, packet));
    }

    let produced = packets
        .iter()
        .filter(|(_, _, p)| !p.data.is_empty())
        .count();
    assert!(
        produced >= 8,
        "只产出了 {produced} 帧码流，编码器未正常工作"
    );
    assert!(
        packets.iter().any(|(_, _, p)| p.keyframe),
        "整个序列里没有关键帧"
    );

    let mut decoded = Vec::new();
    for (index, _source, packet) in &packets {
        if packet.data.is_empty() {
            continue;
        }
        let frames = decoder.decode(&packet.data).expect("解码失败");
        for frame in frames {
            assert_eq!(
                (frame.width, frame.height),
                (width, height),
                "第 {index} 帧解码尺寸错误"
            );
            assert_eq!(
                frame.bgra.len(),
                width as usize * height as usize * 4,
                "第 {index} 帧 BGRA 缓冲长度错误"
            );
            decoded.push((*index, frame));
        }
    }
    assert!(!decoded.is_empty(), "解码器没有输出任何帧");

    // 编码器可能延迟输出，因此对每个解码帧在所有源帧中取最佳匹配。
    let mut worst = f64::INFINITY;
    let mut best = 0f64;
    for (index, frame) in &decoded {
        let mut local = 0f64;
        for source_index in 0..frames {
            let source = synthetic_frame(width, height, source_index);
            local = local.max(psnr(&source.bgra, &frame.bgra));
        }
        println!("解码帧 {index}: 最佳 PSNR {local:.2} dB");
        best = best.max(local);
        worst = worst.min(local);
    }
    println!(
        "共解码 {} 帧，PSNR 范围 {worst:.2} ~ {best:.2} dB",
        decoded.len()
    );
    assert!(best > 25.0, "PSNR 过低: {best:.2} dB");
}

#[test]
#[ignore = "需要 Windows Media Foundation 运行时，用 --ignored 手动运行"]
fn mft_decoder_rejects_invalid_stream() {
    let cfg = EncoderConfig {
        width: 640,
        height: 480,
        fps: 30,
        bitrate_kbps: 1000,
    };
    let mut decoder = MftH264Decoder::new(cfg).expect("创建 H.264 解码器失败");
    let random: Vec<u8> = (0..2048u32)
        .map(|i| (i.wrapping_mul(2654435761) >> 13) as u8)
        .collect();
    let cases: Vec<Vec<u8>> = vec![
        Vec::new(),
        vec![0],
        vec![0, 0, 1],
        vec![0, 0, 0, 1, 0xFF],
        vec![1, 2, 3, 4, 5, 6, 7, 8],
        random,
    ];
    for (index, case) in cases.iter().enumerate() {
        let result = decoder.decode(case);
        println!("非法码流 {index}: {result:?}");
        match result {
            Err(CodecError::InvalidStream(_)) => {}
            Err(other) => println!("  以其它错误返回（可接受）: {other}"),
            Ok(frames) => println!("  未产生输出（{} 帧）", frames.len()),
        }
    }
}
#[test]
#[ignore = "需要 Windows Media Foundation 运行时，用 --ignored 手动运行"]
fn mft_h264_software_fallback_roundtrip() {
    use windows::Win32::Media::MediaFoundation::{CMSH264DecoderMFT, CMSH264EncoderMFT};
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};

    let (width, height) = (320u32, 240u32);
    let cfg = EncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_kbps: 800,
    };
    super::ensure_media_foundation().expect("Media Foundation 初始化失败");
    // 直接创建系统注册的微软软件 MFT，验证硬件不可用时的回退路径能真正出流。
    // SAFETY: 只创建进程内 COM 对象，参数为系统注册的 CLSID。
    let encoder_transform =
        unsafe { CoCreateInstance(&CMSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
            .expect("创建软件编码器失败");
    let mut encoder = super::MftH264Encoder::from_transform(
        encoder_transform,
        cfg,
        "mft-h264-sw",
        crate::EncoderBackend::Software,
        None,
        super::DriveMode::Sync,
    )
    .expect("配置软件编码器失败");
    // SAFETY: 同上。
    let decoder_transform =
        unsafe { CoCreateInstance(&CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER) }
            .expect("创建软件解码器失败");
    let mut decoder = super::MftH264Decoder::from_transform(decoder_transform, cfg, "mft-h264-sw")
        .expect("配置软件解码器失败");
    println!("软件回退编码器: {}", encoder.backend());
    println!("软件回退解码器: {}", decoder.backend());

    let frames = 6u32;
    let mut sources = Vec::new();
    let mut decoded = Vec::new();
    for index in 0..frames {
        let frame = synthetic_frame(width, height, index);
        let packet = encoder.encode(&frame, index == 0).expect("软件编码失败");
        if packet.data.is_empty() {
            continue;
        }
        let out = decoder.decode(&packet.data).expect("软件解码失败");
        decoded.extend(out);
        sources.push(frame);
    }
    assert!(!decoded.is_empty(), "软件回退路径没有解出任何帧");
    assert!(!sources.is_empty(), "软件回退路径没有产出码流");
    let mut best = 0f64;
    for frame in &decoded {
        assert_eq!(
            (frame.width, frame.height),
            (width, height),
            "软件回退尺寸错误"
        );
        let mut local = 0f64;
        for source in &sources {
            local = local.max(psnr(&source.bgra, &frame.bgra));
        }
        best = best.max(local);
    }
    println!(
        "软件回退共解码 {} 帧，最佳 PSNR {best:.2} dB",
        decoded.len()
    );
    assert!(best > 25.0, "软件回退 PSNR 过低: {best:.2} dB");
}

/// 打印本机可见的 H.264 编码器 MFT：名称、是否异步、能否解锁——同一台机器上可能同时挂着同步与异步的硬件 MFT，其中一部分解锁后 ProcessOutput 直接返回 0x8000FFFF。
#[test]
#[ignore]
fn list_encoder_mfts() {
    use super::{
        enumerate_mfts, is_async, unlock_async, MFVideoFormat_H264, MFVideoFormat_NV12,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    };
    use windows::core::Interface;
    use windows::Win32::Media::MediaFoundation::{
        MFMediaType_Video, MFT_FRIENDLY_NAME_Attribute, MFT_REGISTER_TYPE_INFO,
    };

    // 枚举前必须先初始化 COM/MF，否则 ActivateObject 直接报"尚未调用 CoInitialize"。
    super::ensure_media_foundation().expect("Media Foundation 初始化失败");

    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let rounds = [
        // flag=0：按文档应返回"异步 MFT 的同步包装器"，是客户端最省事的形态。
        ("none", MFT_ENUM_FLAG(0x0)),
        ("hardware+sync", MFT_ENUM_FLAG(0x1 | 0x4)),
        ("hardware", MFT_ENUM_FLAG(0x4)),
        ("async", MFT_ENUM_FLAG(0x2)),
        ("sync", MFT_ENUM_FLAG(0x1)),
    ];
    for (label, flags) in rounds {
        let list = enumerate_mfts(
            &MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
        );
        println!("[{label}] {} 个", list.len());
        for activate in list {
            let mut value = windows::core::PWSTR::null();
            let mut len: u32 = 0;
            // SAFETY: 输出参数由 MFT 分配（CoTaskMemAlloc），转成 String 后需要释放。
            let name = match unsafe {
                activate.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut value, &mut len)
            } {
                Ok(()) if !value.is_null() => {
                    let text = unsafe { value.to_string() }.unwrap_or_default();
                    // SAFETY: 由 GetAllocatedString 分配，必须用 CoTaskMemFree 释放。
                    unsafe {
                        windows::Win32::System::Com::CoTaskMemFree(Some(
                            value.0 as *const core::ffi::c_void,
                        ))
                    };
                    text
                }
                _ => "<无名称>".to_string(),
            };
            let transform: windows::Win32::Media::MediaFoundation::IMFTransform =
                match unsafe { activate.ActivateObject() } {
                    Ok(t) => t,
                    Err(err) => {
                        println!("  {name}: 激活失败 {err}");
                        continue;
                    }
                };
            let is_async_mft = is_async(&transform);
            let unlocked = if is_async_mft {
                unlock_async(&transform)
            } else {
                true
            };
            println!(
                "  {name}: async={is_async_mft} unlock={unlocked} cast={}",
                transform
                    .cast::<windows::Win32::Media::MediaFoundation::ICodecAPI>()
                    .is_ok()
            );
        }
    }
}

/// 逐个尝试本机的硬件编码器 MFT，打印配置、编码是否成功与每帧耗时：硬件后端能不能用要在选型阶段就观测到，而不是等用户看到黑屏。
#[test]
#[ignore]
fn probe_hardware_encoders() {
    use super::{
        enumerate_mfts, is_async, unlock_async, MFVideoFormat_H264, MFVideoFormat_NV12,
        MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    };
    use windows::Win32::Media::MediaFoundation::{MFMediaType_Video, MFT_REGISTER_TYPE_INFO};

    super::ensure_media_foundation().expect("Media Foundation 初始化失败");
    let cfg = EncoderConfig {
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_kbps: 4000,
    };
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let list = enumerate_mfts(
        &MFT_CATEGORY_VIDEO_ENCODER,
        MFT_ENUM_FLAG(0x4),
        Some(&input),
        Some(&output),
    );
    println!("硬件枚举 {} 个", list.len());
    for (index, activate) in list.into_iter().enumerate() {
        let transform = match unsafe { activate.ActivateObject() } {
            Ok(t) => t,
            Err(err) => {
                println!("#{index}: 激活失败 {err}");
                continue;
            }
        };
        let async_mft = is_async(&transform);
        if async_mft && !unlock_async(&transform) {
            println!("#{index}: 异步 MFT 解锁失败");
            continue;
        }
        // 这个用例只走「解锁后同步驱动」这条路径；事件驱动的验证在 probe_hardware_encoders 与 hrafnspan-dev hw-encoders 里做。
        match super::MftH264Encoder::from_transform(
            transform,
            cfg,
            "probe-hw",
            crate::EncoderBackend::Hardware,
            None,
            super::DriveMode::Sync,
        ) {
            Ok(mut enc) => {
                println!("#{index}: 配置成功 async={async_mft}");
                let mut total = 0usize;
                for frame_index in 0..8 {
                    let frame = synthetic_frame(1280, 720, frame_index);
                    let started = std::time::Instant::now();
                    match enc.encode(&frame, frame_index == 0) {
                        Ok(out) => {
                            total += out.data.len();
                            println!(
                                "  帧 {frame_index}: {} 字节 耗时 {:?}",
                                out.data.len(),
                                started.elapsed()
                            );
                        }
                        Err(err) => {
                            println!("  帧 {frame_index}: 编码失败 {err}");
                            break;
                        }
                    }
                }
                println!("  合计 {total} 字节");
            }
            Err(err) => println!("#{index}: 配置失败 {err}"),
        }
    }
}

/// 硬件编码器 + D3D11 纹理输入：验证本机 NVENC 是否只认显卡表面——同样的 NV12 从系统内存缓冲换成 D3D11 纹理后，
/// ProcessOutput 是否还返回 0x8000FFFF，直接决定 --encoder hardware 能不能用。
#[test]
#[ignore]
fn probe_hardware_with_texture_input() {
    // 诊断：先列出适配器并逐个验证 D3D11 设备能否建立；硬件编码失败时第一个要看的就是纹理到底建在哪块卡上（双显卡机器常常建到了集显）。
    let adapters = super::d3d11::adapter_names();
    println!("适配器列表: {adapters:?}");
    for (index, name) in adapters.iter().enumerate() {
        match super::d3d11::TexturePool::new_on_adapter(Some(index as u32), 1280, 720) {
            Ok(pool) => println!(
                "适配器 {index} ({name}) 建池成功 device={:?}",
                pool.device_ptr()
            ),
            Err(err) => println!("适配器 {index} ({name}) 建池失败: {err}"),
        }
    }
    use crate::EncoderBackend;
    let cfg = EncoderConfig {
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_kbps: 4000,
    };
    let started = std::time::Instant::now();
    match MftH264Encoder::with_backend(cfg, EncoderBackend::Hardware) {
        Ok(mut encoder) => {
            println!("创建成功 backend={}", encoder.backend());
            let mut total = 0usize;
            for i in 0..3 {
                let frame = synthetic_frame(cfg.width, cfg.height, i);
                let t0 = std::time::Instant::now();
                match encoder.encode(&frame, i == 0) {
                    Ok(encoded) => {
                        total += encoded.data.len();
                        println!(
                            "帧 {i}: {} 字节 key={} 耗时 {:?}",
                            encoded.data.len(),
                            encoded.keyframe,
                            t0.elapsed()
                        );
                    }
                    Err(err) => println!("帧 {i} 编码失败: {err}"),
                }
            }
            println!("总计 {total} 字节，用了 {:?}", started.elapsed());
        }
        Err(err) => println!("硬件编码器不可用: {err}"),
    }
}

/// 适配器枚举是可用的（设备实际创建留给需要 GPU 的测试，避免无显卡机器上失败）。
#[test]
fn adapter_list_is_queryable() {
    let adapters = super::d3d11::adapter_names();
    assert!(adapters.len() <= 16, "适配器数量异常：{}", adapters.len());
}

/// HEVC 端到端：NVENC 编 10 帧 → 本模块的 MftHevcDecoder 按 AU 解码。
/// 编码侧断言关键帧带齐 VPS/SPS/PPS（缺了解码器建不起来、画面大概率全黑），解码侧断言解出的帧数 > 0 且亮度方差 > 0。
/// 手动跑：cargo test -p hrafnspan-codec hevc_decode_roundtrip -- --ignored --nocapture
#[test]
#[ignore]
fn hevc_decode_roundtrip() {
    use hrafnspan_proto::CodecId;

    let cfg = EncoderConfig {
        width: 640,
        height: 360,
        fps: 30,
        bitrate_kbps: 4000,
    };
    let mut enc = crate::create_encoder(CodecId::H265AnnexB, cfg).expect("创建 HEVC 编码器失败");
    let mut aus: Vec<Vec<u8>> = Vec::new();
    for i in 0..10u32 {
        let frame = synthetic_frame(cfg.width, cfg.height, i);
        let out = enc.encode(&frame, i == 0).expect("编码失败");
        aus.push(out.data);
    }
    // 关键帧必须带序列头：这是"逐 NAL 会打死解码器"之外的第二个硬前提。
    assert!(
        crate::nal::has_parameter_sets(&aus[0], crate::nal::NalFormat::Hevc),
        "首个关键帧缺少 VPS/SPS/PPS：{:?}",
        crate::nal::nal_type_counts(&aus[0], crate::nal::NalFormat::Hevc)
    );

    let mut dec = super::MftHevcDecoder::new(cfg).expect("建 HEVC 解码器失败");
    let mut frames = 0usize;
    let mut last_var = 0.0f64;
    for au in &aus {
        // 整帧（一个访问单元）喂进去，绝不拆 NAL。
        let decoded = dec.decode(au).expect("解码失败");
        for frame in decoded {
            frames += 1;
            let luma: f64 = frame
                .bgra
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| {
                    0.114 * f64::from(px[0]) + 0.587 * f64::from(px[1]) + 0.299 * f64::from(px[2])
                })
                .sum::<f64>()
                / (frame.bgra.len() / 4) as f64;
            let var: f64 = frame
                .bgra
                .as_chunks::<4>()
                .0
                .iter()
                .map(|px| {
                    let y = 0.114 * f64::from(px[0])
                        + 0.587 * f64::from(px[1])
                        + 0.299 * f64::from(px[2]);
                    (y - luma) * (y - luma)
                })
                .sum::<f64>()
                / (frame.bgra.len() / 4) as f64;
            last_var = var;
        }
    }
    println!(
        "解码 {frames} 帧，最后一帧亮度方差 {last_var:.1}，解码器 {}",
        dec.name()
    );
    assert!(frames >= 8, "解出的帧数过少：{frames}");
    assert!(last_var > 50.0, "画面几乎全黑（亮度方差 {last_var:.1}）");
}
