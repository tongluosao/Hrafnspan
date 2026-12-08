//! 命名管道控制面的集成测试：真的建管道、真的连接、真的走帧。
//! 用真管道而不是内存流，因为这条路径最容易错的正是 tokio 的管道语义（连接时序、flush、读满一个帧）。
#![cfg(windows)]

use std::time::Duration;

use hrafnspan_proto::{
    pipe_name, ServiceHello, ServiceMessage, SessionStatus, StartSession, StopSession,
};
use hrafnspan_service::{accept_helper, connect_to_service, PipeError, ServiceConn};

/// 起一个服务端任务并返回它的 JoinHandle；客户端连不上时靠重试等它建好管道。
async fn wait_for_client(
    name: &str,
) -> ServiceConn<tokio::net::windows::named_pipe::NamedPipeClient> {
    for _ in 0..100 {
        if let Ok(c) = connect_to_service(name) {
            return c;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("两秒内没能连上管道 {}", name);
}

#[tokio::test]
async fn helper_handshake_roundtrips_over_a_real_pipe() {
    // 名字带进程号与线程号，避免并行测试互相撞管道名（同名管道会被 first_pipe_instance 拒绝）。
    let name = format!(
        r"\\.\pipe\hrafnspan.test.{}.{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("x")
    );

    let server = tokio::spawn({
        let name = name.clone();
        async move {
            let mut conn = accept_helper(&name, 0).await.expect("建管道");
            let hello = conn.recv().await.expect("收 Hello");
            let ServiceMessage::Hello(h) = hello else {
                panic!("第一条不是 Hello")
            };
            assert_eq!(h.session_id, 1);
            assert_eq!(h.version, "0.1.0");
            conn.send(&ServiceMessage::StartSession(StartSession::new(
                "0.0.0.0:9500",
            )))
            .await
            .expect("发 StartSession");
            let status = conn.recv().await.expect("收 Status");
            let ServiceMessage::Status(s) = status else {
                panic!("没收到 Status")
            };
            assert_eq!(s, SessionStatus::new(1, 60, 8000));
            conn.send(&ServiceMessage::StopSession(StopSession::new("测试结束")))
                .await
                .expect("发 StopSession");
            h.pid
        }
    });

    let mut client = wait_for_client(&name).await;
    client
        .send(&ServiceMessage::Hello(ServiceHello::new(1, 4242, "0.1.0")))
        .await
        .expect("发 Hello");
    let start = client.recv().await.expect("收 StartSession");
    let ServiceMessage::StartSession(s) = start else {
        panic!("第一条不是 StartSession")
    };
    assert_eq!(s.listen_addr, "0.0.0.0:9500");
    client
        .send(&ServiceMessage::Status(SessionStatus::new(1, 60, 8000)))
        .await
        .expect("发 Status");
    let stop = client.recv().await.expect("收 StopSession");
    let ServiceMessage::StopSession(s) = stop else {
        panic!("没收到 StopSession")
    };
    assert_eq!(s.reason, "测试结束");

    assert_eq!(server.await.expect("服务端任务"), 4242);
}

#[tokio::test]
async fn oversized_length_prefix_is_rejected_before_allocating() {
    use tokio::io::AsyncWriteExt;

    let name = format!(r"\\.\pipe\hrafnspan.test.big.{}", std::process::id());
    let server = tokio::spawn({
        let name = name.clone();
        async move {
            let mut conn = accept_helper(&name, 0).await.expect("建管道");
            match conn.recv().await {
                Err(PipeError::BadLength(len)) => len,
                other => panic!("应拒绝超长长度前缀，实际 {:?}", other),
            }
        }
    });

    // 服务端建管道是异步的，裸客户端也要重试；直接 open 会在 NotFound 上失败。
    let mut raw = None;
    for _ in 0..100 {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(&name) {
            Ok(c) => {
                raw = Some(c);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    let mut client = raw.expect("两秒内没能连上测试管道");
    // 只发长度前缀，不发类型与载荷：服务端必须在分配内存之前就拒绝。
    client
        .write_all(&0xFFFF_FFFFu32.to_be_bytes())
        .await
        .expect("写长度前缀");

    assert_eq!(server.await.expect("服务端任务"), 0xFFFF_FFFF);
}

#[tokio::test]
async fn pipe_name_helper_matches_expected_shape() {
    let n = pipe_name(3);
    assert!(n.contains("hrafnspan.ctl.3"));
}
