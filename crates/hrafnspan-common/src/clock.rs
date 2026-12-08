//! 会话时钟：全链路延迟统计要求同一时钟、单调、微秒整数，对外只暴露相对会话起点的微秒数，避免把墙上时间混进延迟计算。

use std::time::Instant;

/// 会话内的单调时钟。
#[derive(Debug)]
pub struct SessionClock {
    start: Instant,
}

impl SessionClock {
    pub fn new() -> Self {
        Self {
            start: Instant::now(),
        }
    }

    /// 自会话起点以来的微秒数。
    pub fn micros(&self) -> u64 {
        self.start.elapsed().as_micros() as u64
    }

    /// 自会话起点以来的毫秒数（浮点，仅用于日志展示）。
    pub fn millis_f64(&self) -> f64 {
        self.start.elapsed().as_secs_f64() * 1000.0
    }
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread::sleep;
    use std::time::Duration;

    #[test]
    fn micros_monotonic_and_advancing() {
        let c = SessionClock::new();
        let a = c.micros();
        sleep(Duration::from_millis(2));
        let b = c.micros();
        assert!(b >= a, "时钟必须单调不减");
        assert!(b - a >= 1_000, "2ms 至少应过去 1000 微秒，实际 {}", b - a);
    }
}
