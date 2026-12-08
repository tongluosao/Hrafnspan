//! 调试用：直接读安全桌面共享内存的一帧，写成 BMP，不经过 agent/网络。
//! 用法：dump_frame <session> <nonce-hex> <out.bmp> [timeout-ms]

use std::io::Write;
use std::time::{Duration, Instant};

use hrafnspan_elevate::shm::FrameReader;

fn write_bmp(path: &str, w: u32, h: u32, stride: u32, pixels: &[u8]) -> std::io::Result<()> {
    let row = (w * 4) as usize;
    let image_size = row * h as usize;
    let mut out = Vec::with_capacity(54 + image_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + image_size) as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(image_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    for y in (0..h as usize).rev() {
        let start = y * stride as usize;
        out.extend_from_slice(&pixels[start..start + row]);
    }
    let mut f = std::fs::File::create(path)?;
    f.write_all(&out)
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        anyhow::bail!("用法：dump_frame <session> <nonce-hex> <out.bmp> [timeout-ms]");
    }
    let session: u32 = args[1].parse()?;
    let nonce = u64::from_str_radix(args[2].trim_start_matches("0x"), 16)?;
    let out = &args[3];
    let timeout_ms: u64 = args.get(4).map(|s| s.parse()).transpose()?.unwrap_or(5000);

    let mut reader = FrameReader::open(session, nonce)?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if let Some(f) = reader.next(Duration::from_millis(500)) {
            write_bmp(out, f.width, f.height, f.stride, &f.pixels)?;
            let sampled = f
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .step_by(64)
                .filter(|p| (p[0] | p[1] | p[2]) != 0)
                .count();
            println!(
                "frame_id={} {}x{} stride={} sampled_nonzero={} -> {}",
                f.frame_id, f.width, f.height, f.stride, sampled, out
            );
            return Ok(());
        }
    }
    anyhow::bail!("{} ms 内没有读到帧", timeout_ms);
}
