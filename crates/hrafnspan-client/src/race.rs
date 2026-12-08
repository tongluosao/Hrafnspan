//! 连接码候选的并发竞速：Stagger（默认，RFC 8305 Happy-Eyeballs）、Parallel、Serial（回退）。
//!
//! 所有尝试都是同一任务里的 future，胜出后 drop 即关闭套接字（对端看到 FIN/RST），不留后台任务；
//! 因此并发规模必须小——被控端单会话串行 accept，多开的连接只会堆在对方 backlog 里。

use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use std::time::Duration;

/// 竞速中一条在途候选：候选下标、启动时刻、限时 future（别名只为让 `Vec<Inflight<Fut>>` 可读）。
type Inflight<Fut> = (
    usize,
    std::time::Instant,
    Pin<Box<tokio::time::Timeout<Fut>>>,
);

/// 竞速形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RaceMode {
    /// 串行：逐个候选，等满单候选上限才试下一个（改动前的行为）。
    Serial,
    /// 全并行：最多 max_parallel 个候选同时拨号。
    Parallel,
    /// Happy-Eyeballs：首个立即，其余每 stagger 追加一个（默认）。
    Stagger,
}

impl RaceMode {
    /// CLI / 环境变量用的名字。on/1 视作默认的 stagger，off/0 视作串行，
    /// 这样 HRAFNSPAN_CONNECT_RACE=0 就是个直观的回退开关。
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "stagger" | "happy" | "happy-eyeballs" | "on" | "1" | "true" | "yes" => {
                Some(Self::Stagger)
            }
            "parallel" | "all" | "race" => Some(Self::Parallel),
            "serial" | "off" | "0" | "false" | "no" | "none" => Some(Self::Serial),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Serial => "serial",
            Self::Parallel => "parallel",
            Self::Stagger => "stagger",
        }
    }
}

/// 竞速参数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RacePolicy {
    pub mode: RaceMode,
    /// 同时在途的候选上限（Parallel / Stagger 共用）。
    pub max_parallel: usize,
    /// Happy-Eyeballs 的追加间隔。
    pub stagger: Duration,
}

impl Default for RacePolicy {
    fn default() -> Self {
        Self {
            mode: RaceMode::Stagger,
            max_parallel: 3,
            // 250ms：局域网握手实测 40~62ms，一个 RTT 量级就够判定首选是不是死路；
            // 再短会让对端同时看到两条连接的概率明显上升，收益却很小。
            stagger: Duration::from_millis(250),
        }
    }
}

impl RacePolicy {
    /// 串行（改动前行为）——回退开关用。
    pub const SERIAL: Self = Self {
        mode: RaceMode::Serial,
        max_parallel: 1,
        stagger: Duration::ZERO,
    };

    /// 环境变量：形态。手机端没有 CLI，只能走这条；桌面端 CLI 优先。
    pub const ENV_MODE: &'static str = "HRAFNSPAN_CONNECT_RACE";
    /// 环境变量：并发上限。
    pub const ENV_MAX: &'static str = "HRAFNSPAN_CONNECT_RACE_MAX";
    /// 环境变量：错峰间隔（毫秒）。
    pub const ENV_STAGGER_MS: &'static str = "HRAFNSPAN_CONNECT_STAGGER_MS";

    /// 环境变量：单候选尝试上限（毫秒）。没设时由各调用方给默认值
    /// （桌面 3000、手机 2500——两个数都是实测调出来的，不合并）。
    pub const ENV_ATTEMPT_MS: &'static str = "HRAFNSPAN_CONNECT_ATTEMPT_MS";

    /// 从环境变量读一份策略；未设或写错就退回默认值（写错时留一条 warn）。
    ///
    /// 手机端经 orm_set_connect_race 显式设置，但与桌面共用同一类型与默认值。
    pub fn from_env() -> Self {
        let mut policy = Self::default();
        if let Ok(text) = std::env::var(Self::ENV_MODE) {
            match RaceMode::parse(&text) {
                Some(mode) => policy.mode = mode,
                None => tracing::warn!(
                    event = "race_policy_env_invalid",
                    name = Self::ENV_MODE,
                    value = %text,
                    "无法识别的竞速形态，沿用默认 stagger"
                ),
            }
        }
        if let Some(n) = std::env::var(Self::ENV_MAX)
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
        {
            policy.max_parallel = n.clamp(1, 8);
        }
        if let Some(ms) = std::env::var(Self::ENV_STAGGER_MS)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
        {
            policy.stagger = Duration::from_millis(ms.min(5_000));
        }
        policy
    }

