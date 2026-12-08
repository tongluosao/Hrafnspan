//! 打洞探针：只跑「配对 → STUN → 候选交换 → 撒包 → 命中」，命中后在打通的套接字上做一次双向回声。
//! 正式链路打洞后马上接 QUIC/TLS，失败时分不清是没打中、套接字单向还是上层握手问题；探针把前三步单独拿出来。
//! 经中继：punch_probe --relay <addr> --room abcd --role host|follow --stun <stun>
//! 带外交换：punch_probe --room abcd --role host --cand-out a.txt --peer-cand b.txt
//! 退出码：0 = 命中且双向收到回包；2 = 命中但回声没回来；3 = 没命中。

use std::net::UdpSocket;
use std::time::{Duration, Instant};

use hrafnspan_punch::control::{self, Frame};
use hrafnspan_relay::{punch_direct, PunchConfig, RelayError, Role, SymPunchOptions};

const PROBE_TAG: &[u8] = b"ORPROBE1";

/// 无参开关：出现即为真，**不**吞下一个 token——`arg` 会把紧随其后的任何 token 当成值，放在命令行末尾时会返回 None。
fn flag(name: &str) -> bool {
    std::env::args().skip(1).any(|a| a == format!("--{name}"))
}

fn arg(name: &str) -> Option<String> {
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == format!("--{name}") {
            return it.next();
        }
        if let Some(v) = a.strip_prefix(&format!("--{name}=")) {
            return Some(v.to_string());
        }
    }
    None
}

fn usage() -> ! {
    eprintln!(
        "用法: punch_probe --role host|follow [--relay H:P --room R | --room R --peer-cand FILE [--cand-out FILE] [--wait-peer SECS]] [--stun S] [--stun-alt S] [--sockets N] [--dev ID]"
    );
    std::process::exit(64)
}

