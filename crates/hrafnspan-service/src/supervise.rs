//! helper 的守护循环：拉起 → 等它连上管道 → 服务会话 → 崩了按退避重启。
//!
//! 与 --serve 的区别：这里由服务**自己**拉起 helper，能观察它的生死；--serve 是被人手工塞进来一个 helper。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tracing::{info, warn};

use crate::eventlog::{self, Level};
use crate::pipe::{create_helper_pipe, HelperPipe};
use crate::serve::{handle_helper, SessionOptions};
use crate::session::{process_alive, spawn_helper, spawn_helper_plain};
use crate::supervisor::RestartPolicy;

/// 检查 helper 是否还活着的粒度。250 ms 足够让崩溃后的重启看起来是即时的，
/// 又不会把服务变成忙等。
const WATCH_POLL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone)]
pub struct SuperviseConfig {
    pub registry: Option<Arc<crate::session_registry::SessionRegistry>>,
    /// 目标会话号；u32::MAX 表示不校验（自测）。
    pub session: u32,
    pub pipe: String,
    pub listen: String,
    pub helper_exe: String,
    pub helper_args: Vec<String>,
    /// 诊断用：在当前会话里直接起 helper，而不是 CreateProcessAsUser。
    pub plain: bool,
    pub max_restarts: u32,
}

