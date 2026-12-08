//! 连接码连接路径：候选顺序、指纹核对、过期。
//!
//! 1) 第一个候选不可达时会继续试下一个；2) 连上的指纹必须等于码里的指纹，否则立刻失败——这是连接码唯一的安全价值；
//! 3) 码过期后拒绝连接（过期判定在解析阶段就做掉）。

use std::time::Duration;

use hrafnspan_client::{Client, ClientConfig, ClientError, TlsMode, Transport};
use hrafnspan_proto::linkcode::LinkEndpoint;
use hrafnspan_proto::{HelloAck, Message, PROTOCOL_VERSION};
use hrafnspan_transport::Listener;

/// 假被控端：收 Hello → 回带指定公钥的 HelloAck → 等 StartStream → Bye。
async fn serve_once(listener: Listener, pubkey: Vec<u8>, device_id: Vec<u8>) {
    let (mut conn, _) = listener.accept().await.expect("accept 失败");
    let hello = conn.recv().await.expect("收 Hello 失败");
    assert!(matches!(hello, Message::Hello(_)), "首条消息应为 Hello");
    conn.send(&Message::HelloAck(HelloAck {
        device_pubkey: pubkey,
        device_id,
        protocol_version: PROTOCOL_VERSION,
        server_name: "fake".into(),
        device_name: "假被控端".into(),
        session_id: 7,
        width: 64,
        height: 32,
        caps: 0,
    }))
    .await
    .expect("发 HelloAck 失败");
    let _ = conn.recv().await;
    conn.send(&Message::Bye).await.ok();
}

fn cfg_for(addr: String) -> ClientConfig {
    ClientConfig {
        connect: addr,
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        ..ClientConfig::default()
    }
}

/// 一个确定连不上的地址：先绑一个端口再释放，端口大概率空闲 → 立刻拒绝连接。
async fn dead_addr() -> String {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");
    drop(listener);
    addr.to_string()
}

#[tokio::test]
async fn tries_candidates_in_order_and_verifies_fingerprint() {
    let pubkey = [7u8; 32];
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");
    let port = addr.port();
    let agent = tokio::spawn(serve_once(listener, pubkey.to_vec(), vec![1u8; 16]));

    let dead = dead_addr().await;
    let dead_port: u16 = dead.rsplit(":").next().unwrap().parse().unwrap();
    let endpoints = vec![
        LinkEndpoint::V4([127, 0, 0, 1], dead_port),
        LinkEndpoint::V4([127, 0, 0, 1], port),
    ];
    let generated = hrafnspan_linkcode::generate_with_endpoints(&pubkey, endpoints, 60)
        .expect("生成连接码失败");

    let (client, code, used_addr) =
        Client::connect_code(&cfg_for(dead), &generated.text, Duration::from_millis(800))
            .await
            .expect("第一个候选不可达时应继续试第二个");
    assert_eq!(client.peer_fingerprint(), Some(*code.fingerprint()));
    assert_eq!(used_addr, addr.to_string(), "应报告真正连上的地址");
    assert_eq!(client.peer_pubkey(), pubkey);
    assert_eq!(client.peer_device_id(), vec![1u8; 16]);
    // 显示名随握手一起过线：外壳/设备列表就靠这个 getter 拿名字。
    assert_eq!(client.peer_device_name(), "假被控端");
    drop(client);
    let _ = agent.await;
}

#[tokio::test]
async fn rejects_peer_with_wrong_identity() {
    let listener = Listener::bind("127.0.0.1:0").await.expect("监听失败");
    let addr = listener.local_addr().expect("取地址失败");
    let port = addr.port();
    // 码里记的是 A 的公钥，实际连上的是 B。
    let agent = tokio::spawn(serve_once(listener, vec![9u8; 32], vec![2u8; 16]));
    let endpoints = vec![LinkEndpoint::V4([127, 0, 0, 1], port)];
    let generated = hrafnspan_linkcode::generate_with_endpoints(&[7u8; 32], endpoints, 60)
        .expect("生成连接码失败");
    let err = match Client::connect_code(
        &cfg_for(addr.to_string()),
        &generated.text,
        Duration::from_millis(800),
    )
    .await
    {
        Ok(_) => panic!("指纹不符时不允许连上"),
        Err(e) => e,
    };
    assert!(
        matches!(err, ClientError::LinkCode(_)),
        "应报连接码错误: {err}"
    );
    assert!(
        err.to_string().contains("身份不符"),
        "错误信息应指明身份不符: {err}"
    );
    let _ = agent.await;
}

#[tokio::test]
async fn rejects_expired_code() {
    let pubkey = [7u8; 32];
    let endpoints = vec![LinkEndpoint::V4([127, 0, 0, 1], 9)];
    let generated =
        hrafnspan_linkcode::generate_with_endpoints(&pubkey, endpoints, 1).expect("生成连接码失败");
    // 直接把过期时间拨到过去：等 1 秒真过期的写法在慢机器上会抖。
    let text = generated.text.clone();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let err = match Client::connect_code(
        &cfg_for("127.0.0.1:9".to_string()),
        &text,
        Duration::from_millis(300),
    )
    .await
    {
        Ok(_) => panic!("过期码不允许连接"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("过期"),
        "错误信息应说明过期: {err}"
    );
}
