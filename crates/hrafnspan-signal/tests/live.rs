//! 对着真实的本地服务端跑一遍账号 → 设备 → 会合全流程；默认不跑（需要本地 wrangler dev）。
//! 手动执行：$env:HRAFNSPAN_SIGNAL_BASE = "http://127.0.0.1:8799"; cargo test -p hrafnspan-signal --test live -- --ignored --nocapture

use std::time::{Duration, Instant};

use hrafnspan_signal::account;
use hrafnspan_signal::{
    encode_b64, DeviceSocket, NewSession, SessionState, SignalClient, SignalError, WsEvent,
};

fn base() -> String {
    std::env::var("HRAFNSPAN_SIGNAL_BASE").unwrap_or_else(|_| "http://127.0.0.1:8799".to_string())
}

fn unique_email() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!("it-{nanos}@example.com")
}

#[test]
#[ignore = "需要本地 wrangler dev；见文件头注释"]
fn full_account_flow_against_local_server() {
    let base = base();
    let email = unique_email();
    let password = "correct horse battery staple";

    // 注册 + 登录
    let user = SignalClient::register(&base, &email, password).expect("register");
    assert_eq!(user.email, email);
    let client = SignalClient::login(&base, &email, password, None).expect("login");
    assert_eq!(client.user().id, user.id);

    // 两台设备（同账号），公钥用固定字节数组模拟
    let d1 = client
        .add_device("双端测试-发起", &[1u8; 32])
        .expect("add d1");
    let d2 = client
        .add_device("双端测试-目标", &[2u8; 32])
        .expect("add d2");
    assert!(!d1.online);
    assert_eq!(client.devices().expect("list").len(), 2);

    // 重复注册同一把公钥必须是 409 device_exists
    match client.add_device("重复", &[1u8; 32]) {
        Err(err) => assert_eq!(err.code(), "device_exists"),
        Ok(_) => panic!("重复公钥不该成功"),
    }

    // 建会话：发起方给候选 + 不透明 offer
    let created = client
        .create_session(&NewSession {
            initiator_device_id: d1.id.clone(),
            target_device_id: d2.id.clone(),
            candidates: vec!["udp:203.0.113.7:5010".to_string()],
            offer: encode_b64(b"offer-payload"),
            ttl_seconds: Some(45),
        })
        .expect("create session");
    assert_eq!(created.state, SessionState::Waiting);
    assert_eq!(
        created.offer_bytes().as_deref(),
        Some(b"offer-payload".as_slice())
    );
    assert!(created.answer_bytes().is_none(), "应答前不该返回 answer");

    // 目标设备应答
    let answered = client
        .answer_session(
            &created.id,
            &d2.id,
            &encode_b64(b"answer-payload"),
            &["udp:203.0.113.8:6010".to_string()],
        )
        .expect("answer session");
    assert_eq!(answered.state, SessionState::Answered);
    assert_eq!(
        answered.answer_bytes().as_deref(),
        Some(b"answer-payload".as_slice())
    );
    assert_eq!(answered.answer_candidates.as_deref().unwrap().len(), 1);

    // 非目标设备应答必须被拒（403 not_target）
    match client.answer_session(
        &created.id,
        &d1.id,
        &encode_b64(b"x"),
        &["udp:203.0.113.9:7000".to_string()],
    ) {
        Err(err) => assert_eq!(err.code(), "not_target"),
        Ok(_) => panic!("发起方不该能应答"),
    }

    // 关闭后载荷清空
    let closed = client.close_session(&created.id).expect("close session");
    assert_eq!(closed.state, SessionState::Closed);
    assert!(closed.offer_bytes().is_none(), "关闭后 offer 应被清空");

    // 参数校验：ttl 越界必须是 invalid_ttl
    let bad = client.create_session(&NewSession {
        initiator_device_id: d1.id.clone(),
        target_device_id: d2.id.clone(),
        candidates: vec!["udp:203.0.113.7:5010".to_string()],
        offer: encode_b64(b"o"),
        ttl_seconds: Some(0),
    });
    match bad {
        Err(SignalError::Api { code, status, .. }) => {
            assert_eq!(code, "invalid_ttl");
            assert_eq!(status, 400);
        }
        other => panic!("期望 invalid_ttl，得到 {other:?}"),
    }

    println!("端到端通过：注册/登录/建设备/建会话/应答/关闭/参数校验 全部符合 API.md");
}

/// 等到某个事件满足条件（或超时），返回它。WS 事件是异步的，测试里必须轮询。
fn wait_event<F>(socket: &DeviceSocket, limit: Duration, mut pred: F) -> Option<WsEvent>
where
    F: FnMut(&WsEvent) -> bool,
{
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        match socket.next_event(Duration::from_millis(200)) {
            Some(event) => {
                if pred(&event) {
                    return Some(event);
                }
            }
            None => continue,
        }
    }
    None
}

