//! 用真实桌面跑 DXGI 采集，打印尺寸/耗时/校验和，并可存一帧 BMP。
//! 独立于编解码与传输，用来快速判断采集这一层是否真的工作。
//! 用法：cargo run -p hrafnspan-capture --example grab_dxgi -- [帧数] [输出.bmp]

use std::time::Instant;

use hrafnspan_capture::dxgi::DxgiCapture;
use hrafnspan_capture::Capture;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let frames: usize = args.first().and_then(|s| s.parse().ok()).unwrap_or(30);
    let out = args.get(1).cloned();

    let mut cap = DxgiCapture::new(0)?;
    let (w, h) = cap.size();
    println!("后端: {} 尺寸: {w}x{h}", cap.backend());

    let mut times = Vec::with_capacity(frames);
    let mut last_checksum = 0u64;
    let mut distinct = 0;
    let mut prev: Option<Vec<u8>> = None;
    let mut keep: Option<(u32, u32, Vec<u8>)> = None;

    for i in 0..frames {
        let t0 = Instant::now();
        let frame = cap.next_frame(500)?;
        let dt = t0.elapsed().as_micros() as u64;
        let Some(f) = frame else {
            println!("第 {i} 帧超时（500ms 内没有变化）");
            continue;
        };
        times.push(dt);
        last_checksum = f.bgra.iter().map(|b| u64::from(*b)).sum::<u64>();
        if let Some(p) = &prev {
            if p.len() == f.bgra.len() && p != &f.bgra {
                distinct += 1;
            }
        }
        prev = Some(f.bgra.clone());
        if keep.is_none() {
            keep = Some((f.width, f.height, f.bgra.clone()));
        }
    }

    times.sort_unstable();
    let p50 = times.get(times.len() / 2).copied().unwrap_or(0);
    let max = times.last().copied().unwrap_or(0);
    println!(
        "有效帧 {} / {frames}，抓帧耗时 p50 {p50} us，max {max} us，内容变化帧数 {distinct}",
        times.len()
    );
    println!("末帧字节和 {last_checksum}");

    if let (Some(path), Some((w, h, px))) = (out, keep) {
        write_bmp(&path, w, h, &px)?;
        println!("已写出 {path} ({w}x{h})");
    }
    Ok(())
}

fn write_bmp(path: &str, width: u32, height: u32, bgra: &[u8]) -> std::io::Result<()> {
    let row = width as usize * 4;
    let need = row * height as usize;
    if bgra.len() < need {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "像素数据不足",
        ));
    }
    let file_size = 54 + need;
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
