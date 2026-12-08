//! 极简 BMP 导出，用于自动化验证画面正确性，不引入图像库依赖。

use std::path::Path;

/// 把 BGRA 自上而下像素写成 32 位 BMP（内部翻转为自下而上）。
pub fn write_bmp(path: &Path, width: u32, height: u32, bgra: &[u8]) -> std::io::Result<()> {
    let row = width as usize * 4;
    let need = row * height as usize;
    if bgra.len() < need || width == 0 || height == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "像素数据不足或尺寸为零",
        ));
    }
    let file_size = 14 + 40 + need;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(need as u32).to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&2835u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    for y in (0..height as usize).rev() {
        out.extend_from_slice(&bgra[y * row..y * row + row]);
    }
    std::fs::write(path, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_valid_header() {
        let dir = std::env::temp_dir().join("hrafnspan-client-bmp");
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("t.bmp");
        let px = vec![0x80u8; 4 * 4 * 4];
        write_bmp(&p, 4, 4, &px).unwrap();
        let data = std::fs::read(&p).unwrap();
        assert_eq!(&data[0..2], b"BM");
        assert_eq!(data.len(), 54 + 64);
        assert_eq!(
            u32::from_le_bytes([data[18], data[19], data[20], data[21]]),
            4
        );
        std::fs::remove_file(&p).ok();
    }

    #[test]
    fn rejects_short_buffer() {
        let p = std::env::temp_dir().join("nope.bmp");
        assert!(write_bmp(&p, 4, 4, &[0u8; 8]).is_err());
    }
}