    /// 实际并发上限：不超过候选数，也不低于 1。
    pub fn effective_parallel(&self, candidates: usize) -> usize {
        if self.mode == RaceMode::Serial {
            return 1;
        }
        self.max_parallel.clamp(1, 8).min(candidates.max(1))
    }

    /// 整场竞速的最坏耗时：串行是 n × attempt_timeout，stagger/parallel 是 (启动数-1) × stagger + attempt_timeout；由单测钉住，避免调参后预算漂移。
    pub fn worst_case(&self, candidates: usize, attempt_timeout: Duration) -> Duration {
        match self.mode {
            RaceMode::Serial => attempt_timeout.saturating_mul(candidates.max(1) as u32),
            _ => {
                let started = self.effective_parallel(candidates);
                self.stagger
                    .saturating_mul(started.saturating_sub(1) as u32)
                    .saturating_add(attempt_timeout)
            }
        }
    }
}

/// 单个候选的失败分类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptError {
    /// 这个候选彻底失败（连不上 / 握手失败 / 超时），可以继续试别人。
    Failed(String),
    /// 致命失败（对端身份不符、鉴权失败）：停掉整场竞速，原样报给用户。
    ///
    /// 不继续试别的候选是有意的：连接码指的不是这台设备时，继续扫等于替用户「找一台能连的机器」。
    Fatal(String),
}

/// 一场竞速的结果。
#[derive(Debug)]
pub struct RaceOutcome<T> {
    /// 胜出的客户端与实际连上的地址。
    pub winner: Option<(T, String)>,
    /// 失败候选及原因，顺序 = 启动顺序。
    pub failures: Vec<(String, String)>,
    /// 被 AttemptError::Fatal 中止时的原因。
    pub fatal: Option<String>,
    /// 整场耗时（毫秒）。
    pub elapsed_ms: u64,
    /// 有多少个候选是「等满自己的上限」才失败的（区别于拒绝、解析失败这类硬失败）。
    ///
    /// 决定是否换另一种传输再试一轮：纯超时说明对端在该传输上毫无回应，换一种只会再等一遍。
    pub timed_out: usize,
}

impl<T> RaceOutcome<T> {
    /// 失败摘要：把每条候选的原因拼成一句人话（并行后顺序不可预期，必须逐条带上）。
    pub fn describe_failures(&self) -> String {
        if self.failures.is_empty() {
            return "没有候选被尝试".to_string();
        }
        let mut parts: Vec<String> = self
            .failures
            .iter()
            .map(|(addr, why)| format!("{addr} {why}"))
            .collect();
        if parts.len() > MAX_REPORTED_FAILURES {
            parts.truncate(MAX_REPORTED_FAILURES);
            parts.push(format!("……（共 {} 个候选）", self.failures.len()));
        }
        parts.join("；")
    }

    /// 所有失败都是"等满上限"造成的吗？（空失败集不算）
    pub fn all_timed_out(&self) -> bool {
        !self.failures.is_empty() && self.timed_out == self.failures.len()
    }
}

/// 摘要里最多列几条候选：排障看的是"为什么都不通"，不是全量清单。
const MAX_REPORTED_FAILURES: usize = 6;

