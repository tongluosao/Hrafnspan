//! QUIC 传输的端到端测试：真实握手、真实 datagram、真实指纹校验。

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use hrafnspan_proto::{CodecId, FrameMeta, Message, Reassembler};
use hrafnspan_tls::{TlsIdentity, SERVER_NAME};

const STEP_TIMEOUT: Duration = Duration::from_secs(15);

fn temp_dir(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!(
        "hrafnspan-quic-{name}-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default()
    ));
    p
}

fn identity(name: &str) -> TlsIdentity {
    let dir = temp_dir(name);
    let id = TlsIdentity::load_or_create(&dir).expect("生成自签证书");
    let _ = std::fs::remove_dir_all(&dir);
    id
}

fn meta() -> FrameMeta {
    FrameMeta::new(64, 48, CodecId::RawBgra, true)
}

#[tokio::test]
async fn control_stream_roundtrip_and_tofu_fingerprint() {
    let id = identity("control");
    let server = hrafnspan_quic::server_endpoint(SocketAddr::from(([127, 0, 0, 1], 0)), &id)
        .expect("建被控端端点");
    let addr = server.local_addr().expect("取本地地址");

    let server_task = tokio::spawn(async move {
        let incoming = tokio::time::timeout(STEP_TIMEOUT, server.accept())
            .await
            .expect("等待连接超时")
            .expect("端点已关闭");
        let conn = incoming.await.expect("完成 QUIC 握手");
        let mut ctrl = hrafnspan_quic::accept_control(&conn)
            .await
            .expect("接受控制流");
        let msg = ctrl.recv().await.expect("读一条消息");
        assert_eq!(msg, Message::Ping(7), "被控端应当收到 Ping(7)");
        ctrl.send(&Message::Pong(7)).await.expect("回 Pong");
        // 保持连接存活，直到控制端主动断开。
        tokio::time::sleep(Duration::from_millis(200)).await;
    });

    let endpoint = hrafnspan_quic::client_endpoint().expect("建控制端端点");
    let (cfg, recorder) = hrafnspan_quic::client_config(None).expect("控制端配置");
    let conn = tokio::time::timeout(
        STEP_TIMEOUT,
        hrafnspan_quic::connect(&endpoint, &cfg, addr, SERVER_NAME),
    )
    .await
    .expect("连接超时")
    .expect("连接失败");

    // 首次信任：指纹必须被观察到，且与被控端身份一致。
    assert_eq!(
        recorder.observed(),
        Some(id.fingerprint),
        "TOFU 记录的指纹应当等于被控端证书指纹"
    );

    let mut ctrl = hrafnspan_quic::open_control(&conn)
        .await
        .expect("打开控制流");
    ctrl.send(&Message::Ping(7)).await.expect("发送 Ping");
    let reply = tokio::time::timeout(STEP_TIMEOUT, ctrl.recv())
        .await
        .expect("等待 Pong 超时")
        .expect("读 Pong");
    assert_eq!(reply, Message::Pong(7));

    conn.close(0u32.into(), b"done");
    server_task.await.expect("被控端任务失败");
}

#[tokio::test]
async fn video_datagrams_reassemble_into_frames() {
    let id = identity("datagram");
    let server = hrafnspan_quic::server_endpoint(SocketAddr::from(([127, 0, 0, 1], 0)), &id)
        .expect("建被控端端点");
    let addr = server.local_addr().expect("取本地地址");

    // 三帧不同大小：跨度覆盖单分片、多分片。
    let payloads: Arc<Vec<Vec<u8>>> = Arc::new(vec![
        (0..100u32).map(|i| (i % 251) as u8).collect(),
        (0..3000u32).map(|i| (i % 251) as u8).collect(),
        (0..5000u32).map(|i| (i % 251) as u8).collect(),
    ]);
    let expected = Arc::clone(&payloads);

    let server_task = tokio::spawn(async move {
        let incoming = tokio::time::timeout(STEP_TIMEOUT, server.accept())
            .await
            .expect("等待连接超时")
            .expect("端点已关闭");
        let conn = incoming.await.expect("完成 QUIC 握手");
        assert!(
            hrafnspan_quic::max_datagram_size(&conn).is_some(),
            "对端必须声明支持 datagram"
        );

        let mut reasm = Reassembler::new();
        let mut got: Vec<Vec<u8>> = Vec::new();
        while got.len() < expected.len() {
            let dg = tokio::time::timeout(STEP_TIMEOUT, hrafnspan_quic::recv_datagram(&conn))
                .await
                .expect("等待 datagram 超时")
                .expect("读 datagram 失败");
            if let Some(frame) = reasm.push(&dg).expect("分片格式错误") {
                got.push(frame.payload);
            }
        }
        // 允许最后一帧之后还有零星分片，这里只比对已交付的三帧。
        assert_eq!(got.len(), expected.len());
        for (got, want) in got.iter().zip(expected.iter()) {
            assert_eq!(got, want, "重组后的载荷必须逐字节一致");
        }
    });

    let endpoint = hrafnspan_quic::client_endpoint().expect("建控制端端点");
    let (cfg, _rec) = hrafnspan_quic::client_config(None).expect("控制端配置");
    let conn = tokio::time::timeout(
        STEP_TIMEOUT,
        hrafnspan_quic::connect(&endpoint, &cfg, addr, SERVER_NAME),
    )
    .await
    .expect("连接超时")
    .expect("连接失败");

    for (i, payload) in payloads.iter().enumerate() {
        let sent = hrafnspan_quic::send_video_frame(
            &conn,
            i as u32 + 1,
            (i as u64 + 1) * 1000,
            meta(),
            payload,
            // 0 = 不发校验片，方便逐片核对分片数
            0,
        )
        .expect("发送视频帧");
        assert_eq!(
            sent,
            payload.len().div_ceil(hrafnspan_quic::FRAGMENT_PAYLOAD),
            "分片数应当等于 ceil(载荷 / 分片大小)"
        );
    }

    tokio::time::timeout(STEP_TIMEOUT, server_task)
        .await
        .expect("被控端任务超时")
        .expect("被控端断言失败");
    conn.close(0u32.into(), b"done");
}

