//! 录制器的测试：不碰网络、不碰编码器，只验证"写出来的东西能不能被正确读回"。

use std::path::PathBuf;

use hrafnspan_record::{
    audio_index_path, read_index, sidecar_path, AudioRecording, H264Recorder, OpusRecorder,
    Recording,
};

/// 每个测试用独立的临时目录（并行跑测试时不能抢同一个路径）。
fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hrafnspan-record-{}-{}", std::process::id(), tag));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建临时目录失败");
    dir
}

/// 假的 H.264 访问单元：起始码 + 指定长度的填充（内容不重要，只有边界重要）。
fn fake_au(len: usize, seed: u8) -> Vec<u8> {
    let mut out = vec![0u8, 0, 0, 1, 0x65, seed];
    out.resize(len.max(6), seed);
    out
}

#[test]
fn records_frames_and_writes_a_consistent_index() {
    let dir = temp_dir("basic");
    let path = dir.join("session.h264");
    let mut rec = H264Recorder::create(&path, 1280, 720).expect("创建录制器失败");
    let mut expected = 0usize;
    for i in 0..5u8 {
        let au = fake_au(100 + usize::from(i) * 10, i);
        expected += au.len();
        rec.write_frame(u32::from(i), u64::from(i) * 33_333, i == 0, &au)
            .expect("写帧失败");
    }
    let summary = rec.finish().expect("收尾失败");
    assert_eq!(summary.frames, 5);
    assert_eq!(summary.bytes, expected as u64);
    assert_eq!(summary.keyframes, 1);
    // 五个时间戳跨四个间隔：4 × 33.333 ms ≈ 133 ms（按采集时间戳算，不按本地耗时）。
    assert_eq!(summary.duration_ms, 133);
    assert_eq!(
        std::fs::metadata(&path).expect("主文件不存在").len(),
        expected as u64
    );

    let index = read_index(&sidecar_path(&path)).expect("索引读不回来");
    assert_eq!(index.frames, 5);
    assert_eq!(index.width, 1280);
    assert!(index.segments[0].key);
    assert!(!index.segments[1].key);
    // 每帧的偏移必须严格接上前一帧，否则回放会错位。
    let mut offset = 0u64;
    for (i, seg) in index.segments.iter().enumerate() {
        assert_eq!(seg.offset, offset, "第 {i} 帧偏移不对");
        assert_eq!(seg.id, i as u32);
        offset += u64::from(seg.len);
    }
}

#[test]
fn summary_reports_bitrate_from_capture_timestamps() {
    let dir = temp_dir("bitrate");
    let path = dir.join("b.h264");
    let mut rec = H264Recorder::create(&path, 640, 360).expect("创建录制器失败");
    // 30 帧 × 3200 字节，跨 0.966 秒 → 约 795 kbps。
    for i in 0..30u32 {
        let au = fake_au(3_200, 1);
        rec.write_frame(i, u64::from(i) * 33_333, i == 0, &au)
            .expect("写帧失败");
    }
    let summary = rec.finish().expect("收尾失败");
    // 29 个间隔 × 33.333 ms ≈ 966 ms；取整误差只影响最后一位。
    assert!(
        (750..=850).contains(&summary.kbps()),
        "码率应接近 795 kbps，实际 {}",
        summary.kbps()
    );
}

#[test]
fn empty_recording_still_produces_an_index() {
    let dir = temp_dir("empty");
    let path = dir.join("empty.h264");
    let rec = H264Recorder::create(&path, 320, 240).expect("创建录制器失败");
    let summary = rec.finish().expect("收尾失败");
    assert_eq!(summary.frames, 0);
    assert_eq!(summary.duration_ms, 0);
    assert_eq!(summary.kbps(), 0);
    let index = read_index(&sidecar_path(&path)).expect("空录制也应有索引");
    assert!(index.segments.is_empty());
}

