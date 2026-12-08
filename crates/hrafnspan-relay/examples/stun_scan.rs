//! 批量 STUN 探测：一个服务器一个套接字，逐条打印结果；移动网络常只放通部分 STUN 或某个端口，punch_probe 一次只能试两台。

use std::net::UdpSocket;
use std::time::Duration;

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
    let servers: Vec<String> = std::env::args().skip(1).collect();
    if servers.is_empty() {
        eprintln!("用法: stun_scan HOST:PORT [HOST:PORT ...]");
        std::process::exit(64);
    }
    for server in servers {
        let sock: Result<UdpSocket, std::io::Error> = bind_probe_socket();
        match sock {
            Ok(sock) => {
                let local = sock.local_addr().map(|a| a.to_string()).unwrap_or_default();
                match hrafnspan_punch::stun_reflexive_host(&sock, &server, Duration::from_secs(3)) {
                    Ok(addr) => println!("{server}: ok local={local} mapped={addr}"),
                    Err(e) => println!("{server}: err local={local} {e}"),
                }
            }
            Err(e) => println!("{server}: bind-fail {e}"),
        }
    }
}
