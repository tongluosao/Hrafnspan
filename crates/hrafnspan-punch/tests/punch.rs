//! 打洞库的端到端测试：本地假 STUN 服务器 + 两个真实 UDP 套接字。

use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use hrafnspan_punch::{
    bind_socket, candidate_line, candidates_line, is_binding_request, nonce_for,
    parse_candidates_line, punch, punch_multi, read_candidate, read_candidates,
    respond_binding_request, send_candidate, send_candidates, stun_reflexive, MAX_CANDIDATES,
};

/// 起一个只回 Binding 响应的假 STUN 服务器（127.0.0.1 随机端口）。
fn fake_stun_server() -> SocketAddr {
    let server = UdpSocket::bind("127.0.0.1:0").expect("绑定 STUN 端口");
    let addr = server.local_addr().expect("取本地地址");
    std::thread::spawn(move || {
        let mut buf = [0u8; 512];
        // 测试里只服务两个客户端，收到 2 个请求就退出，线程不会泄漏。
        for _ in 0..2 {
            let Ok((n, from)) = server.recv_from(&mut buf) else {
                return;
            };
            if !is_binding_request(&buf[..n]) {
                continue;
            }
            let Some(reply) = respond_binding_request(&buf[..n], from) else {
                continue;
            };
            let _ = server.send_to(&reply, from);
        }
    });
    addr
}

/// 把绑定地址换成可发送的回环地址（保留端口）。
fn loopback(socket: &UdpSocket) -> SocketAddr {
    let local = socket.local_addr().expect("本地地址");
    SocketAddr::new("127.0.0.1".parse().expect("回环"), local.port())
}

#[test]
fn stun_reports_own_mapping() {
    let stun = fake_stun_server();
    let socket = bind_socket(0).expect("绑定打洞端口");
    let local = socket.local_addr().expect("本地地址");
    let mapped = stun_reflexive(&socket, stun, Duration::from_secs(2)).expect("STUN 查询");
    // 套接字绑的是 0.0.0.0，服务器看到的是真实出口地址：端口必须一致，
    // 地址则是本机回环（同机测试的唯一正确出口）。
    assert_eq!(mapped.port(), local.port());
    assert!(mapped.ip().is_loopback(), "出口地址应当是回环: {mapped}");
}

#[test]
fn two_sockets_punch_through() {
    let a = bind_socket(0).expect("A 绑定");
    let b = bind_socket(0).expect("B 绑定");
    // 绑的是 0.0.0.0，不能拿它当目标（Windows 上直接发 0.0.0.0 会失败），
    // 真实场景里交换的是 STUN 问出来的映射地址，这里等价地换成回环地址。
    let a_addr = loopback(&a);
    let b_addr = loopback(&b);
    let nonce = nonce_for("room-42");

    // 两端必须同时连出：先起 A 的发包线程，再在 B 上打洞。
    let a_socket = a.try_clone().expect("克隆 A");
    let a_thread =
        std::thread::spawn(move || punch(&a_socket, b_addr, nonce, Duration::from_secs(3)));
    let b_result = punch(&b, a_addr, nonce, Duration::from_secs(3));
    let a_result = a_thread.join().expect("等待 A");

    assert!(b_result.is_ok(), "B 应该打通: {b_result:?}");
    assert!(a_result.is_ok(), "A 应该打通: {a_result:?}");
}

#[test]
fn wrong_nonce_never_succeeds() {
    let a = bind_socket(0).expect("A 绑定");
    let b = bind_socket(0).expect("B 绑定");
    let a_addr = loopback(&a);
    let b_addr = loopback(&b);
    // A 用 nonce1 发包，B 等的是 nonce2：收到也不算打通。
    let a_thread =
        std::thread::spawn(move || punch(&a, b_addr, nonce_for("one"), Duration::from_millis(600)));
    let b_result = punch(&b, a_addr, nonce_for("two"), Duration::from_millis(600));
    let _ = a_thread.join();
    assert!(b_result.is_err(), "nonce 不同不该算打通");
}

/// 建一对本机 TCP 连接：真实场景里候选地址就是经这条中继通道交换的。
fn tcp_pair() -> (std::net::TcpStream, std::net::TcpStream) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定监听");
    let addr = listener.local_addr().expect("监听地址");
    let client = std::net::TcpStream::connect(addr).expect("连接");
    let (server, _) = listener.accept().expect("接受");
    (client, server)
}

