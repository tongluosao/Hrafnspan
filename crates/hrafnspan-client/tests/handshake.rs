//! 用进程内假被控端验证：握手、推流请求、收帧、帧号缺口统计。

use std::time::Duration;

use hrafnspan_capture::FrameData;
use hrafnspan_client::{Client, ClientConfig, ClientError, ClientEvent, TlsMode, Transport};
use hrafnspan_codec::EncoderConfig;
use hrafnspan_proto::{
    Argon2Wire, AuthChallenge, AuthResult, CodecId, HelloAck, Message, StartStream,
    PROTOCOL_VERSION,
};
use hrafnspan_transport::Listener;

#[tokio::test]
async fn late_keyframe_cannot_rewind_pixels_or_resolution() {
    let listener = Listener::bind("127.0.0.1:0").await.unwrap();
    let cfg = ClientConfig {
        connect: listener.local_addr().unwrap().to_string(),
        codec: CodecId::RawBgra,
        tls: TlsMode::Off,
        ..ClientConfig::default()
    };
    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        assert!(matches!(conn.recv().await.unwrap(), Message::Hello(_)));
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "late-idr".into(),
            session_id: 1,
            width: 16,
            height: 16,
            caps: 0,
        }))
        .await
        .unwrap();
        assert!(matches!(
            conn.recv().await.unwrap(),
            Message::StartStream(_)
        ));
        // Frame 0 is retransmitted after the new 32px mode is already live.
        // It must not be delivered again, nor rebuild the decoder to 16px.
        for (id, size, key) in [(0, 16, true), (1, 32, true), (0, 16, true), (2, 32, false)] {
            let mut encoder = hrafnspan_codec::create_encoder(
                CodecId::RawBgra,
                EncoderConfig {
                    width: size,
                    height: size,
                    fps: 30,
                    bitrate_kbps: 0,
                },
            )
            .unwrap();
            let pixels = FrameData::new(size, size, vec![id as u8; (size * size * 4) as usize]);
            let encoded = encoder.encode(&pixels, key).unwrap();
            conn.send_frame(
                &hrafnspan_proto::FrameHeader {
                    frame_id: id,
                    capture_ts_us: u64::from(id) * 33_333,
                    width: size as u16,
                    height: size as u16,
                    codec: CodecId::RawBgra,
                    flag_bits: if key {
                        hrafnspan_proto::flags::KEYFRAME
                    } else {
                        0
                    },
                    frag_index: 0,
                    frag_count: 0,
                    total_len: encoded.data.len() as u32,
                    fec_group: 0,
                },
                &encoded.data,
                64 * 1024,
            )
            .await
            .unwrap();
        }
        conn.send(&Message::Bye).await.unwrap();
    });
    let dimensions = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = dimensions.clone();
    let factory: hrafnspan_client::DecoderFactory = std::sync::Arc::new(move |cfg| {
        observed.lock().unwrap().push((cfg.width, cfg.height));
        hrafnspan_codec::create_decoder(CodecId::RawBgra, cfg)
    });
    let mut client = Client::connect_with(&cfg, Some(factory)).await.unwrap();
    let mut displayed = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), client.next_event())
            .await
            .unwrap()
            .unwrap()
        {
            ClientEvent::Frame(frame) => displayed.push((frame.bgra[0], frame.width)),
            ClientEvent::Closed => break,
            _ => {}
        }
    }
    assert_eq!(displayed, vec![(0, 16), (1, 32), (2, 32)]);
    assert_eq!(client.stats().reorder_dropped, 1);
    assert_eq!(
        *dimensions.lock().unwrap(),
        vec![(16, 16), (32, 32)],
        "display changes must retain the mobile decoder factory"
    );
    agent.await.unwrap();
}

#[tokio::test]
async fn pairing_rejection_is_distinct_from_denial_without_a_challenge() {
    for send_challenge in [true, false] {
        let listener = Listener::bind("127.0.0.1:0").await.unwrap();
        let cfg = ClientConfig {
            connect: listener.local_addr().unwrap().to_string(),
            pair_code: Some("12345678".into()),
            tls: TlsMode::Off,
            ..ClientConfig::default()
        };
        let agent = tokio::spawn(async move {
            let (mut conn, _) = listener.accept().await.unwrap();
            let Message::Hello(hello) = conn.recv().await.unwrap() else {
                panic!("期望 Hello");
            };
            if send_challenge {
                conn.send(&Message::AuthChallenge(AuthChallenge {
                    nonce: vec![1; 32],
                    device_id: vec![2; 16],
                    salt: Some(vec![3; 16]),
                    argon2: Some(Argon2Wire {
                        m_kib: 8,
                        t_cost: 1,
                        p_cost: 1,
                    }),
                }))
                .await
                .unwrap();
                let Message::AuthResponse(response) = conn.recv().await.unwrap() else {
                    panic!("期望 AuthResponse");
                };
                assert_eq!(response.client_id, hello.client_id);
            }
            conn.send(&Message::AuthResult(AuthResult::denied("拒绝")))
                .await
                .unwrap();
        });
        let result = Client::connect(&cfg).await;
        if send_challenge {
            assert!(matches!(result, Err(ClientError::PairCodeRejected(_))));
        } else {
            assert!(matches!(result, Err(ClientError::Auth(_))));
        }
        agent.await.unwrap();
    }
}

/// 假被控端：收 Hello → 回 HelloAck → 等 StartStream → 发 frames 帧 → Bye。
async fn fake_agent(listener: Listener, frames: u32, width: u32, height: u32, skip: u32) {
    let (mut conn, _) = listener.accept().await.expect("accept 失败");

    let hello = conn.recv().await.expect("收 Hello 失败");
    assert!(matches!(hello, Message::Hello(_)), "首条消息应为 Hello");

    conn.send(&Message::HelloAck(HelloAck {
        device_pubkey: Vec::new(),
        device_id: Vec::new(),
        protocol_version: PROTOCOL_VERSION,
        server_name: "fake".into(),
        device_name: "假被控端".into(),
        session_id: 7,
        width: width as u16,
        height: height as u16,
        caps: 0,
    }))
    .await
    .expect("发 HelloAck 失败");

    let start = conn.recv().await.expect("收 StartStream 失败");
    assert!(
        matches!(start, Message::StartStream(_)),
        "第二条应为 StartStream"
    );

    let cfg = EncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_kbps: 0,
    };
    let mut enc = hrafnspan_codec::create_encoder(CodecId::RawBgra, cfg).expect("建编码器");
    let mut id = 0u32;
    for i in 0..frames {
        // 人为跳过若干帧号，制造缺口
        if i == 1 {
            id += skip;
        }
        let px = vec![(i % 251) as u8; (width * height * 4) as usize];
        let frame = FrameData::new(width, height, px);
        let encoded = enc.encode(&frame, i == 0).expect("编码失败");
        let header = hrafnspan_proto::FrameHeader {
            frame_id: id,
            capture_ts_us: u64::from(i) * 1000,
            width: width as u16,
            height: height as u16,
            codec: CodecId::RawBgra,
            // 只有首帧是关键帧：每帧都标关键帧会让控制端的重排逻辑不停重置，测不出缺口。
            flag_bits: if i == 0 {
                hrafnspan_proto::flags::KEYFRAME
            } else {
                0
            },
            frag_index: 0,
            frag_count: 0,
            total_len: encoded.data.len() as u32,
            fec_group: 0,
        };
        conn.send_frame(&header, &encoded.data, 64 * 1024)
            .await
            .expect("发帧失败");
        id += 1;
    }
    // 留出重排窗口：控制端要在"等补发"和"撤销会话"之间做选择，
    // 立刻 Bye 会让还在排队的帧跟着会话一起结束（真实场景不会这样）。
    tokio::time::sleep(Duration::from_millis(150)).await;
    conn.send(&Message::Bye).await.ok();
}

