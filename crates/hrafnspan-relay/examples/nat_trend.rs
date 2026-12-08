//! 同一个套接字依次问多个 STUN，按询问顺序打印映射端口：判 NAT4 的端口分配方向（递增/递减/随机），是定向预测（±20）的前提。
//! 与 classify 的区别是保留顺序，classify 只留 min/max，看不出方向。

use std::net::UdpSocket;
use std::time::Duration;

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
    let servers: Vec<String> = std::env::args().skip(1).collect();
    if servers.is_empty() {
        eprintln!("用法: nat_trend HOST:PORT [HOST:PORT ...]（建议 3 个以上可用的 STUN）");
        std::process::exit(64);
    }
    let sock: UdpSocket = match bind_probe_socket() {
        Ok(s) => s,
        Err(e) => {
            println!("bind 失败: {e}");
            return;
        }
    };
    println!("local={:?}", sock.local_addr());
    let mut ports: Vec<u16> = Vec::new();
    for server in &servers {
        match hrafnspan_punch::stun_reflexive_host(&sock, server, Duration::from_secs(3)) {
            Ok(addr) => {
                ports.push(addr.port());
                println!("{server}: mapped={addr}");
            }
            Err(e) => println!("{server}: err {e}"),
        }
    }
    if ports.len() >= 2 {
        let deltas: Vec<i64> = ports
            .windows(2)
            .map(|w| w[1] as i64 - w[0] as i64)
            .collect();
        let inc = deltas.iter().all(|d| *d > 0 && *d < 100);
        let dec = deltas.iter().all(|d| *d < 0 && *d > -100);
        println!(
            "ports={ports:?} deltas={deltas:?} trend={}",
            if inc {
                "inc"
            } else if dec {
                "dec"
            } else {
                "random"
            }
        );
    }
}
