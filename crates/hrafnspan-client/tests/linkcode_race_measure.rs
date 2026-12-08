//! 手动量测：对**真实被控端**跑一遍连接码竞速（单测里只有假 future，量不到真握手耗时）。
//!
//! 用法（PowerShell）：
//!   $env:OR_MEASURE_CODE = "<forge_code 产出的码>"    # 2 个不可达 + 1 个可达
//!   $env:HRAFNSPAN_CONNECT_RACE = "serial"            # serial / stagger / parallel
//!   cargo test -p hrafnspan-client --test linkcode_race_measure -- --ignored --nocapture
//!
//! 一次进程只跑一种形态：被控端是单会话串行的，串着跑三种形态会互相干扰。
use std::time::Instant;

use hrafnspan_client::race::{attempt_timeout_from_env, RacePolicy};
use hrafnspan_client::{Client, ClientConfig};

#[tokio::test]
#[ignore = "需要真实被控端：用 OR_MEASURE_CODE 指定连接码，手动跑"]
async fn measure_connect_code_on_a_real_agent() {
    let Ok(text) = std::env::var("OR_MEASURE_CODE") else {
        eprintln!("没设 OR_MEASURE_CODE，不量测");
        return;
    };
    let policy = RacePolicy::from_env();
    let attempt = attempt_timeout_from_env(3000);
    let mut cfg = ClientConfig::default();
    // 连接码自带候选地址，cfg.connect 留空，避免把别的地址混进来。
    cfg.connect.clear();

    let started = Instant::now();
    let result = Client::connect_code_with_policy(&cfg, &text, attempt, &policy).await;
    let elapsed = started.elapsed();
    match &result {
        Ok((_client, _code, addr)) => println!(
            "MEASURE ok mode={} attempt_ms={} elapsed_ms={} used={}",
            policy.mode.as_str(),
            attempt.as_millis(),
            elapsed.as_millis(),
            addr
        ),
        Err(e) => println!(
            "MEASURE fail mode={} attempt_ms={} elapsed_ms={} error={e}",
            policy.mode.as_str(),
            attempt.as_millis(),
            elapsed.as_millis()
        ),
    }
    // 让"被控端忙"可复现：连上之后保持会话若干毫秒，别的控制端这时来连就是"忙"。
    let hold_ms: u64 = std::env::var("OR_MEASURE_HOLD_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if hold_ms > 0 {
        println!("MEASURE hold_ms={hold_ms}");
        tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
    }
    assert!(result.is_ok(), "量测必须先连上，否则测的不是竞速耗时");
}
