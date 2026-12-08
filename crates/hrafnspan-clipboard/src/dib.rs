//! 设备无关位图（DIB）与自上而下 BGRA 的互转。
//!
//! Windows 剪贴板的图片格式是 CF_DIB：自带 BITMAPINFOHEADER 的裸像素，行序自下而上、24/32 位都可能出现、
//! alpha 常常全是 0；网络与渲染用的是自上而下 32bpp BGRA。这层转换不碰 Windows API，可脱离剪贴板单测。

use crate::{ClipboardError, ImageData, MAX_IMAGE_BYTES, MAX_IMAGE_DIM};

/// BITMAPINFOHEADER 固定 40 字节。
const BITMAPINFOHEADER_SIZE: u32 = 40;
/// BI_RGB：未压缩。
const BI_RGB: u32 = 0;
/// BI_BITFIELDS：像素按掩码解释。.NET（System.Drawing）写 32 位剪贴板图片就用这个，
/// 所以必须支持——不支持的话「在浏览器/画图里复制一张图」到对端就是完全没反应。
const BI_BITFIELDS: u32 = 3;
/// BITMAPV4HEADER 起掩码进了头里（偏移 40/44/48/52），像素紧接在头之后。
const BITMAPV4HEADER_SIZE: u32 = 108;

fn invalid(message: impl Into<String>) -> ClipboardError {
    ClipboardError::Platform(message.into())
}

fn read_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn read_i32(data: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

/// 按掩码取一个通道并缩放到 0..=255。
/// 掩码可能不是满 8 位（5-6-5 或 10 位色深），故先归一到最大值再乘 255，任何宽度都给出正确亮度。
fn scale_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max = mask >> shift;
    if max == 0 {
        return 0;
    }
    let value = (pixel & mask) >> shift;
    // 用 u64 防止 max 接近 u32::MAX 时溢出。
    (((value as u64) * 255 + (max as u64) / 2) / max as u64) as u8
}

