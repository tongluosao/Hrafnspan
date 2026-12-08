//! Opus-in-MP4 端到端回读：真的用 libopus 编 3 秒正弦，封装后再解析回来。
//! 与 mp4.rs 的盒子单测分工：那边用手工字节验证 stsd/dOps/stts 形状，这里验证真包 + 真时长
//! （3 秒 = 150 包 × 960 采样 = 144000，把 20 ms 写成 21.33 ms 会在这里露馅）。

use std::path::Path;

use hrafnspan_audio::{OpusAudioEncoder, PcmChunk, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE};
use hrafnspan_record::{
    export_mp4_with_opus, mp4_tracks, H264Recorder, Mp4Opus, OPUS_FRAME_SAMPLES, OPUS_TIMESCALE,
};

/// 起录点在 GOP 中间：音轨开头那一段在画面上没有对应的画面。
/// 录制从 IDR 才开始写，音频却从「开始录制」就收了；不裁的话音轨比视频长出这段空档，播放时声音比画面早。
/// 这条测试用真 libopus 编 4 秒（200 包），只给 1 秒空档，封装后必须剩 3 秒、与视频对齐。
#[test]
fn audio_before_the_first_idr_is_trimmed_so_a_v_starts_together() {
    let dir = temp_dir("preroll");
    let raw = dir.join("mid.h264");
    let mut rec = H264Recorder::create(&raw, 640, 360).unwrap();
    let sps = nal(&[
        0x67, 0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22, 0x11, 0xa8,
    ]);
    let pps = nal(&[0x68, 0xce, 0x3c, 0x80]);
    // 首帧 0 时刻到、但不是关键帧：被丢掉，只用来标定「起录时刻」。
    rec.write_frame(0, 0, false, &nal(&[0x41, 0x9a, 0x00, 0x11]))
        .unwrap();
    // 1 秒后才等到 IDR：这 1 秒里音频一直在收包，正是要裁掉的那段。
    let mut first = sps.clone();
    first.extend_from_slice(&pps);
    first.extend_from_slice(&nal(&[0x65, 0x88, 0x84, 0x00, 0x33]));
    rec.write_frame(1, 1_000_000, true, &first).unwrap();
    // 再补 90 帧：IDR + 90 帧 = 91 帧，按 33.333 ms 算是 3.000 s 的画面。
    for i in 2..=91u32 {
        let ts = 1_000_000 + u64::from(i - 1) * 33_333;
        let payload = nal(&[0x41, 0x9a, (i & 0xff) as u8, 0x11]);
        rec.write_frame(i, ts, false, &payload).unwrap();
    }
    let summary = rec.finish().unwrap();
    assert_eq!(summary.pre_roll_ms, 1_000, "1 秒空档要进索引");
    let index = hrafnspan_record::read_index(&summary.index_path).unwrap();
    assert_eq!(index.pre_roll_ms, 1_000);

    // 4 秒音频（200 包），其中前 1 秒属于空档。
    let packets = encode_sine_packets(200);
    let audio = Mp4Opus::new(&packets, 2);
    let out = dir.join("mid-aligned.mp4");
    let mp4 = export_mp4_with_opus(&raw, &index, &audio, &out).unwrap();

    // 1) 音轨只剩 3 秒：150 包 × 960 = 144000，与 3.000 s 的画面齐平。
    assert_eq!(mp4.audio_samples, 150, "空档里的 50 包必须被裁掉");
    let tracks = mp4_tracks(&out).unwrap();
    let video = tracks.iter().find(|t| &t.handler == b"vide").unwrap();
    let soun = tracks.iter().find(|t| &t.handler == b"soun").unwrap();
    assert_eq!(soun.sample_count, 150);
    assert_eq!(soun.duration, 144_000);
    assert_eq!(soun.duration_ms(), 3_000);
    // 2) 裁完两条轨就一样长了。容许一个视频帧的余量：视频轨时长含最后一帧的显示时长（stts 末项），
    //    音频到最后一个包结束为止，两者天然差不到一帧（33 ms）；不裁则是整整 1000 ms 的差。
    let (video_ms, audio_ms) = (video.duration_ms(), soun.duration_ms());
    assert!(
        audio_ms <= video_ms && video_ms - audio_ms < 50,
        "裁完音画必须齐平（≤ 一帧）：视频 {video_ms} ms，音频 {audio_ms} ms"
    );
    // 3) 被裁掉的包真的不在文件里（不是只改了样本表的计数）。
    let data = std::fs::read(&out).unwrap();
    for (i, packet) in packets.iter().enumerate() {
        let found = data.windows(packet.len()).any(|w| w == packet.as_slice());
        if i < 50 {
            assert!(!found, "第 {i} 包属于起录空档，不该写进文件");
        } else {
            assert!(found, "第 {i} 包应当写进文件");
        }
    }
    println!(
        "preroll-align: video_ms={video_ms} audio_ms={audio_ms} audio_samples={}",
        soun.sample_count
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// 空档比整条音轨还长（音频几乎全丢）：必须报错而不是封出一条「声音早一截」的轨。
/// 手机端的处理是回退成无声视频并提示原因，所以这里只要求错误信息说清是对齐问题。
#[test]
fn audio_shorter_than_the_pre_roll_is_rejected() {
    let dir = temp_dir("preroll-short");
    let raw = dir.join("short.h264");
    let mut rec = H264Recorder::create(&raw, 320, 240).unwrap();
    rec.write_frame(0, 0, false, &nal(&[0x41, 0x9a, 0x00, 0x11]))
        .unwrap();
    let mut first = nal(&[
        0x67, 0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22, 0x11, 0xa8,
    ]);
    first.extend_from_slice(&nal(&[0x68, 0xce, 0x3c, 0x80]));
    first.extend_from_slice(&nal(&[0x65, 0x88, 0x84, 0x00, 0x33]));
    rec.write_frame(1, 2_000_000, true, &first).unwrap();
    for i in 2..=31u32 {
        let ts = 2_000_000 + u64::from(i - 1) * 33_333;
        rec.write_frame(i, ts, false, &nal(&[0x41, 0x9a, i as u8, 0x11]))
            .unwrap();
    }
    let summary = rec.finish().unwrap();
    let index = hrafnspan_record::read_index(&summary.index_path).unwrap();
    // 2 秒空档 = 100 包，而音轨只有 20 包（0.4 秒）。
    let packets = encode_sine_packets(20);
    let audio = Mp4Opus::new(&packets, 2);
    let err = export_mp4_with_opus(&raw, &index, &audio, &dir.join("bad.mp4")).unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("无法对齐"),
        "错误信息要说清是对齐问题: {text}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

/// 编 `count` 个 20 ms 的 440 Hz 正弦包（左=右，音量 0.3）。
fn encode_sine_packets(count: usize) -> Vec<Vec<u8>> {
    let mut enc = OpusAudioEncoder::new_with_dtx(96, false).unwrap();
    let mut packets = Vec::with_capacity(count);
    for packet in 0..count {
        let mut samples = Vec::with_capacity(FRAME_SAMPLES * CHANNELS as usize);
        for i in 0..FRAME_SAMPLES {
            let n = (packet * FRAME_SAMPLES + i) as f32;
            let t = n / SAMPLE_RATE as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.3 * 32767.0) as i16;
            for _ in 0..CHANNELS {
                samples.push(s);
            }
        }
        packets.push(enc.encode(&PcmChunk::new(samples)).unwrap());
    }
    packets
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "hrafnspan-opusmp4-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// 一帧 Annex-B：4 字节起始码 + 完整 NAL（含 NAL 头字节）。
fn nal(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend_from_slice(raw);
    out
}

/// 合成一段 30 fps、约 3 秒的 H.264 录制（画面内容无所谓，容器只关心样本边界）。
/// SPS 用真机产出的那组字节，这样 avcC 与宽高解析都走真实路径（否则会退回索引宽高，少测一段）。
fn record_three_seconds(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf, u32) {
    let raw = dir.join("clip.h264");
    let mut rec = H264Recorder::create(&raw, 640, 360).unwrap();
    let sps = nal(&[
        0x67, 0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22, 0x11, 0xa8,
    ]);
    let pps = nal(&[0x68, 0xce, 0x3c, 0x80]);
    let mut first = sps.clone();
    first.extend_from_slice(&pps);
    first.extend_from_slice(&nal(&[0x65, 0x88, 0x84, 0x00, 0x33]));
    rec.write_frame(0, 0, true, &first).unwrap();
    let mut frames = 1u32;
    // 90 帧 x 33333 us = 2 999 970 us ≈ 3.000 s。不能取 91 帧：那样视频轨是 3.033 s，比 3 秒的音频长出整整一帧，
    // 下面的「跨轨误差 < 1 包」必然挂。
    for i in 1..90u32 {
        let payload = nal(&[0x41, 0x9a, (i & 0xff) as u8, 0x11]);
        rec.write_frame(i, u64::from(i) * 33_333, false, &payload)
            .unwrap();
        frames += 1;
    }
    let summary = rec.finish().unwrap();
    (raw, summary.index_path, frames)
}

/// 编 3 秒 440 Hz 正弦（48 kHz 立体声，20 ms 一包 = 150 包）。
fn encode_three_seconds_of_sine() -> Vec<Vec<u8>> {
    let mut enc = OpusAudioEncoder::new_with_dtx(96, false).unwrap();
    let mut packets = Vec::with_capacity(150);
    for packet in 0..150usize {
        let mut samples = Vec::with_capacity(FRAME_SAMPLES * CHANNELS as usize);
        for i in 0..FRAME_SAMPLES {
            let n = (packet * FRAME_SAMPLES + i) as f32;
            let t = n / SAMPLE_RATE as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.3 * 32767.0) as i16;
            // 左右声道同相：单音，解码后两侧应当一致（这里只验证包能被搬运）。
            for _ in 0..CHANNELS {
                samples.push(s);
            }
        }
        packets.push(enc.encode(&PcmChunk::new(samples)).unwrap());
    }
    packets
}

#[test]
fn three_seconds_of_opus_muxes_and_reads_back_as_a_second_track() {
    let dir = temp_dir("roundtrip");
    let (raw, index, video_frames) = record_three_seconds(&dir);
    let index_data = hrafnspan_record::read_index(&index).unwrap();
    let packets = encode_three_seconds_of_sine();
    assert_eq!(packets.len(), 150);
    assert!(packets.iter().all(|p| !p.is_empty()), "不该有空的 Opus 包");

    let audio = Mp4Opus::new(&packets, 2);
    let out = dir.join("clip-opus.mp4");
    let summary = export_mp4_with_opus(&raw, &index_data, &audio, &out).unwrap();

    // 1) 两条轨都在，样本数与输入一致（视频 91 帧、音频 150 包）。
    assert_eq!(summary.samples, video_frames);
    assert_eq!(summary.audio_samples, 150);
    let bytes = std::fs::metadata(&out).unwrap().len();
    assert!(bytes > 0);

    let tracks = mp4_tracks(&out).unwrap();
    assert_eq!(tracks.len(), 2, "必须是视频 + 音频两条轨");
    let video = tracks.iter().find(|t| &t.handler == b"vide").unwrap();
    let audio = tracks.iter().find(|t| &t.handler == b"soun").unwrap();
    assert_eq!(&video.coding, b"avc1");
    assert_eq!(&audio.coding, b"Opus");
    assert_eq!(audio.timescale, OPUS_TIMESCALE, "Opus 轨必须用 48000 刻度");
    assert_eq!(audio.sample_count, 150, "每包一个样本");
    assert_eq!(audio.duration, 144_000, "150 x 960");
    assert_eq!(audio.stts_total, audio.duration);
    // 每包时长固定 960（20 ms），不是 AAC 的 1024（21.33 ms）。
    assert_eq!(audio.duration / audio.sample_count, OPUS_FRAME_SAMPLES);
    assert_eq!(audio.duration_ms(), 3_000);

    // 2) 总时长误差 < 1 个包（20 ms）：视频 91 帧按 33 ms 算是 3003 ms。
    let video_ms = video.duration_ms();
    let audio_ms = audio.duration_ms();
    assert!(
        video_ms.abs_diff(audio_ms) < 20,
        "音视频总时长差超过一个包：视频 {video_ms} ms，音频 {audio_ms} ms"
    );
    assert!(
        summary.duration_ms.abs_diff(3_000) < 20,
        "汇总时长该是 3 秒附近，实际 {} ms",
        summary.duration_ms
    );

    // 3) 文件里真的有大端 dOps 与 Opus sample entry（不是只在内存里构造过）。
    let data = std::fs::read(&out).unwrap();
    for marker in [&b"Opus"[..], &b"dOps"[..], &b"soun"[..]] {
        assert!(
            data.windows(marker.len()).any(|w| w == marker),
            "文件里缺少 {}",
            String::from_utf8_lossy(marker)
        );
    }

    // 4) 每一包都必须能在文件里找到（逐包搜索，防止 stco/stsz 偏移错位时只“看起来很长”）。
    for (i, packet) in packets.iter().enumerate() {
        assert!(
            data.windows(packet.len()).any(|w| w == packet.as_slice()),
            "第 {i} 包 Opus 数据没写进文件"
        );
    }

    println!(
        "opus-mp4: bytes={bytes} tracks={} video_samples={} audio_samples={} audio_ms={audio_ms} video_ms={video_ms}",
        tracks.len(),
        video.sample_count,
        audio.sample_count
    );
    std::fs::remove_dir_all(&dir).ok();
}