/// 带外交换：写本端 Hello，等对端 Hello；文件里放的就是控制帧的一行文本，与走中继时同一种编码。
fn exchange_via_files(
    cand_out: String,
    peer_cand: String,
    wait: Duration,
) -> impl FnOnce(
    &hrafnspan_punch::control::Hello,
) -> Result<hrafnspan_punch::control::Hello, RelayError>
       + Send
       + 'static {
    move |mine| {
        let line = control::encode(&Frame::Hello(mine.clone()));
        std::fs::write(&cand_out, line.as_bytes())
            .map_err(|e| RelayError::Punch(format!("写本端候选失败（{cand_out}）: {e}")))?;
        println!("probe: 本端候选已写入 {cand_out}");
        let deadline = Instant::now() + wait;
        loop {
            if let Ok(text) = std::fs::read_to_string(&peer_cand) {
                if let Ok(Frame::Hello(peer)) = control::parse(text.trim()) {
                    println!("probe: 已读到对端候选 {peer_cand}");
                    return Ok(peer);
                }
            }
            if Instant::now() >= deadline {
                return Err(RelayError::Punch(format!(
                    "等对端候选超时（{peer_cand}，{} s）",
                    wait.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(300));
        }
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("HRAFNSPAN_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .try_init();

    let room = arg("room").unwrap_or_else(|| usage());
    let role = match arg("role").as_deref() {
        Some("host") => Role::Host,
        Some("follow") | Some("client") => Role::Client,
        _ => usage(),
    };
    let stun = arg("stun");
    let stun_alt = arg("stun-alt");
    let mut cfg = match stun {
        Some(s) => PunchConfig::with_stun(s),
        None => PunchConfig::default(),
    };
    if let Some(alt) = stun_alt {
        cfg = cfg.with_stun_alt(alt);
    }
    if flag("physical-only") {
        cfg.physical_only = true;
    }
    if let Some(raw) = arg("punch-extra") {
        match hrafnspan_punch::parse_extra_list(&raw) {
            Ok(list) => cfg.extra = list,
            Err(e) => {
                eprintln!("probe: --punch-extra 解析失败: {e}");
                std::process::exit(64);
            }
        }
    }

    let mut opts = SymPunchOptions::default();
    if let Some(n) = arg("sockets").and_then(|v| v.parse::<usize>().ok()) {
        opts.sym.sockets = n.max(1);
    }
    if let Some(dev) = arg("dev") {
        opts.dev = Some(dev);
    }

    let started = Instant::now();
    let punched = if let Some(peer_cand) = arg("peer-cand") {
        let cand_out = arg("cand-out").unwrap_or_else(|| format!("{peer_cand}.mine"));
        let wait = Duration::from_secs(
            arg("wait-peer")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(120),
        );
        println!(
            "probe: 起步 offline room={room} role={role:?} stun={:?} alt={:?} peer={peer_cand} out={cand_out}",
            cfg.stun, cfg.stun_alt
        );
        punch_direct(
            &room,
            &cfg,
            &opts,
            role,
            exchange_via_files(cand_out, peer_cand, wait),
        )
        .await
    } else {
        let relay = arg("relay").unwrap_or_else(|| usage());
        println!(
            "probe: 起步 relay={relay} room={room} role={role:?} stun={:?} alt={:?}",
            cfg.stun, cfg.stun_alt
        );
        cfg.attempt_sym(&relay, role, &room, &opts).await
    };
    let punched = match punched {
        Ok(p) => p,
        Err(e) => {
            println!(
                "probe: 打洞失败 elapsed_ms={} err={e}",
                started.elapsed().as_millis()
            );
            std::process::exit(3);
        }
    };
    println!(
        "probe: HIT peer={} elapsed_ms={}",
        punched.peer,
        started.elapsed().as_millis()
    );

    // 双向回声：两端都发 PROBE_TAG+nonce，收到对方的包就回一个 PROBE_TAG+nonce+"ack"。
    let socket: UdpSocket = punched.socket;
    let peer = punched.peer;
    socket
        .set_read_timeout(Some(Duration::from_millis(200)))
        .expect("set_read_timeout");
    let nonce: [u8; 8] = hrafnspan_punch::nonce_for(&room);
    let mut sent = 0u32;
    let mut rx = 0u32;
    let mut acks = 0u32;
    let mut first_from: Option<std::net::SocketAddr> = None;
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut next_send = Instant::now();
    let mut buf = [0u8; 256];
    while Instant::now() < deadline {
        if Instant::now() >= next_send {
            let mut pkt = Vec::with_capacity(24);
            pkt.extend_from_slice(PROBE_TAG);
            pkt.extend_from_slice(&nonce);
            match socket.send_to(&pkt, peer) {
                Ok(_) => sent += 1,
                Err(e) => println!("probe: 发包失败 {e}"),
            }
            next_send = Instant::now() + Duration::from_millis(200);
        }
        if let Ok((n, from)) = socket.recv_from(&mut buf) {
            if n >= 16 && &buf[..8] == PROBE_TAG {
                if first_from.is_none() {
                    first_from = Some(from);
                }
                if n >= 19 && &buf[16..19] == b"ack" {
                    acks += 1;
                } else {
                    // 对方的主动探针：回一个 ack，证明上行也通。
                    let mut ack = Vec::with_capacity(19);
                    ack.extend_from_slice(&buf[..16]);
                    ack.extend_from_slice(b"ack");
                    let _ = socket.send_to(&ack, from);
                    rx += 1;
                }
            }
        }
        if rx > 0 && acks > 0 && sent >= 3 {
            break;
        }
    }
    println!(
        "probe: 回声 sent={sent} peer_probe_rx={rx} acks={acks} first_from={:?}",
        first_from
    );
    if rx > 0 && acks > 0 {
        println!("probe: OK 双向直连成立");
    } else if rx > 0 || acks > 0 {
        println!(
            "probe: 单向 只收到 {}（{}）",
            if rx > 0 { "探针" } else { "回包" },
            if rx > 0 { rx } else { acks }
        );
        std::process::exit(2);
    } else {
        println!("probe: 命中但零收包（打通的端口互相不可达）");
        std::process::exit(2);
    }
}