/// 按策略拨号，返回第一个「尝试成功」的候选。
///
/// attempt 必须自己完成完整握手（含对端身份核对）；每个候选从自己启动那一刻起算 attempt_timeout，错峰启动不会少拿预算。
/// Serial 也走这条路径，保证只有一份超时/取消实现，回退开关才真正等价。
pub async fn race_candidates<T, F, Fut>(
    policy: &RacePolicy,
    candidates: &[String],
    attempt_timeout: Duration,
    attempt: F,
) -> RaceOutcome<T>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<T, AttemptError>>,
{
    let started = std::time::Instant::now();
    let mut failures: Vec<(String, String)> = Vec::new();
    let mut fatal: Option<String> = None;
    let mut winner: Option<(T, String)> = None;
    let mut launched = 0usize;
    let mut canceled = 0usize;
    let mut timed_out = 0usize;

    tracing::info!(
        event = "race_start",
        mode = policy.mode.as_str(),
        candidates = candidates.len(),
        max_parallel = policy.effective_parallel(candidates.len()),
        stagger_ms = policy.stagger.as_millis() as u64,
        attempt_timeout_ms = attempt_timeout.as_millis() as u64,
        "开始候选竞速"
    );

    if policy.mode == RaceMode::Serial {
        // ---- 串行：改动前的行为 ----
        for addr in candidates {
            launched += 1;
            tracing::info!(event = "race_candidate_start", addr = %addr, slot = launched, "开始拨号候选");
            let one = tokio::time::timeout(attempt_timeout, attempt(addr.clone())).await;
            match one {
                Ok(Ok(value)) => {
                    winner = Some((value, addr.clone()));
                    break;
                }
                Ok(Err(AttemptError::Fatal(msg))) => {
                    failures.push((addr.clone(), msg.clone()));
                    fatal = Some(msg);
                    break;
                }
                Ok(Err(AttemptError::Failed(msg))) => {
                    tracing::warn!(event = "race_candidate_failed", addr = %addr, error = %msg);
                    failures.push((addr.clone(), msg));
                }
                Err(_) => {
                    timed_out += 1;
                    let why = format!("超时（{}ms）", attempt_timeout.as_millis());
                    tracing::warn!(event = "race_candidate_failed", addr = %addr, error = %why);
                    failures.push((addr.clone(), why));
                }
            }
        }
    } else {
        // ---- 并发：同一任务里轮询多个 future，胜出即 drop 其余 ----
        let step = if policy.mode == RaceMode::Parallel {
            Duration::ZERO
        } else {
            policy.stagger
        };
        let max_parallel = policy.effective_parallel(candidates.len());
        let mut inflight: Vec<Inflight<Fut>> = Vec::with_capacity(max_parallel);
        let mut next_start = tokio::time::Instant::now();
        let mut next_idx = 0usize;
        // 错峰定时器必须活到下一次 poll：Sleep 一旦被 drop 就会注销唤醒。
        let mut stagger_sleep: Option<Pin<Box<tokio::time::Sleep>>> = None;

        std::future::poll_fn(|cx| loop {
            // 1) 到点就追加候选（受并发上限与错峰间隔约束）。
            while next_idx < candidates.len()
                && inflight.len() < max_parallel
                && tokio::time::Instant::now() >= next_start
            {
                let addr = candidates[next_idx].clone();
                launched += 1;
                tracing::info!(
                    event = "race_candidate_start",
                    addr = %addr,
                    slot = launched,
                    inflight = inflight.len() + 1,
                    "开始拨号候选"
                );
                inflight.push((
                    next_idx,
                    std::time::Instant::now(),
                    Box::pin(tokio::time::timeout(attempt_timeout, attempt(addr))),
                ));
                next_idx += 1;
                next_start = tokio::time::Instant::now() + step;
            }

            // 2) 轮询在途候选。
            let mut i = 0;
            while i < inflight.len() {
                let (idx, at, fut) = &mut inflight[i];
                match fut.as_mut().poll(cx) {
                    Poll::Pending => i += 1,
                    Poll::Ready(Ok(Ok(value))) => {
                        let addr = candidates[*idx].clone();
                        tracing::info!(
                            event = "race_win",
                            addr = %addr,
                            elapsed_ms = at.elapsed().as_millis() as u64,
                            canceled = inflight.len() - 1,
                            "候选胜出，取消其余在途连接"
                        );
                        canceled = inflight.len() - 1;
                        winner = Some((value, addr));
                        // drop 掉其余 future：套接字随之关闭，不留后台任务。
                        inflight.clear();
                        return Poll::Ready(());
                    }
                    Poll::Ready(Ok(Err(AttemptError::Fatal(msg)))) => {
                        let addr = candidates[*idx].clone();
                        canceled = inflight.len() - 1;
                        failures.push((addr, msg.clone()));
                        fatal = Some(msg);
                        inflight.clear();
                        return Poll::Ready(());
                    }
                    Poll::Ready(Ok(Err(AttemptError::Failed(msg)))) => {
                        let addr = candidates[*idx].clone();
                        tracing::warn!(
                            event = "race_candidate_failed",
                            addr = %addr,
                            error = %msg,
                            elapsed_ms = at.elapsed().as_millis() as u64
                        );
                        failures.push((addr, msg));
                        drop(inflight.remove(i));
                        // 快速失败（连接被拒/无路由）不该等满错峰间隔才试下一个：
                        // RFC 8305 同样建议前一条失败就立刻启动下一条。
                        next_start = next_start.min(tokio::time::Instant::now());
                    }
                    Poll::Ready(Err(_elapsed)) => {
                        timed_out += 1;
                        let addr = candidates[*idx].clone();
                        let why = format!("超时（{}ms）", attempt_timeout.as_millis());
                        tracing::warn!(event = "race_candidate_failed", addr = %addr, error = %why);
                        failures.push((addr, why));
                        drop(inflight.remove(i));
                    }
                }
            }

            // 3) 还有候选没启动：到点就直接重跑第 1 步（已到点的 sleep 首次 poll 即 Ready，
            //    这里返回 Pending 会丢掉唤醒）；没到点才注册定时器。
            if next_idx < candidates.len() && inflight.len() < max_parallel {
                if tokio::time::Instant::now() >= next_start {
                    continue;
                }
                match stagger_sleep.as_mut() {
                    Some(sleep) => sleep.as_mut().reset(next_start),
                    None => stagger_sleep = Some(Box::pin(tokio::time::sleep_until(next_start))),
                }
                let ready = stagger_sleep
                    .as_mut()
                    .expect("定时器刚被创建")
                    .as_mut()
                    .poll(cx)
                    .is_ready();
                if ready {
                    continue;
                }
                return Poll::Pending;
            }
            if inflight.is_empty() {
                return Poll::Ready(());
            }
            return Poll::Pending;
        })
        .await;
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    tracing::info!(
        event = "race_done",
        mode = policy.mode.as_str(),
        launched,
        canceled,
        failures = failures.len(),
        timed_out,
        won = winner.is_some(),
        elapsed_ms,
        "候选竞速结束"
    );
    RaceOutcome {
        winner,
        failures,
        fatal,
        elapsed_ms,
        timed_out,
    }
}

/// 从环境变量读单候选尝试上限；未设则用调用方默认值。
///
/// 夹取到 200..15000ms：局域网握手实测 40~62ms，200ms 留三倍余量；超过 15s 说明地址根本不通。
pub fn attempt_timeout_from_env(default_ms: u64) -> Duration {
    let ms = std::env::var(RacePolicy::ENV_ATTEMPT_MS)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default_ms);
    Duration::from_millis(ms.clamp(200, 15_000))
}

