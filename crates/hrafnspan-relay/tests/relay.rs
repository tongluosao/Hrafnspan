//! 中继的配对与转发行为：真的起中继、真的走 TCP——中继的价值全在「两个陌生连接能不能被配到一起」，用 mock 测等于没测。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hrafnspan_punch::sym::SymConfig;
use hrafnspan_relay::{
    connect, connect_with_token, derive_session_token, validate_room, PunchConfig, Relay,
    RelayError, Role, SymPunchOptions,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn start_relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = Relay::new().serve_on(listener).await;
    });
    addr
}

async fn start_relay_with_token(token: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let token = token.to_string();
    tokio::spawn(async move {
        let _ = Relay::new().with_token(token).serve_on(listener).await;
    });
    addr
}

#[tokio::test]
async fn bandwidth_caps_include_prefetched_bytes_and_share_across_rooms() {
    // Exercise session and server-wide caps separately. Both use actual TCP,
    // with payload sent before pairing to cover the prefetched hello tail.
    for global in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let relay = tokio::spawn(async move {
            Relay::with_limits(hrafnspan_relay::RelayLimits {
                max_kbps: if global { 64 } else { 0 },
                max_kbps_per_session: if global { 0 } else { 64 },
                ..Default::default()
            })
            .serve_on(listener)
            .await
            .unwrap();
        });
        let mut a = connect(&addr, Role::Host, "rate-a").await.unwrap();
        let mut c = connect(&addr, Role::Host, "rate-b").await.unwrap();
        let payload = vec![0x42; 8000];
        a.write_all(&payload).await.unwrap();
        c.write_all(&payload).await.unwrap();
        a.shutdown().await.unwrap();
        c.shutdown().await.unwrap();
        let began = std::time::Instant::now();
        let mut b = connect(&addr, Role::Client, "rate-a").await.unwrap();
        let mut d = connect(&addr, Role::Client, "rate-b").await.unwrap();
        let read = async {
            let mut left = vec![0; 8000];
            let mut right = vec![0; 8000];
            tokio::try_join!(b.read_exact(&mut left), d.read_exact(&mut right)).unwrap();
            assert_eq!(left, payload);
            assert_eq!(right, payload);
            // Half-close preserves the reverse direction and its rate budget.
            b.write_all(b"ack").await.unwrap();
            let mut ack = [0; 3];
            a.read_exact(&mut ack).await.unwrap();
            assert_eq!(&ack, b"ack");
        };
        tokio::time::timeout(Duration::from_secs(8), read)
            .await
            .unwrap();
        let elapsed = began.elapsed();
        assert!(
            elapsed >= Duration::from_millis(if global { 1700 } else { 800 }),
            "cap bypass: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(6),
            "forwarder stalled: {elapsed:?}"
        );
        relay.abort();
    }
}

#[tokio::test]
async fn identical_punch_rooms_on_distinct_relay_instances_never_cross_pair() {
    let first = start_relay().await;
    let second = start_relay().await;
    let mut a = connect(&first, Role::Punch, "instance-isolation")
        .await
        .unwrap();
    let mut b = connect(&second, Role::Punch, "instance-isolation")
        .await
        .unwrap();
    a.write_all(b"first").await.unwrap();
    b.write_all(b"second").await.unwrap();
    let mut data = [0; 8];
    assert!(
        tokio::time::timeout(Duration::from_millis(150), a.read(&mut data))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(150), b.read(&mut data))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn connection_limits_include_both_sockets_after_the_room_is_paired() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        hrafnspan_relay::Relay::with_limits(hrafnspan_relay::RelayLimits {
            max_connections: 8,
            max_connections_per_ip: 2,
            ..Default::default()
        })
        .serve_on(listener)
        .await
        .unwrap();
    });
    let mut a = connect(&addr, Role::Host, "quota").await.unwrap();
    let mut b = connect(&addr, Role::Client, "quota").await.unwrap();
    a.write_all(b"a").await.unwrap();
    let mut byte = [0];
    tokio::time::timeout(Duration::from_secs(2), b.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte, [b'a']);
    let mut rejected = tokio::net::TcpStream::connect(&addr).await.unwrap();
    match tokio::time::timeout(Duration::from_secs(2), rejected.read(&mut byte)).await {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        _ => panic!("paired sockets must keep consuming the per-IP quota"),
    }
    drop((a, b));
    // Closing a pair must release both permits, rather than leaking quota.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut a = connect(&addr, Role::Host, "quota-next").await.unwrap();
    let mut b = connect(&addr, Role::Client, "quota-next").await.unwrap();
    a.write_all(b"b").await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), b.read_exact(&mut byte))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(byte, [b'b']);
}