#[tokio::test]
async fn handshake_stream_and_stats() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    let agent = tokio::spawn(fake_agent(listener, 5, 64, 32, 2));

    let cfg = ClientConfig {
        session_broker: false,
        session_selector: None,
        connect: addr.to_string(),
        codec: CodecId::RawBgra,
        fps: 30,
        max_kbps: 0,
        client_name: "test".into(),
        pair_code: None,
        identity_path: None,
        clipboard: true,
        voice: false,
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        pin_dir: None,
        trusted_peer: None,
        relay: None,
        relay_fallback: None,
        crash_reports: true,
        cc: hrafnspan_client::Congestion::default(),
        punch: None,
        punch_dev: None,
        punch_only: false,
        simulate_datagram_loss: 0,
        recv_dir: None,
        decoder: hrafnspan_codec::DecoderBackend::Auto,
        // 阶段回调只有 UI 用得上；测试不需要，但字段必须显式给出。
        state_hook: None,
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    assert_eq!(client.peer_session_id(), 7);

    let mut frames = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout_at(deadline, client.next_event())
            .await
            .expect("超时")
            .expect("事件失败");
        match ev {
            ClientEvent::Frame(f) => {
                assert_eq!(f.width, 64);
                assert_eq!(f.height, 32);
                assert_eq!(f.bgra.len(), 64 * 32 * 4);
                frames += 1;
                if frames == 5 {
                    break;
                }
            }
            ClientEvent::Closed => break,
            _ => {}
        }
    }
    agent.await.expect("假被控端失败");

    let snap = client.stats();
    assert_eq!(snap.frames, 5, "收到 5 帧");
    assert_eq!(snap.gaps, 2, "跳号 2 帧应被统计到");
    assert_eq!(snap.decode_errors, 0);
    client.shutdown().await;
}

/// 被控端在推流中插入一条通告：控制端必须把它当成独立事件交付，
/// 而不是当成错误或静默丢弃（锁屏提示就靠这条路径）。
#[tokio::test]
async fn notice_is_delivered_as_event() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await;
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 9,
            width: 8,
            height: 8,
            caps: 0,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await;
        conn.send(&Message::Notice(hrafnspan_proto::Notice::new(
            hrafnspan_proto::NoticeLevel::Warn,
            hrafnspan_proto::NoticeCode::CaptureUnavailable,
            "会话已锁定，画面暂停，连接保持",
        )))
        .await
        .expect("发 Notice 失败");
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        session_broker: false,
        session_selector: None,
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");

    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    match ev {
        ClientEvent::Notice(n) => {
            assert_eq!(n.code, hrafnspan_proto::NoticeCode::CaptureUnavailable);
            assert_eq!(n.level, hrafnspan_proto::NoticeLevel::Warn);
            assert!(n.text.contains("连接保持"));
        }
        other => panic!("应交付 Notice 事件，实际 {other:?}"),
    }

    let closed = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(
        matches!(closed, ClientEvent::Closed),
        "通告后连接仍应正常收尾"
    );
}

#[tokio::test]
async fn rejects_wrong_protocol_version() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await;
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION + 1,
            server_name: "old".into(),
            device_name: "旧版被控端".into(),
            session_id: 1,
            width: 8,
            height: 8,
            caps: 0,
        }))
        .await
        .ok();
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let err = match Client::connect(&cfg).await {
        Ok(_) => panic!("版本不符时必须失败"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(msg.contains("协议版本"), "错误信息应提到版本: {msg}");
}

#[tokio::test]
async fn rejects_first_message_not_ack() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await;
        conn.send(&Message::StartStream(StartStream {
            codec: CodecId::RawBgra,
            fps: 30,
            max_kbps: 0,
        }))
        .await
        .ok();
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let err = match Client::connect(&cfg).await {
        Ok(_) => panic!("首条消息不是 HelloAck 时必须失败"),
        Err(e) => e,
    };
    // v2 的握手循环里，非握手消息统一报"握手阶段收到意外消息"，
    // 关键是"没当成成功"——不锁死具体措辞，避免每次改文案都要动测试。
    assert!(
        err.to_string().contains("握手"),
        "错误信息应指明握手阶段: {err}"
    );
}

/// 剪贴板：客户端要在 Hello 里声明能力，也要把对端的 Clipboard 交付成独立事件。
#[tokio::test]
async fn clipboard_event_is_delivered() {
    use hrafnspan_proto::{ClipboardUpdate, CAP_CLIPBOARD};

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let hello = conn.recv().await.expect("收 Hello 失败");
        match hello {
            Message::Hello(h) => assert!(
                h.caps & CAP_CLIPBOARD != 0,
                "客户端默认应声明剪贴板能力，否则被控端永远不会发"
            ),
            other => panic!("首条消息应为 Hello，实际 {other:?}"),
        }
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 11,
            width: 8,
            height: 8,
            caps: CAP_CLIPBOARD,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await;
        conn.send(&Message::Clipboard(ClipboardUpdate::new(
            "来自被控端的文本",
        )))
        .await
        .expect("发 Clipboard 失败");
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    assert!(client.supports_clipboard(), "HelloAck 声明能力后应可识别");

    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    match ev {
        ClientEvent::Clipboard(u) => assert_eq!(u.text, "来自被控端的文本"),
        other => panic!("应交付 Clipboard 事件，实际 {other:?}"),
    }
    agent.await.expect("假被控端失败");
}