#[test]
fn truncated_file_is_rejected_by_the_index_check() {
    let dir = temp_dir("truncated");
    let path = dir.join("t.h264");
    let mut rec = H264Recorder::create(&path, 320, 240).expect("创建录制器失败");
    rec.write_frame(0, 0, true, &fake_au(64, 1))
        .expect("写帧失败");
    rec.finish().expect("收尾失败");

    // 模拟"文件被截断"：索引还在，字节数却对不上。
    let text = std::fs::read_to_string(sidecar_path(&path)).expect("读索引失败");
    let mut value: serde_json::Value = serde_json::from_str(&text).expect("解析索引失败");
    value["bytes"] = serde_json::json!(1);
    std::fs::write(sidecar_path(&path), serde_json::to_string(&value).unwrap())
        .expect("写索引失败");
    let err = read_index(&sidecar_path(&path)).expect_err("字节数不符时必须报错");
    let text = err.to_string();
    assert!(
        text.contains("索引声明"),
        "错误信息应说明字节数不符: {text}"
    );
}

#[test]
fn create_makes_missing_directories() {
    let dir = temp_dir("nested");
    let path = dir.join("a").join("b").join("deep.h264");
    let mut rec = H264Recorder::create(&path, 320, 240).expect("创建录制器失败");
    rec.write_frame(0, 0, true, &fake_au(32, 2))
        .expect("写帧失败");
    rec.finish().expect("收尾失败");
    assert!(path.exists(), "多级目录应被自动创建");
}

/// 会话中途开始录制：起录点落在 GOP 中间，录制必须等第一个关键帧，
/// 否则文件开头是引用缺失参考帧的坏帧（播放器与 record-check 都会报错）。
#[test]
fn recording_waits_for_the_first_keyframe() {
    let dir = temp_dir("mid_keyframe");
    let path = dir.join("mid.stream.h264");
    let mut rec = H264Recorder::create(&path, 640, 360).unwrap();
    // 0..2 是非关键帧（GOP 中间），3 才是 IDR。
    for i in 0..6u32 {
        let au = if i == 3 {
            fake_au(200, 9)
        } else {
            fake_au(120, (i + 1) as u8)
        };
        rec.write_frame(i, u64::from(i) * 33_333, i == 3, &au)
            .unwrap();
    }
    assert_eq!(
        rec.skipped_before_key(),
        3,
        "起录点到 IDR 之间的三帧必须丢掉"
    );
    assert_eq!(rec.frames(), 3, "IDR 与它之后的帧都要保留");
    let summary = rec.finish().unwrap();
    let index = read_index(&summary.index_path).unwrap();
    assert_eq!(index.segments[0].id, 3, "索引第一条必须是关键帧");
    assert!(index.segments[0].key);
    assert_eq!(index.bytes, summary.bytes);
}

#[test]
fn recording_opens_by_index_or_by_stream_and_seeks_to_keyframes() {
    let dir = temp_dir("playback");
    let path = dir.join("session.h264");
    let mut rec = H264Recorder::create(&path, 640, 360).expect("创建录制器失败");
    // 每 5 帧一个关键帧：起播与拖动都要能落回关键帧。
    for i in 0..20u32 {
        let au = fake_au(50 + i as usize, (i % 8) as u8);
        rec.write_frame(i, u64::from(i) * 33_333, i % 5 == 0, &au)
            .expect("写帧失败");
    }
    let summary = rec.finish().expect("收尾失败");

    // 两种入口都指向同一份录像：外壳拿到的是 .h264，命令行也常给 .json。
    let by_stream = Recording::open(&path).expect("按码流打开失败");
    let by_index = Recording::open(&sidecar_path(&path)).expect("按索引打开失败");
    assert_eq!(by_stream.index.frames, summary.frames);
    assert_eq!(by_index.index.frames, summary.frames);
    assert_eq!(by_stream.data.len(), summary.bytes as usize);

    // 帧切片必须刚好对上索引里的偏移与长度。
    let (entry, bytes) = by_stream.frame(3).expect("第 3 帧不存在");
    assert_eq!(bytes.len(), entry.len as usize);
    assert_eq!(bytes[0..4], [0, 0, 0, 1]);
    assert!(by_stream.frame(20).is_none());

    // 拖动：落在 3 帧之间要回到起始帧，起播要退到该帧之前的关键帧。
    assert_eq!(by_stream.index_for_time_us(33_333 * 3), 3);
    assert_eq!(by_stream.index_for_time_us(0), 0);
    assert_eq!(by_stream.index_for_time_us(u64::MAX), 19);
    assert_eq!(by_stream.keyframe_at_or_before(7), Some(5));
    assert_eq!(by_stream.keyframe_at_or_before(0), Some(0));
}