#[tokio::test]
async fn pairs_host_and_client_and_forwards_bytes() {
    let addr = start_relay().await;
    let room = "room-a";

    let host = tokio::spawn({
        let addr = addr.clone();
        async move {
            let mut s = connect(&addr, Role::Host, room).await.unwrap();
            let mut buf = vec![0u8; 5];
            s.read_exact(&mut buf).await.unwrap();
            s.write_all(b"world").await.unwrap();
            s.flush().await.unwrap();
            buf
        }
    });

    // 让被控端先进入等待，验证「先到的等后到的」这条路径。
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut client = connect(&addr, Role::Client, room).await.unwrap();
    client.write_all(b"hello").await.unwrap();
    client.flush().await.unwrap();
    let mut buf = vec![0u8; 5];
    client.read_exact(&mut buf).await.unwrap();

    let got = host.await.unwrap();
    assert_eq!(&got, b"hello", "中继必须把控制端的字节原样送到被控端");
    assert_eq!(&buf, b"world", "反向也一样");
}

#[tokio::test]
async fn different_rooms_are_not_paired() {
    let addr = start_relay().await;
    // 只有 host 在 room-x 等；room-y 的 client 不该被配过去。
    let _host = connect(&addr, Role::Host, "room-x").await.unwrap();
    let mut client = connect(&addr, Role::Client, "room-y").await.unwrap();
    let mut buf = [0u8; 1];
    client.write_all(b"?").await.unwrap();
    client.flush().await.unwrap();
    // 没有对端，读会一直阻塞：用超时证明它没被错误配对。
    let r = tokio::time::timeout(Duration::from_millis(300), client.read(&mut buf)).await;
    assert!(r.is_err(), "不同房间不应被配对");
}

#[tokio::test]
async fn rejects_bad_room_name() {
    assert!(validate_room("").is_err());
    assert!(validate_room(&"a".repeat(65)).is_err());
    assert!(validate_room("有中文").is_err());
    assert!(
        validate_room("line\nbreak").is_err(),
        "不允许往日志里注入换行"
    );
    assert!(validate_room("ok-room_1.2").is_ok());
}

#[tokio::test]
async fn magic_mismatch_is_rejected() {
    let addr = start_relay().await;
    let mut raw = tokio::net::TcpStream::connect(&addr).await.unwrap();
    raw.write_all(b"HTTP/1.1 GET").await.unwrap();
    raw.flush().await.unwrap();
    // 中继发现魔数不对会直接关连接：这里读到 EOF 或错误都算合格。
    let mut buf = [0u8; 8];
    let r = tokio::time::timeout(Duration::from_secs(2), raw.read(&mut buf)).await;
    match r {
        Ok(Ok(0)) => {}
        Ok(Ok(_)) => panic!("中继不应向错误握手回数据"),
        Ok(Err(_)) => {}
        Err(_) => panic!("中继没有关闭错误握手的连接"),
    }
}

#[test]
fn error_type_is_public() {
    // 让 RelayError 出现在测试里，防止它被改成私有类型而破坏调用方的 match。
    let e = RelayError::BadRoom("x".into());
    assert!(e.to_string().contains("房间名"));
}

/// STUN 服务与打洞库必须能对上：中继顺手提供的 STUN 是自建部署的唯一依赖。
#[tokio::test]
async fn stun_server_answers_binding_request() {
    let bind: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let addr = hrafnspan_relay::spawn_stun_server(bind).expect("起 STUN");
    // 打洞与 STUN 必须共用同一个套接字，否则 NAT 上是两条映射。
    let socket = hrafnspan_punch::bind_socket(0).expect("绑定打洞端口");
    let local = socket.local_addr().expect("本地地址");
    let mapped =
        hrafnspan_punch::stun_reflexive(&socket, addr, Duration::from_secs(2)).expect("STUN 查询");
    assert_eq!(mapped.port(), local.port());
    assert!(mapped.ip().is_loopback());
}

