//! 应用层发送整形（pacing）：把一帧的几十个 datagram 摊到时间轴上发。
//! 编码器按帧出码流（一帧 4 Mbps/60 fps 约 8 KB，关键帧十倍以上），直接连发会在几毫秒内把一个窗口的量推给网卡，交换机队列一满就是成串丢包，而 FEC 只能补随机丢包。
//! 实现是令牌桶 + 允许透支：欠账记下来，下一次 `reserve` 返回需要等待的时长；不直接丢字节，整帧丢不丢由调用方决定。

use std::time::{Duration, Instant};

/// 最低可用速率：低于这个值就当整形器没开（避免除零，也避免把链路掐死）。
const MIN_RATE_BYTES_PER_S: f64 = 1024.0;
/// 默认突发上限占一秒钟额度的比例（25 ms 的量）。
const DEFAULT_BURST_MS: u32 = 25;

/// 令牌桶整形器。
#[derive(Debug)]
pub struct Pacer {
    rate_bytes_per_s: f64,
    burst_bytes: f64,
    tokens: f64,
    last: Instant,
}

impl Pacer {
    /// 按字节速率建一个整形器，突发额度取 25 ms 的量。
    pub fn new(rate_bytes_per_s: u64) -> Self {
        Self::with_burst(rate_bytes_per_s, DEFAULT_BURST_MS)
    }

    /// 指定突发窗口（毫秒）。窗口越大突发越猛，越小越平滑但越容易让帧发不完。
    pub fn with_burst(rate_bytes_per_s: u64, burst_ms: u32) -> Self {
        let rate = (rate_bytes_per_s as f64).max(MIN_RATE_BYTES_PER_S);
        let burst = rate * (burst_ms.max(1) as f64) / 1000.0;
        Self {
            rate_bytes_per_s: rate,
            burst_bytes: burst.max(1500.0),
            tokens: burst.max(1500.0),
            last: Instant::now(),
        }
    }

    /// 运行中调整速率（例如按控制端回报的带宽改）。令牌与欠账都保留，避免调整瞬间清空欠账。
    pub fn set_rate(&mut self, rate_bytes_per_s: u64) {
        let rate = (rate_bytes_per_s as f64).max(MIN_RATE_BYTES_PER_S);
        self.rate_bytes_per_s = rate;
        self.burst_bytes = (rate * DEFAULT_BURST_MS as f64 / 1000.0).max(1500.0);
        self.tokens = self.tokens.min(self.burst_bytes);
    }

    /// 当前速率（字节/秒）。
    pub fn rate_bytes_per_s(&self) -> u64 {
        self.rate_bytes_per_s as u64
    }

    /// 突发额度（字节）。
    pub fn burst_bytes(&self) -> u64 {
        self.burst_bytes as u64
    }

    /// 记一笔 `bytes` 的账，返回还需要等多久才能发出去（0 表示现在就能发）；吃 `now` 是为了测试里能用假时钟精确断言。
    pub fn reserve(&mut self, bytes: usize, now: Instant) -> Duration {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        // 欠账（tokens < 0）不回填，只把真实经过的时间折算成令牌；
        // 回填上界是突发额度，避免长时间空闲后攒出一大笔额度、一次全砸出去。
        self.tokens = (self.tokens + elapsed * self.rate_bytes_per_s).min(self.burst_bytes);
        self.tokens -= bytes as f64;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / self.rate_bytes_per_s)
        }
    }

    /// 清掉欠账（换链路、重新开始计时的时候用）。
    pub fn reset(&mut self, now: Instant) {
        self.last = now;
        self.tokens = self.burst_bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn burst_is_sent_immediately_then_paced() {
        // 100 kB/s、默认 25 ms 突发 = 2500 字节。
        let mut p = Pacer::new(100_000);
        let t0 = Instant::now();
        assert!(p.reserve(1_500, t0).is_zero(), "突发额度内的第一笔不该等");
        // 第二笔超过剩余额度，应该要等。
        let wait = p.reserve(2_000, t0);
        assert!(
            wait > Duration::from_millis(5),
            "超额度后应当等候，实际 {wait:?}"
        );
        assert!(
            wait < Duration::from_millis(100),
            "等候不该超过一个突发窗口太多，实际 {wait:?}"
        );
    }

    #[test]
    fn waiting_is_proportional_to_debt() {
        let mut p = Pacer::new(10_000); // 10 kB/s，突发 250 字节 → 被 1500 下限抬到 1500
        let t0 = Instant::now();
        let _ = p.reserve(1_500, t0);
        // 欠 5000 字节，10 kB/s 下应当约 0.5 s。
        let wait = p.reserve(5_000, t0);
        assert!(
            wait >= Duration::from_millis(400) && wait <= Duration::from_millis(600),
            "实际 {wait:?}"
        );
    }

    #[test]
    fn elapsed_time_refills_tokens() {
        let mut p = Pacer::new(100_000);
        let t0 = Instant::now();
        let _ = p.reserve(2_500, t0);
        // 过 100 ms，按 100 kB/s 回填 10 kB（但被突发额度 2500 截住）。
        let t1 = t0 + Duration::from_millis(100);
        let wait = p.reserve(2_500, t1);
        assert!(
            wait.is_zero(),
            "回填后应该又能在突发额度内立刻发，实际 {wait:?}"
        );
    }

    #[test]
    fn idle_time_does_not_bank_unbounded_credit() {
        let mut p = Pacer::new(100_000);
        let t0 = Instant::now();
        let t1 = t0 + Duration::from_secs(10);
        // 空闲 10 秒最多攒 2500 字节，不可能一次发 50 kB。
        let wait = p.reserve(50_000, t1);
        assert!(
            wait > Duration::from_millis(100),
            "空闲不该攒出无限额度，实际 {wait:?}"
        );
    }

    #[test]
    fn rate_change_applies_to_following_debt() {
        let mut p = Pacer::new(10_000);
        let t0 = Instant::now();
        let _ = p.reserve(1_500, t0);
        p.set_rate(100_000);
        let wait = p.reserve(10_000, t0);
        // 10 kB 在 100 kB/s 下约 100 ms。
        assert!(
            wait >= Duration::from_millis(80) && wait <= Duration::from_millis(150),
            "实际 {wait:?}"
        );
    }

    #[test]
    fn reset_clears_debt() {
        let mut p = Pacer::new(10_000);
        let t0 = Instant::now();
        let _ = p.reserve(20_000, t0);
        p.reset(t0);
        assert!(p.reserve(1_000, t0).is_zero());
    }
}
