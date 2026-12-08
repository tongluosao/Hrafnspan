//! 多会话守护：让「谁登录就为谁起 helper、谁注销就停谁」自动发生。
//!
//! 用轮询而非 WTS 会话事件：会话通知要求隐藏窗口 + 消息泵，而服务主线程已被 SCM 分发器占住；登录/注销是
//! 低频事件，2 秒轮询开销可忽略，且整条路径能在普通权限下自测（--sessions-selftest）。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use hrafnspan_proto::pipe_name;
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::session::{list_sessions, SessionError, SessionInfo};
use crate::sessionmgr::{desired_sessions, plan, session_listen};
use crate::supervise::{supervise, SuperviseConfig};

/// 默认轮询周期。登录到能连上大致是「用户看到桌面之前」，2 秒足够跟上。
pub const DEFAULT_POLL: Duration = Duration::from_secs(2);
/// 停止一个会话时最多等多久：helper 要收尾投 Bye，但服务不能被它拖住。
const STOP_GRACE: Duration = Duration::from_secs(10);
/// 守护任务刚结束时，同一会话至少等这么久才允许重开：否则 helper 连续崩溃触发 supervise 放弃后，
/// manager 下一轮立刻再拉一次，「崩溃—重开」会变成每秒一次的风暴。
const RESTART_COOLDOWN: Duration = Duration::from_secs(30);

/// 冷却是否仍然生效；顺手清掉过期条目，避免 map 无界增长。
fn cooling(cooldown: &mut HashMap<u32, Instant>, id: u32, now: Instant) -> bool {
    match cooldown.get(&id).copied() {
        Some(until) if until > now => true,
        Some(_) => {
            cooldown.remove(&id);
            false
        }
        None => false,
    }
}

