//! 手工打洞对照：先 STUN 出自己的公网映射，再朝对端发心跳，收到什么就回什么。
//! 绕开整套控制协议，直接回答「对端能不能真打进来」「我发包时 NAT 分配的实际源端口是多少」。

use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

fn bind_probe_socket() -> std::io::Result<std::net::UdpSocket> {
    if std::env::var_os("HRAFNSPAN_PHYSICAL").is_some() {
        if let Some(iface) = hrafnspan_punch::physical_iface() {
            eprintln!("bind: iface={} ip={}", iface.name, iface.ip);
            return hrafnspan_punch::bind_socket_family_on(
                0,
                hrafnspan_punch::AddrFamily::V4,
                Some(iface.ip),
            )
            .map_err(|e| std::io::Error::other(e.to_string()));
        }
    }
    hrafnspan_punch::bind_socket(0).map_err(|e| std::io::Error::other(e.to_string()))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stun: Option<String> = None;
    let mut peer: Option<SocketAddr> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--stun" => {
                stun = args.get(i + 1).cloned();
                i += 2;
            }
            "--peer" => {
                peer = args.get(i + 1).and_then(|s| s.parse().ok());
                i += 2;
            }
            other => {
                eprintln!("未知参数 {other}");
                std::process::exit(64);
            }
        }
    }
    let sock: UdpSocket = match bind_probe_socket() {
        Ok(s) => s,
        Err(e) => {
            println!("bind 失败: {e}");
            return;
        }
    };
    let local = sock.local_addr().map(|a| a.to_string()).unwrap_or_default();
    sock.set_read_timeout(Some(Duration::from_millis(100))).ok();
    let mut public = None;
    if let Some(server) = &stun {
        match hrafnspan_punch::stun_reflexive_host(&sock, server, Duration::from_secs(3)) {
            Ok(addr) => {
                public = Some(addr);
                println!("local={local} public={addr}");
            }
            Err(e) => println!("local={local} stun 失败: {e}"),
        }
    }
    let _ = public;
    if let Some(peer) = peer {
        println!("peer={peer} 开始发心跳");
    }
    let start = Instant::now();
    let mut last_send = Instant::now() - Duration::from_secs(1);
    let mut buf = [0u8; 2048];
    let mut recv_count = 0usize;
    while start.elapsed() < Duration::from_secs(20) {
        if let Some(peer) = peer {
            if last_send.elapsed() >= Duration::from_millis(300) {
                let msg = format!("ORHELLO {}", start.elapsed().as_millis());
                let _ = sock.send_to(msg.as_bytes(), peer);
                last_send = Instant::now();
            }
        }
        if let Ok((n, from)) = sock.recv_from(&mut buf) {
            recv_count += 1;
            let body = String::from_utf8_lossy(&buf[..n.min(48)]).to_string();
            println!("recv#{recv_count} from={from} len={n} body={body}");
            if body.starts_with("ORHELLO") {
                let reply = format!("ORREPLY {}", start.elapsed().as_millis());
                let _ = sock.send_to(reply.as_bytes(), from);
                println!("已回包 -> {from}");
            }
        }
    }
    println!("结束：收到 {recv_count} 个包");
}
