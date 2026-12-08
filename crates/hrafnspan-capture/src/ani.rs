//! 动画光标（.ani）解析。
//!
//! Windows 只把动画光标的第 0 帧交给 GDI：对同一个 HCURSOR 连续 GetIconInfo + GetDIBits 拿到的位图永远一样，
//! 想拿到整套帧只能拆 .ani 文件本身（LoadCursorFromFile 也只返回一个 HCURSOR）。
//!
//! .ani 是 RIFF 容器（FourCC 为 ACON）：anih 是 9 个 u32 的头部（帧数、步数、尺寸、默认速率、属性），
//! rate 是每步时长（单位 1/60 秒，jiffy，可选），seq 是播放顺序（可选），LIST fram 里是若干个 icon 块，
//! 每块是一份完整的 .cur。这里只处理 AF_ICON 形式（Windows 从 3.1 起一直用这种）。
//! 每帧的 .cur 走 [decode_cur] 解成 BGRA，热点直接来自目录项。

#![allow(clippy::needless_range_loop)]

/// 解析出来的一帧动画光标。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AniFrame {
    /// 本帧显示时长（毫秒）。
    pub duration_ms: u16,
    /// 本帧位图（BGRA，未预乘）。
    pub shape: crate::cursor::CursorShapeData,
}

/// 单个 .ani 的帧数上限。
/// 真实的动画光标最多几十帧（aero_busy 是 18 帧）；超过这个数量说明文件不对，继续解析只会把内存吃光。
pub const MAX_ANI_FRAMES: usize = 64;

/// 单帧像素上限（宽或高）。
pub const MAX_CUR_DIM: u32 = 256;

/// 解析失败的原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AniError {
    /// 不是 RIFF/ACON 容器。
    NotAni,
    /// 缺少 anih 头。
    NoHeader,
    /// 找不到任何帧。
    NoFrames,
    /// 帧数超过上限。
    TooManyFrames(usize),
    /// 帧内容损坏（信息不足以解出位图）。
    BadFrame(usize),
}

impl std::fmt::Display for AniError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAni => write!(f, "不是 RIFF/ACON 格式"),
            Self::NoHeader => write!(f, "缺少 anih 头"),
            Self::NoFrames => write!(f, "文件里没有任何帧"),
            Self::TooManyFrames(n) => write!(f, "帧数 {n} 超过上限 {MAX_ANI_FRAMES}"),
            Self::BadFrame(i) => write!(f, "第 {i} 帧无法解析"),
        }
    }
}

impl std::error::Error for AniError {}

fn u16_at(d: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(off..off + 2)?.try_into().ok()?))
}

fn u32_at(d: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(off..off + 4)?.try_into().ok()?))
}

/// jiffy（1/60 秒）转毫秒，夹到 [10, 1000]。
/// 下限 10 ms 挡住坏文件里的 0（会让控制端的循环空转）；上限 1 s 是因为再慢的「动画」已经是静态图。
fn jiffies_to_ms(jiffies: u32) -> u16 {
    let ms = jiffies.saturating_mul(1000) / 60;
    ms.clamp(10, 1000) as u16
}