/// 文件传输：客户端把文件切块发出，被控端按顺序收齐后回结果。
///
/// 这里用真实 TCP 通道跑完整流程，验证的是"分块 + 收尾 + 结果回传"这条链路，
/// 而不是 hrafnspan-files 内部的落盘逻辑（那部分有自己的单测）。
#[tokio::test]
async fn file_transfer_streams_chunks_and_result() {
    use hrafnspan_proto::{FileResult, CAP_FILE_TRANSFER};
    use sha2::Digest;
    use std::sync::{Arc, Mutex};

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    // 1.5 个块：既验证满块，也验证最后一块更短
    let payload: Vec<u8> = (0..150_000u32).map(|i| (i % 253) as u8).collect();
    let received = Arc::new(Mutex::new(Vec::<u8>::new()));
    let received_in_agent = Arc::clone(&received);
    let agent_payload = payload.clone();

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await.expect("收 Hello 失败");
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 21,
            width: 8,
            height: 8,
            caps: CAP_FILE_TRANSFER,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await.expect("收 StartStream 失败");

        let mut declared = (String::new(), 0u64, 0u32);
        // 发送方应在 FileFinish 之前给出整文件摘要，接收方才能落盘前校验。
        let expected_digest: [u8; 32] = sha2::Sha256::digest(&agent_payload).into();
        let mut got_digest: Option<[u8; 32]> = None;
        loop {
            match conn.recv().await.expect("收文件消息失败") {
                Message::FileVerify(v) => {
                    assert_eq!(v.transfer_id, declared.2, "摘要必须属于同一传输");
                    got_digest = Some(v.sha256);
                }
                Message::FileStart(s) => {
                    declared = (s.name.clone(), s.size, s.transfer_id);
                    // 新增的断点续传握手：接收方必须先回起点，发送方才开始发块。
                    assert_eq!(s.sha256, expected_digest, "FileStart 必须带上整文件摘要");
                    conn.send(&Message::FileAccept(hrafnspan_proto::FileAccept::new(
                        s.transfer_id,
                        0,
                    )))
                    .await
                    .expect("发 FileAccept 失败");
                }
                Message::FileChunk(c) => {
                    assert_eq!(c.transfer_id, declared.2, "块必须属于同一传输");
                    received_in_agent.lock().unwrap().extend_from_slice(&c.data);
                }
                Message::FileFinish(f) => {
                    let got = received_in_agent.lock().unwrap().clone();
                    assert_eq!(f.transfer_id, declared.2);
                    assert_eq!(got_digest, Some(expected_digest), "摘要必须等于内容摘要");
                    let local: [u8; 32] = sha2::Sha256::digest(&got).into();
                    assert_eq!(local, expected_digest, "收到的字节必须能通过摘要校验");
                    assert_eq!(declared.0, "payload.bin", "被控端应收到原始文件名");
                    assert_eq!(got.len() as u64, declared.1, "字节数应与声明一致");
                    conn.send(&Message::FileResult(FileResult {
                        transfer_id: declared.2,
                        ok: true,
                        written: got.len() as u64,
                        error: String::new(),
                    }))
                    .await
                    .expect("发结果失败");
                    break;
                }
                other => panic!("文件传输期间收到意外消息: {other:?}"),
            }
        }
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    assert!(
        client.supports_file_transfer(),
        "HelloAck 声明能力后应可识别"
    );

    let dir = std::env::temp_dir().join(format!("hrafnspan-client-file-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("payload.bin");
    std::fs::write(&path, &payload).unwrap();

    let result = tokio::time::timeout(Duration::from_secs(20), client.send_file(&path))
        .await
        .expect("发送超时")
        .expect("发送失败");
    assert!(result.ok, "对端应报告成功");
    assert_eq!(result.written, payload.len() as u64);
    assert_eq!(
        *received.lock().unwrap(),
        payload,
        "收到的字节必须与文件一致"
    );

    agent.await.expect("假被控端失败");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 丢帧 → 控制端主动请求关键帧。
///
/// 这条路径是「花屏自愈」的核心：没有它，一次抖动之后要等编码器自然产生 IDR
/// （在低码率下可能好几秒）画面才恢复。
#[tokio::test]
async fn frame_gap_triggers_keyframe_request() {
    use hrafnspan_proto::{FrameHeader, CAP_KEYFRAME_REQUEST};

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");
    let (tx, rx) = tokio::sync::oneshot::channel::<bool>();

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await.expect("收 Hello 失败");
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 31,
            width: 16,
            height: 16,
            // 声明关键帧请求能力：控制端才允许发 21 号消息
            caps: CAP_KEYFRAME_REQUEST,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await.expect("收 StartStream 失败");
        // 会话起点会立刻来一条关键帧请求（连上就主动要 IDR，新行为）；
        // 先把它吃掉，后面才测得到"丢帧之后又请求了一次"。
        let _ = tokio::time::timeout(Duration::from_millis(150), conn.recv()).await;

        let cfg = EncoderConfig {
            width: 16,
            height: 16,
            fps: 30,
            bitrate_kbps: 0,
        };
        let mut enc = hrafnspan_codec::create_encoder(CodecId::RawBgra, cfg).expect("建编码器");
        // 先发 0 号帧，再直接发 3 号帧：中间两帧"丢了"，控制端必须察觉并请求关键帧
        let mut send_frame = async |conn: &mut hrafnspan_transport::Connection<_>, id: u32| {
            let px = vec![0x40u8; 16 * 16 * 4];
            let frame = FrameData::new(16, 16, px);
            let encoded = enc.encode(&frame, id == 0).expect("编码失败");
            let header = FrameHeader {
                frame_id: id,
                capture_ts_us: 0,
                width: 16,
                height: 16,
                codec: CodecId::RawBgra,
                flag_bits: if id == 0 {
                    hrafnspan_proto::flags::KEYFRAME
                } else {
                    0
                },
                frag_index: 0,
                frag_count: 0,
                total_len: encoded.data.len() as u32,
                fec_group: 0,
            };
            conn.send_frame(&header, &encoded.data, 64 * 1024)
                .await
                .expect("发帧失败");
        };
        send_frame(&mut conn, 0).await;
        send_frame(&mut conn, 3).await;

        // 等控制端的请求（最多 5 秒）
        let got = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match conn.recv().await {
                    Ok(Message::RequestKeyframe) => break true,
                    Ok(other) => {
                        eprintln!("忽略: {other:?}");
                        continue;
                    }
                    Err(_) => break false,
                }
            }
        })
        .await
        .unwrap_or(false);
        tx.send(got).ok();
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");

    // 收到 0 号帧：无缺口
    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Frame(_)));

    // 收到 3 号帧：缺口 2 → 置位请求
    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Frame(_)));
    assert_eq!(client.stats().gaps, 2, "缺口应被统计");

    // 再取一次事件：这次调用开头会把关键帧请求发出去
    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Closed), "Bye 应正常收尾");

    assert!(
        rx.await.expect("假被控端退出"),
        "控制端必须在丢帧后请求关键帧"
    );
    agent.await.expect("假被控端失败");
}
#[tokio::test]
async fn compressed_gap_retries_idr_and_never_decodes_deltas_across_gap() {
    use hrafnspan_proto::{FrameHeader, CAP_KEYFRAME_REQUEST};

    let listener = Listener::bind("127.0.0.1:0").await.unwrap();
    let cfg = ClientConfig {
        connect: listener.local_addr().unwrap().to_string(),
        codec: CodecId::H264AnnexB,
        transport: Transport::Tcp,
        prefer_quic: false,
        tls: TlsMode::Off,
        ..ClientConfig::default()
    };
    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.unwrap();
        assert!(matches!(conn.recv().await.unwrap(), Message::Hello(_)));
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "gap-test".into(),
            session_id: 33,
            width: 16,
            height: 16,
            caps: CAP_KEYFRAME_REQUEST,
        }))
        .await
        .unwrap();
        let Message::StartStream(start) = conn.recv().await.unwrap() else {
            panic!("expected StartStream");
        };
        assert_eq!(start.codec, CodecId::H264AnnexB);
        assert!(matches!(
            conn.recv().await.unwrap(),
            Message::RequestKeyframe
        ));

        // Raw pixels stand in for decoder output, with H.264 frame sequencing.
        let mut encoder = hrafnspan_codec::create_encoder(
            CodecId::RawBgra,
            EncoderConfig {
                width: 16,
                height: 16,
                fps: 30,
                bitrate_kbps: 0,
            },
        )
        .unwrap();
        let mut send = async |conn: &mut hrafnspan_transport::Connection<_>, id: u32, key| {
            let pixels = FrameData::new(16, 16, vec![id as u8; 16 * 16 * 4]);
            let encoded = encoder.encode(&pixels, key).unwrap();
            let header = FrameHeader {
                frame_id: id,
                capture_ts_us: u64::from(id) * 33_333,
                width: 16,
                height: 16,
                codec: CodecId::H264AnnexB,
                flag_bits: if key {
                    hrafnspan_proto::flags::KEYFRAME
                } else {
                    0
                },
                frag_index: 0,
                frag_count: 0,
                total_len: encoded.data.len() as u32,
                fec_group: 0,
            };
            conn.send_frame(&header, &encoded.data, 4096).await.unwrap();
        };
        send(&mut conn, 0, true).await;
        send(&mut conn, 2, false).await;
        let mut requests = 0;
        while requests < 2 {
            if matches!(conn.recv().await.unwrap(), Message::RequestKeyframe) {
                requests += 1;
                if requests == 1 {
                    // Simulate losing the first recovery frame too.
                    send(&mut conn, 4, false).await;
                }
            }
        }
        send(&mut conn, 5, true).await;
        send(&mut conn, 6, false).await;
        conn.send(&Message::Bye).await.unwrap();
    });

    let decoder = std::sync::Arc::new(|cfg| hrafnspan_codec::create_decoder(CodecId::RawBgra, cfg));
    let mut client = Client::connect_with(&cfg, Some(decoder)).await.unwrap();
    let mut displayed = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), client.next_event())
            .await
            .unwrap()
            .unwrap()
        {
            ClientEvent::Frame(frame) => displayed.push(frame.bgra[0]),
            ClientEvent::Closed => break,
            _ => {}
        }
    }
    assert_eq!(displayed, [0, 5, 6]);
    agent.await.unwrap();
}