/// 经中继打洞：两端交换候选后各自拿到一个已打通的 UDP 套接字，还要在打通后的套接字上真发包真收包，才证明后续 QUIC 会落在同一条 NAT 映射上。
#[tokio::test]
async fn punch_via_relay_gives_both_sides_a_usable_socket() {
    let relay = start_relay().await;
    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap())
        .expect("起 STUN")
        .to_string();
    let room = "room-punch";

    let host = tokio::spawn({
        let relay = relay.clone();
        let stun = stun.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Host,
                room,
                Some(&stun),
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });
    let client = tokio::spawn({
        let relay = relay.clone();
        let stun = stun.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Client,
                room,
                Some(&stun),
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });

    let host = host.await.unwrap().expect("被控端打洞失败");
    let client = client.await.unwrap().expect("控制端打洞失败");

    // 回环环境下没有 NAT，双方看到的端口就是对方套接字的本机端口。
    assert_eq!(
        host.peer.port(),
        client.socket.local_addr().unwrap().port(),
        "被控端拿到的候选地址不是控制端的套接字"
    );
    assert_eq!(
        client.peer.port(),
        host.socket.local_addr().unwrap().port(),
        "控制端拿到的候选地址不是被控端的套接字"
    );

    // handoff_socket 已经把套接字转成非阻塞，所以这里轮询等包而不是设超时。
    // 注意发包方向：host.peer 是控制端的地址，client.peer 才是被控端的地址。
    let want_port = client.socket.local_addr().unwrap().port();
    client.socket.send_to(b"ping", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = None;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, addr)) => {
                // 打洞阶段残留的 ORPNCH 包可能还在队列里，只认我们的 ping。
                if n == 4 && &buf[..4] == b"ping" {
                    got = Some(addr);
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    let addr = got.expect("打通后应该能直接收到对端的包");
    // 源地址在这里会显示成走回环的那条路由，所以只比端口。
    assert_eq!(addr.port(), want_port);
}
/// 造一个「说谎」的 STUN：不管谁问都回答同一个假端口——两个这样的服务器给出不同端口，就能在本机伪造出对称型 NAT 的观感。
fn spawn_lying_stun(lie_port: u16) -> std::net::SocketAddr {
    let sock = std::net::UdpSocket::bind("127.0.0.1:0").expect("绑 UDP");
    // 读超时只是让线程能定期看 deadline，不是「没人问就退出」：STUN 只在打洞开始前问两次，中间可能空闲几百毫秒，按超时退出会让后续查询拿到 Err(StunNoResponse)。
    sock.set_read_timeout(Some(Duration::from_secs(2))).ok();
    let addr = sock.local_addr().unwrap();
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        // 打洞会话最长几十秒；deadline 到点或测试进程退出，线程就不再占着。
        while std::time::Instant::now() < deadline {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) => {
                    let fake = std::net::SocketAddr::from(([127, 0, 0, 1], lie_port));
                    if let Some(resp) = hrafnspan_punch::respond_binding_request(&buf[..n], fake) {
                        let _ = sock.send_to(&resp, from);
                    }
                }
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut => {}
                Err(_) => break,
            }
        }
    });
    addr
}

