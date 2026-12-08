//! 通用 UDP 回环测试：往目标发一行 `ORPING`，看有没有回包——回显服务不限载荷，可区分「封 UDP 端口」与「只封 STUN 载荷」。

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

/// 诊断工具统一走物理网卡（设 HRAFNSPAN_PHYSICAL=1）：本机 TUN 会把
/// 任意 UDP 劫走，绑 0.0.0.0 测出来的「通/不通」不代表运营商那条路。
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
        eprintln!("bind: 找不到物理网卡，退回默认");
    }
    hrafnspan_punch::bind_socket(0).map_err(|e| std::io::Error::other(e.to_string()))
}

fn main() {
    let Some(target) = std::env::args().nth(1) else {
        eprintln!("用法: udp_ping HOST:PORT");
        std::process::exit(64);
    };
    let Some(addr) = target
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.find(|a| a.is_ipv4()))
    else {
        println!("{target}: 解析失败");
        return;
    };
    let sock: UdpSocket = match bind_probe_socket() {
        Ok(s) => s,
        Err(e) => {
            println!("{target}: bind 失败 {e}");
            return;
        }
    };
    let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
    let start = Instant::now();
    if let Err(e) = sock.send_to(b"ORPING", addr) {
        println!("{target}: 发送失败 {e}");
        return;
    }
    let local: SocketAddr = sock
        .local_addr()
        .unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
    let mut buf = [0u8; 2048];
    match sock.recv_from(&mut buf) {
        Ok((n, from)) => println!(
            "{target}: ok local={local} from={from} len={n} rtt={}ms body={:?}",
            start.elapsed().as_millis(),
            String::from_utf8_lossy(&buf[..n.min(32)])
        ),
        Err(e) => println!("{target}: err local={local} {e}"),
    }
}