/// 丢帧 → 先按帧号请补发，补不回来再退回要关键帧。
///
/// 顺序是重点：补发几帧只要几十字节，一个 IDR 可能几十 KB；
/// 但补发不一定成功（被控端历史有限），所以必须留退回路径。
#[tokio::test]
async fn frame_gap_requests_retransmit_then_keyframe() {
    use hrafnspan_proto::{FrameHeader, CAP_KEYFRAME_REQUEST, CAP_RETRANSMIT};

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");
    let (tx, rx) = tokio::sync::oneshot::channel::<(Option<Vec<u32>>, bool)>();

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await.expect("收 Hello 失败");
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 32,
            width: 16,
            height: 16,
            caps: CAP_RETRANSMIT | CAP_KEYFRAME_REQUEST,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await.expect("收 StartStream 失败");
        // 会话起点会立刻来一条关键帧请求（连上就主动要 IDR，新行为）；
        // 先把它吃掉，后面才测得到"丢帧之后又请求了一次"。
        let _ = tokio::time::timeout(Duration::from_millis(150), conn.recv()).await;

        let cfg = EncoderConfig {
            width: 16,
            height: 16,
            fps: 30,
            bitrate_kbps: 0,
        };
        let mut enc = hrafnspan_codec::create_encoder(CodecId::RawBgra, cfg).expect("建编码器");
        let mut send_frame = async |conn: &mut hrafnspan_transport::Connection<_>, id: u32| {
            let px = vec![0x40u8; 16 * 16 * 4];
            let frame = FrameData::new(16, 16, px);
            let encoded = enc.encode(&frame, false).expect("编码失败");
            let header = FrameHeader {
                frame_id: id,
                capture_ts_us: 0,
                width: 16,
                height: 16,
                codec: CodecId::RawBgra,
                flag_bits: 0,
                frag_index: 0,
                frag_count: 0,
                total_len: encoded.data.len() as u32,
                fec_group: 0,
            };
            conn.send_frame(&header, &encoded.data, 64 * 1024)
                .await
                .expect("发帧失败");
        };
        // 0 号之后直接 3 号：1、2 号"丢了"
        send_frame(&mut conn, 0).await;
        send_frame(&mut conn, 3).await;

        let mut ids: Option<Vec<u32>> = None;
        let mut keyframe_seen = false;
        let mut pushed = false;
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        while tokio::time::Instant::now() < end {
            match tokio::time::timeout(Duration::from_millis(400), conn.recv()).await {
                Ok(Ok(Message::RetransmitRequest(r))) => {
                    ids = Some(r.frame_ids);
                    // 收到补发请求就立刻推 4 号帧：被问就答，判定与关键帧请求的 500 ms 节拍无关。
                    if !pushed {
                        send_frame(&mut conn, 4).await;
                        pushed = true;
                    }
                }
                Ok(Ok(Message::RequestKeyframe)) => keyframe_seen = true,
                Ok(Ok(_)) => {}
                Ok(Err(_)) => break,
                Err(_) => {}
            }
            if ids.is_some() && keyframe_seen {
                break;
            }
        }
        tx.send((ids, keyframe_seen)).ok();
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    assert!(client.supports_retransmit(), "HelloAck 声明能力后应可识别");

    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Frame(_)));

    let ev = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Frame(_)));
    assert_eq!(client.stats().gaps, 2, "缺口应被统计");

    // 这一次调用开头会把补发请求发出去，然后阻塞等下一帧
    let ev = tokio::time::timeout(Duration::from_secs(10), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Frame(_)));

    // 补发窗口过去后仍在缺帧（假被控端没真补发）→ 退回要关键帧
    let ev = tokio::time::timeout(Duration::from_secs(10), client.next_event())
        .await
        .expect("超时")
        .expect("事件失败");
    assert!(matches!(ev, ClientEvent::Closed));

    let (ids, keyframe_seen) = rx.await.expect("假被控端退出");
    let ids = ids.expect("控制端必须先请求补发缺帧");
    assert_eq!(ids, vec![1, 2], "补发请求必须点名缺掉的帧号");
    assert!(keyframe_seen, "补发无果后必须退回请求关键帧");
    agent.await.expect("假被控端失败");
}

