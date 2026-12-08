//! helper 崩溃后的重启退避策略。
//!
//! 单独成型是为了能纯逻辑测试：拉起/等待进程需要 SYSTEM 权限与真实会话，而退避的边界（第几次放弃、上限多少）最容易写错。

use std::time::Duration;

/// 指数退避：base、base*2、base*4 …… 到 cap 封顶，用完 max_restarts 次后返回 None。
#[derive(Debug, Clone)]
pub struct Backoff {
    max_restarts: u32,
    base: Duration,
    cap: Duration,
    attempt: u32,
}

impl Backoff {
    pub fn new(max_restarts: u32, base: Duration, cap: Duration) -> Self {
        Self {
            max_restarts,
            base,
            cap,
            attempt: 0,
        }
    }

    /// 取下一次重试前要等的时长；None 表示已经放弃（该写事件日志并停止重拉了）。
    pub fn next_delay(&mut self) -> Option<Duration> {
        if self.attempt >= self.max_restarts {
            return None;
        }
        // 位移上限取 16：再往上乘出来的值早就被 cap 夹住了，
        // 而 u32 位移超过 31 会 panic（debug）或回绕（release）。
        let factor = 1u32 << self.attempt.min(16);
        let delay = self.base.saturating_mul(factor).min(self.cap);
        self.attempt += 1;
        Some(delay)
    }

    /// helper 稳定运行一段时间后再崩，重新给满次数。
    pub fn reset(&mut self) {
        self.attempt = 0;
    }

    pub fn attempts(&self) -> u32 {
        self.attempt
    }

    pub fn remaining(&self) -> u32 {
        self.max_restarts.saturating_sub(self.attempt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grows_exponentially_then_gives_up() {
        let mut b = Backoff::new(3, Duration::from_millis(100), Duration::from_secs(10));
        assert_eq!(b.next_delay(), Some(Duration::from_millis(100)));
        assert_eq!(b.next_delay(), Some(Duration::from_millis(200)));
        assert_eq!(b.next_delay(), Some(Duration::from_millis(400)));
        assert_eq!(b.next_delay(), None);
        assert_eq!(b.attempts(), 3);
        assert_eq!(b.remaining(), 0);
    }

    #[test]
    fn cap_stops_the_growth() {
        let mut b = Backoff::new(4, Duration::from_secs(1), Duration::from_millis(1500));
        assert_eq!(b.next_delay(), Some(Duration::from_secs(1)));
        assert_eq!(b.next_delay(), Some(Duration::from_millis(1500)));
        assert_eq!(b.next_delay(), Some(Duration::from_millis(1500)));
        assert_eq!(b.next_delay(), Some(Duration::from_millis(1500)));
        assert_eq!(b.next_delay(), None);
    }

    #[test]
    fn reset_restores_the_budget() {
        let mut b = Backoff::new(2, Duration::from_millis(50), Duration::from_secs(1));
        assert!(b.next_delay().is_some());
        assert!(b.next_delay().is_some());
        assert_eq!(b.next_delay(), None);
        b.reset();
        assert_eq!(b.remaining(), 2);
        assert_eq!(b.next_delay(), Some(Duration::from_millis(50)));
    }

    #[test]
    fn zero_restarts_means_immediate_give_up() {
        let mut b = Backoff::new(0, Duration::from_millis(10), Duration::from_secs(1));
        assert_eq!(b.next_delay(), None);
    }
}
