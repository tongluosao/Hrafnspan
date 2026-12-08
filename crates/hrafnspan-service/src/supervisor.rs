//! helper 崩溃后的重启策略。
//!
//! 只有策略是纯逻辑：真正拉起需要 SYSTEM 与用户令牌，验证脚本跑不到；但「第几次放弃、跑多久算稳定」最该被测试覆盖。

use std::time::Duration;

use crate::backoff::Backoff;

/// 跑满这么久才算「起来了」：启动即崩（缺 DLL、参数拼错）占比远高于运行一分钟后再崩，
/// 所以短命进程必须计入失败次数，否则一个坏掉的 helper 会被无限重启。
pub const DEFAULT_HEALTHY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct RestartPolicy {
    backoff: Backoff,
    healthy_after: Duration,
    gave_up: bool,
}

impl RestartPolicy {
    pub fn new(max_restarts: u32, base: Duration, cap: Duration) -> Self {
        Self::with_healthy_after(max_restarts, base, cap, DEFAULT_HEALTHY_AFTER)
    }

    pub fn with_healthy_after(
        max_restarts: u32,
        base: Duration,
        cap: Duration,
        healthy_after: Duration,
    ) -> Self {
        Self {
            backoff: Backoff::new(max_restarts, base, cap),
            healthy_after,
            gave_up: false,
        }
    }

    /// 一次运行结束后调用：Some(延迟) 表示等待后重启，None 表示放弃。
    /// ran_for 是这次 helper 活了多久：跑满 healthy_after 就重置失败计数，稳定服务数小时后偶尔崩一次不该吃满最大退避。
    pub fn on_exit(&mut self, ran_for: Duration) -> Option<Duration> {
        if ran_for >= self.healthy_after {
            self.backoff.reset();
        }
        let delay = self.backoff.next_delay();
        if delay.is_none() {
            self.gave_up = true;
        }
        delay
    }

    pub fn attempts(&self) -> u32 {
        self.backoff.attempts()
    }

    pub fn remaining(&self) -> u32 {
        self.backoff.remaining()
    }

    pub fn gave_up(&self) -> bool {
        self.gave_up
    }

    pub fn healthy_after(&self) -> Duration {
        self.healthy_after
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn quick_crashes_back_off_then_give_up() {
        let mut p = RestartPolicy::with_healthy_after(3, ms(100), Duration::from_secs(10), ms(500));
        assert_eq!(p.on_exit(ms(10)), Some(ms(100)));
        assert_eq!(p.on_exit(ms(10)), Some(ms(200)));
        assert_eq!(p.on_exit(ms(10)), Some(ms(400)));
        assert_eq!(p.on_exit(ms(10)), None);
        assert!(p.gave_up());
        assert_eq!(p.attempts(), 3);
    }

    #[test]
    fn long_run_resets_the_budget() {
        let mut p = RestartPolicy::with_healthy_after(2, ms(100), Duration::from_secs(10), ms(500));
        assert_eq!(p.on_exit(ms(10)), Some(ms(100)));
        // 这次跑满了健康时长：失败计数清零，下一次又是第一次退避。
        assert_eq!(p.on_exit(ms(500)), Some(ms(100)));
        assert_eq!(p.remaining(), 1);
    }

    #[test]
    fn healthy_threshold_is_inclusive() {
        let mut p = RestartPolicy::with_healthy_after(1, ms(100), Duration::from_secs(10), ms(500));
        // 恰好等于阈值视为健康：边界写反会让长期稳定的进程每次崩都吃满退避。
        assert_eq!(p.on_exit(ms(500)), Some(ms(100)));
        assert_eq!(p.remaining(), 0);
    }

    #[test]
    fn zero_restarts_gives_up_immediately() {
        let mut p = RestartPolicy::with_healthy_after(0, ms(10), ms(100), ms(500));
        assert_eq!(p.on_exit(ms(1)), None);
        assert!(p.gave_up());
    }

    #[test]
    fn attempts_do_not_exceed_budget_after_resets() {
        let mut p = RestartPolicy::with_healthy_after(1, ms(10), ms(100), ms(1));
        for _ in 0..5 {
            assert!(p.on_exit(ms(10)).is_some());
        }
        assert_eq!(p.attempts(), 1);
    }
}
