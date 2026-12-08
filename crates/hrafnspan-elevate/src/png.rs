//! 最小 PNG 编码（BGRA8888 → RGBA，filter 0，zlib 存储块），不引第三方 png crate。

/// PNG 签名。
const SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];

fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    table
}

fn crc32(bytes: &[u8]) -> u32 {
    let table = crc_table();
    let mut c = 0xFFFF_FFFFu32;
    for b in bytes {
        c = table[((c ^ u32::from(*b)) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

fn adler32(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in bytes.chunks(5552) {
        for x in chunk {
            a += u32::from(*x);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let crc = crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// 把 zlib 流写成「存储型 deflate」：不压缩，只加块头（证据图体积无所谓，自实现哈夫曼只会引入「图片打不开」）。
fn zlib_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + raw.len() / 65535 * 5 + 16);
    out.push(0x78); // CMF: deflate, 32K window
    out.push(0x01); // FLG: 无字典、最快压缩级别；0x7801 % 31 == 0，满足 zlib 校验
    let mut chunks = raw.chunks(65535).peekable();
    while let Some(block) = chunks.next() {
        let final_block = chunks.peek().is_none();
        out.push(if final_block { 0x01 } else { 0x00 });
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    if raw.is_empty() {
        // 空输入也要有终止块，否则解压器会一直等数据。
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    }
    out.extend_from_slice(&adler32(raw).to_be_bytes());
    out
}

/// 编码一帧。`stride` 是每行字节数，允许大于 `width * 4`（桌面复制会给对齐后的 stride）。
pub fn encode(width: u32, height: u32, stride: usize, bgra: &[u8]) -> Vec<u8> {
    let row_bytes = width as usize * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0); // filter type 0 (None)
        let start = y * stride;
        let row = &bgra[start..start + row_bytes];
        // BGRA → RGBA：PNG 的颜色类型是 6（真彩 + alpha），通道顺序与 Win32 的 BGRA 相反。
        for px in row.as_chunks::<4>().0 {
            raw.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }

    let mut out = Vec::with_capacity(raw.len() + 128);
    out.extend_from_slice(&SIGNATURE);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8 bit、RGBA、deflate、filter 0、非隔行
    chunk(&mut out, b"IHDR", &ihdr);
    chunk(&mut out, b"IDAT", &zlib_stored(&raw));
    chunk(&mut out, b"IEND", &[]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_known_value() {
        // IEND 的 CRC 是 PNG 规范里少数的常量之一：0xAE426082。
        assert_eq!(crc32(b"IEND"), 0xAE42_6082);
    }

    #[test]
    fn adler32_matches_known_value() {
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
    }

    #[test]
    fn zlib_header_is_valid() {
        let z = zlib_stored(b"hello");
        assert_eq!(&z[..2], &[0x78, 0x01]);
        assert_eq!(((u16::from(z[0]) << 8) | u16::from(z[1])) % 31, 0);
        assert_eq!(z[2], 0x01, "单块必须带 BFINAL=1");
    }

    #[test]
    fn encode_has_signature_and_ihdr() {
        let bgra = vec![0u8; 4 * 2 * 2];
        let png = encode(2, 2, 8, &bgra);
        assert_eq!(&png[..8], &SIGNATURE);
        assert_eq!(&png[12..16], b"IHDR");
        assert_eq!(u32::from_be_bytes([png[16], png[17], png[18], png[19]]), 2);
        assert_eq!(u32::from_be_bytes([png[20], png[21], png[22], png[23]]), 2);
        // 结尾必须是 IEND 块。
        assert_eq!(&png[png.len() - 8..png.len() - 4], b"IEND");
    }

    #[test]
    fn encode_swaps_bgra_to_rgba() {
        // 一个像素：B=1,G=2,R=3,A=4 → PNG 里应当是 3,2,1,4。
        let png = encode(1, 1, 4, &[1, 2, 3, 4]);
        let idat_start = png.windows(4).position(|w| w == b"IDAT").unwrap();
        let data = &png[idat_start + 4..];
        // 布局：zlib 头(2) + 块头/长度(5) + filter(1) + 像素(4)。
        assert_eq!(&data[8..12], &[3, 2, 1, 4]);
    }
}