/// 判定为对称型 NAT 时，打洞要在候选端口附近多发几个包，且不能因此丢掉连通性。
#[tokio::test]
async fn symmetric_nat_prediction_keeps_punch_working() {
    let relay = start_relay().await;
    // 两个 STUN 报出不同端口 → 客户端会判成 AddressDependent → 启用端口预测。
    let stun = spawn_lying_stun(40001).to_string();
    let stun_alt = spawn_lying_stun(40002).to_string();
    let room = "room-symmetric";

    let host = tokio::spawn({
        let relay = relay.clone();
        let stun = stun.clone();
        let stun_alt = stun_alt.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Host,
                room,
                Some(&stun),
                Some(&stun_alt),
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });
    let client = tokio::spawn({
        let relay = relay.clone();
        let stun = stun.clone();
        let stun_alt = stun_alt.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Client,
                room,
                Some(&stun),
                Some(&stun_alt),
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });

    let host = host.await.unwrap().expect("被控端打洞失败");
    let client = client.await.unwrap().expect("控制端打洞失败");

    // 假 STUN 给的映射地址是死地址，真正起作用的是局域网候选；
    // 端口预测在它附近展开，不能把原候选挤掉。
    assert_eq!(host.peer.port(), client.socket.local_addr().unwrap().port());

    client.socket.send_to(b"pong", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = false;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, _)) if n == 4 && &buf[..4] == b"pong" => {
                got = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            // 打洞期间会往假的 STUN 端口发包，收到的 ICMP 不可达在 Windows 上
            // 会以 ConnectionReset 的形式从 recv_from 冒出来，这不是失败。
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    assert!(got, "启用端口预测后打通仍应能收到对端的包");
}
/// NAT3 与 NAT4 互通的关键：只有对称一侧发了预测端口，锥型一侧照着打。
/// 这里真跑「一侧单 STUN（锥型）、一侧双 STUN（对称）」的拓扑，覆盖 PREDICT 行的发布与读取路径（回环上没有真 NAT）。
#[tokio::test]
async fn one_sided_symmetric_nat_still_punches() {
    let relay = start_relay().await;
    // 对称一侧：两个 STUN 报不同端口；锥型一侧：只问一个 STUN。
    let stun_sym = spawn_lying_stun(41001).to_string();
    let stun_alt = spawn_lying_stun(41002).to_string();
    let stun_cone = spawn_lying_stun(41003).to_string();
    let room = "room-nat34";

    let host = tokio::spawn({
        let relay = relay.clone();
        let stun = stun_sym.clone();
        let stun_alt = stun_alt.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Host,
                room,
                Some(&stun),
                Some(&stun_alt),
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });
    let client = tokio::spawn({
        let relay = relay.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Client,
                room,
                Some(&stun_cone),
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });

    let host = host.await.unwrap().expect("对称一侧打洞失败");
    let client = client.await.unwrap().expect("锥型一侧打洞失败");
    assert_eq!(host.peer.port(), client.socket.local_addr().unwrap().port());

    client.socket.send_to(b"ping", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = false;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, _)) if n == 4 && &buf[..4] == b"ping" => {
                got = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    assert!(got, "单边对称时也必须打通并收到对端的包");
}
/// IPv6 回环上的打洞：候选地址来自中继那条 TCP 的本地地址（::1），套接字跟着绑到 v6 双栈上；一律绑 0.0.0.0 时对端给 v6 候选永远打不通。
#[tokio::test]
async fn ipv6_loopback_punch_works() {
    let listener = match TcpListener::bind("[::1]:0").await {
        Ok(l) => l,
        Err(e) => {
            println!("本机没有 IPv6 回环，跳过: {e}");
            return;
        }
    };
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = Relay::new().serve_on(listener).await;
    });
    let room = "room-v6";

    let host = tokio::spawn({
        let addr = addr.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &addr,
                Role::Host,
                room,
                None,
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });
    let client = tokio::spawn({
        let addr = addr.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &addr,
                Role::Client,
                room,
                None,
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });

    let host = host.await.unwrap().expect("被控端在 IPv6 回环上打洞失败");
    let client = client.await.unwrap().expect("控制端在 IPv6 回环上打洞失败");
    assert!(
        host.peer.is_ipv6(),
        "v6 路径给出的对端地址应当是 v6: {}",
        host.peer
    );
    assert_eq!(host.peer.port(), client.socket.local_addr().unwrap().port());

    client.socket.send_to(b"v6!", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = false;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, _)) if n == 3 && &buf[..3] == b"v6!" => {
                got = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    assert!(got, "IPv6 直连通路应当能直接收到对端的包");
}
/// 中继走 v4、STUN 只有 AAAA：套接字必须切到 v6，候选里才有可直连的地址。
/// resolve 先取全部 A/AAAA 再按套接字族挑，需要时用 v6 STUN 反推本机源地址；只取第一个地址会直接判死。
#[tokio::test]
async fn ipv6_only_stun_switches_socket_family_off_v4_relay() {
    let listener = match TcpListener::bind("127.0.0.1:0").await {
        Ok(l) => l,
        Err(e) => {
            println!("本机没有 IPv4 回环，跳过: {e}");
            return;
        }
    };
    let relay_addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        let _ = Relay::new().serve_on(listener).await;
    });

    let stun = match hrafnspan_relay::spawn_stun_server("[::1]:0".parse().unwrap()) {
        Ok(addr) => addr.to_string(),
        Err(e) => {
            println!("本机没有 IPv6 STUN 回环，跳过: {e}");
            return;
        }
    };
    let room = "room-v6-stun";

    let host = tokio::spawn({
        let relay_addr = relay_addr.clone();
        let stun = stun.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay_addr,
                Role::Host,
                room,
                Some(&stun),
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });
    let client = tokio::spawn({
        let relay_addr = relay_addr.clone();
        let stun = stun.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay_addr,
                Role::Client,
                room,
                Some(&stun),
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });

    let host = host
        .await
        .unwrap()
        .expect("只有 AAAA 的 STUN：被控端打洞失败");
    let client = client
        .await
        .unwrap()
        .expect("只有 AAAA 的 STUN：控制端打洞失败");
    assert!(
        host.peer.is_ipv6(),
        "只有 AAAA 的 STUN 应当给出 v6 对端: {}",
        host.peer
    );
    assert!(client.peer.is_ipv6(), "控制端也应看到 v6 对端");

    client.socket.send_to(b"v6stun", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = false;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, _)) if n == 6 && &buf[..6] == b"v6stun" => {
                got = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    assert!(got, "只有 AAAA 的 STUN 场景应当能收到对端的包");
}