/// 把一段 CF_DIB 解析成自上而下 32bpp BGRA。
/// 只接受未压缩的 24/32 位位图：掩码位图（BI_BITFIELDS）与调色板位图解析错会给出明显错误的颜色，比直接拒绝更糟。
pub fn dib_to_bgra(dib: &[u8]) -> Result<ImageData, ClipboardError> {
    if dib.len() < BITMAPINFOHEADER_SIZE as usize {
        return Err(invalid("DIB 太短，读不出 BITMAPINFOHEADER"));
    }
    let header_size = read_u32(dib, 0);
    if header_size < BITMAPINFOHEADER_SIZE {
        return Err(invalid(format!("DIB 头长度异常: {header_size}")));
    }
    if dib.len() < header_size as usize {
        return Err(invalid("DIB 头长度超出了数据长度"));
    }
    let width = read_i32(dib, 4);
    let raw_height = read_i32(dib, 8);
    let bit_count = read_u16(dib, 14);
    let compression = read_u32(dib, 16);

    if compression != BI_RGB && compression != BI_BITFIELDS {
        return Err(invalid(format!("不支持的 DIB 压缩方式: {compression}")));
    }
    if bit_count != 24 && bit_count != 32 {
        return Err(invalid(format!("不支持的 DIB 位深: {bit_count}")));
    }
    if compression == BI_BITFIELDS && bit_count != 32 {
        // 只有 32 位才谈得上掩码；24 位的 BI_BITFIELDS 在剪贴板里没见过，别猜。
        return Err(invalid("BI_BITFIELDS 只支持 32 位"));
    }
    // 掩码位置随头长度变：BITMAPINFOHEADER 的掩码紧跟在 40 字节头之后（12 字节，
    // 只有 RGB 三个）；BITMAPV4/V5 的掩码在头内偏移 40 起，第 4 个是 alpha。
    let (mask_r, mask_g, mask_b, mask_a) = if compression == BI_BITFIELDS {
        let base = if header_size >= BITMAPV4HEADER_SIZE {
            40
        } else {
            header_size as usize
        };
        if dib.len() < base + 12 {
            return Err(invalid("BI_BITFIELDS 的掩码被截断"));
        }
        let alpha = if header_size >= BITMAPV4HEADER_SIZE {
            read_u32(dib, 52)
        } else {
            0
        };
        (
            read_u32(dib, base),
            read_u32(dib, base + 4),
            read_u32(dib, base + 8),
            alpha,
        )
    } else {
        (0, 0, 0, 0)
    };
    // 高度为负表示自上而下，这是合法的（有些程序就这么写）。
    let top_down = raw_height < 0;
    let height = raw_height.unsigned_abs();
    if width <= 0 || height == 0 {
        return Err(invalid(format!("DIB 尺寸非法: {width}x{raw_height}")));
    }
    let width_u = width as u32;
    if width_u > MAX_IMAGE_DIM || height > MAX_IMAGE_DIM {
        return Err(invalid(format!("DIB 尺寸过大: {width}x{height}")));
    }
    let bytes_per_pixel = (bit_count / 8) as usize;
    // 行按 4 字节对齐：24 位位图的宽度不是 4 的倍数时每行末尾有填充。
    let stride = (width_u as usize * bytes_per_pixel).div_ceil(4) * 4;
    let needed = header_size as usize + stride * height as usize;
    if dib.len() < needed {
        return Err(invalid(format!(
            "DIB 像素数据不足：需要 {needed} 字节，实际 {}",
            dib.len()
        )));
    }
    if width_u as usize * height as usize * 4 > MAX_IMAGE_BYTES {
        return Err(invalid("DIB 解码后超出图片大小上限"));
    }

    // 40 字节头的 BI_BITFIELDS：12 字节掩码夹在头和像素之间，必须跳过去。
    let pixel_start = if compression == BI_BITFIELDS && header_size < BITMAPV4HEADER_SIZE {
        header_size as usize + 12
    } else {
        header_size as usize
    };
    let needed = pixel_start + stride * height as usize;
    if dib.len() < needed {
        return Err(invalid(format!(
            "DIB 像素数据不足：需要 {needed} 字节，实际 {}",
            dib.len()
        )));
    }
    let pixels = &dib[pixel_start..];
    let mut bgra = vec![0u8; width_u as usize * height as usize * 4];
    let mut any_alpha = false;
    for row in 0..height as usize {
        // 自下而上的位图要把第一行放到输出的最后一行。
        let src_row = if top_down {
            row
        } else {
            height as usize - 1 - row
        };
        let src_start = src_row * stride;
        let dst_start = row * width_u as usize * 4;
        for column in 0..width_u as usize {
            let src = src_start + column * bytes_per_pixel;
            let dst = dst_start + column * 4;
            if compression == BI_BITFIELDS {
                let v = read_u32(pixels, src);
                bgra[dst] = scale_channel(v, mask_b);
                bgra[dst + 1] = scale_channel(v, mask_g);
                bgra[dst + 2] = scale_channel(v, mask_r);
                bgra[dst + 3] = if mask_a == 0 {
                    255
                } else {
                    scale_channel(v, mask_a)
                };
                any_alpha |= mask_a != 0 && bgra[dst + 3] != 0;
            } else {
                bgra[dst] = pixels[src];
                bgra[dst + 1] = pixels[src + 1];
                bgra[dst + 2] = pixels[src + 2];
                let alpha = if bytes_per_pixel == 4 {
                    pixels[src + 3]
                } else {
                    255
                };
                any_alpha |= alpha != 0;
                bgra[dst + 3] = alpha;
            }
        }
    }
    // 大量程序的 CF_DIB 是 32 位但 alpha 全 0（它们指望接收方当作不透明）。
    // 原样转发到对端会让整张图变成全透明，所以这里补成不透明。
    if !any_alpha {
        for pixel in bgra.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    ImageData::new(width_u, height, bgra)
}

/// 把一张自上而下 32bpp BGRA 打包成 CF_DIB（自下而上、BITMAPINFOHEADER）。
/// 写出的 alpha 一律置 255：CF_DIB 的 32 位像素在多数接收方被视为无 alpha，留着 0 会让图片在别处粘贴时整张透明。
pub fn bgra_to_dib(image: &ImageData) -> Result<Vec<u8>, ClipboardError> {
    if image.width == 0
        || image.height == 0
        || image.width > MAX_IMAGE_DIM
        || image.height > MAX_IMAGE_DIM
    {
        return Err(invalid(format!(
            "图片尺寸非法: {}x{}",
            image.width, image.height
        )));
    }
    let expected = image.width as usize * image.height as usize * 4;
    if image.bgra.len() != expected {
        return Err(invalid(format!(
            "图片数据长度不符：期望 {expected}，实际 {}",
            image.bgra.len()
        )));
    }
    let stride = image.width as usize * 4;
    let mut out = vec![0u8; BITMAPINFOHEADER_SIZE as usize + stride * image.height as usize];
    out[0..4].copy_from_slice(&BITMAPINFOHEADER_SIZE.to_le_bytes());
    out[4..8].copy_from_slice(&(image.width as i32).to_le_bytes());
    out[8..12].copy_from_slice(&(image.height as i32).to_le_bytes());
    out[12..14].copy_from_slice(&1u16.to_le_bytes());
    out[14..16].copy_from_slice(&32u16.to_le_bytes());
    out[16..20].copy_from_slice(&BI_RGB.to_le_bytes());
    out[20..24].copy_from_slice(&((stride * image.height as usize) as u32).to_le_bytes());
    for row in 0..image.height as usize {
        let src_start = row * stride;
        // 输出自下而上：源的第 0 行放到输出最后一行。
        let dst_start = BITMAPINFOHEADER_SIZE as usize + (image.height as usize - 1 - row) * stride;
        let src = &image.bgra[src_start..src_start + stride];
        let dst = &mut out[dst_start..dst_start + stride];
        dst.copy_from_slice(src);
        for pixel in dst.as_chunks_mut::<4>().0 {
            pixel[3] = 255;
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(width: u32, height: u32) -> ImageData {
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&[(x * 10) as u8, (y * 20) as u8, ((x + y) * 5) as u8, 255]);
            }
        }
        ImageData::new(width, height, bgra).unwrap()
    }

    #[test]
    fn roundtrip_preserves_pixels_and_orientation() {
        let image = sample(3, 2);
        let dib = bgra_to_dib(&image).unwrap();
        let back = dib_to_bgra(&dib).unwrap();
        assert_eq!(back, image, "往返必须逐像素一致（含行序）");
    }

    #[test]
    fn top_down_dib_is_accepted() {
        let image = sample(2, 2);
        let mut dib = bgra_to_dib(&image).unwrap();
        // 把高度改成正数取负：表示自上而下，同时像素不用翻转。
        let height = image.height as i32;
        dib[8..12].copy_from_slice(&(-height).to_le_bytes());
        let stride = image.width as usize * 4;
        let header = BITMAPINFOHEADER_SIZE as usize;
        for row in 0..image.height as usize {
            let src = row * stride;
            let dst = header + row * stride;
            dib[dst..dst + stride].copy_from_slice(&image.bgra[src..src + stride]);
        }
        let back = dib_to_bgra(&dib).unwrap();
        assert_eq!(back, image);
    }

    #[test]
    fn twenty_four_bpp_is_converted_with_padding() {
        // 宽度 3 的 24 位行有 9 字节，填充到 12 字节。
        let width = 3u32;
        let height = 2u32;
        let stride = 12usize;
        let mut dib = vec![0u8; BITMAPINFOHEADER_SIZE as usize + stride * height as usize];
        dib[0..4].copy_from_slice(&BITMAPINFOHEADER_SIZE.to_le_bytes());
        dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
        dib[8..12].copy_from_slice(&(height as i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&24u16.to_le_bytes());
        // 自下而上：输出第 0 行来自输入最后一行。
        for row in 0..height as usize {
            for column in 0..width as usize {
                let offset = BITMAPINFOHEADER_SIZE as usize + row * stride + column * 3;
                dib[offset] = 1;
                dib[offset + 1] = 2;
                dib[offset + 2] = 3;
            }
        }
        let image = dib_to_bgra(&dib).unwrap();
        assert_eq!(image.width, width);
        assert_eq!(image.height, height);
        for pixel in image.bgra.as_chunks::<4>().0 {
            assert_eq!(pixel, &[1, 2, 3, 255]);
        }
    }

    #[test]
    fn zero_alpha_is_repaired_to_opaque() {
        let image = sample(2, 2);
        let mut dib = bgra_to_dib(&image).unwrap();
        for pixel in dib[BITMAPINFOHEADER_SIZE as usize..].as_chunks_mut::<4>().0 {
            pixel[3] = 0;
        }
        let back = dib_to_bgra(&dib).unwrap();
        assert!(
            back.bgra.as_chunks::<4>().0.iter().all(|p| p[3] == 255),
            "全 0 的 alpha 必须补成不透明，否则对端看到的是全透明图片"
        );
    }

    #[test]
    fn truncated_and_oversized_dib_are_rejected() {
        let image = sample(4, 4);
        let dib = bgra_to_dib(&image).unwrap();
        assert!(dib_to_bgra(&dib[..20]).is_err(), "头都不全必须拒绝");
        assert!(
            dib_to_bgra(&dib[..dib.len() - 8]).is_err(),
            "像素数据不足必须拒绝"
        );
        let mut huge = dib.clone();
        let big = (MAX_IMAGE_DIM + 1) as i32;
        huge[4..8].copy_from_slice(&big.to_le_bytes());
        assert!(dib_to_bgra(&huge).is_err(), "超大尺寸必须拒绝");
    }

    #[test]
    fn bitfields_with_masks_decode_correctly() {
        // 照着 .NET（System.Drawing）写出来的形状造一份：
        // BITMAPINFOHEADER(40) + 三个掩码（12 字节）+ 32 位像素，compression=BI_BITFIELDS。
        let width = 2u32;
        let height = 2u32;
        let stride = (width * 4) as usize;
        let mut dib = vec![0u8; 40 + 12 + stride * height as usize];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
        dib[8..12].copy_from_slice(&(height as i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        dib[20..24].copy_from_slice(&((stride * height as usize) as u32).to_le_bytes());
        dib[40..44].copy_from_slice(&0x00FF_0000u32.to_le_bytes()); // R
        dib[44..48].copy_from_slice(&0x0000_FF00u32.to_le_bytes()); // G
        dib[48..52].copy_from_slice(&0x0000_00FFu32.to_le_bytes()); // B
                                                                    // 自下而上：先写最后一行。像素值按 XOR 组合，顺序写错了颜色立刻不对。
        let pixels: [(u8, u8, u8); 4] = [(255, 0, 0), (0, 255, 0), (0, 0, 255), (10, 20, 30)];
        for (i, (r, g, b)) in pixels.iter().enumerate() {
            let row = i / width as usize;
            let column = i % width as usize;
            let offset = 52 + (height as usize - 1 - row) * stride + column * 4;
            dib[offset] = *b;
            dib[offset + 1] = *g;
            dib[offset + 2] = *r;
            dib[offset + 3] = 0; // 没有 alpha 掩码：应当补成不透明
        }
        let image = dib_to_bgra(&dib).expect("BI_BITFIELDS 应当能解");
        assert_eq!(image.width, width);
        assert_eq!(image.height, height);
        for (i, (r, g, b)) in pixels.iter().enumerate() {
            assert_eq!(image.bgra[i * 4], *b, "B 通道");
            assert_eq!(image.bgra[i * 4 + 1], *g, "G 通道");
            assert_eq!(image.bgra[i * 4 + 2], *r, "R 通道");
            assert_eq!(
                image.bgra[i * 4 + 3],
                255,
                "没有 alpha 掩码时必须补成不透明"
            );
        }
    }

    #[test]
    fn bitfields_with_nonstandard_mask_widths_are_scaled() {
        // 5-6-5 掩码：R=0xF800 G=0x07E0 B=0x001F。用来确认不是硬编码的 8 位移位。
        let width = 1u32;
        let height = 1u32;
        let mut dib = vec![0u8; 40 + 12 + 4];
        dib[0..4].copy_from_slice(&40u32.to_le_bytes());
        dib[4..8].copy_from_slice(&(width as i32).to_le_bytes());
        dib[8..12].copy_from_slice(&(height as i32).to_le_bytes());
        dib[12..14].copy_from_slice(&1u16.to_le_bytes());
        dib[14..16].copy_from_slice(&32u16.to_le_bytes());
        dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        dib[40..44].copy_from_slice(&0x0000_F800u32.to_le_bytes());
        dib[44..48].copy_from_slice(&0x0000_07E0u32.to_le_bytes());
        dib[48..52].copy_from_slice(&0x0000_001Fu32.to_le_bytes());
        // 0xF800 | 0x0000 | 0x001F → 纯红 + 纯蓝各满位
        let value: u32 = 0xF800 | 0x001F;
        dib[52..56].copy_from_slice(&value.to_le_bytes());
        let image = dib_to_bgra(&dib).expect("5-6-5 掩码也应当能解");
        assert_eq!(image.bgra[0], 255, "B 满位");
        assert_eq!(image.bgra[1], 0, "G 为 0");
        assert_eq!(image.bgra[2], 255, "R 满位");
    }

    #[test]
    fn bitfields_truncated_masks_are_rejected() {
        let image = sample(2, 2);
        let mut dib = bgra_to_dib(&image).unwrap();
        dib[16..20].copy_from_slice(&BI_BITFIELDS.to_le_bytes());
        // 只留下 40 字节头：掩码不存在，必须报错而不是越界读。
        dib.truncate(40);
        assert!(dib_to_bgra(&dib).is_err());
    }

    #[test]
    fn non_bitfields_bad_depth_is_rejected() {
        let image = sample(2, 2);
        let mut dib = bgra_to_dib(&image).unwrap();
        dib[14..16].copy_from_slice(&8u16.to_le_bytes());
        assert!(dib_to_bgra(&dib).is_err(), "8 位调色板位图不支持");
    }
}
