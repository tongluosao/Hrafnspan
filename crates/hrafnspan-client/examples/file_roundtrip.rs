//! 端到端验双向文件传输：上传一个文件到被控端，再原样拉回来。
//!
//! 用法（先起一个本机被控端）：`cargo run -p hrafnspan-client --example file_roundtrip -- <addr> <待上传文件> <接收目录>`
//! 打印 UPLOAD/PULL 两行结果与 sha256，供脚本比对；任一步失败都以非零码退出。

use std::path::Path;
use std::time::Duration;

use hrafnspan_client::{Client, ClientConfig, ClientEvent, TlsMode, Transport};
use sha2::{Digest, Sha256};

fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    let data = std::fs::read(path)?;
    Ok(Sha256::digest(&data).into())
}

fn hex(d: &[u8; 32]) -> String {
    d.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let all: Vec<String> = std::env::args().skip(1).collect();
    // 第二个参数是 "recv" 时只等对端推送（用于验被控端 --pipe 的 sendfile 命令）。
    let recv_only = all.get(1).map(String::as_str) == Some("recv");
    let mut args = all.into_iter();
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:9615".into());
    if recv_only {
        args.next();
        let recv = args.next().expect("缺少接收目录");
        std::fs::create_dir_all(&recv).expect("建接收目录失败");
        let cfg = ClientConfig {
            connect: addr,
            tls: TlsMode::Off,
            transport: Transport::Tcp,
            recv_dir: Some(recv.into()),
            ..ClientConfig::default()
        };
        let mut client = Client::connect(&cfg).await.expect("连接被控端失败");
        println!("WAITING for pushed files...");
        loop {
            match tokio::time::timeout(Duration::from_secs(120), client.next_event()).await {
                Ok(Ok(ClientEvent::FileReceived {
                    path,
                    written,
                    ok,
                    error,
                    ..
                })) => {
                    println!("PUSH ok={ok} written={written} path={path} err={error}");
                    if let Ok(sum) = sha256_file(Path::new(&path)) {
                        println!("SHA_PUSHED {}", hex(&sum));
                    }
                    if !ok {
                        std::process::exit(2);
                    }
                    return;
                }
                Ok(Ok(_)) => {}
                Ok(Err(e)) => {
                    eprintln!("会话结束：{e}");
                    std::process::exit(6);
                }
                Err(_) => {
                    eprintln!("等待推送超时");
                    std::process::exit(7);
                }
            }
        }
    }
    let up = args.next().expect("缺少待上传文件路径");
    let recv = args.next().expect("缺少接收目录");
    std::fs::create_dir_all(&recv).expect("建接收目录失败");

    let cfg = ClientConfig {
        connect: addr,
        tls: TlsMode::Off,
        transport: Transport::Tcp,
        recv_dir: Some(recv.clone().into()),
        ..ClientConfig::default()
    };
    let mut client = Client::connect(&cfg).await.expect("连接被控端失败");
    println!(
        "CONNECTED files={} written={} tree={}",
        client.supports_file_transfer(),
        client.supports_file_written(),
        client.supports_file_tree()
    );

    let src_sum = sha256_file(Path::new(&up)).expect("读源文件失败");
    // 上传：send_file 内部会驱动事件循环直到拿到 FileResult。
    let res = tokio::time::timeout(Duration::from_secs(120), client.send_file(Path::new(&up)))
        .await
        .expect("上传超时")
        .expect("上传失败");
    println!(
        "UPLOAD ok={} written={} err={}",
        res.ok, res.written, res.error
    );
    if !res.ok {
        std::process::exit(2);
    }
    // 本地 file_id 是 begin_upload 分配的，send_file 不返回它；路径回报按 1 递增的编号查不到时
    // 就跳过——拉回用的是被控端上的原始路径由命令行给，不依赖这个映射。
    let remote = args.next().unwrap_or_else(|| {
        // 没给远端路径时按"接收目录/文件名"猜（被控端 --recv-dir 的常见布局）。
        format!(
            "{recv}\\{}\\{}",
            "..",
            Path::new(&up).file_name().unwrap().to_string_lossy()
        )
    });
    println!("REMOTE {remote}");

    // 拉回：先发 PullRequest，再按事件等 FileReceived；期间可能有别的消息插进来。
    client
        .request_pull(vec![remote.clone()])
        .await
        .expect("拉取请求发送失败");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        if tokio::time::Instant::now() >= deadline {
            eprintln!("PULL 超时");
            std::process::exit(3);
        }
        match tokio::time::timeout(Duration::from_secs(5), client.next_event()).await {
            Ok(Ok(ClientEvent::FileReceived {
                path,
                written,
                ok,
                error,
                ..
            })) => {
                println!("PULL ok={ok} written={written} path={path} err={error}");
                let got = sha256_file(Path::new(&path)).expect("读回文件失败");
                println!("SHA_SRC {}", hex(&src_sum));
                println!("SHA_GOT {}", hex(&got));
                if !ok || got != src_sum {
                    std::process::exit(4);
                }
                println!("ROUNDTRIP OK");
                return;
            }
            Ok(Ok(ClientEvent::FileResult(r))) => {
                // 被拒的拉取请求会回 transfer_id=0 的 FileResult（见协议注释）。
                if r.transfer_id == 0 && !r.ok {
                    eprintln!("PULL 被拒：{}", r.error);
                    std::process::exit(5);
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => {
                eprintln!("会话结束：{e}");
                std::process::exit(6);
            }
            Err(_) => {}
        }
    }
}