/// 反向推送：被控端主动把文件推给控制端，控制端落盘并回结果。
///
/// 方向反了但消息一模一样，这里验证的是控制端"接收侧"的完整流程：
/// 声明能力 → 回应 FileAccept → 收块 → 收摘要 → 落盘校验 → 回 FileResult。
#[tokio::test]
async fn agent_can_push_file_to_client() {
    use hrafnspan_proto::{FileChunk, FileFinish, FileStart, FileVerify, CAP_FILE_TRANSFER};
    use sha2::Digest;

    let dir = std::env::temp_dir().join(format!("hrafnspan-recv-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);

    let payload: Vec<u8> = (0..150_000u32).map(|i| (i % 251) as u8).collect();
    let digest: [u8; 32] = sha2::Sha256::digest(&payload).into();
    let expected = payload.clone();

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let hello = conn.recv().await.expect("收 Hello 失败");
        let Message::Hello(h) = hello else {
            panic!("首条消息应为 Hello");
        };
        // 控制端给了 --recv-dir 才会声明接收能力，否则被控端不该推。
        assert_ne!(h.caps & CAP_FILE_TRANSFER, 0, "控制端应声明文件接收能力");
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake-push".into(),
            device_name: "假被控端".into(),
            session_id: 33,
            width: 8,
            height: 8,
            caps: CAP_FILE_TRANSFER,
        }))
        .await
        .expect("发 HelloAck 失败");
        assert!(matches!(
            conn.recv().await.expect("收 StartStream 失败"),
            Message::StartStream(_)
        ));

        conn.send(&Message::FileStart(FileStart {
            transfer_id: 9,
            name: "push.bin".into(),
            size: expected.len() as u64,
            sha256: digest,
        }))
        .await
        .expect("发 FileStart 失败");
        let offset = match conn.recv().await.expect("收 FileAccept 失败") {
            Message::FileAccept(a) => {
                assert_eq!(a.transfer_id, 9);
                a.offset
            }
            other => panic!("应为 FileAccept，实际 {other:?}"),
        };
        assert_eq!(offset, 0, "新文件应从 0 开始");

        for piece in expected.chunks(hrafnspan_proto::MAX_FILE_CHUNK) {
            conn.send(&Message::FileChunk(FileChunk {
                transfer_id: 9,
                data: piece.to_vec(),
            }))
            .await
            .expect("发文件块失败");
        }
        conn.send(&Message::FileVerify(FileVerify {
            transfer_id: 9,
            sha256: digest,
        }))
        .await
        .expect("发摘要失败");
        conn.send(&Message::FileFinish(FileFinish { transfer_id: 9 }))
            .await
            .expect("发 FileFinish 失败");

        match conn.recv().await.expect("收 FileResult 失败") {
            Message::FileResult(r) => {
                assert_eq!(r.transfer_id, 9);
                assert!(r.ok, "接收端应回成功: {}", r.error);
                assert_eq!(r.written, expected.len() as u64);
            }
            other => panic!("应为 FileResult，实际 {other:?}"),
        }
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        recv_dir: Some(dir.clone()),
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout_at(deadline, client.next_event())
            .await
            .expect("超时")
            .expect("事件失败");
        match ev {
            ClientEvent::FileReceived {
                transfer_id: _,
                path,
                written,
                ok,
                error,
            } => {
                assert!(ok, "接收失败: {error}");
                assert_eq!(written, payload.len() as u64);
                // 落盘的是"目标路径"，与约定目录一致且内容逐字节相同。
                let got = std::fs::read(&path).expect("读回落盘文件失败");
                assert_eq!(got, payload);
                assert!(std::path::Path::new(&path).starts_with(&dir));
                break;
            }
            ClientEvent::Closed => panic!("会话在收到文件之前就结束了"),
            _ => {}
        }
    }
    agent.await.expect("假被控端失败");
    let _ = std::fs::remove_dir_all(&dir);
}