/// 第一种传输方式整轮失败后，要不要换另一种再试一轮。
///
/// 连接码里没有传输方式字段，HelloAck 能力位又只在连上后可见，所以唯一依据是第一轮失败形状：
/// 全部等满上限 = 对端在该传输上毫无回应，换一种只会再等一遍。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AltRound {
    /// 默认：第一轮出现任何"硬失败"（被拒绝/解析失败/指纹不符）就换一种再试；
    /// 全部都是超时就跳过。
    Auto,
    /// 总是换（保守，等同改动前的行为）。
    Always,
    /// 从不换（最快，但 QUIC-only 的被控端在 TCP 上会被立刻拒绝 → 这里就不试 QUIC 了）。
    Never,
}

impl AltRound {
    /// 环境变量：HRAFNSPAN_CONNECT_ALT_ROUNDS=auto|always|never。
    pub const ENV: &'static str = "HRAFNSPAN_CONNECT_ALT_ROUNDS";

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Some(Self::Auto),
            "always" | "1" | "on" | "yes" | "true" => Some(Self::Always),
            "never" | "0" | "off" | "no" | "false" | "skip" => Some(Self::Never),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
        }
    }

    /// 读环境变量；写错了按 auto 处理并留一条日志（不能因为一个环境变量连不上）。
    pub fn from_env() -> Self {
        let Ok(text) = std::env::var(Self::ENV) else {
            return Self::Auto;
        };
        match Self::parse(&text) {
            Some(p) => p,
            None => {
                tracing::warn!(
                    event = "alt_round_env_invalid",
                    env = Self::ENV,
                    value = %text,
                    "换传输方式策略取值不合法（auto/always/never），按 auto 处理"
                );
                Self::Auto
            }
        }
    }
}