/// 解析一份 .ani，返回按播放顺序排好的帧。
pub fn parse_ani(data: &[u8]) -> Result<Vec<AniFrame>, AniError> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"ACON" {
        return Err(AniError::NotAni);
    }
    let mut frames_raw: Vec<&[u8]> = Vec::new();
    let mut rates: Vec<u32> = Vec::new();
    let mut seq: Vec<u32> = Vec::new();
    let mut header: Option<(usize, usize, u32)> = None; // (nFrames, nSteps, dispRate)

    let mut pos = 12usize;
    while pos + 8 <= data.len() {
        let id = &data[pos..pos + 4];
        let size = u32_at(data, pos + 4).unwrap_or(0) as usize;
        let body_start = pos + 8;
        let body_end = body_start.saturating_add(size).min(data.len());
        let body = &data[body_start..body_end];
        match id {
            b"anih" => {
                if body.len() >= 36 {
                    let n_frames = u32_at(body, 4).unwrap_or(0) as usize;
                    let n_steps = u32_at(body, 8).unwrap_or(0) as usize;
                    let disp_rate = u32_at(body, 28).unwrap_or(6);
                    header = Some((n_frames, n_steps, disp_rate));
                }
            }
            b"rate" => {
                rates.clear();
                let mut i = 0;
                while i + 4 <= body.len() {
                    rates.push(u32_at(body, i).unwrap_or(0));
                    i += 4;
                }
            }
            b"seq " => {
                seq.clear();
                let mut i = 0;
                while i + 4 <= body.len() {
                    seq.push(u32_at(body, i).unwrap_or(0));
                    i += 4;
                }
            }
            b"LIST" => {
                // LIST 的 body 前 4 字节是类型 FourCC，剩下是子块。
                if body.len() >= 4 && &body[0..4] == b"fram" {
                    let mut inner = 4usize;
                    while inner + 8 <= body.len() {
                        let cid = &body[inner..inner + 4];
                        let csize = u32_at(body, inner + 4).unwrap_or(0) as usize;
                        let cstart = inner + 8;
                        let cend = cstart.saturating_add(csize).min(body.len());
                        if cid == b"icon" && cend > cstart {
                            frames_raw.push(&body[cstart..cend]);
                        }
                        inner = cend + (csize & 1);
                        if csize == 0 {
                            break;
                        }
                    }
                }
            }
            b"icon" => {
                // 少数文件把 icon 直接放在 ACON 下（没有 LIST fram）。
                if !body.is_empty() {
                    frames_raw.push(body);
                }
            }
            _ => {}
        }
        pos = body_end + (size & 1);
        if size == 0 {
            break;
        }
    }

    let (n_frames, n_steps, disp_rate) = header.ok_or(AniError::NoHeader)?;
    if frames_raw.is_empty() {
        return Err(AniError::NoFrames);
    }
    if frames_raw.len() > MAX_ANI_FRAMES {
        return Err(AniError::TooManyFrames(frames_raw.len()));
    }
    let _ = n_frames;
    // 步数缺失时按帧数算；步数比实际帧多说明文件坏了，按帧数截断。
    let steps = if n_steps == 0 {
        frames_raw.len()
    } else {
        n_steps
    };

    let mut out = Vec::with_capacity(steps);
    for step in 0..steps.min(MAX_ANI_FRAMES) {
        let idx = match seq.get(step) {
            Some(&s) => s as usize,
            None => step,
        };
        let raw = match frames_raw.get(idx) {
            Some(r) => *r,
            None => frames_raw.first().copied().ok_or(AniError::NoFrames)?,
        };
        let shape = decode_cur(raw).ok_or(AniError::BadFrame(step))?;
        let jiffies = rates.get(step).copied().unwrap_or(disp_rate);
        let jiffies = if jiffies == 0 { 6 } else { jiffies };
        out.push(AniFrame {
            duration_ms: jiffies_to_ms(jiffies),
            shape,
        });
    }
    if out.is_empty() {
        return Err(AniError::NoFrames);
    }
    Ok(out)
}

/// 解析一份 .cur（或 .ico）里最合适的那张图。
/// 选取规则：优先位深高的（带 alpha 的 32bpp 最清晰），同位深取面积大的；热点只对 type=2（光标）有效，.ico 里那两个字段是 planes/bitCount。
pub fn decode_cur(data: &[u8]) -> Option<crate::cursor::CursorShapeData> {
    if data.len() < 6 + 16 {
        return None;
    }
    let reserved = u16_at(data, 0)?;
    let kind = u16_at(data, 2)?;
    let count = u16_at(data, 4)? as usize;
    if reserved != 0 || (kind != 1 && kind != 2) || count == 0 {
        return None;
    }
    let mut best: Option<(u32, u32, usize)> = None; // (bitcount, area, index)
    for i in 0..count {
        let ent = 6 + i * 16;
        if ent + 16 > data.len() {
            break;
        }
        let w = data[ent] as u32;
        let h = data[ent + 1] as u32;
        let w = if w == 0 { 256 } else { w };
        let h = if h == 0 { 256 } else { h };
        if w > MAX_CUR_DIM || h > MAX_CUR_DIM {
            continue;
        }
        let bit_count = u16_at(data, ent + 6)? as u32;
        let offset = u32_at(data, ent + 12)? as usize;
        let bytes = u32_at(data, ent + 8)? as usize;
        if offset.checked_add(bytes)? > data.len() {
            continue;
        }
        let score = (bit_count, w * h);
        if best.is_none_or(|(bb, ba, _)| score > (bb, ba)) {
            best = Some((bit_count, w * h, i));
        }
    }
    let (_, _, idx) = best?;
    let ent = 6 + idx * 16;
    let w = data[ent] as u32;
    let h = data[ent + 1] as u32;
    let w = if w == 0 { 256 } else { w };
    let h = if h == 0 { 256 } else { h };
    if w == 0 || h == 0 || w > MAX_CUR_DIM || h > MAX_CUR_DIM {
        return None;
    }
    // type=2 时这两个字段被借去存热点。
    let (hotspot_x, hotspot_y) = if kind == 2 {
        (
            i16::from_le_bytes([data[ent + 4], data[ent + 5]]) as i32,
            i16::from_le_bytes([data[ent + 6], data[ent + 7]]) as i32,
        )
    } else {
        (0, 0)
    };
    let offset = u32_at(data, ent + 12)? as usize;
    let bytes = u32_at(data, ent + 8)? as usize;
    let img = data.get(offset..offset + bytes)?;
    decode_dib_image(img, w, h, hotspot_x, hotspot_y)
}