#[test]
fn audio_track_is_found_by_the_video_stream_name() {
    let dir = temp_dir("playback-audio");
    let video = dir.join("clip.h264");
    // 视频文件本身只提供名字：音频轨按同名规则找，这里不必真的写视频。
    std::fs::write(&video, b"not-a-real-stream").expect("写占位视频失败");
    assert!(
        AudioRecording::open_for(&video)
            .expect("查找音频轨失败")
            .is_none(),
        "没有音频文件时应当返回 None"
    );

    let audio_path = video.with_extension("opus");
    let mut rec = OpusRecorder::create(&audio_path).expect("创建音频录制器失败");
    for i in 0..7u32 {
        let payload = vec![0xABu8; 40 + i as usize];
        rec.write_packet(i, &payload).expect("写音频包失败");
    }
    let summary = rec.finish().expect("音频收尾失败");
    assert_eq!(summary.packets, 7);
    assert!(audio_index_path(&audio_path).exists());

    let track = AudioRecording::open_for(&video)
        .expect("查找音频轨失败")
        .expect("应当找到音频轨");
    assert_eq!(track.packets(), 7);
    let (entry, bytes) = track.packet(2).expect("第 2 个音频包不存在");
    assert_eq!(bytes.len(), entry.len as usize);
    assert_eq!(entry.dts_ms, 40, "dts 按包序号 × 20 ms 推进");
    assert!(track.packet(7).is_none());
}

/// 起录点到第一个关键帧之间的空档必须落进索引：封装层靠它裁掉音轨开头。
/// 录制从 IDR 才开始写，音频却从「开始录制」就在收包——这个差值就是音画对不上的全部原因。
#[test]
fn pre_roll_measures_the_wait_for_the_first_keyframe() {
    let dir = temp_dir("pre-roll");
    let path = dir.join("mid.h264");
    let mut rec = H264Recorder::create(&path, 640, 360).expect("创建录制器失败");
    // 首帧 0.2 s 到、0.7 s 一帧落在 GOP 中间（被丢掉），1.28 s 才等到 IDR。
    // 丢掉不代表没发生：它们的采集时刻就是音频已经在收包的时刻。
    rec.write_frame(0, 200_000, false, &fake_au(80, 1)).unwrap();
    rec.write_frame(1, 700_000, false, &fake_au(80, 2)).unwrap();
    rec.write_frame(2, 1_280_000, true, &fake_au(200, 3))
        .unwrap();
    rec.write_frame(3, 1_313_333, false, &fake_au(90, 4))
        .unwrap();
    // 空档 = 首个写入帧 - 首个见到的帧（1.28 s - 0.2 s）。
    // 最多少算一帧间隔（首帧到达前的几毫秒没有帧可参照），对唇音同步远小于阈值。
    assert_eq!(
        rec.pre_roll_ms(),
        1_080,
        "空档必须是首帧写入时刻 - 首帧见到时刻"
    );
    let summary = rec.finish().unwrap();
    assert_eq!(summary.pre_roll_ms, 1_080);
    let index = read_index(&summary.index_path).unwrap();
    assert_eq!(
        index.pre_roll_ms, 1_080,
        "索引里要带空档，封装层才裁得动音轨"
    );
    assert_eq!(index.segments[0].id, 2, "文件仍从关键帧开始");
}

