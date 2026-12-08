//! 真机验收：以控制端身份连上安卓被控端，收帧统计缺口，再在画面中心点一下；被控端日志应出现「点击 收到 (x,y) → 换算 (X,Y) ...」，用来对账注入坐标。
//!
//! 需要真机在线，默认 ignore：
//!   HRAFNSPAN_HOST=10.87.165.24:9710 HRAFNSPAN_PAIR_CODE=12345678 \
//!   cargo test -p hrafnspan-mobile --test host_acceptance -- --ignored --nocapture

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use hrafnspan_auth::{derive_pair_key, pair_proof, Argon2Params, ClientIdentity};
use hrafnspan_proto::{
    AuthResponse, CodecId, FrameHeader, Hello, InputEvent, Message, StartStream,
    CAP_KEYFRAME_REQUEST, PROTOCOL_VERSION,
};
use hrafnspan_transport::Connection;

#[test]
#[ignore = "需要真机被控端在线"]
fn connect_receive_frames_and_click_center() {
    let addr = std::env::var("HRAFNSPAN_HOST").expect("需要 HRAFNSPAN_HOST=<ip:port>");
    let code = std::env::var("HRAFNSPAN_PAIR_CODE").expect("需要 HRAFNSPAN_PAIR_CODE=八位配对码");
    let want: usize = std::env::var("HRAFNSPAN_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("建运行时失败");
    rt.block_on(async move {
        let mut conn = Connection::connect(&addr).await.expect("连接被控端失败");
        let id = ClientIdentity::generate();
        conn.send(&Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            client_name: "验收探针".to_string(),
            caps: CAP_KEYFRAME_REQUEST,
            client_id: id.client_id().to_vec(),
            client_pubkey: id.public_key().to_vec(),
        }))
        .await
        .expect("发 Hello 失败");

        let challenge = match conn.recv().await.expect("收挑战失败") {
            Message::AuthChallenge(c) => c,
            other => panic!("期望挑战，收到 {other:?}"),
        };
        let salt = challenge.salt.clone().unwrap_or_default();
        let params = challenge
            .argon2
            .map(|a| Argon2Params {
                m_kib: a.m_kib,
                t_cost: a.t_cost,
                p_cost: a.p_cost,
            })
            .unwrap_or_default();
        let key = derive_pair_key(&code, &salt, &params).expect("配对码派生失败");
        let proof = pair_proof(
            &key,
            &challenge.nonce,
            &id.client_id(),
            &challenge.device_id,
        );
        conn.send(&Message::AuthResponse(AuthResponse {
            client_id: id.client_id().to_vec(),
            proof: proof.to_vec(),
        }))
        .await
        .expect("发鉴权响应失败");
        match conn.recv().await.expect("收鉴权结果失败") {
            Message::AuthResult(r) if !r.ok => panic!("鉴权被拒: {}", r.reason),
            Message::AuthResult(_) => {}
            other => panic!("期望鉴权结果，收到 {other:?}"),
        }
        let ack = match conn.recv().await.expect("收 HelloAck 失败") {
            Message::HelloAck(a) => a,
            other => panic!("期望 HelloAck，收到 {other:?}"),
        };
        println!(
            "握手通过：{} / {} {}x{} caps=0x{:x}",
            ack.server_name, ack.device_name, ack.width, ack.height, ack.caps
        );
        assert_eq!(
            ack.device_name, "Android 设备",
            "被控端应给出可显示的设备名"
        );

        conn.send(&Message::StartStream(StartStream {
            codec: CodecId::H264AnnexB,
            fps: 30,
            max_kbps: 8000,
        }))
        .await
        .expect("发 StartStream 失败");
        conn.send(&Message::RequestKeyframe)
            .await
            .expect("请求关键帧失败");

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut frames = BTreeSet::new();
        let mut bytes = 0usize;
        let mut frags = 0usize;
        for _ in 0..200 {
            if frames.len() >= want || Instant::now() >= deadline {
                break;
            }
            match tokio::time::timeout(Duration::from_secs(5), conn.recv()).await {
                Ok(Ok(Message::Video(v))) => {
                    let h = FrameHeader::decode(&v).expect("解帧头失败");
                    bytes += v.len() - 32;
                    frags += 1;
                    frames.insert(h.frame_id);
                }
                Ok(Ok(Message::Notice(n))) => {
                    println!("被控端通告 code={:?} text={}", n.code, n.text);
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => panic!("接收失败: {e}"),
                Err(_) => panic!("等帧超时"),
            }
        }
        let first = frames.iter().next().copied().unwrap_or(0);
        let last = frames.iter().next_back().copied().unwrap_or(0);
        let span = if frames.is_empty() {
            0
        } else {
            (last - first + 1) as usize
        };
        let gaps = span.saturating_sub(frames.len());
        println!(
            "收帧：unique={} span={} gaps={} frags={} payload_bytes={}",
            frames.len(),
            span,
            gaps,
            frags,
            bytes
        );
        assert!(
            frames.len() >= want,
            "只收到 {} 帧，少于目标 {want}",
            frames.len()
        );
        assert!(gaps <= 5, "缺口 {gaps} 过大");

        // 在画面中心点一下：按下 → 60ms → 抬起（Client 侧就是两次 Input）。
        let cx = i32::from(ack.width) / 2;
        let cy = i32::from(ack.height) / 2;
        conn.send(&Message::Input(InputEvent::MouseMove { x: cx, y: cy }))
            .await
            .expect("发鼠标移动失败");
        conn.send(&Message::Input(InputEvent::MouseButtonDown {
            button: 0,
            x: cx,
            y: cy,
        }))
        .await
        .expect("发按下失败");
        tokio::time::sleep(Duration::from_millis(60)).await;
        conn.send(&Message::Input(InputEvent::MouseButtonUp {
            button: 0,
            x: cx,
            y: cy,
        }))
        .await
        .expect("发抬起失败");
        println!(
            "已发送点击：({cx},{cy}) 虚拟显示 {}x{}",
            ack.width, ack.height
        );
        // 留一点时间给被控端写日志（注入是 8ms 轮询 + 手势异步）。
        tokio::time::sleep(Duration::from_millis(800)).await;
        let _ = conn.send(&Message::Bye).await;
    });
}