/// 按策略与第一轮结果判断：要不要换另一种传输方式再试一轮。
pub fn should_try_next_transport<T>(policy: AltRound, outcome: &RaceOutcome<T>) -> bool {
    match policy {
        AltRound::Always => true,
        AltRound::Never => false,
        AltRound::Auto => !outcome.all_timed_out(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    fn addrs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// 并行：只有最快者胜出，其余在胜出瞬间被 drop（不是跑完再丢）。
    #[tokio::test]
    async fn parallel_returns_fastest_and_cancels_the_rest() {
        let policy = RacePolicy {
            mode: RaceMode::Parallel,
            max_parallel: 3,
            stagger: Duration::ZERO,
        };
        let candidates = addrs(&["slow-a", "fast", "slow-b"]);
        let live: Arc<Vec<AtomicBool>> = Arc::new(vec![
            AtomicBool::new(false),
            AtomicBool::new(false),
            AtomicBool::new(false),
        ]);
        // 每个候选自己记"我活着"，并在 drop 时计数；fast 50ms 完成，其余 5 秒后才完成。
        let dropped = Arc::new(AtomicUsize::new(0));
        let started = std::time::Instant::now();
        let outcome = race_candidates(&policy, &candidates, Duration::from_secs(10), |a| {
            let live = Arc::clone(&live);
            let dropped = Arc::clone(&dropped);
            async move {
                let slot = match a.as_str() {
                    "slow-a" => 0,
                    "fast" => 1,
                    _ => 2,
                };
                live[slot].store(true, Ordering::SeqCst);
                struct Guard(Arc<AtomicUsize>);
                impl Drop for Guard {
                    fn drop(&mut self) {
                        self.0.fetch_add(1, Ordering::SeqCst);
                    }
                }
                let _guard = Guard(dropped);
                let ms = if slot == 1 { 50 } else { 5_000 };
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok::<&'static str, AttemptError>(match slot {
                    0 => "slow-a",
                    1 => "fast",
                    _ => "slow-b",
                })
            }
        })
        .await;
        let elapsed = started.elapsed();
        let (value, addr) = outcome.winner.expect("必须有胜者");
        assert_eq!(value, "fast");
        assert_eq!(addr, "fast");
        assert!(
            elapsed < Duration::from_millis(400),
            "胜出后必须立刻返回，实际 {elapsed:?}"
        );
        // 三个 future 全部被 drop（胜者自己也是），说明另外两条被真正取消而不是跑完。
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            3,
            "每个候选的 future 都应被 drop"
        );
        assert!(
            live[1].load(Ordering::SeqCst),
            "胜者必须真的被启动过（否则 drop 计数没有意义）"
        );
    }

    /// 串行回退：逐个来，第二个候选只在第一个结束之后才启动。
    #[tokio::test]
    async fn serial_fallback_is_still_sequential() {
        let policy = RacePolicy::SERIAL;
        let candidates = addrs(&["first", "second"]);
        let log: Arc<std::sync::Mutex<Vec<(String, Duration)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let t0 = std::time::Instant::now();
        let sink = Arc::clone(&log);
        let outcome = race_candidates(&policy, &candidates, Duration::from_millis(500), move |a| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push((a.clone(), t0.elapsed()));
                if a == "first" {
                    // 第一个候选失败（不是超时）：串行下仍必须等它结束。
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    return Err(AttemptError::Failed("连不上".into()));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok::<String, AttemptError>(a)
            }
        })
        .await;
        let (value, _addr) = outcome.winner.expect("第二个候选应连上");
        assert_eq!(value, "second");
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 2, "两个候选都应被尝试");
        assert_eq!(log[0].0, "first");
        assert_eq!(log[1].0, "second");
        assert!(
            log[1].1 >= Duration::from_millis(115),
            "串行下第二个候选必须等第一个结束（实际 {:?}）",
            log[1].1
        );
    }

    /// 超时预算：全部候选卡住时，总耗时 = (并发数-1)×错峰 + 单候选上限。
    #[tokio::test]
    async fn timeout_budget_matches_policy() {
        let policy = RacePolicy {
            mode: RaceMode::Stagger,
            max_parallel: 3,
            stagger: Duration::from_millis(100),
        };
        let candidates = addrs(&["a", "b", "c"]);
        let attempt_timeout = Duration::from_millis(200);
        let expected = policy.worst_case(candidates.len(), attempt_timeout);
        assert_eq!(
            expected,
            Duration::from_millis(400),
            "预算公式：2×100 + 200"
        );

        let started = std::time::Instant::now();
        let outcome = race_candidates(&policy, &candidates, attempt_timeout, |_a| async move {
            // 永远不完成：只有单候选上限能结束它。
            std::future::pending::<Result<String, AttemptError>>().await
        })
        .await;
        let elapsed = started.elapsed();
        assert!(outcome.winner.is_none());
        assert!(outcome.fatal.is_none());
        assert_eq!(outcome.failures.len(), 3, "三个候选都应记一次超时");
        assert!(
            elapsed >= expected - Duration::from_millis(20),
            "不能早于预算结束：{elapsed:?} < {expected:?}"
        );
        assert!(
            elapsed <= expected + Duration::from_millis(250),
            "不能超出预算太多：{elapsed:?} > {expected:?}"
        );
        // 串行形态下 3 个候选要 600ms，预算必须明显更短。
        assert!(
            elapsed < Duration::from_millis(600),
            "实测 {elapsed:?}，应接近 {expected:?}"
        );
    }

    /// 换传输方式：只有"每一个候选都等满上限"才跳过第二轮。
    #[tokio::test]
    async fn alt_round_is_skipped_only_when_every_candidate_timed_out() {
        let policy = RacePolicy::SERIAL;
        let candidates = addrs(&["a", "b"]);

        // 场景 1：两条都是纯超时（对端一点回应都没有）→ 换传输方式只会再等一遍。
        let all_timeout = race_candidates(
            &policy,
            &candidates,
            Duration::from_millis(60),
            |_a| async move { std::future::pending::<Result<String, AttemptError>>().await },
        )
        .await;
        assert_eq!(all_timeout.timed_out, 2, "两条都应是等满上限");
        assert!(all_timeout.all_timed_out());
        assert!(
            !should_try_next_transport(AltRound::Auto, &all_timeout),
            "auto 下纯超时不该再换一种传输方式"
        );
        assert!(should_try_next_transport(AltRound::Always, &all_timeout));

        // 场景 2：一条被硬拒（忙时的 RST 就长这样），一条超时 → auto 仍要换一种：
        // 硬拒说明对端在这台机器的这个端口上活着，只是没监听 TCP。
        let mixed = race_candidates(
            &policy,
            &candidates,
            Duration::from_millis(80),
            |a| async move {
                if a == "a" {
                    return Err(AttemptError::Failed("连接被重置（os error 10054）".into()));
                }
                std::future::pending::<Result<String, AttemptError>>().await
            },
        )
        .await;
        assert_eq!(mixed.failures.len(), 2);
        assert_eq!(mixed.timed_out, 1, "只有 b 是超时");
        assert!(!mixed.all_timed_out());
        assert!(
            should_try_next_transport(AltRound::Auto, &mixed),
            "出现硬失败时必须换一种传输方式再试"
        );
        assert!(!should_try_next_transport(AltRound::Never, &mixed));
    }

    /// 形态解析与默认值：回退开关就是 HRAFNSPAN_CONNECT_RACE=0。
    #[test]
    fn policy_names_and_defaults() {
        assert_eq!(RaceMode::parse("0"), Some(RaceMode::Serial));
        assert_eq!(RaceMode::parse("off"), Some(RaceMode::Serial));
        assert_eq!(RaceMode::parse("parallel"), Some(RaceMode::Parallel));
        assert_eq!(RaceMode::parse("happy-eyeballs"), Some(RaceMode::Stagger));
        assert_eq!(RaceMode::parse("nonsense"), None);
        let d = RacePolicy::default();
        assert_eq!(d.mode, RaceMode::Stagger);
        assert_eq!(d.max_parallel, 3);
        assert_eq!(d.stagger, Duration::from_millis(250));
        assert_eq!(d.effective_parallel(1), 1, "候选比并发上限少时按候选数");
        assert_eq!(d.effective_parallel(9), 3);
        assert_eq!(
            RacePolicy::SERIAL.worst_case(3, Duration::from_millis(2500)),
            Duration::from_millis(7500),
            "回退开关的总预算必须等于改动前的 Σ 超时"
        );
    }

    /// 致命失败立刻中止整场（不继续扫别的地址）。
    #[tokio::test]
    async fn fatal_stops_the_race() {
        let policy = RacePolicy {
            mode: RaceMode::Parallel,
            max_parallel: 3,
            stagger: Duration::ZERO,
        };
        let candidates = addrs(&["bad-identity", "other"]);
        let started = std::time::Instant::now();
        let outcome = race_candidates(
            &policy,
            &candidates,
            Duration::from_secs(5),
            |a| async move {
                if a == "bad-identity" {
                    return Err(AttemptError::Fatal("对端身份不符".into()));
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
                Ok::<String, AttemptError>(a)
            },
        )
        .await;
        assert!(outcome.winner.is_none());
        assert_eq!(outcome.fatal.as_deref(), Some("对端身份不符"));
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "致命失败不该等满超时"
        );
    }
}
