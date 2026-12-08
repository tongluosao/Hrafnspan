//! 量测小工具：保留原连接码的指纹与 nonce，只把候选地址换掉。
//! 用法：cargo run -p hrafnspan-linkcode --example forge_code -- "OR1-..." 3600 192.0.2.1:9711 203.0.113.9:9711 127.0.0.1:9711
//! 第二个参数是新码有效期（秒），可放宽以便多轮量测；指纹没变，安全性语义不受影响。
//! 只接受 ip:port 字面量（量测不依赖 DNS，避免把解析耗时算进连接耗时）。
use std::net::{IpAddr, SocketAddr};

use hrafnspan_proto::linkcode::{now_unix, LinkCode, LinkEndpoint};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(text), Some(ttl)) = (args.next(), args.next()) else {
        eprintln!("用法: forge_code <原码> <ttl秒> <host:port>...");
        std::process::exit(2);
    };
    let ttl: u32 = ttl
        .parse()
        .map_err(|_| format!("ttl 要是整数秒，收到: {ttl}"))?;
    let base = LinkCode::decode(&text)?;
    let mut endpoints = Vec::new();
    for spec in args {
        let addr: SocketAddr = spec
            .parse()
            .map_err(|_| format!("地址要写成 ip:port，收到: {spec}"))?;
        endpoints.push(match addr.ip() {
            IpAddr::V4(v4) => LinkEndpoint::V4(v4.octets(), addr.port()),
            IpAddr::V6(v6) => LinkEndpoint::V6(v6.octets(), addr.port()),
        });
    }
    let expires_at = now_unix() + ttl;
    let code = LinkCode::new(*base.fingerprint(), endpoints, expires_at, *base.nonce())?;
    println!("{}", code.encode());
    Ok(())
}