/// 上传不阻塞画面：发文件期间视频帧必须继续交付。
///
/// 锁的是「控制面只有一条通道」时最容易犯的错：send_file 一次发完整个文件、next_event 不被调用，帧全堵在 socket 里。
#[tokio::test]
async fn upload_keeps_frames_flowing() {
    use hrafnspan_proto::{FileResult, FrameHeader, CAP_FILE_TRANSFER};
    use std::sync::{Arc, Mutex};

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    // 2 MiB = 32 个整块，足够和帧交错很多轮。
    let payload: Vec<u8> = (0..2_000_000u32).map(|i| (i % 251) as u8).collect();
    let received = Arc::new(Mutex::new(Vec::<u8>::new()));
    let received_in_agent = Arc::clone(&received);

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await.expect("收 Hello 失败");
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 33,
            width: 16,
            height: 16,
            caps: CAP_FILE_TRANSFER,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await.expect("收 StartStream 失败");

        let cfg = EncoderConfig {
            width: 16,
            height: 16,
            fps: 30,
            bitrate_kbps: 0,
        };
        let mut enc = hrafnspan_codec::create_encoder(CodecId::RawBgra, cfg).expect("建编码器");
        let mut frame_id = 0u32;
        let mut declared = (0u32, 0u64);
        let mut verified = false;
        loop {
            match conn.recv().await.expect("收消息失败") {
                Message::FileStart(s) => {
                    declared = (s.transfer_id, s.size);
                    conn.send(&Message::FileAccept(hrafnspan_proto::FileAccept::new(
                        s.transfer_id,
                        0,
                    )))
                    .await
                    .expect("发 FileAccept 失败");
                }
                Message::FileChunk(c) => {
                    assert_eq!(c.transfer_id, declared.0);
                    received_in_agent.lock().unwrap().extend_from_slice(&c.data);

                    // 每收到一块就回一帧：这样"帧在传输进行中到达"是因果关系，
                    // 不依赖机器快慢（用定时器推帧时，快机器上文件早就发完了）。
                    let px = vec![0x33u8; 16 * 16 * 4];
                    let frame = FrameData::new(16, 16, px);
                    let encoded = enc.encode(&frame, frame_id == 0).expect("编码失败");
                    let header = FrameHeader {
                        frame_id,
                        capture_ts_us: 0,
                        width: 16,
                        height: 16,
                        codec: CodecId::RawBgra,
                        flag_bits: if frame_id == 0 {
                            hrafnspan_proto::flags::KEYFRAME
                        } else {
                            0
                        },
                        frag_index: 0,
                        frag_count: 0,
                        total_len: encoded.data.len() as u32,
                        fec_group: 0,
                    };
                    conn.send_frame(&header, &encoded.data, 64 * 1024)
                        .await
                        .expect("发帧失败");
                    frame_id += 1;
                }
                Message::FileVerify(_) => {
                    verified = true;
                }
                Message::FileFinish(_) => {
                    assert!(verified, "digest must survive cancellation before finish");
                    let got = received_in_agent.lock().unwrap().clone();
                    assert_eq!(got.len() as u64, declared.1, "字节数应与声明一致");
                    conn.send(&Message::FileResult(FileResult {
                        transfer_id: declared.0,
                        ok: true,
                        written: got.len() as u64,
                        error: String::new(),
                    }))
                    .await
                    .expect("发结果失败");
                    break;
                }
                // 摘要等其它消息与本测试无关
                _ => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");

    let dir = std::env::temp_dir().join(format!("hrafnspan-upload-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("big.bin");
    std::fs::write(&path, &payload).unwrap();

    let transfer_id = client.begin_upload(&path, "").await.expect("开始上传失败");
    assert!(client.upload_active(), "上传期间应报告进行中");

    let mut frames_during_upload = 0u32;
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            // Simulate repeated UI wakeups while both receive and upload are active.
            let Ok(event) =
                tokio::time::timeout(Duration::from_millis(10), client.next_event()).await
            else {
                continue;
            };
            match event.expect("事件失败") {
                ClientEvent::Frame(_) => frames_during_upload += 1,
                ClientEvent::FileResult(r) => {
                    assert_eq!(r.transfer_id, transfer_id);
                    break r;
                }
                ClientEvent::Closed => panic!("会话在传输完成前就结束了"),
                _ => {}
            }
        }
    })
    .await
    .expect("上传超时");

    assert!(result.ok, "对端应报告成功");
    assert_eq!(result.written, payload.len() as u64);
    assert!(!client.upload_active(), "完成后应清掉上传状态");
    // 31 块对应 31 帧；给足余量，只要证明"传输期间画面在动"即可。
    assert!(
        frames_during_upload >= 20,
        "上传期间应该持续交付视频帧，实际只收到 {frames_during_upload} 帧"
    );
    assert_eq!(
        *received.lock().unwrap(),
        payload,
        "收到的内容必须与文件一致"
    );

    agent.await.expect("假被控端失败");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn clipboard_files_and_written_paths_flow() {
    use hrafnspan_proto::{ClipboardFiles, FileWritten, CAP_CLIPBOARD_FILES, CAP_FILE_WRITTEN};

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");

    tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _ = conn.recv().await;
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 11,
            width: 8,
            height: 8,
            caps: CAP_CLIPBOARD_FILES | CAP_FILE_WRITTEN,
        }))
        .await
        .expect("发 HelloAck 失败");
        let _ = conn.recv().await;

        // 1) 控制端应该把"我剪贴板里有哪些文件"发过来。
        match tokio::time::timeout(Duration::from_secs(5), conn.recv())
            .await
            .expect("超时")
            .expect("收消息失败")
        {
            Message::ClipboardFiles(c) => {
                assert_eq!(c.paths.len(), 2);
                assert!(c.paths[0].ends_with("alpha.txt"));
            }
            other => panic!("应为 ClipboardFiles，实际 {other:?}"),
        }

        // 2) 被控端回报最终落盘路径（真实场景里这个名字可能被改过）。
        conn.send(&Message::FileWritten(FileWritten::new(
            3,
            r"C:\recv\alpha (1).txt".to_string(),
        )))
        .await
        .expect("发 FileWritten 失败");
        // 3) 再告诉控制端"被控端剪贴板里有文件了"。
        conn.send(&Message::ClipboardFiles(ClipboardFiles::new(vec![
            r"C:\remote\report.docx".to_string(),
        ])))
        .await
        .expect("发 ClipboardFiles 失败");
        conn.send(&Message::Bye).await.ok();
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    assert!(client.supports_clipboard_files());
    assert!(client.supports_file_written());

    client
        .send_clipboard_files(vec![
            r"C:\Users\me\Desktop\alpha.txt".to_string(),
            r"C:\Users\me\Desktop\beta.bin".to_string(),
        ])
        .await
        .expect("发剪贴板文件列表失败");

    // 三条事件：FileWritten、ClipboardFiles、Closed。
    let mut seen_written = None;
    let mut seen_files = None;
    for _ in 0..3 {
        match tokio::time::timeout(Duration::from_secs(5), client.next_event())
            .await
            .expect("超时")
            .expect("事件失败")
        {
            ClientEvent::FileWritten(w) => seen_written = Some(w),
            ClientEvent::ClipboardFiles(c) => seen_files = Some(c),
            ClientEvent::Closed => break,
            _ => {}
        }
    }
    let written = seen_written.expect("应收到 FileWritten 事件");
    assert_eq!(written.transfer_id, 3);
    assert!(written.path.contains("(1)"), "应保留被控端改过的名字");
    // 客户端要把路径记下来：上传方靠它把真实路径写进对端剪贴板。
    assert_eq!(client.written_path(3), Some(written.path.as_str()));
    let files = seen_files.expect("应收到 ClipboardFiles 事件");
    assert_eq!(files.paths.len(), 1);
}

