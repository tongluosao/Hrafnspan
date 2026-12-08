//! 现场诊断：确认 UDP 回包到底通不通——DNS(53) / NTP(123) / STUN(3478) 各发一次，打印是否回包。

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

fn dns_query() -> Vec<u8> {
    let mut q = Vec::new();
    q.extend_from_slice(&[
        0x12, 0x34, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ]);
    for label in ["www", "baidu", "com"] {
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
    q
}

fn ntp_query() -> Vec<u8> {
    let mut q = vec![0u8; 48];
    q[0] = 0x1B; // LI=0 VN=3 Mode=3 (client)
    q
}

fn stun_binding() -> Vec<u8> {
    let mut q = Vec::with_capacity(20);
    q.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]);
    q.extend_from_slice(&[0x21, 0x12, 0xA4, 0x42]);
    q.extend_from_slice(&[
        0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B, 0x0C,
    ]);
    q
}

fn resolve(host: &str, port: u16) -> Option<SocketAddr> {
    (host, port)
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.find(|a| a.is_ipv4()))
}

fn probe(label: &str, host: &str, port: u16, payload: Vec<u8>) {
    let Some(target) = resolve(host, port) else {
        println!("{label}: 解析失败 {host}");
        return;
    };
    let start = Instant::now();
    let sock = match UdpSocket::bind("0.0.0.0:0") {
        Ok(s) => s,
        Err(e) => {
            println!("{label}: bind 失败 {e}");
            return;
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
    if let Err(e) = sock.send_to(&payload, target) {
        println!("{label}: 发送失败 {e}");
        return;
    }
    let local = sock.local_addr().map(|a| a.to_string()).unwrap_or_default();
    let mut buf = [0u8; 2048];
    match sock.recv_from(&mut buf) {
        Ok((n, from)) => println!(
            "{label}: ok target={target} local={local} from={from} len={n} rtt={}ms",
            start.elapsed().as_millis()
        ),
        Err(e) => println!("{label}: err target={target} local={local} {e}"),
    }
}

fn main() {
    probe("dns-223.5.5.5:53", "223.5.5.5", 53, dns_query());
    probe("dns-8.8.8.8:53", "8.8.8.8", 53, dns_query());
    probe("ntp-ntp.aliyun.com:123", "ntp.aliyun.com", 123, ntp_query());
    probe(
        "ntp-time.cloudflare.com:123",
        "time.cloudflare.com",
        123,
        ntp_query(),
    );
    probe("stun-miwifi:3478", "111.206.174.2", 3478, stun_binding());
    probe(
        "stun-cloudflare:3478",
        "stun.cloudflare.com",
        3478,
        stun_binding(),
    );
}