#[derive(Debug, Clone)]
pub struct ManagerConfig {
    pub broker: Option<crate::broker::BrokerConfig>,
    pub registry: Option<Arc<crate::session_registry::SessionRegistry>>,
    pub helper_exe: String,
    pub helper_args: Vec<String>,
    /// 基地址，实际端口 = 基端口 + 会话号（见 sessionmgr::session_listen）。
    pub listen_base: String,
    pub max_restarts: u32,
    /// 诊断：在当前会话里直接起 helper（不需要 SYSTEM）。
    pub plain: bool,
    pub poll: Duration,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ManagerStats {
    pub started: u32,
    pub stopped: u32,
    /// 因为冷却而被跳过的启动次数：这个值持续增长说明 helper 在反复崩溃。
    pub cooldown_skipped: u32,
}

struct Running {
    stop: Arc<AtomicBool>,
    handle: JoinHandle<()>,
}

/// 真实部署用这个：会话来源就是 WTS 枚举。
pub async fn run(cfg: ManagerConfig, stopping: Arc<AtomicBool>) -> Result<ManagerStats> {
    let Some(config) = &cfg.broker else {
        return run_with(cfg, stopping, || Some(list_sessions())).await;
    };
    let registry = cfg
        .registry
        .clone()
        .ok_or_else(|| anyhow::anyhow!("设备会话代理缺少会话注册表"))?;
    let broker = crate::broker::SessionBroker::from_config(config, registry).await?;
    info!(event="session_broker_ready",listen=%broker.local_addr()?,"设备会话代理已启动");
    let stop = stopping.clone();
    let task = tokio::spawn(async move {
        let result = broker.run(stop.clone()).await;
        if result.is_err() {
            stop.store(true, Ordering::Release);
        }
        result
    });
    let result = run_with(cfg, stopping.clone(), || Some(list_sessions())).await;
    stopping.store(true, Ordering::Release);
    task.await??;
    result
}

/// 会话来源可注入：自测时用脚本化的会话表把「登录→拉起→注销→停止」跑通，不需要真有人登录或 SYSTEM。
/// provider 返回 None 表示「不用再问下一次了」，循环收尾退出（自测用）。
pub async fn run_with<F>(
    cfg: ManagerConfig,
    stopping: Arc<AtomicBool>,
    sessions: F,
) -> Result<ManagerStats>
where
    F: FnMut() -> Option<Result<Vec<SessionInfo>, SessionError>>,
{
    run_with_supervisor(cfg, stopping, sessions, |scfg, stop| {
        tokio::spawn(async move {
            let session = scfg.session;
            if let Err(e) = supervise(scfg, stop).await {
                warn!(event = "manager_supervise_failed", session, error = %e, "会话守护失败");
            }
        })
    })
    .await
}

/// 会话来源与「起一个守护任务」都可注入：spawner 拿到该会话的守护配置与停止标志并返回 JoinHandle，
/// manager 只通过这个句柄判断守护还在不在、收尾时等它退出。
pub async fn run_with_supervisor<F, S>(
    cfg: ManagerConfig,
    stopping: Arc<AtomicBool>,
    mut sessions: F,
    mut spawner: S,
) -> Result<ManagerStats>
where
    F: FnMut() -> Option<Result<Vec<SessionInfo>, SessionError>>,
    S: FnMut(SuperviseConfig, Arc<AtomicBool>) -> JoinHandle<()>,
{
    let poll = if cfg.poll.is_zero() {
        DEFAULT_POLL
    } else {
        cfg.poll
    };
    let mut running: HashMap<u32, Running> = HashMap::new();
    // 会话号 -> 最早允许重开的时间点，见 RESTART_COOLDOWN 的注释。
    let mut cooldown: HashMap<u32, Instant> = HashMap::new();
    let mut stats = ManagerStats::default();
    info!(
        event = "manager_start",
        listen_base = cfg.listen_base,
        poll_ms = poll.as_millis() as u64,
        plain = cfg.plain,
        "多会话守护启动"
    );

    loop {
        if stopping.load(Ordering::SeqCst) {
            info!(event = "manager_stopping", "收到停止指令，多会话守护退出");
            break;
        }

        // 先回收自然结束的任务：helper 连续崩溃放弃重启时守护任务就退出了，
        // 不回收会让 map 越攒越多，而且「已结束」的会话再做 plan 会被误当成还在守护。
        let finished: Vec<u32> = running
            .iter()
            .filter(|(_, r)| r.handle.is_finished())
            .map(|(id, _)| *id)
            .collect();
        for id in finished {
            running.remove(&id);
            // 任务自然结束（helper 放弃重启）要冷却；主动 stop 的不需要，
            // 那些走 action.stop 分支、本来就不会被同一轮重新拉起。
            cooldown.insert(id, Instant::now() + RESTART_COOLDOWN);
            info!(
                event = "manager_task_end",
                session = id,
                "该会话的守护任务已结束"
            );
        }

        match sessions() {
            None => {
                info!(
                    event = "manager_provider_done",
                    "会话来源结束，多会话守护收尾"
                );
                break;
            }
            Some(Ok(list)) => {
                let desired = desired_sessions(&list);
                let ids: Vec<u32> = running.keys().copied().collect();
                let action = plan(&ids, &desired);

                for id in action.stop {
                    let Some(mut task) = running.remove(&id) else {
                        continue;
                    };
                    task.stop.store(true, Ordering::SeqCst);
                    stats.stopped += 1;
                    info!(
                        event = "manager_session_stop",
                        session = id,
                        "会话不再可用，让 helper 收尾退出"
                    );
                    let _ = tokio::time::timeout(STOP_GRACE, &mut task.handle).await;
                }

                for id in action.start {
                    if cooling(&mut cooldown, id, Instant::now()) {
                        info!(
                            event = "manager_session_cooldown",
                            session = id,
                            "该会话刚结束过，冷却中，暂不重开"
                        );
                        stats.cooldown_skipped += 1;
                        continue;
                    }
                    let listen = match session_listen(&cfg.listen_base, id) {
                        Ok(addr) => addr,
                        Err(e) => {
                            // 端口算不出来就不起：起一个监听在错误端口上的 helper 等于让用户连不上。
                            warn!(event = "manager_bad_port", session = id, error = %e, "端口分配失败，跳过该会话");
                            continue;
                        }
                    };
                    let scfg = SuperviseConfig {
                        registry: cfg.registry.clone(),
                        session: id,
                        pipe: pipe_name(id),
                        listen: listen.clone(),
                        helper_exe: cfg.helper_exe.clone(),
                        helper_args: cfg.helper_args.clone(),
                        plain: cfg.plain,
                        max_restarts: cfg.max_restarts,
                    };
                    let stop = Arc::new(AtomicBool::new(false));
                    info!(
                        event = "manager_session_start",
                        session = id,
                        listen = listen,
                        "有新活动会话，为该会话拉起 helper"
                    );
                    let handle = spawner(scfg, stop.clone());
                    running.insert(id, Running { stop, handle });
                    cooldown.remove(&id);
                    stats.started += 1;
                }
            }
            Some(Err(e)) => {
                // 枚举失败时**什么都不做**：把「读不到会话」当成「会话都没了」会把
                // 正在服务的会话全部停掉，用户看到的是画面突然断。这里宁可空转一轮。
                warn!(event = "manager_enum_failed", error = %e, "枚举会话失败，本轮不做任何动作");
            }
        }

        tokio::time::sleep(poll).await;
    }

    // 收尾：给每个会话下发停止，并等它们退出。
    for (id, mut task) in running {
        task.stop.store(true, Ordering::SeqCst);
        stats.stopped += 1;
        info!(event = "manager_session_stop", session = id, "会话守护收尾");
        let _ = tokio::time::timeout(STOP_GRACE, &mut task.handle).await;
    }
    info!(
        event = "manager_end",
        started = stats.started,
        stopped = stats.stopped,
        "多会话守护结束"
    );
    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionState;

    fn info(id: u32, state: SessionState) -> SessionInfo {
        SessionInfo {
            id,
            name: format!("s{id}"),
            state,
        }
    }

    fn cfg() -> ManagerConfig {
        ManagerConfig {
            broker: None,
            registry: None,
            helper_exe: "unused-in-tests.exe".to_string(),
            helper_args: Vec::new(),
            listen_base: "127.0.0.1:9960".to_string(),
            max_restarts: 0,
            plain: true,
            poll: Duration::from_millis(10),
        }
    }

    /// 假的守护任务：一直等到被要求停止才结束——模仿真实 helper 的行为，
    /// 这样「会话消失 → 下发停止 → 等它退出」这条路径才会真的被走到。
    fn patiently_waits(_scfg: SuperviseConfig, stop: Arc<AtomicBool>) -> JoinHandle<()> {
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    }

    #[tokio::test]
    async fn starts_on_login_and_stops_on_logout() {
        let mut ticks = 0u32;
        let stats = run_with_supervisor(
            cfg(),
            Arc::new(AtomicBool::new(false)),
            move || {
                ticks += 1;
                match ticks {
                    1 => Some(Ok(vec![info(9, SessionState::Active)])),
                    2 => Some(Ok(Vec::new())),
                    3 => Some(Ok(Vec::new())),
                    _ => None,
                }
            },
            patiently_waits,
        )
        .await
        .unwrap();
        assert_eq!(stats.started, 1);
        assert_eq!(stats.stopped, 1);
    }

    #[tokio::test]
    async fn enumeration_failure_keeps_running_sessions() {
        let mut ticks = 0u32;
        let stats = run_with_supervisor(
            cfg(),
            Arc::new(AtomicBool::new(false)),
            move || {
                ticks += 1;
                match ticks {
                    1 => Some(Ok(vec![info(5, SessionState::Active)])),
                    // 中间一次枚举失败：不许把 5 停掉。
                    2 => Some(Err(SessionError::Windows("boom".into()))),
                    3 => Some(Ok(vec![info(5, SessionState::Active)])),
                    _ => None,
                }
            },
            patiently_waits,
        )
        .await
        .unwrap();
        assert_eq!(stats.started, 1);
        // 只在退出收尾时停一次，枚举失败那一轮不算。
        assert_eq!(stats.stopped, 1);
    }

    #[tokio::test]
    async fn a_finished_task_is_reaped_and_then_held_by_cooldown() {
        // 守护任务秒退（helper 连续崩溃放弃重启）：任务要被回收（不能当成「还在守护」
        // 而永远不管），但同一会话在冷却期内不许立刻重开，否则就是重启风暴。
        let mut ticks = 0u32;
        let stats = run_with_supervisor(
            cfg(),
            Arc::new(AtomicBool::new(false)),
            move || {
                ticks += 1;
                match ticks {
                    1..=6 => Some(Ok(vec![info(3, SessionState::Active)])),
                    _ => None,
                }
            },
            |_scfg, _stop| tokio::spawn(async {}),
        )
        .await
        .unwrap();
        assert_eq!(stats.started, 1, "冷却期内只允许起一次");
        assert!(stats.cooldown_skipped >= 3, "后续 tick 应记录为被冷却拦住");
    }

    #[tokio::test]
    async fn stopping_flag_ends_the_loop() {
        let stop = Arc::new(AtomicBool::new(true));
        let stats = run_with_supervisor(cfg(), stop, || Some(Ok(Vec::new())), patiently_waits)
            .await
            .unwrap();
        assert_eq!(stats, ManagerStats::default());
    }

    #[test]
    fn cooldown_blocks_until_deadline() {
        let mut map = HashMap::new();
        let now = Instant::now();
        map.insert(1, now + Duration::from_secs(30));
        assert!(cooling(&mut map, 1, now), "冷却期内应拦住重开");
        assert!(
            cooling(&mut map, 1, now + Duration::from_secs(29)),
            "到最后一秒仍然拦住"
        );
        assert!(!cooling(&mut map, 2, now), "没记录的会话不受影响");
        assert!(
            !cooling(&mut map, 1, now + Duration::from_secs(30)),
            "到点即可重开（until > now 才算冷却）"
        );
    }

    #[test]
    fn cooldown_entries_expire_and_are_removed() {
        let mut map = HashMap::new();
        let now = Instant::now();
        map.insert(3, now);
        assert!(!cooling(&mut map, 3, now));
        assert!(map.is_empty(), "过期条目应被清掉，避免 map 无界增长");
    }
}
