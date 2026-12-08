//! 手工验收样片：造一段「起录点在 GOP 中间」的录像并封装成带 Opus 音轨的 MP4。
//!
//! 单元测试会把产物删掉，而真机验收需要一份能用 ffprobe/播放器直接看的文件：「声音比画面早」这类问题
//! 只有把两条轨时长并排看才一眼看得出（裁对了同长，差不到一帧；没裁就是差一整个 GOP）。
//!
//! 用法（仓库根目录）：cargo run -p hrafnspan-record --example mux_preroll_sample -- out.mp4
//! 默认写到 target/verify/preroll-sample.mp4。
//!
//! 产物：1280x720 视频 3.0 s（前 1 s 是起录空档，视频从第一个 IDR 才开始）+ 4.0 s 音频；
//! 封装时音轨按 pre_roll_ms 裁掉开头 1 s，所以两条轨都应当报 3 s 上下。

use std::path::PathBuf;

use hrafnspan_audio::{OpusAudioEncoder, PcmChunk, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE};
use hrafnspan_record::{export_mp4_with_opus, mp4_tracks, H264Recorder, Mp4Opus};

/// 4 字节起始码 + NAL。
fn nal(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend_from_slice(raw);
    out
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out: PathBuf = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/verify/preroll-sample.mp4"));
    let dir = out.parent().map(|p| p.to_path_buf()).unwrap_or_default();
    std::fs::create_dir_all(&dir)?;
    let raw = dir.join("preroll-sample.h264");

    // ---- 视频：1 s 空档后才是第一个 IDR，画面本身 3.0 s（91 帧 @30fps） ----
    let mut rec = H264Recorder::create(&raw, 1280, 720)?;
    let sps = nal(&[
        0x67, 0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22, 0x11, 0xa8,
    ]);
    let pps = nal(&[0x68, 0xce, 0x3c, 0x80]);
    // 起录时刻的那一帧不是关键帧：录制器会丢掉它，但要记住它的采集时刻（音画对齐用）。
    rec.write_frame(0, 0, false, &nal(&[0x41, 0x9a, 0x00, 0x11]))?;
    let mut first = sps;
    first.extend_from_slice(&pps);
    first.extend_from_slice(&nal(&[0x65, 0x88, 0x84, 0x00, 0x33]));
    rec.write_frame(1, 1_000_000, true, &first)?;
    for i in 2..=91u32 {
        let ts = 1_000_000 + u64::from(i - 1) * 33_333;
        rec.write_frame(i, ts, false, &nal(&[0x41, 0x9a, (i & 0xff) as u8, 0x11]))?;
    }
    let summary = rec.finish()?;
    let index = hrafnspan_record::read_index(&summary.index_path)?;
    println!(
        "录制：视频 {} 帧 / {} ms，起录空档 {} ms",
        summary.frames, summary.duration_ms, summary.pre_roll_ms
    );

    // ---- 音频：4.0 s（200 包 × 20 ms），其中前 1 s 在空档里 ----
    let mut enc = OpusAudioEncoder::new_with_dtx(96, false)?;
    let mut packets = Vec::with_capacity(200);
    for packet in 0..200usize {
        let mut samples = Vec::with_capacity(FRAME_SAMPLES * CHANNELS as usize);
        for i in 0..FRAME_SAMPLES {
            let n = (packet * FRAME_SAMPLES + i) as f32;
            let t = n / SAMPLE_RATE as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.3 * 32767.0) as i16;
            for _ in 0..CHANNELS {
                samples.push(s);
            }
        }
        packets.push(enc.encode(&PcmChunk::new(samples))?);
    }
    println!(
        "音频：{} 包 / {} ms（其中 {} ms 属于起录空档）",
        packets.len(),
        packets.len() * 20,
        index.pre_roll_ms
    );

    // ---- 封装：音轨会被 aligned_to 自动裁到与画面同起点 ----
    let audio = Mp4Opus::new(&packets, 2);
    let mp4 = export_mp4_with_opus(&raw, &index, &audio, &out)?;
    println!(
        "导出：{} bytes，视频样本 {}，音频样本 {}，汇总时长 {} ms",
        mp4.bytes, mp4.samples, mp4.audio_samples, mp4.duration_ms
    );
    for track in mp4_tracks(&out)? {
        println!(
            "  轨 handler={} coding={} samples={} timescale={} duration={} ({} ms)",
            String::from_utf8_lossy(&track.handler),
            String::from_utf8_lossy(&track.coding),
            track.sample_count,
            track.timescale,
            track.duration,
            track.duration_ms()
        );
    }

    // ---- A/B：--no-align 把 pre_roll_ms 抹成 0（不裁音轨）。同一条 4 s 音轨会整段留在文件里，音频比视频长 1 s，
    // 正是真机产物上「声音比画面早」的形状；用同一个 ffprobe 看两份文件，差别一眼可见。
    if std::env::args().any(|a| a == "--no-align") {
        let mut legacy = index.clone();
        legacy.pre_roll_ms = 0;
        let before = dir.join("preroll-sample-before.mp4");
        let audio = Mp4Opus::new(&packets, 2);
        let mp4 = export_mp4_with_opus(&raw, &legacy, &audio, &before)?;
        println!(
            "对照（不裁）：音频样本 {}，汇总时长 {} ms -> {}",
            mp4.audio_samples,
            mp4.duration_ms,
            before.display()
        );
        for track in mp4_tracks(&before)? {
            println!(
                "  轨 handler={} coding={} samples={} duration={} ms",
                String::from_utf8_lossy(&track.handler),
                String::from_utf8_lossy(&track.coding),
                track.sample_count,
                track.duration_ms()
            );
        }
    }
    println!("产物：{}", out.display());
    Ok(())
}