/// 只写 IP 的手填项不能把打洞搞坏：端口由打洞路径按 STUN 观测到的同族映射补齐（expand_extra_ips）。
/// 补齐写错（比如把 v4 端口拼给 v6）会让分包失败、整次会话退回中继，线上看不出原因。
#[tokio::test]
async fn ip_only_extra_does_not_break_punching() {
    let relay = start_relay().await;
    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap())
        .expect("起 STUN")
        .to_string();
    let room = "room-extra-ip";
    let extra = vec![hrafnspan_punch::ExtraEgress::new(
        "127.0.0.1".parse().unwrap(),
    )];

    let host = tokio::spawn({
        let relay = relay.clone();
        let stun = stun.clone();
        async move {
            hrafnspan_relay::punch_via_relay(
                &relay,
                Role::Host,
                room,
                Some(&stun),
                None,
                0,
                Duration::from_secs(5),
            )
            .await
        }
    });
    let client = tokio::spawn({
        let relay = relay.clone();
        let stun = stun.clone();
        async move {
            hrafnspan_relay::punch_via_relay_multi(
                &relay,
                Role::Client,
                room,
                Some(&stun),
                None,
                0,
                &extra,
                Duration::from_secs(5),
            )
            .await
        }
    });

    let client = client.await.unwrap().expect("控制端打洞失败");
    let host = host.await.unwrap().expect("被控端打洞失败");
    assert!(
        client.peer.ip().is_loopback(),
        "本机联调的对端应当在回环地址上: {}",
        client.peer
    );
    client
        .socket
        .send_to(b"ip-only", client.peer)
        .expect("发包");
    let mut buf = [0u8; 16];
    let mut got = false;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, _)) if n == 7 && &buf[..7] == b"ip-only" => {
                got = true;
                break;
            }
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    assert!(got, "只写 IP 的手填项不该让会话字节走不通");
}

