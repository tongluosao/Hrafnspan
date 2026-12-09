//! 端口探测韧性回归：握手窗口里的对端失败（裸 TCP 连上就断、发垃圾、不发 StartStream 就断）
//! 只能结束这一条连接，不能带走被控端进程；断言日志里留下 event="handshake_abandoned"。

use std::io::Write;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hrafnspan_proto::{CodecId, Hello, Message, StartStream, PROTOCOL_VERSION};
use hrafnspan_transport::Connection;

/// 被控端进程句柄。Drop 里收尸：测试失败/提前返回也不留孤儿进程。
struct Agent {
    child: Child,
    addr: String,
    log: PathBuf,
    data_dir: PathBuf,
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

impl Agent {
    fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    /// 进程死了就别再断言别的：把日志尾巴带出来，失败原因才看得见。
    fn assert_alive(&mut self, when: &str) {
        if !self.alive() {
            let text = self.log_text();
            let tail: Vec<&str> = text.lines().rev().take(15).collect();
            panic!(
                "{when} 之后被控端进程退出了。日志尾巴：\n{}",
                tail.into_iter().rev().collect::<Vec<_>>().join("\n")
            );
        }
    }
}

fn free_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑定临时端口失败");
    let port = listener.local_addr().expect("取临时端口失败").port();
    drop(listener);
    port
}

fn spawn_agent() -> Agent {
    let port = free_port();
    // 目录名必须每个 Agent 唯一：同一个测试二进制里的多个用例是并行跑的，
    // 只用进程号会让它们互相删掉对方的日志目录（症状是断言里日志一片空白）。
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let data_dir =
        std::env::temp_dir().join(format!("hrafnspan-probe-{}-{}", std::process::id(), seq));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).expect("建数据目录失败");
    let log = data_dir.join("agent.log");
    let stderr = std::fs::File::create(&log).expect("建日志文件失败");
    let child = Command::new(env!("CARGO_BIN_EXE_hrafnspan-agent"))
        .args([
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--capture",
            "synthetic",
            "--width",
            "320",
            "--height",
            "240",
            "--no-auth",
            "--clipboard",
            "off",
            "--audio",
            "off",
            "--discover",
            "off",
            "--mdns",
            "off",
            "--input",
            "dry-run",
            "--data-dir",
            &data_dir.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr))
        .spawn()
        .expect("启动被控端失败");
    let agent = Agent {
        child,
        addr: format!("127.0.0.1:{port}"),
        log,
        data_dir,
    };

    // 等「agent 就绪」再开始探测：固定 sleep 既慢又不稳。
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let text = agent.log_text();
        if text.contains("agent 就绪") {
            return agent;
        }
        if Instant::now() > deadline {
            panic!("被控端 30 秒内没有就绪。日志：\n{text}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// probeAddr 的等价物：连上就走，一个字节都不发。
fn probe_bare(addr: &str) {
    let stream = TcpStream::connect(addr).expect("探测连接失败");
    drop(stream);
}

/// 端口扫描发垃圾字节的等价物。
fn probe_garbage(addr: &str) {
    let mut stream = TcpStream::connect(addr).expect("探测连接失败");
    stream.write_all(&[0xA5u8; 24]).expect("写垃圾字节失败");
    let _ = stream.flush();
    drop(stream);
}

async fn complete_hello(addr: &str, name: &str) -> Result<Connection, String> {
    let tcp = tokio::net::TcpStream::connect(addr)
        .await
        .map_err(|e| format!("连接失败: {e}"))?;
    let mut conn = Connection::from_tcp(tcp);
    conn.send(&Message::Hello(Hello::anonymous(name)))
        .await
        .map_err(|e| format!("发 Hello 失败: {e}"))?;
    let ack = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match conn.recv().await {
                Ok(Message::HelloAck(ack)) => return Ok(ack),
                Ok(_) => continue,
                Err(e) => return Err(format!("读握手消息失败: {e}")),
            }
        }
    })
    .await
    .map_err(|_| "3 秒内没收到 HelloAck".to_string())??;
    if ack.protocol_version != PROTOCOL_VERSION {
        return Err(format!(
            "协议版本不符：期望 {PROTOCOL_VERSION}，实际 {}",
            ack.protocol_version
        ));
    }
    Ok(conn)
}