#[tokio::test]
async fn wrong_fingerprint_is_rejected() {
    let id = identity("pin");
    let server = hrafnspan_quic::server_endpoint(SocketAddr::from(([127, 0, 0, 1], 0)), &id)
        .expect("建被控端端点");
    let addr = server.local_addr().expect("取本地地址");
    let _server_task = tokio::spawn(async move {
        if let Some(incoming) = server.accept().await {
            let _ = incoming.await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });

    let endpoint = hrafnspan_quic::client_endpoint().expect("建控制端端点");
    let mut wrong = id.fingerprint;
    wrong[0] ^= 0xFF;
    let (cfg, _rec) = hrafnspan_quic::client_config(Some(wrong)).expect("控制端配置");
    let outcome = tokio::time::timeout(
        STEP_TIMEOUT,
        hrafnspan_quic::connect(&endpoint, &cfg, addr, SERVER_NAME),
    )
    .await
    .expect("连接超时");
    assert!(outcome.is_err(), "指纹不符必须握手失败，实际却连上了");
}

#[test]
fn congestion_algorithms_are_parseable() {
    use hrafnspan_quic::Congestion;
    assert_eq!(Congestion::parse("bbr"), Some(Congestion::Bbr));
    assert_eq!(Congestion::parse(" BBR "), Some(Congestion::Bbr));
    assert_eq!(Congestion::parse("cubic"), Some(Congestion::Cubic));
    assert_eq!(Congestion::parse("reno"), Some(Congestion::Reno));
    assert_eq!(
        Congestion::parse("vegas"),
        None,
        "未知算法必须报错而不是悄悄退回默认"
    );
    assert_eq!(
        Congestion::default(),
        Congestion::Cubic,
        "库的默认值保持保守"
    );
    assert_eq!(Congestion::Bbr.as_str(), "bbr");
}

/// BBR 配置下真握手与真实 datagram 都要能通过。
#[tokio::test]
async fn bbr_handshake_and_datagrams_work() {
    use hrafnspan_quic::Congestion;

    let id = identity("bbr");
    let server = hrafnspan_quic::server_endpoint_with(
        SocketAddr::from(([127, 0, 0, 1], 0)),
        &id,
        Congestion::Bbr,
    )
    .expect("建被控端端点");
    let addr = server.local_addr().expect("取本地地址");
    let server_task = tokio::spawn(async move {
        let incoming = tokio::time::timeout(STEP_TIMEOUT, server.accept())
            .await
            .expect("等待连接超时")
            .expect("端点已关闭");
        let conn = incoming.await.expect("完成 QUIC 握手");
        let mut reasm = Reassembler::new();
        let deadline = tokio::time::Instant::now() + STEP_TIMEOUT;
        while tokio::time::Instant::now() < deadline {
            let buf = match conn.read_datagram().await {
                Ok(b) => b,
                Err(_) => break,
            };
            if let Some(frame) = reasm.push(&buf).expect("帧头合法") {
                assert_eq!(frame.payload, vec![7u8; 64 * 48 * 4], "像素应逐字节一致");
                return;
            }
        }
        panic!("没有在超时内收到完整帧");
    });

    let endpoint = hrafnspan_quic::client_endpoint().expect("建控制端端点");
    let (cfg, _rec) =
        hrafnspan_quic::client_config_with(None, Congestion::Bbr).expect("控制端配置");
    let conn = hrafnspan_quic::connect(&endpoint, &cfg, addr, SERVER_NAME)
        .await
        .expect("QUIC 握手");
    let meta = FrameMeta::new(64, 48, CodecId::RawBgra, true);
    hrafnspan_quic::send_video_frame(&conn, 1, 1_000, meta, &vec![7u8; 64 * 48 * 4], 0)
        .expect("发一帧");
    server_task.await.expect("被控端任务");
    endpoint.close(0u32.into(), b"done");
}