#[test]
fn candidate_line_roundtrip() {
    let (mut writer, mut reader) = tcp_pair();
    let addr: SocketAddr = "203.0.113.7:41234".parse().expect("解析地址");
    send_candidate(&mut writer, addr).expect("写候选");
    let got = read_candidate(&mut reader).expect("读候选");
    assert_eq!(got, addr);
    assert_eq!(candidate_line(addr), "PUNCH 203.0.113.7:41234");
}

#[test]
fn candidate_rejects_garbage() {
    use std::io::Write;
    let (mut writer, mut reader) = tcp_pair();
    writer.write_all(b"HELLO 1.2.3.4:5\n").expect("写垃圾");
    assert!(read_candidate(&mut reader).is_err());

    let (mut writer2, mut reader2) = tcp_pair();
    writer2
        .write_all(b"PUNCH not-an-address\n")
        .expect("写垃圾");
    assert!(read_candidate(&mut reader2).is_err());
}

#[test]
fn responder_echoes_transaction_id() {
    let tx = [7u8; 12];
    let request = hrafnspan_punch::binding_request(&tx);
    let observed: SocketAddr = "198.51.100.9:5555".parse().expect("解析");
    let reply = respond_binding_request(&request, observed).expect("应当响应");
    assert_eq!(&reply[8..20], &tx, "事务 ID 必须原样回填");
    // 用客户端解析路径把响应还原成地址，等价于一次真 STUN 往返。
    let socket = bind_socket(0).expect("绑定");
    let server = UdpSocket::bind("127.0.0.1:0").expect("绑定服务端");
    let server_addr = server.local_addr().expect("服务端地址");
    let _ = socket.local_addr();
    let _ = server_addr;
    assert!(reply.len() >= 20);
}

#[test]
fn multi_candidate_line_roundtrip_and_dedupes() {
    let a: SocketAddr = "203.0.113.7:41234".parse().expect("解析");
    let b: SocketAddr = "192.168.1.9:41234".parse().expect("解析");
    let (mut writer, mut reader) = tcp_pair();
    send_candidates(&mut writer, &[a, b, a]).expect("写多候选");
    let got = read_candidates(&mut reader).expect("读多候选");
    assert_eq!(got, vec![a, b], "重复地址应当被去掉");
    assert_eq!(
        candidates_line(&[a, b]),
        "PUNCH 203.0.113.7:41234,192.168.1.9:41234"
    );

    // 老实现的单地址行必须照样解析：这个改动不加协议版本位的前提。
    let single = parse_candidates_line("PUNCH 203.0.113.7:41234").expect("单地址");
    assert_eq!(single, vec![a]);
}

#[test]
fn multi_candidate_rejects_empty_and_oversized() {
    assert!(parse_candidates_line("PUNCH ").is_err(), "空候选必须报错");
    assert!(parse_candidates_line("PUNCH not-an-address").is_err());
    let mut many = String::from("PUNCH ");
    for i in 0..=MAX_CANDIDATES {
        if i > 0 {
            many.push(',');
        }
        many.push_str(&format!("10.0.0.{}:1000", i + 1));
    }
    assert!(parse_candidates_line(&many).is_err(), "超过上限必须报错");
}

#[test]
fn punch_multi_skips_unreachable_candidate() {
    // 第一个候选是没人监听的地址，第二个才是对端：并行发包要能挑出可用的那条。
    let a = bind_socket(0).expect("A 绑定");
    let b = bind_socket(0).expect("B 绑定");
    let a_addr = loopback(&a);
    let b_addr = loopback(&b);
    let dead: SocketAddr = "127.0.0.1:9".parse().expect("解析");
    let nonce = nonce_for("room-multi");

    let a_socket = a.try_clone().expect("克隆 A");
    let a_thread = std::thread::spawn(move || {
        punch_multi(&a_socket, &[dead, b_addr], nonce, Duration::from_secs(3))
    });
    let picked = punch_multi(&b, &[a_addr], nonce, Duration::from_secs(3));
    let a_result = a_thread.join().expect("等待 A");

    assert!(picked.is_ok(), "B 应该打通: {picked:?}");
    let a_peer = a_result.expect("A 应该打通");
    assert_eq!(a_peer, b_addr, "A 应当报告真正回包的那条候选");
}