pub async fn supervise(cfg: SuperviseConfig, stopping: Arc<AtomicBool>) -> Result<()> {
    let mut policy = RestartPolicy::new(
        cfg.max_restarts,
        Duration::from_secs(1),
        Duration::from_secs(30),
    );
    loop {
        if stopping.load(Ordering::SeqCst) {
            info!(event = "service_stopping", "收到停止指令，守护循环退出");
            break;
        }

        // 每轮一个唯一管道名：上一轮的实例句柄可能还没释放，同名再加 FILE_FLAG_FIRST_PIPE_INSTANCE
        // 会直接 ERROR_ACCESS_DENIED（表现为服务一直建管道、helper 一直连不上）。名字通过 --pipe 传给 helper。
        let pipe = next_pipe_name(&cfg.pipe);
        // 先把管道建好再拉起 helper：反过来会出现 helper 先连一次、发现没管道就退出，
        // 服务随后才建好实例，双方互等的竞态。
        let server: HelperPipe = match create_helper_pipe(&pipe, cfg.session) {
            Ok(server) => server,
            Err(e) => {
                warn!(event = "service_pipe_failed", pipe = %pipe, error = %e, "建管道失败");
                eventlog::log(
                    Level::Error,
                    eventlog::EVENT_SERVICE_ERROR,
                    &format!("建管道失败: {e}"),
                );
                // 管道都建不出来（重名/权限）是配置或环境问题，重启 helper 也无济于事，
                // 交给 manager 冷却后重试，不在这里空转。
                return Err(anyhow::anyhow!("建管道失败: {e}"));
            }
        };
        let args = helper_arguments(&cfg, &pipe);
        let spawned = if cfg.plain {
            spawn_helper_plain(&cfg.helper_exe, &args)
        } else {
            spawn_helper(cfg.session, &cfg.helper_exe, &args)
        };
        let pid = match spawned {
            Ok(pid) => {
                info!(
                    event = "service_spawned",
                    pid,
                    plain = cfg.plain,
                    "helper 已启动"
                );
                eventlog::log(
                    Level::Info,
                    eventlog::EVENT_HELPER_SPAWNED,
                    &format!("helper 已启动 pid={pid} session={}", cfg.session),
                );
                pid
            }
            Err(e) => {
                warn!(event = "service_spawn_failed", error = %e, "拉起 helper 失败");
                eventlog::log(
                    Level::Error,
                    eventlog::EVENT_SERVICE_ERROR,
                    &format!("拉起 helper 失败: {e}"),
                );
                // 拉起失败按「活了 0 秒」计入退避，否则会以最快速度空转。
                match policy.on_exit(Duration::ZERO) {
                    Some(delay) => {
                        info!(
                            event = "helper_restart",
                            delay_ms = delay.as_millis() as u64,
                            "等待后重试"
                        );
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    None => {
                        give_up(&policy);
                        return Ok(());
                    }
                }
            }
        };

        let started = Instant::now();
        let mut connected = None;
        // 管道已经建好，只剩等 helper 连上来；同时盯着它的生死。
        let checked_session = ((!cfg.plain || cfg.registry.is_some()) && cfg.session != u32::MAX)
            .then_some(cfg.session);
        let connecting = server.connect_verified(pid, checked_session);
        tokio::pin!(connecting);
        while !stopping.load(Ordering::SeqCst) {
            tokio::select! {
                accepted = &mut connecting => {
                    match accepted {
                        Ok(conn) => connected = Some(conn),
                        Err(e) => {
                            warn!(event = "service_pipe_failed", pipe = %pipe, error = %e, "等 helper 连上来失败");
                            eventlog::log(Level::Error, eventlog::EVENT_SERVICE_ERROR, &format!("等 helper 连上来失败: {e}"));
                        }
                    }
                    break;
                }
                _ = tokio::time::sleep(WATCH_POLL) => {
                    if !process_alive(pid) {
                        break;
                    }
                }
            }
        }

        if let Some(conn) = connected {
            let opts = SessionOptions {
                registry: cfg.registry.clone(),
                expected_pid: Some(pid),
                listen: &cfg.listen,
                // u32::MAX 是「不校验」的哨兵：自测时 helper 是当前 shell 起的，会话号对不上。
                // plain 模式同理：它就是在当前会话里起 helper，上报的会话号必然不是目标会话。
                expected_session: checked_session,
                deadline: None,
                stopping: Some(stopping.clone()),
            };
            match handle_helper(conn, opts).await {
                Ok(outcome) => info!(event = "service_session_end", outcome = ?outcome, "会话结束"),
                Err(e) => warn!(event = "service_session_error", error = %e, "会话异常结束"),
            }
        }

        if stopping.load(Ordering::SeqCst) {
            break;
        }
        let ran_for = started.elapsed();
        match policy.on_exit(ran_for) {
            Some(delay) => {
                info!(
                    event = "helper_restart",
                    pid,
                    ran_ms = ran_for.as_millis() as u64,
                    delay_ms = delay.as_millis() as u64,
                    attempts = policy.attempts(),
                    "helper 退出，等待后重启"
                );
                eventlog::log(
                    Level::Warning,
                    eventlog::EVENT_HELPER_EXITED,
                    &format!(
                        "helper pid={pid} 运行 {} ms 后退出，{} ms 后重启（第 {} 次）",
                        ran_for.as_millis(),
                        delay.as_millis(),
                        policy.attempts()
                    ),
                );
                tokio::time::sleep(delay).await;
            }
            None => {
                give_up(&policy);
                break;
            }
        }
    }
    Ok(())
}

fn give_up(policy: &RestartPolicy) {
    warn!(
        event = "helper_gave_up",
        attempts = policy.attempts(),
        "helper 连续崩溃，放弃重启"
    );
    eventlog::log(
        Level::Error,
        eventlog::EVENT_HELPER_GIVE_UP,
        &format!(
            "helper 连续 {} 次未稳定运行（阈值 {} ms），已停止重启",
            policy.attempts(),
            policy.healthy_after().as_millis()
        ),
    );
}

/// 拼给 helper 的参数；--helper 在 agent 那边是 on/off 开关而不是布尔开关，漏掉 on 会让 clap 把下一个选项当成它的值。
/// 生成下一轮的管道名（每轮唯一，避免 FILE_FLAG_FIRST_PIPE_INSTANCE 撞名）。
fn next_pipe_name(base: &str) -> String {
    use std::sync::atomic::AtomicU32;
    static SEQ: AtomicU32 = AtomicU32::new(0);
    format!("{}.{}", base, SEQ.fetch_add(1, Ordering::Relaxed))
}

fn helper_arguments(cfg: &SuperviseConfig, pipe: &str) -> Vec<String> {
    let mut args = vec![
        "--helper".to_string(),
        "on".to_string(),
        "--pipe".to_string(),
        pipe.to_string(),
    ];
    // 服务模式下 helper 要长期在，默认单会话关闭；调用方显式给了就不覆盖。
    if cfg.registry.is_some() {
        args.push("--broker-channel".to_string());
        if !cfg
            .helper_args
            .iter()
            .any(|arg| arg == "--transport" || arg.starts_with("--transport="))
        {
            args.extend(["--transport".into(), "tcp".into()]);
        }
        if !cfg
            .helper_args
            .iter()
            .any(|arg| arg == "--tls" || arg.starts_with("--tls="))
        {
            args.extend(["--tls".into(), "on".into()]);
        }
    }
    if !cfg.helper_args.iter().any(|a| a == "--single-session") {
        args.push("--single-session".to_string());
        args.push("off".to_string());
    }
    args.extend(cfg.helper_args.iter().cloned());
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(args: Vec<String>) -> SuperviseConfig {
        SuperviseConfig {
            registry: None,
            session: 1,
            pipe: r"\\.\pipe\hrafnspan.ctl.1".to_string(),
            listen: "0.0.0.0:9500".to_string(),
            helper_exe: "hrafnspan-agent.exe".to_string(),
            helper_args: args,
            plain: true,
            max_restarts: 3,
        }
    }

    #[test]
    fn helper_gets_helper_on_and_single_session_off() {
        let args = helper_arguments(&cfg(Vec::new()), r"\\.\pipe\hrafnspan.ctl.1");
        assert_eq!(
            args,
            vec![
                "--helper",
                "on",
                "--pipe",
                r"\\.\pipe\hrafnspan.ctl.1",
                "--single-session",
                "off"
            ]
        );
    }

    #[test]
    fn explicit_single_session_is_not_overridden() {
        let args = helper_arguments(
            &cfg(vec!["--single-session".into(), "on".into()]),
            r"\.pipehrafnspan.ctl.1",
        );
        assert_eq!(args.iter().filter(|a| *a == "--single-session").count(), 1);
    }

    #[test]
    fn extra_arguments_are_appended_in_order() {
        let args = helper_arguments(
            &cfg(vec!["--codec".into(), "h264".into()]),
            r"\.pipehrafnspan.ctl.1",
        );
        assert_eq!(&args[args.len() - 2..], &["--codec", "h264"]);
    }
}