/// 账号模式的会合路径：登录 → 两台设备各自长连接 → 建会话 → 目标端从 WS 收到 created 并应答 → 发起方拿到 answer_candidates → 关闭。
/// 与上面的测试不同，这里走 agent/viewer 真正用的那条路（WebSocket 通知 + 候选地址拼装 + 载荷）。
#[test]
#[ignore = "需要本地 wrangler dev；见文件头注释"]
fn account_mvp_flow_with_websocket() {
    let base = base();
    let email = unique_email();
    let password = "correct horse battery staple";

    SignalClient::register(&base, &email, password).expect("register");
    let client = SignalClient::login(&base, &email, password, None).expect("login");

    // 两台设备 = 一台 agent + 一台 viewer，公钥用固定字节数组模拟真实设备密钥。
    let initiator = client
        .add_device("会合测试-控制端", &[11u8; 32])
        .expect("add initiator");
    let target = client
        .add_device("会合测试-被控端", &[12u8; 32])
        .expect("add target");

    // 两端都开长连接：账号模式就是靠它把 session 事件推给被控端。
    let initiator_socket = client.open_socket(&initiator.id).expect("initiator socket");
    let target_socket = client.open_socket(&target.id).expect("target socket");

    // 连接建立后服务端会先发 ready（可能带离线期间的积压会话）。收到 ready 才算订阅完成；
    // 订阅之前截获事件是允许的，所以这里把 session 事件也一并放过。
    for socket in [&initiator_socket, &target_socket] {
        let ready = wait_event(socket, Duration::from_secs(10), |event| {
            matches!(event, WsEvent::Ready { .. } | WsEvent::Session { .. })
        });
        assert!(ready.is_some(), "10 秒内没收到 ready 事件");
    }

    // 候选地址：拼装结果必须能被服务端接受（1..32 条、每条 1..256 字符、无控制字符）。
    let candidates = account::candidates_for(
        9500,
        Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
    );
    assert!(!candidates.is_empty(), "至少一条候选");

    let created = client
        .create_session(&NewSession {
            initiator_device_id: initiator.id.clone(),
            target_device_id: target.id.clone(),
            candidates: candidates.clone(),
            offer: encode_b64(account::payload("initiator", &initiator.id).as_bytes()),
            ttl_seconds: Some(60),
        })
        .expect("create session");

    // 被控端应当从长连接里收到 created 事件，并带上对端设备 id。
    let event = wait_event(
        &target_socket,
        Duration::from_secs(10),
        |event| matches!(event, WsEvent::Session { event, .. } if event == "created"),
    )
    .expect("目标端没收到 session created 事件");
    match event {
        WsEvent::Session {
            session_id,
            peer_device_id,
            ..
        } => {
            assert_eq!(session_id, created.id);
            assert_eq!(peer_device_id, initiator.id.clone());
        }
        other => panic!("期望 session 事件，得到 {other:?}"),
    }

    // 目标端应答（agent 的真实行为：读会话 → 用自己的候选 + payload 应答）。
    let answered = client
        .answer_session(
            &created.id,
            &target.id,
            &encode_b64(account::payload("target", &target.id).as_bytes()),
            &candidates,
        )
        .expect("answer session");
    assert_eq!(answered.state, SessionState::Answered);
    let payload = String::from_utf8(answered.answer_bytes().expect("应答载荷")).expect("utf8");
    let (role, device) = account::parse_payload(&payload).expect("应答载荷格式");
    assert_eq!(role, "target");
    assert_eq!(device, target.id);
    assert!(answered
        .answer_candidates
        .as_deref()
        .is_some_and(|list| !list.is_empty()));

    // 发起方也应当收到 answered 事件（viewer 是靠轮询 session 拿的，这里顺带验证事件）。
    let answered_event = wait_event(
        &initiator_socket,
        Duration::from_secs(10),
        |event| matches!(event, WsEvent::Session { event, .. } if event == "answered"),
    );
    assert!(answered_event.is_some(), "发起端没收到 answered 事件");

    // 关闭：两端都应收到 closed 事件。
    let closed = client.close_session(&created.id).expect("close session");
    assert_eq!(closed.state, SessionState::Closed);
    let closed_event = wait_event(
        &target_socket,
        Duration::from_secs(10),
        |event| matches!(event, WsEvent::Session { event, .. } if event == "closed"),
    );
    assert!(closed_event.is_some(), "目标端没收到 closed 事件");

    // 断线走的是 close，不能把整个日志刷成错误。
    // 收尾失败不影响测试结论：连接已经用完，服务端会按超时清掉。
    let _ = initiator_socket.close();
    let _ = target_socket.close();
    println!("账号模式会合路径通过：登录/两台设备/长连接/建会话/应答/关闭 全部符合 API.md");
}