/// 起录就撞上关键帧时空档为 0：音轨一包都不能裁（否则声音会晚于画面）。
#[test]
fn pre_roll_is_zero_when_recording_starts_on_a_keyframe() {
    let dir = temp_dir("pre-roll-zero");
    let path = dir.join("clean.h264");
    let mut rec = H264Recorder::create(&path, 640, 360).unwrap();
    for i in 0..5u32 {
        rec.write_frame(i, u64::from(i) * 33_333, i == 0, &fake_au(64, i as u8))
            .unwrap();
    }
    let summary = rec.finish().unwrap();
    assert_eq!(summary.pre_roll_ms, 0);
    assert_eq!(read_index(&summary.index_path).unwrap().pre_roll_ms, 0);
}

/// 老索引里没有 pre_roll_ms（这一项是后加的）：读回来必须是 0，即不裁音轨。
/// 反序列化失败会让所有历史录像打不开，所以这条守的是兼容性。
#[test]
fn old_index_without_pre_roll_still_reads_as_zero() {
    let dir = temp_dir("pre-roll-compat");
    let path = dir.join("old.h264");
    let mut rec = H264Recorder::create(&path, 320, 240).unwrap();
    rec.write_frame(0, 0, true, &fake_au(32, 5)).unwrap();
    let summary = rec.finish().unwrap();
    let text = std::fs::read_to_string(&summary.index_path).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(value.get("pre_roll_ms").is_some(), "新索引应当写出这一项");
    value.as_object_mut().unwrap().remove("pre_roll_ms");
    std::fs::write(&summary.index_path, serde_json::to_string(&value).unwrap()).unwrap();
    let index = read_index(&summary.index_path).expect("老索引仍应能读");
    assert_eq!(index.pre_roll_ms, 0);
}

/// 崩溃现场：录制器没 finish（进程被杀），索引不存在，只剩码流与 journal。
/// 回放不该要求用户先跑命令行修一遍——open_recovering 应当自己把索引补出来。
#[test]
fn open_recovering_rebuilds_index_from_journal_after_crash() {
    let dir = temp_dir("recover");
    let path = dir.join("session.h264");
    {
        let mut rec = H264Recorder::create(&path, 640, 360).expect("创建录制器失败");
        for i in 0..4u32 {
            let au = fake_au(64 + i as usize, i as u8);
            rec.write_frame(i, u64::from(i) * 33_333, i == 0, &au)
                .expect("写帧失败");
        }
        // 不调 finish：模拟进程被杀。Drop 会把 journal 里攒着的记录刷出去。
    }
    assert!(
        !sidecar_path(&path).exists(),
        "索引不该存在，否则测的不是恢复路径"
    );
    assert!(
        hrafnspan_record::has_journal(&path),
        "journal 应当随录制落盘"
    );

    let (rec, recovered) = Recording::open_recovering(&path).expect("恢复打开失败");
    assert!(recovered, "应当报告这次是修过之后才打开的");
    assert_eq!(rec.index.segments.len(), 4);
    assert_eq!(rec.index.width, 640);
    assert_eq!(rec.index.height, 360);
    assert!(sidecar_path(&path).exists(), "恢复应当写出索引");
    // journal 不删：repair 是只读一次现场、写索引，留着可以重复修
    // （只有正常收尾的 finish 才会删）。
    assert!(
        hrafnspan_record::has_journal(&path),
        "修复不该销毁现场：journal 留着才能重复核对"
    );

    // 第二次打开不该再报"修复过"：索引已经在，走的是普通路径。
    let (again, recovered_again) = Recording::open_recovering(&path).expect("再打开失败");
    assert!(!recovered_again);
    assert_eq!(again.index.segments.len(), 4);
}