#[tokio::test]
async fn reconnecting_client_takes_over_pending_slot() {
    // 现场缺陷：控制端断线后立刻重连，中继里还留着上一条（可能已是半开 TCP）的等待位，
    // 重连会被「同角色」拒绝，直到 30 秒超时才有机会配上。后到的一方必须能接管。
    let addr = start_relay().await;
    let room = "room-takeover";

    let mut zombie = connect(&addr, Role::Client, room).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut fresh = connect(&addr, Role::Client, room).await.unwrap();

    // 旧连接被接管后应当被关掉（读到 EOF 或出错），不会一直挂着继续收字节。
    let mut one = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(2), zombie.read(&mut one)).await;
    assert!(
        matches!(closed, Ok(Ok(0)) | Ok(Err(_))),
        "接管后旧等待连接应被关闭，实际: {closed:?}"
    );

    let host = tokio::spawn({
        let addr = addr.clone();
        async move {
            let mut s = connect(&addr, Role::Host, room).await.unwrap();
            s.write_all(b"ok").await.unwrap();
            s.flush().await.unwrap();
        }
    });

    let mut buf = [0u8; 2];
    fresh.read_exact(&mut buf).await.unwrap();
    assert_eq!(&buf, b"ok", "接管后的新连接才应该被配对到被控端");
    host.await.unwrap();
}

/// 二期打洞的端到端：真起中继、真起 STUN，两个对端各跑完一次完整会话。
/// 刻意用单 socket：回环上没有 NAT，「收到的这一路」就是「对端看到的发送方那一路」，于是能断言打通后真收到字节；多 socket 路径由下一条覆盖。
#[tokio::test]
async fn sym_punch_hands_off_a_socket_that_carries_data() {
    let relay = start_relay().await;
    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap())
        .expect("起 STUN")
        .to_string();
    let room = "room-sym-punch";
    // 节奏压到几百毫秒量级，整条测试几百毫秒就能出结果。
    let opts = SymPunchOptions {
        sym: SymConfig {
            sockets: 1,
            sweep: 2,
            per_round_wait: Duration::from_millis(200),
            total_budget: Duration::from_secs(8),
            keepalive: Duration::from_millis(200),
            ..SymConfig::default()
        },
        startup_probe: Duration::from_millis(120),
        ..Default::default()
    };
    let host = tokio::spawn({
        let relay = relay.clone();
        let opts = opts.clone();
        let stun = stun.clone();
        async move {
            PunchConfig::with_stun(stun)
                .attempt_sym(&relay, Role::Host, room, &opts)
                .await
        }
    });
    let client = tokio::spawn({
        let relay = relay.clone();
        let opts = opts.clone();
        let stun = stun.clone();
        async move {
            PunchConfig::with_stun(stun)
                .attempt_sym(&relay, Role::Client, room, &opts)
                .await
        }
    });

    let host = host.await.unwrap().expect("被控端二期打洞失败");
    let client = client.await.unwrap().expect("控制端二期打洞失败");
    assert!(
        host.peer.ip().is_loopback() && client.peer.ip().is_loopback(),
        "回环上打洞，命中地址必须是回环：{:?} / {:?}",
        host.peer,
        client.peer
    );

    // host.peer 指向控制端那一路套接字（单 socket 配置下就是它唯一的那一路）。
    let want_port = client.socket.local_addr().unwrap().port();
    client.socket.send_to(b"ping", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = None;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, addr)) => {
                // 打洞阶段残留的 ORPNCH 包可能还在队列里，只认真正的业务包。
                if n == 4 && &buf[..4] == b"ping" {
                    got = Some(addr);
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    let addr = got.expect("二期打洞交出套接字后应该能直接收到对端的包");
    assert_eq!(addr.port(), want_port);
}

/// 即使本地 STUN 与中继都可用，公网模式也不能接受回环候选。
#[tokio::test]
async fn public_only_punch_rejects_a_working_local_route() {
    let relay = start_relay().await;
    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap())
        .unwrap()
        .to_string();
    let punch = PunchConfig::with_stun(stun);
    let opts = SymPunchOptions {
        public_only: true,
        startup_probe: Duration::from_millis(50),
        sym: SymConfig {
            sockets: 1,
            ..SymConfig::default()
        },
        ..Default::default()
    };
    let (host, client) = tokio::join!(
        punch.attempt_sym(&relay, Role::Host, "public-only-local", &opts),
        punch.attempt_sym(&relay, Role::Client, "public-only-local", &opts),
    );
    for result in [host, client] {
        let error = result.err().expect("Local candidates must never succeed");
        assert!(error.to_string().contains("没有可用候选"), "{error}");
    }
}