/// 真实会话：Hello → HelloAck → StartStream → 至少一片视频数据。
/// 失败返回错误而不是 panic：上一条连接收尾期间可能吃一次忙拒绝（RST），按控制端做法重试。
async fn try_real_session(addr: &str) -> Result<(), String> {
    let mut conn = complete_hello(addr, "probe-resilience").await?;
    conn.send(&Message::StartStream(StartStream {
        codec: CodecId::RawBgra,
        fps: 30,
        max_kbps: 0,
    }))
    .await
    .map_err(|e| format!("发 StartStream 失败: {e}"))?;

    let got_video = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match conn.recv().await {
                Ok(Message::Video(_)) => return Ok(true),
                Ok(_) => continue,
                Err(e) => return Err(format!("读推流消息失败: {e}")),
            }
        }
    })
    .await
    .map_err(|_| "30 秒内没有收到视频数据".to_string())??;
    if !got_video {
        return Err("握手成功但推流没有开始".to_string());
    }
    let _ = conn.send(&Message::Bye).await;
    Ok(())
}

/// 真实会话，撞上忙拒绝（RST）就重试：最多 10 次、每次间隔 250ms。
async fn real_session(addr: &str) {
    let mut last = String::from("(没有尝试)");
    for _ in 0..10 {
        match try_real_session(addr).await {
            Ok(()) => return,
            Err(e) => {
                last = e;
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    }
    panic!("真实会话连续 10 次都没成功，最后一次错误：{last}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probes_do_not_kill_agent() {
    let mut agent = spawn_agent();
    let addr = agent.addr.clone();

    // 1) 连续 50 次裸探测（设备列表/端口扫描的形状）。
    for i in 0..50 {
        probe_bare(&addr);
        agent.assert_alive(&format!("第 {i} 次裸探测"));
    }

    // 2) 垃圾字节：解析不出消息时只该结束这条连接。
    for i in 0..5 {
        probe_garbage(&addr);
        agent.assert_alive(&format!("第 {i} 次垃圾字节探测"));
    }

    // 3) 等到 HelloAck 后主动结束，确保测到的是握手中断而非忙时拒绝新连接。
    let conn = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match complete_hello(&addr, "probe-hello-then-close").await {
                Ok(conn) => break conn,
                Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
            }
        }
    })
    .await
    .expect("被控端 10 秒内未完成取消会话所需的 Hello");
    drop(conn);
    // 等日志落盘（上限 5 秒），而不是赌一个固定 sleep。
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if agent.log_text().contains("handshake_abandoned") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    agent.assert_alive("Hello 后未发 StartStream 的探测");
    assert!(
        agent.log_text().contains("handshake_abandoned"),
        "完成 Hello 后中断会话时应记录 handshake_abandoned。日志：\n{}",
        agent.log_text()
    );

    // 4) 被控端还得能正常服务一次真实会话。
    real_session(&addr).await;
    agent.assert_alive("真实会话之后");

    let log = agent.log_text();
    assert!(
        !log.contains("等待 StartStream 失败"),
        "旧缺陷的报错文案不该再出现（它意味着错误冒泡到了 main）。日志：\n{log}"
    );
}

/// 日志里是否留下了某个 stage 的读超时（event / stage / reason 必须在同一行）。
/// 两种引号形式都认：tracing 的字符串字段可能带引号，换 formatter 就可能没有。
fn has_stage_timeout(log: &str, stage: &str) -> bool {
    let quoted = format!("stage=\"{stage}\"");
    let bare = format!("stage={stage}");
    log.lines().any(|line| {
        let timed_out = line.contains("reason=\"timeout\"") || line.contains("reason=timeout");
        let at_stage = line.contains(&quoted) || line.contains(&bare);
        line.contains("handshake_abandoned") && timed_out && at_stage
    })
}

