//! 中继服务进程：一台有公网地址的机器跑它，两端用 `--relay <addr> --room <name>` 连过来，不需要端口转发。

use std::process::ExitCode;

use clap::Parser;
use hrafnspan_relay::{Relay, RelayLimits};

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-relay", about = "Hrafnspan 中继服务")]
struct Args {
    /// 监听地址。对外提供服务时应监听 0.0.0.0。
    #[arg(long, default_value = "0.0.0.0:9802")]
    listen: String,

    /// 要求客户端携带中继 token（也可用 HRAFNSPAN_RELAY_TOKEN）。
    /// 配置后只接受带 HMAC 证明的 v2 hello；最短 16 个字符，不写进日志。
    #[arg(long)]
    relay_token: Option<String>,

    /// 同时提供 STUN（UDP）的端口，0 表示关闭。打洞要靠它问出自己的公网映射。
    #[arg(long, default_value_t = 0)]
    stun_port: u16,

    /// Total admitted sockets, including slow hello, waiting and paired sockets.
    #[arg(long, default_value_t = 2048, value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
    max_connections: u32,

    /// Maximum simultaneously admitted sockets from one source IP.
    #[arg(long, default_value_t = 128, value_parser = clap::value_parser!(u32).range(1..=1_000_000))]
    max_connections_per_ip: u32,

    /// Aggregate relay payload limit (decimal kbps, both directions), 0 = unlimited.
    #[arg(long, default_value_t = 0)]
    max_kbps: u32,

    /// Aggregate payload per paired session (decimal kbps, both directions), 0 = unlimited.
    #[arg(long, default_value_t = 0)]
    max_kbps_per_session: u32,
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("HRAFNSPAN_LOG")
                .unwrap_or_else(|_| "info".into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .init();
    let args = Args::parse();
    if args.stun_port != 0 {
        let bind = format!("0.0.0.0:{}", args.stun_port);
        let bind: std::net::SocketAddr = match bind.parse() {
            Ok(addr) => addr,
            Err(e) => {
                tracing::error!(error = %e, "STUN 监听地址非法");
                return ExitCode::FAILURE;
            }
        };
        if let Err(e) = hrafnspan_relay::spawn_stun_server(bind) {
            tracing::error!(error = %e, "STUN 启动失败");
            return ExitCode::FAILURE;
        }
    }
    let token = args
        .relay_token
        .clone()
        .or_else(|| std::env::var("HRAFNSPAN_RELAY_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(token) = &token {
        if token.len() < 16 {
            eprintln!("--relay-token / HRAFNSPAN_RELAY_TOKEN 至少 16 个字符");
            return ExitCode::FAILURE;
        }
    }
    let relay = Relay::with_limits(RelayLimits {
        max_connections: args.max_connections as usize,
        max_connections_per_ip: args.max_connections_per_ip as usize,
        max_kbps: args.max_kbps,
        max_kbps_per_session: args.max_kbps_per_session,
    });
    let relay = match token {
        Some(token) => {
            tracing::info!(event = "relay_auth_enabled", "中继 token 鉴权已启用");
            relay.with_token(token)
        }
        None => {
            tracing::warn!(
                event = "relay_auth_disabled",
                "中继未配置 token：知道房间名的人仍可占位"
            );
            relay
        }
    };
    match relay.serve(&args.listen).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!(error = %e, "中继启动失败");
            ExitCode::FAILURE
        }
    }
}