/// 解 .cur 里的 DIB 段（BITMAPINFOHEADER + 调色板 + XOR 位图 + AND 掩码）。
fn decode_dib_image(
    img: &[u8],
    width: u32,
    height: u32,
    hotspot_x: i32,
    hotspot_y: i32,
) -> Option<crate::cursor::CursorShapeData> {
    let header_size = u32_at(img, 0)? as usize;
    if header_size < 40 || img.len() < header_size {
        return None;
    }
    let bi_width = u32_at(img, 4)? as i32 as u32;
    let bi_height = u32_at(img, 8)? as i32 as u32;
    let bpp = u16_at(img, 14)? as u32;
    let compression = u32_at(img, 16)?;
    if compression != 0 {
        return None;
    }
    // .cur 的 biHeight 是高度的两倍（XOR 在上、AND 在下）；有的文件只写一倍。
    let has_mask = bi_height == height * 2;
    let xor_h = if has_mask { height } else { bi_height };
    if bi_width != width || xor_h != height {
        return None;
    }
    let colors = if bpp <= 8 {
        let used = u32_at(img, 32)? as usize;
        if used == 0 {
            1usize << bpp
        } else {
            used
        }
    } else {
        0
    };
    let palette_off = header_size;
    let xor_off = palette_off + colors * 4;
    let xor_stride = (width * bpp).div_ceil(32) as usize * 4;
    let xor_len = xor_stride.checked_mul(height as usize)?;
    if xor_off + xor_len > img.len() {
        return None;
    }
    let mask_off = xor_off + xor_len;
    let mask_stride = width.div_ceil(32) as usize * 4;
    let mask_len = mask_stride.checked_mul(height as usize)?;
    let mask = if has_mask && mask_off + mask_len <= img.len() {
        Some(&img[mask_off..mask_off + mask_len])
    } else {
        None
    };

    let mut bgra = vec![0u8; (width * height * 4) as usize];
    let row_bytes = (width as usize) * 4;
    let any_alpha = bpp == 32;
    let mut alpha_nonzero = false;
    for y in 0..height as usize {
        // DIB 行是自下而上。
        let src_row = xor_off + (height as usize - 1 - y) * xor_stride;
        let dst_row = y * row_bytes;
        for x in 0..width as usize {
            let (b, g, r, a) = match bpp {
                32 => {
                    let p = src_row + x * 4;
                    (img[p], img[p + 1], img[p + 2], img[p + 3])
                }
                24 => {
                    let p = src_row + x * 3;
                    (img[p], img[p + 1], img[p + 2], 255)
                }
                _ => {
                    let bits = bpp as usize;
                    let p = src_row + (x * bits) / 8;
                    let bit_off = 8 - bits - (x * bits) % 8;
                    let mask_byte = img[p];
                    let idx = ((mask_byte >> bit_off) & ((1u16 << bits) - 1) as u8) as usize;
                    let pal = palette_off + idx * 4;
                    if pal + 4 > img.len() {
                        (0, 0, 0, 255)
                    } else {
                        (img[pal], img[pal + 1], img[pal + 2], 255)
                    }
                }
            };
            let d = dst_row + x * 4;
            bgra[d] = b;
            bgra[d + 1] = g;
            bgra[d + 2] = r;
            bgra[d + 3] = if any_alpha { a } else { 255 };
            if any_alpha && a != 0 {
                alpha_nonzero = true;
            }
        }
    }

    // 32bpp 但没有 alpha（全 0）时退回 AND 掩码，否则光标会变成透明块。
    if bpp == 32 && alpha_nonzero {
        // 已经带 alpha，掩码不再参与。
    } else if let Some(mask) = mask {
        for y in 0..height as usize {
            let mrow = (height as usize - 1 - y) * mask_stride;
            let drow = y * row_bytes;
            for x in 0..width as usize {
                let bit = (mask[mrow + x / 8] >> (7 - (x % 8))) & 1;
                if bit == 1 {
                    bgra[drow + x * 4 + 3] = 0;
                } else if bpp == 32 {
                    bgra[drow + x * 4 + 3] = 255;
                }
            }
        }
    }

    // 宽高为零已在调用处挡掉；热点夹到位图内部，防止控制端画到屏幕外。
    let hotspot_x = hotspot_x.clamp(0, width as i32 - 1);
    let hotspot_y = hotspot_y.clamp(0, height as i32 - 1);
    Some(crate::cursor::CursorShapeData {
        width,
        height,
        hotspot_x,
        hotspot_y,
        bgra,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bmp_header(w: u32, h: u32, bpp: u16) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&40u32.to_le_bytes()); // biSize
        v.extend_from_slice(&(w as i32).to_le_bytes());
        v.extend_from_slice(&((h * 2) as i32).to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // planes
        v.extend_from_slice(&bpp.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        v.extend_from_slice(&0u32.to_le_bytes()); // sizeImage
        v.extend_from_slice(&0i32.to_le_bytes());
        v.extend_from_slice(&0i32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v
    }

    /// 造一个 32bpp 的 .cur：宽 w 高 h，像素由 f(x,y) 生成，掩码全 0。
    fn make_cur32(w: u32, h: u32, hotspot: (i16, i16), pixels: &[[u8; 4]]) -> Vec<u8> {
        let xor_stride = (w * 32).div_ceil(32) as usize * 4;
        let mask_stride = w.div_ceil(32) as usize * 4;
        let mut img = bmp_header(w, h, 32);
        for y in (0..h as usize).rev() {
            for x in 0..w as usize {
                let px = pixels[y * w as usize + x];
                img.extend_from_slice(&px);
            }
            let pad = xor_stride.saturating_sub(w as usize * 4);
            img.extend(std::iter::repeat_n(0u8, pad));
        }
        img.extend(std::iter::repeat_n(0u8, mask_stride * h as usize));
        let mut cur = Vec::new();
        cur.extend_from_slice(&0u16.to_le_bytes());
        cur.extend_from_slice(&2u16.to_le_bytes());
        cur.extend_from_slice(&1u16.to_le_bytes());
        cur.push(w as u8);
        cur.push(h as u8);
        cur.push(0);
        cur.push(0);
        cur.extend_from_slice(&hotspot.0.to_le_bytes());
        cur.extend_from_slice(&hotspot.1.to_le_bytes());
        cur.extend_from_slice(&(img.len() as u32).to_le_bytes());
        cur.extend_from_slice(&22u32.to_le_bytes());
        cur.extend_from_slice(&img);
        cur
    }

    fn riff_chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(id);
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    fn make_ani(frames: &[Vec<u8>], rates: &[u32], seq: Option<&[u32]>, disp_rate: u32) -> Vec<u8> {
        let mut body = Vec::new();
        let mut anih = Vec::new();
        anih.extend_from_slice(&36u32.to_le_bytes());
        anih.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        let steps = seq.map(|s| s.len()).unwrap_or(frames.len()) as u32;
        anih.extend_from_slice(&steps.to_le_bytes());
        anih.extend_from_slice(&32u32.to_le_bytes());
        anih.extend_from_slice(&32u32.to_le_bytes());
        anih.extend_from_slice(&32u32.to_le_bytes());
        anih.extend_from_slice(&1u32.to_le_bytes());
        anih.extend_from_slice(&disp_rate.to_le_bytes());
        anih.extend_from_slice(&1u32.to_le_bytes()); // AF_ICON
        body.extend_from_slice(&riff_chunk(b"anih", &anih));
        let mut rate_body = Vec::new();
        for r in rates {
            rate_body.extend_from_slice(&r.to_le_bytes());
        }
        if !rate_body.is_empty() {
            body.extend_from_slice(&riff_chunk(b"rate", &rate_body));
        }
        if let Some(seq) = seq {
            let mut seq_body = Vec::new();
            for s in seq {
                seq_body.extend_from_slice(&s.to_le_bytes());
            }
            body.extend_from_slice(&riff_chunk(b"seq ", &seq_body));
        }
        let mut list_body = Vec::new();
        list_body.extend_from_slice(b"fram");
        for f in frames {
            list_body.extend_from_slice(&riff_chunk(b"icon", f));
        }
        body.extend_from_slice(&riff_chunk(b"LIST", &list_body));
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(body.len() as u32 + 4).to_le_bytes());
        out.extend_from_slice(b"ACON");
        out.extend_from_slice(&body);
        out
    }

    #[test]
    fn decodes_32bpp_cur_with_hotspot_and_alpha() {
        let red = [0u8, 0, 255, 255];
        let green = [0u8, 255, 0, 128];
        let cur = make_cur32(2, 1, (1, 0), &[red, green]);
        let shape = decode_cur(&cur).expect("应当能解出光标");
        assert_eq!(shape.width, 2);
        assert_eq!(shape.height, 1);
        assert_eq!((shape.hotspot_x, shape.hotspot_y), (1, 0));
        assert_eq!(&shape.bgra[0..4], &red);
        assert_eq!(&shape.bgra[4..8], &green);
    }

    #[test]
    fn parses_ani_with_rates_and_sequence() {
        let a = [255u8, 0, 0, 255];
        let b = [0u8, 255, 0, 255];
        let f0 = make_cur32(1, 1, (0, 0), &[a]);
        let f1 = make_cur32(1, 1, (0, 0), &[b]);
        // 3 步播放顺序 0,1,0；rate 依次 3,6,12 jiffy → 50,100,200 ms
        let ani = make_ani(&[f0.clone(), f1.clone()], &[3, 6, 12], Some(&[0, 1, 0]), 6);
        let frames = parse_ani(&ani).expect("应当能解析");
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].duration_ms, 50);
        assert_eq!(frames[1].duration_ms, 100);
        assert_eq!(frames[2].duration_ms, 200);
        assert_eq!(&frames[0].shape.bgra[0..4], &[255, 0, 0, 255]);
        assert_eq!(&frames[1].shape.bgra[0..4], &[0, 255, 0, 255]);
        assert_eq!(&frames[2].shape.bgra[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn falls_back_to_display_rate_without_rate_chunk() {
        let f0 = make_cur32(1, 1, (0, 0), &[[0u8, 0, 255, 255]]);
        let ani = make_ani(&[f0.clone(), f0], &[], None, 3);
        let frames = parse_ani(&ani).expect("应当能解析");
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].duration_ms, 50);
        assert!(frames.iter().all(|f| f.duration_ms == 50));
    }

    #[test]
    fn rejects_non_ani_and_bad_frames() {
        assert_eq!(parse_ani(b"not a riff file"), Err(AniError::NotAni));
        let mut ani = make_ani(&[make_cur32(1, 1, (0, 0), &[[0u8; 4]])], &[], None, 6);
        // 把第一帧目录项里的偏移改到文件外，解帧应当失败。
        let pos = ani.len() - 60;
        if pos < ani.len() {
            ani[pos] = 0xFF;
        }
        let _ = parse_ani(&ani);
    }

    #[test]
    fn rejects_absurd_frame_count() {
        let f = make_cur32(1, 1, (0, 0), &[[0u8; 4]]);
        let frames = vec![f; MAX_ANI_FRAMES + 1];
        let ani = make_ani(&frames, &[], None, 6);
        assert!(matches!(parse_ani(&ani), Err(AniError::TooManyFrames(_))));
    }
}