/// 离线入口（punch_direct）不依赖中继：两端只靠带外交换 Hello，然后在回环上直接命中。
/// 意义是把「打洞逻辑」和「中继可达性」拆开——中继连不上时还能验证撒包核心有没有坏。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn punch_direct_works_without_relay() {
    use std::sync::mpsc;

    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap())
        .expect("起 STUN")
        .to_string();
    let opts = SymPunchOptions {
        sym: SymConfig {
            sockets: 1,
            sweep: 2,
            per_round_wait: Duration::from_millis(200),
            total_budget: Duration::from_secs(8),
            keepalive: Duration::from_millis(200),
            ..SymConfig::default()
        },
        startup_probe: Duration::from_millis(120),
        ..Default::default()
    };

    // 带外通道：各自把本端 Hello 塞进对方的队列，模拟「文件/聊天/adb 交换」。
    let (host_tx, host_rx) = mpsc::channel::<hrafnspan_punch::control::Hello>();
    let (client_tx, client_rx) = mpsc::channel::<hrafnspan_punch::control::Hello>();
    let handoff = |peer_rx: mpsc::Receiver<hrafnspan_punch::control::Hello>,
                   mine_tx: mpsc::Sender<hrafnspan_punch::control::Hello>| {
        move |mine: &hrafnspan_punch::control::Hello| {
            mine_tx
                .send(mine.clone())
                .map_err(|e| RelayError::Punch(format!("送本端 Hello 失败: {e}")))?;
            peer_rx
                .recv_timeout(Duration::from_secs(10))
                .map_err(|e| RelayError::Punch(format!("等对端 Hello 失败: {e}")))
        }
    };

    let host = tokio::spawn({
        let stun = stun.clone();
        let opts = opts.clone();
        let exchange = handoff(client_rx, host_tx);
        async move {
            hrafnspan_relay::punch_direct(
                "room-direct",
                &PunchConfig::with_stun(stun),
                &opts,
                Role::Host,
                exchange,
            )
            .await
        }
    });
    let client = tokio::spawn({
        let stun = stun.clone();
        let opts = opts.clone();
        let exchange = handoff(host_rx, client_tx);
        async move {
            hrafnspan_relay::punch_direct(
                "room-direct",
                &PunchConfig::with_stun(stun),
                &opts,
                Role::Client,
                exchange,
            )
            .await
        }
    });

    let host = host.await.unwrap().expect("被控端离线打洞失败");
    let client = client.await.unwrap().expect("控制端离线打洞失败");
    assert!(
        host.peer.ip().is_loopback() && client.peer.ip().is_loopback(),
        "回环上打洞，命中地址必须是回环：{:?} / {:?}",
        host.peer,
        client.peer
    );

    // 命中只是第一步：交给 QUIC 的那条套接字必须真的能收发。
    let want_port = client.socket.local_addr().unwrap().port();
    client.socket.send_to(b"ping", client.peer).expect("发包");
    let mut buf = [0u8; 16];
    let mut got = None;
    for _ in 0..100 {
        match host.socket.recv_from(&mut buf) {
            Ok((n, addr)) => {
                if n == 4 && &buf[..4] == b"ping" {
                    got = Some(addr);
                    break;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(e) => panic!("收包失败: {e}"),
        }
    }
    let addr = got.expect("离线打通后应该能直接收到对端的包");
    assert_eq!(addr.port(), want_port);
}

/// 伪造对称型 NAT：两个「说谎」的 STUN 各报一个固定端口，于是分类必判 Symmetric。
/// 覆盖对称侧驱动、多轮 Hard、朝对端出口 IP 撒包；多路同时撒包不保证收发落在同一路，所以只断言双方都命中回环地址。
#[tokio::test]
async fn sym_punch_survives_mock_symmetric_nat() {
    let relay = start_relay().await;
    let stun = spawn_lying_stun(43001).to_string();
    let stun_alt = spawn_lying_stun(43002).to_string();
    let room = "room-sym-mock-nat4";
    let opts = SymPunchOptions {
        sym: SymConfig {
            sockets: 2,
            sweep: 4,
            per_round_wait: Duration::from_millis(150),
            total_budget: Duration::from_secs(8),
            keepalive: Duration::from_millis(150),
            ..SymConfig::default()
        },
        startup_probe: Duration::from_millis(120),
        ..Default::default()
    };
    let host = tokio::spawn({
        let relay = relay.clone();
        let opts = opts.clone();
        let stun = stun.clone();
        let stun_alt = stun_alt.clone();
        async move {
            PunchConfig::with_stun(stun)
                .with_stun_alt(stun_alt)
                .attempt_sym(&relay, Role::Host, room, &opts)
                .await
        }
    });
    let client = tokio::spawn({
        let relay = relay.clone();
        let opts = opts.clone();
        let stun = stun.clone();
        let stun_alt = stun_alt.clone();
        async move {
            PunchConfig::with_stun(stun)
                .with_stun_alt(stun_alt)
                .attempt_sym(&relay, Role::Client, room, &opts)
                .await
        }
    });

    let host = host.await.unwrap().expect("对称型伪造下被控端打洞失败");
    let client = client.await.unwrap().expect("对称型伪造下控制端打洞失败");
    assert!(
        host.peer.ip().is_loopback() && client.peer.ip().is_loopback(),
        "命中地址应当是回环：{:?} / {:?}",
        host.peer,
        client.peer
    );
}

/// token 中继：无 token 的连接必须被关掉，带正确 token 的两端正常配对转发。
#[tokio::test]
async fn token_relay_rejects_anonymous_and_accepts_valid_proof() {
    const TOKEN: &str = "relay-test-token-0123456789";
    let addr = start_relay_with_token(TOKEN).await;

    let mut anonymous = connect(&addr, Role::Host, "auth-room").await.unwrap();
    let mut byte = [0u8];
    match tokio::time::timeout(Duration::from_secs(2), anonymous.read(&mut byte)).await {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        other => panic!("无 token 的连接应当被中继关掉，实际: {other:?}"),
    }

    let mut host = connect_with_token(&addr, Role::Host, "auth-pair", Some(TOKEN.as_bytes()))
        .await
        .unwrap();
    let mut client = connect_with_token(&addr, Role::Client, "auth-pair", Some(TOKEN.as_bytes()))
        .await
        .unwrap();
    host.write_all(b"hello").await.unwrap();
    let mut got = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"hello");

    let mut wrong = connect_with_token(
        &addr,
        Role::Host,
        "auth-wrong",
        Some(b"wrong-token-0123456789"),
    )
    .await
    .unwrap();
    match tokio::time::timeout(Duration::from_secs(2), wrong.read(&mut byte)).await {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        other => panic!("错误 token 的连接应当被中继关掉，实际: {other:?}"),
    }
}