/// 轮询等某条日志出现（上限 secs 秒）：CI 的 2 vCPU runner 上读超时可能晚于固定 sleep 才落盘。
async fn wait_log<F: Fn(&str) -> bool>(agent: &mut Agent, secs: u64, pred: F) -> String {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        let log = agent.log_text();
        if pred(&log) || Instant::now() >= deadline {
            return log;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// 只发一个字节的慢速客户端不能长期占住会话槽位。
/// TLS 首字节探测 5 秒只处理「一个字节都不发」的对端；半帧客户端落在应用层 Hello 的 10 秒读超时上。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn silent_client_is_dropped_and_agent_keeps_serving() {
    let mut agent = spawn_agent();
    let addr = agent.addr.clone();

    // 1) 连上后一个字节都不发，持住 12 秒（端口扫描、挂死的控制端）。
    let silent = std::net::TcpStream::connect(&addr).expect("静默连接失败");
    tokio::time::sleep(Duration::from_secs(12)).await;
    agent.assert_alive("静默客户端持住 12 秒");

    // 2) 只发一个字节就停：半个帧头，应用层等不到完整消息。
    {
        let mut slow = std::net::TcpStream::connect(&addr).expect("慢速连接失败");
        slow.write_all(&[0x00]).expect("写首字节失败");
        let _ = slow.flush();
        tokio::time::sleep(Duration::from_secs(12)).await;
        drop(slow);
    }
    drop(silent);
    tokio::time::sleep(Duration::from_millis(300)).await;
    agent.assert_alive("只发一个字节的慢速客户端持住 12 秒");

    let log = wait_log(&mut agent, 30, |log| {
        log.contains("等待对端首字节超时") && has_stage_timeout(log, "hello")
    })
    .await;
    assert!(
        log.contains("等待对端首字节超时"),
        "一个字节都不发的对端应当死在 TLS 首字节探测（5 秒）上。日志：\n{log}"
    );
    assert!(
        has_stage_timeout(&log, "hello"),
        "半帧慢速客户端必须留下 handshake_abandoned(stage=hello, reason=timeout)。日志：\n{log}"
    );
    // 握手阶段不许拉起编码器：这条连接一个字节都没说对，不该动 GPU。
    assert!(
        !log.contains("encoder_effective") && !log.contains("encoder_selected"),
        "握手阶段不应该建编码器（P1-a 要求推迟到 StartStream 之后）。日志：\n{log}"
    );
    assert!(
        !log.contains("codec_hevc_probe"),
        "握手阶段不应该跑 HEVC 探针会话（P1-a）。日志：\n{log}"
    );
    // 这里不查 codec_hevc_capability：那一行是在 HelloAck 里声明能力位时打的，
    // 而这个用例的两条连接一条都没走到 Hello，本就不该出现。

    // 3) 超时清掉之后，真实会话必须还能正常开起来。
    real_session(&addr).await;
    agent.assert_alive("慢速客户端之后");
    let after = agent.log_text();
    assert!(
        after.contains("encoder_effective"),
        "真实会话应当实际建编码器。日志：\n{after}"
    );
}

/// P1-b 回归（start_stream 档）：Hello / HelloAck 都做完，然后既不发 StartStream
/// 也不断开——修复前这种对端会一直占住串行会话槽位，后面的真实控制端只能吃忙拒绝。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_then_hold_times_out_start_stream() {
    let mut agent = spawn_agent();
    let addr = agent.addr.clone();

    let tcp = tokio::net::TcpStream::connect(&addr)
        .await
        .expect("连接失败");
    let mut conn = Connection::from_tcp(tcp);
    conn.send(&Message::Hello(Hello::anonymous("probe-hold-before-start")))
        .await
        .expect("发 Hello 失败");
    let ack = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match conn.recv().await.expect("读握手消息失败") {
                Message::HelloAck(ack) => return ack,
                _ => continue,
            }
        }
    })
    .await
    .expect("30 秒内没收到 HelloAck");
    assert_eq!(ack.protocol_version, PROTOCOL_VERSION);

    // 不发 StartStream，也不关连接：真正的「赖着不走」。
    tokio::time::sleep(Duration::from_secs(12)).await;
    agent.assert_alive("HelloAck 后不发 StartStream 持住 12 秒");

    let log = wait_log(&mut agent, 30, |log| has_stage_timeout(log, "start_stream")).await;
    assert!(
        has_stage_timeout(&log, "start_stream"),
        "赖在 StartStream 之前的对端必须留下 handshake_abandoned(stage=start_stream, reason=timeout)。日志：\n{log}"
    );
    assert!(
        !log.contains("encoder_effective") && !log.contains("encoder_selected"),
        "StartStream 之前不该建编码器（P1-a）。日志：\n{log}"
    );
    assert!(
        !log.contains("codec_hevc_probe"),
        "握手阶段不该跑 HEVC 探针会话（P1-a）。日志：\n{log}"
    );
    assert!(
        log.contains("codec_hevc_capability"),
        "HEVC 能力位应当由静态判断声明（source=static），而不是靠探针。日志：\n{log}"
    );

    drop(conn);
    real_session(&addr).await;
    agent.assert_alive("赖住的对端被读超时清理之后");
}