/// 会话一建立就要一个关键帧：重连时被控端可能已经在推 P 帧，不主动要 IDR，
/// 控制端就得等它自然出关键帧（最长好几秒），期间画面是花的。
#[tokio::test]
async fn connect_asks_for_a_keyframe_immediately() {
    use hrafnspan_proto::CAP_KEYFRAME_REQUEST;

    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");
    let (tx, rx) = tokio::sync::oneshot::channel::<bool>();

    let agent = tokio::spawn(async move {
        let (mut conn, _) = listener.accept().await.expect("accept 失败");
        let _hello = conn.recv().await.expect("收 Hello 失败");
        conn.send(&Message::HelloAck(HelloAck {
            device_pubkey: Vec::new(),
            device_id: Vec::new(),
            protocol_version: PROTOCOL_VERSION,
            server_name: "fake".into(),
            device_name: "假被控端".into(),
            session_id: 11,
            width: 64,
            height: 32,
            caps: CAP_KEYFRAME_REQUEST,
        }))
        .await
        .expect("发 HelloAck 失败");

        let mut asked = false;
        for _ in 0..4 {
            match tokio::time::timeout(Duration::from_secs(2), conn.recv()).await {
                Ok(Ok(Message::RequestKeyframe)) => {
                    asked = true;
                    break;
                }
                // StartStream 之类的前置消息：继续等。
                Ok(Ok(_)) => continue,
                _ => break,
            }
        }
        let _ = tx.send(asked);
        let _ = conn.send(&Message::Bye).await;
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        codec: CodecId::RawBgra,
        fps: 30,
        max_kbps: 0,
        client_name: "test".into(),
        pair_code: None,
        identity_path: None,
        clipboard: false,
        voice: false,
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        pin_dir: None,
        trusted_peer: None,
        relay: None,
        relay_fallback: None,
        crash_reports: true,
        cc: hrafnspan_client::Congestion::default(),
        punch: None,
        punch_dev: None,
        simulate_datagram_loss: 0,
        punch_only: false,
        recv_dir: None,
        decoder: hrafnspan_codec::DecoderBackend::Auto,
        // 阶段回调只有 UI 用得上；测试不需要，但字段必须显式给出。
        state_hook: None,
        session_broker: false,
        session_selector: None,
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    let asked = tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("等关键帧请求超时")
        .expect("通道失败");
    assert!(asked, "会话建立后应当立刻请求关键帧");
    // 让客户端看到 Bye：否则它还会握着一个已经结束的连接。
    let _ = tokio::time::timeout(Duration::from_secs(2), client.next_event()).await;
    agent.await.expect("假被控端失败");
}

/// 传输层断了不结束会话：控制端应自己换腿重连，把画面接上。
///
/// 假被控端开两轮：第一轮发两帧后**不打招呼**直接丢连接（模拟 P2P 断流），第二轮再接上发两帧；控制端必须当「换腿」处理而不是判 Closed。
#[tokio::test]
async fn transport_error_relinks_without_closing() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取本地地址");

    let agent = tokio::spawn(async move {
        for round in 0..2u32 {
            let (mut conn, _) = listener.accept().await.expect("accept 失败");
            let hello = conn.recv().await.expect("收 Hello 失败");
            assert!(matches!(hello, Message::Hello(_)), "首条消息应为 Hello");
            conn.send(&Message::HelloAck(HelloAck {
                device_pubkey: Vec::new(),
                device_id: Vec::new(),
                protocol_version: PROTOCOL_VERSION,
                server_name: "fake".into(),
                device_name: "假被控端".into(),
                session_id: 9,
                width: 16,
                height: 16,
                // 不声明补发/关键帧能力：这条测试只看换腿，不要别的机制掺进来。
                caps: 0,
            }))
            .await
            .expect("发 HelloAck 失败");
            let start = conn.recv().await.expect("收 StartStream 失败");
            assert!(
                matches!(start, Message::StartStream(_)),
                "第二条应为 StartStream"
            );

            let cfg = EncoderConfig {
                width: 16,
                height: 16,
                fps: 30,
                bitrate_kbps: 0,
            };
            let mut enc = hrafnspan_codec::create_encoder(CodecId::RawBgra, cfg).expect("建编码器");
            for i in 0..4u32 {
                let px = vec![(round * 16 + i) as u8; 16 * 16 * 4];
                let frame = FrameData::new(16, 16, px);
                let encoded = enc.encode(&frame, i == 0).expect("编码失败");
                let header = hrafnspan_proto::FrameHeader {
                    frame_id: round * 10 + i,
                    capture_ts_us: u64::from(i) * 1000,
                    width: 16,
                    height: 16,
                    codec: CodecId::RawBgra,
                    // 每轮首帧标关键帧：控制端要靠它把首帧门控放下来。
                    flag_bits: if i == 0 {
                        hrafnspan_proto::flags::KEYFRAME
                    } else {
                        0
                    },
                    frag_index: 0,
                    frag_count: 0,
                    total_len: encoded.data.len() as u32,
                    fec_group: 0,
                };
                conn.send_frame(&header, &encoded.data, 64 * 1024)
                    .await
                    .expect("发帧失败");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            if round == 0 {
                // 第一条路"断了"：没有 Bye，直接丢连接，控制端只能靠读错误发现。
                drop(conn);
            } else {
                // A sender obtained before failover must follow the new socket.
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Message::Input(event) = conn.recv().await.unwrap() {
                            assert_eq!(
                                event,
                                hrafnspan_proto::InputEvent::MouseMove { x: 7, y: 9 }
                            );
                            break;
                        }
                    }
                })
                .await
                .expect("input sender stayed on the old transport");
            }
        }
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");
    let input_sender = client.input_sender();

    let mut frames = 0u32;
    let mut closed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    // 换腿后 frames_delivered 从 0 重计，要到第 3 帧才算回到 Streaming，
    // 所以这里要等 4（第一轮）+ 3（第二轮）= 7 帧。
    while tokio::time::Instant::now() < deadline && frames < 7 {
        match tokio::time::timeout(Duration::from_secs(15), client.next_event()).await {
            Ok(Ok(ClientEvent::Frame(_))) => frames += 1,
            Ok(Ok(ClientEvent::Closed)) => {
                closed = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("换腿过程中不应把错误抛给上层：{e}"),
            Err(_) => break,
        }
    }

    assert!(!closed, "断链换腿期间不应把会话判成 Closed");
    assert!(frames >= 7, "换腿后应继续收到新帧，实际只有 {frames} 帧");
    assert_eq!(
        client.session_stage(),
        hrafnspan_client::SessionStage::Streaming,
        "换腿成功后应回到 Streaming"
    );
    input_sender
        .send(vec![hrafnspan_proto::InputEvent::MouseMove { x: 7, y: 9 }])
        .await
        .expect("send input after failover");
    drop(client);
    agent.await.expect("假被控端失败");
}

/// 换腿前必须先跟旧对端说一声：被控端同一时刻只服务一个会话，收不到「这段会话结束了」就一直在旧会话里等，新腿只会干等配对。
///
/// 假被控端第一轮发四帧后**不主动断链**，而是等客户端的 Bye（最长 8 秒），收到才 drop 并 accept 第二轮。
#[tokio::test]
async fn failover_says_bye_before_dialing_the_new_leg() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取本地地址");
    let (bye_tx, bye_rx) = tokio::sync::oneshot::channel::<bool>();
    // 塞进 Option 才能在第一轮里 take 走：oneshot::Sender::send 会消耗自身，
    // 直接捕获进 for 循环的话编译器会认为第二轮还想用。
    let mut bye_tx = Some(bye_tx);

    let agent = tokio::spawn(async move {
        for round in 0..2u32 {
            let (mut conn, _) = listener.accept().await.expect("accept 失败");
            say_hello(&mut conn).await;
            send_raw_frames(&mut conn, round).await;
            if round == 0 {
                // 旧腿只是"没有帧"，连接本身还活着：这里专等客户端的 Bye。
                let got = wait_for_bye(&mut conn).await;
                if let Some(tx) = bye_tx.take() {
                    let _ = tx.send(got);
                }
                drop(conn);
            } else {
                // 留住第二条腿，别让测试还没读到帧就收尾。
                let _ = tokio::time::timeout(Duration::from_secs(6), conn.recv()).await;
            }
        }
    });

    let cfg = ClientConfig {
        connect: addr.to_string(),
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        prefer_quic: false,
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接失败");

    // 先正常看几帧，等它进 Streaming（健康巡检只对稳态生效）。
    let mut frames = 0u32;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline && frames < 3 {
        match tokio::time::timeout(Duration::from_secs(5), client.next_event()).await {
            Ok(Ok(ClientEvent::Frame(_))) => frames += 1,
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("首帧阶段不应报错：{e}"),
            Err(_) => break,
        }
    }
    assert!(frames >= 3, "第一轮应收到至少 3 帧，实际 {frames}");
    assert_eq!(
        client.session_stage(),
        hrafnspan_client::SessionStage::Streaming
    );

    // 制造一次 800 ms 无帧：真链路要掐网才能做到，这里直接拨时钟。
    client.force_frame_stall(Duration::from_millis(900));

    let mut total = frames;
    let mut closed = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::time::Instant::now() < deadline && total < 7 {
        match tokio::time::timeout(Duration::from_secs(12), client.next_event()).await {
            Ok(Ok(ClientEvent::Frame(_))) => total += 1,
            Ok(Ok(ClientEvent::Closed)) => {
                closed = true;
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => panic!("换腿过程中不应把错误抛给上层：{e}"),
            Err(_) => break,
        }
    }

    let got_bye = tokio::time::timeout(Duration::from_secs(5), bye_rx)
        .await
        .expect("等 Bye 记录超时")
        .expect("Bye 记录通道失败");
    assert!(
        got_bye,
        "换腿前应先给旧对端发 Bye，否则单会话的被控端不会回到 accept"
    );
    assert!(!closed, "换腿期间不应把会话判成 Closed");
    assert!(total >= 7, "换腿后应继续收到新帧，实际只有 {total} 帧");
    assert_eq!(
        client.session_stage(),
        hrafnspan_client::SessionStage::Streaming,
        "换腿成功后应回到 Streaming"
    );
    drop(client);
    agent.await.expect("假被控端失败");
}

/// 握手到 StartStream（假被控端的两轮都要走一遍）。
async fn say_hello(conn: &mut hrafnspan_transport::Connection<tokio::net::TcpStream>) {
    let hello = conn.recv().await.expect("收 Hello 失败");
    assert!(matches!(hello, Message::Hello(_)), "首条消息应为 Hello");
    conn.send(&Message::HelloAck(HelloAck {
        device_pubkey: Vec::new(),
        device_id: Vec::new(),
        protocol_version: PROTOCOL_VERSION,
        server_name: "fake".into(),
        device_name: "假被控端".into(),
        session_id: 12,
        width: 16,
        height: 16,
        // 不声明补发/关键帧/会话通告能力：这条测试只看换腿，不要别的机制掺进来。
        caps: 0,
    }))
    .await
    .expect("发 HelloAck 失败");

    let start = conn.recv().await.expect("收 StartStream 失败");
    assert!(
        matches!(start, Message::StartStream(_)),
        "第二条应为 StartStream"
    );
}

/// 发四帧原始 BGRA（首帧标关键帧），让控制端的首帧门控放下来。
async fn send_raw_frames(
    conn: &mut hrafnspan_transport::Connection<tokio::net::TcpStream>,
    round: u32,
) {
    let cfg = EncoderConfig {
        width: 16,
        height: 16,
        fps: 30,
        bitrate_kbps: 0,
    };
    let mut enc = hrafnspan_codec::create_encoder(CodecId::RawBgra, cfg).expect("建编码器");
    for i in 0..4u32 {
        let px = vec![(round * 16 + i) as u8; 16 * 16 * 4];
        let frame = FrameData::new(16, 16, px);
        let encoded = enc.encode(&frame, i == 0).expect("编码失败");
        let header = hrafnspan_proto::FrameHeader {
            frame_id: round * 10 + i,
            capture_ts_us: u64::from(i) * 1000,
            width: 16,
            height: 16,
            codec: CodecId::RawBgra,
            flag_bits: if i == 0 {
                hrafnspan_proto::flags::KEYFRAME
            } else {
                0
            },
            frag_index: 0,
            frag_count: 0,
            total_len: encoded.data.len() as u32,
            fec_group: 0,
        };
        conn.send_frame(&header, &encoded.data, 64 * 1024)
            .await
            .expect("发帧失败");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 等客户端的 Bye；顺便把中途的其它消息（Ping 等）读掉。
async fn wait_for_bye(conn: &mut hrafnspan_transport::Connection<tokio::net::TcpStream>) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(500), conn.recv()).await {
            Ok(Ok(Message::Bye)) => return true,
            Ok(Ok(_)) => continue,
            // 读错了就是连接没了：没有 Bye 也要老实说。
            Ok(Err(_)) => return false,
            Err(_) => continue,
        }
    }
    false
}