/// 服务端下发的按会话短期 token：中继用同一个部署 secret 重算后放行。
#[tokio::test]
async fn short_session_token_is_accepted_for_its_room() {
    const SECRET: &str = "relay-master-secret-0123456789";
    let addr = start_relay_with_token(SECRET).await;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let room = "s-11111111-2222-3333-4444-555555555555";
    let token = derive_session_token(SECRET, room, now);

    let mut host = connect_with_token(&addr, Role::Host, room, Some(token.as_bytes()))
        .await
        .unwrap();
    let mut client = connect_with_token(&addr, Role::Client, room, Some(token.as_bytes()))
        .await
        .unwrap();
    host.write_all(b"short").await.unwrap();
    let mut got = [0u8; 5];
    tokio::time::timeout(Duration::from_secs(2), client.read_exact(&mut got))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&got, b"short");

    // 同一 secret 但房间不同 -> 派生的 token 也不同，必须被拒。
    let other = derive_session_token(SECRET, "s-other-room", now);
    let mut wrong = connect_with_token(&addr, Role::Host, room, Some(other.as_bytes()))
        .await
        .unwrap();
    let mut byte = [0u8];
    match tokio::time::timeout(Duration::from_secs(2), wrong.read(&mut byte)).await {
        Ok(Ok(0)) | Ok(Err(_)) => {}
        other => panic!("跨房间的短期 token 应当被拒，实际: {other:?}"),
    }
}
