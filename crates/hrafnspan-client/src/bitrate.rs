//! 码率自适应：只看本端观测到的丢帧/解码错误与接收积压，决定是否调整目标码率。
//!
//! 纯逻辑 + 显式输入 + 虚拟时钟，不读时钟也不碰 IO，便于单测与移动端复用。

use hrafnspan_proto::{MAX_BITRATE_KBPS, MIN_BITRATE_KBPS};

/// 自适应策略参数。
#[derive(Clone, Copy, Debug)]
pub struct BitratePolicy {
    /// 码率下限（kbps）。低于它画面会糊到不可用，宁可继续丢帧。
    pub min_kbps: u32,
    /// 码率上限（kbps），通常等于用户给的 --max-kbps。
    pub max_kbps: u32,
    /// 窗口内缺失帧比例超过该值就降码率。
    pub loss_threshold: f64,
    /// 每次降的比例（0.3 = 降 30%）。实际幅度还会被 max_step_ratio 夹住。
    pub decrease_ratio: f64,
    /// 每次升的比例（0.1 = 升 10%）。实际幅度还会被 max_step_ratio 夹住。
    pub increase_ratio: f64,
    /// 连续多少个「干净」窗口才升一次：避免一抖一升、一升一抖的振荡。
    pub clean_windows_before_increase: u32,
    /// 往返超过它就当成拥塞信号（微秒）。300 ms 已经明显影响操作手感。
    pub rtt_high_us: u64,
    /// 往返超过它就不再加码率（微秒）：链路在排队，再推只会把队列排得更长。
    pub rtt_ok_us: u64,
    /// 单帧可用的时间预算（微秒），由帧率推导（30 fps 约 33333 us）；也用于判断接收队列是否积压多个帧间隔。
    pub frame_budget_us: u32,
    /// 编码占用整段采样窗口的比例，超过该值视为过载。
    pub encode_high_ratio: f64,
    /// 编码过载时每次降的比例。比丢包降得轻：编码耗时是平滑均值，不像丢包那样突发。
    pub encode_decrease_ratio: f64,

    // ---- 迟滞参数 ----
    /// 连续多少个坏窗口才降一次（取 2：真实拥塞会连续异常，单窗突发多为关键帧或 GC 停顿）。
    pub bad_windows_before_decrease: u32,
    /// 两次调整之间的最小间隔（毫秒，取 5 s，避免逐窗调整）。
    pub min_adjust_interval_ms: u64,
    /// 距上次调整不足该时长就不升码率（毫秒，取 10 s，等编码器与发送队列爬坡）。
    pub increase_hold_ms: u64,
    /// 单次调整幅度上限（比例，0.25 = 最多动 25%）。
    pub max_step_ratio: f64,
    /// 每个统计窗口的时长（毫秒），update 用它推进虚拟时钟；默认 1000，调用方窗口变化时必须同步调整。
    pub window_ms: u64,
}

impl BitratePolicy {
    /// 以用户给定的上限推导一套默认策略：下限取上限的 1/4（至少 256 kbps）。
    pub fn for_max(max_kbps: u32) -> Self {
        let max_kbps = max_kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS);
        Self {
            min_kbps: (max_kbps / 4).max(256).min(max_kbps),
            max_kbps,
            loss_threshold: 0.02,
            decrease_ratio: 0.3,
            increase_ratio: 0.1,
            // 3 → 4：给「真干净」多留一窗，配合 increase_hold_ms 把回升做成斜坡。
            clean_windows_before_increase: 4,
            rtt_high_us: 300_000,
            rtt_ok_us: 150_000,
            frame_budget_us: 33_333,
            encode_high_ratio: 0.9,
            encode_decrease_ratio: 0.2,
            bad_windows_before_decrease: 2,
            min_adjust_interval_ms: 5_000,
            increase_hold_ms: 10_000,
            max_step_ratio: 0.25,
            window_ms: 1_000,
        }
    }

    /// 实际生效的单次降幅：策略里的降幅与上限取小。
    fn effective_decrease(&self, ratio: f64) -> f64 {
        ratio.min(self.max_step_ratio)
    }
}

/// 自适应决策器：每个统计窗口结束时调用 update，返回 Some(kbps) 表示请把新码率下发给被控端。
#[derive(Debug)]
pub struct BitrateController {
    policy: BitratePolicy,
    current_kbps: u32,
    previous_kbps: u32,
    prev_gaps: u64,
    prev_decode_errors: u64,
    clean_windows: u32,
    /// 连续多少个窗口出现「变坏」信号（丢帧/解码失败/编码过载/持续拥塞）。
    bad_windows: u32,
    /// 下一次 update 要消费的接收侧积压观测（微秒，0 = 本窗口没观测到）。
    backlog_us: u64,
    /// 连续多少个窗口处于拥塞状态。单点尖峰不算（见 update 里的说明）。
    congested_windows: u32,
    /// 虚拟时钟（毫秒）：update 每次推进一个 window_ms。
    now_ms: u64,
    /// 上一次真正下发新码率的时刻（虚拟时钟，毫秒）。None = 还没调整过。
    last_adjust_ms: Option<u64>,
    /// 累计调整次数：日志/长跑统计用，也让「抖动输入不该连续调整」能被断言。
    adjustments: u32,
    /// Consecutive measured, loss-free receive time. Unknown RTT is not proof of recovery.
    healthy_since_ms: Option<u64>,
}

impl BitrateController {
    pub fn new(policy: BitratePolicy) -> Self {
        Self {
            current_kbps: policy.max_kbps,
            previous_kbps: policy.max_kbps,
            policy,
            prev_gaps: 0,
            prev_decode_errors: 0,
            clean_windows: 0,
            bad_windows: 0,
            backlog_us: 0,
            congested_windows: 0,
            now_ms: 0,
            last_adjust_ms: None,
            adjustments: 0,
            healthy_since_ms: None,
        }
    }

    /// 报告本窗口观测到的最大接收积压（capture_ts → 到达），由下一次 update 消费。
    ///
    /// 不复用 rtt：收帧循环里同步解码会让 Pong 排在视频后面，积压只反映帧在路上排了多久。
    pub fn observe_backlog(&mut self, us: u64) {
        self.backlog_us = self.backlog_us.max(us);
    }

    pub fn policy(&self) -> BitratePolicy {
        self.policy
    }

    /// 告诉策略本会话的帧预算（按 fps 推导）。默认按 30 fps 算，60 fps 必须调小。
    pub fn set_frame_budget_us(&mut self, us: u32) {
        if us > 0 {
            self.policy.frame_budget_us = us;
        }
    }

    /// 当前生效的目标码率（kbps）。
    pub fn current_kbps(&self) -> u32 {
        self.current_kbps
    }

    /// 上一次下发的码率（日志里用来显示「从多少调到多少」）。
    pub fn previous_kbps(&self) -> u32 {
        self.previous_kbps
    }

    /// 累计下发过多少次新码率。
    pub fn adjustments(&self) -> u32 {
        self.adjustments
    }

    /// 虚拟时钟（毫秒），从第一次 update 起累计。
    pub fn elapsed_ms(&self) -> u64 {
        self.now_ms
    }

    /// 喂一个窗口的累计统计，返回需要下发的新码率。
    ///
    /// rtt_us / encode_us 为 0 表示无观测（跳过对应判断，而非当作 0 耗时）；gaps / decode_errors 传累计值（与 StatsSnapshot 一致），frames 为本窗口收帧数；每次调用推进一个 window_ms 虚拟时钟。
    pub fn update(
        &mut self,
        gaps: u64,
        decode_errors: u64,
        frames: u64,
        rtt_us: u64,
        encode_us: u32,
    ) -> Option<u32> {
        let now = self.now_ms.saturating_add(self.policy.window_ms);
        self.update_at(now, gaps, decode_errors, frames, rtt_us, encode_us)
    }

    /// 与 update 相同，但时间（毫秒绝对时刻）由调用方给定，仅供测试或窗口时长不固定的调用方。
    pub fn update_at(
        &mut self,
        now_ms: u64,
        gaps: u64,
        decode_errors: u64,
        frames: u64,
        rtt_us: u64,
        encode_us: u32,
    ) -> Option<u32> {
        // 单调：调用方给回退的时刻也不能让冷却/升降判断倒退。
        let window_ms = now_ms
            .saturating_sub(self.now_ms)
            .max(self.policy.window_ms);
        self.now_ms = self.now_ms.max(now_ms);
        let now = self.now_ms;
        // 冷却：距上次调整不足 min_adjust_interval_ms 就不许动。
        let since_last = self
            .last_adjust_ms
            .map(|at| now.saturating_sub(at))
            .unwrap_or(u64::MAX);
        let cooldown_ok = since_last >= self.policy.min_adjust_interval_ms;
        // 升比降更慢：距上次调整不足 increase_hold_ms 时一律不加。
        let increase_hold_ok = since_last >= self.policy.increase_hold_ms;

        // 积压观测是一次性的：消费掉，别让它影响下一个窗口。
        let backlog_us = std::mem::take(&mut self.backlog_us);
        let delta_gaps = gaps.saturating_sub(self.prev_gaps);
        let delta_errors = decode_errors.saturating_sub(self.prev_decode_errors);
        self.prev_gaps = gaps;
        self.prev_decode_errors = decode_errors;

        // 分母用「应该到的帧数」：收到的 + 缺的。只用收到的会让小窗口的丢包率被放大。
        let frame_count = frames.saturating_add(delta_gaps);
        let expected = frame_count.max(1) as f64;
        let loss_ratio = delta_gaps as f64 / expected;
        let error_ratio = delta_errors as f64 / expected;

        // 拥塞的两个独立信号：往返超过 300 ms，或接收积压超过三个帧预算。
        // 积压不受本端解码速度污染（收帧循环里同步解码会把 Pong 排到视频后面），是首选依据。
        let congested = rtt_us > self.policy.rtt_high_us
            || backlog_us > u64::from(self.policy.frame_budget_us) * 3;
        // 连续两个窗口才动手：启动期与一次瞬时排队都会给出单点尖峰（本机忙等也会抬高往返，那不是链路慢）。
        self.congested_windows = if congested {
            self.congested_windows.saturating_add(1)
        } else {
            0
        };

        // 用实际输出帧数估计工作量。静止、低活动区间每秒可能只发几帧，
        // 单帧耗时大于目标帧间隔并不表示编码器在持续排队。
        let encode_overloaded = frame_count as f64 * f64::from(encode_us)
            > window_ms as f64 * 1000.0 * self.policy.encode_high_ratio;
        let healthy = frames > 0
            && delta_gaps == 0
            && delta_errors == 0
            && rtt_us > 0
            && rtt_us <= self.policy.rtt_ok_us
            && !congested
            && !encode_overloaded;
        if healthy {
            self.healthy_since_ms.get_or_insert(now);
        } else {
            self.healthy_since_ms = None;
        }
        // Keep the cautious first probe. After 12 measured healthy seconds,
        // recover at most 25% per cooldown instead of taking minutes to reach
        // the user's ceiling. Any loss/queue growth immediately resets this ramp.
        let recovering = self
            .healthy_since_ms
            .is_some_and(|since| now.saturating_sub(since) >= 12_000);

        // 「变坏」的三种来源降幅不同：拥塞最轻，丢帧最重，编码过载居中。
        // 拥塞自带确认计数器（连续 2 窗），不再叠 bad_windows 迟滞，否则一条 400 ms 往返要烧掉 4 秒才动手。
        let congestion_confirmed = self.congested_windows >= 2;
        let decrease_ratio = if congestion_confirmed {
            Some(self.policy.decrease_ratio * 0.5)
        } else if loss_ratio > self.policy.loss_threshold
            || error_ratio > self.policy.loss_threshold
        {
            Some(self.policy.decrease_ratio)
        } else if encode_overloaded {
            Some(self.policy.encode_decrease_ratio)
        } else {
            None
        };

        if let Some(ratio) = decrease_ratio {
            // 坏窗口：清干净窗口计数。
            self.clean_windows = 0;
            if congestion_confirmed {
                // 拥塞路径已经连确认 2 窗：坏窗口计数不再叠加，避免重复计延迟。
                self.bad_windows = 0;
            } else {
                self.bad_windows = self.bad_windows.saturating_add(1);
                // 迟滞第一道闸：连续坏够 N 窗才降。抖动输入（坏一窗好一窗）
                // 永远凑不满，所以一次都不会调。
                if self.bad_windows < self.policy.bad_windows_before_decrease {
                    return None;
                }
            }
            // 第二道闸：冷却。
            if !cooldown_ok {
                return None;
            }
            let step = self.policy.effective_decrease(ratio);
            let target = (self.current_kbps as f64 * (1.0 - step)) as u32;
            return self.apply(target.max(self.policy.min_kbps));
        }

        // 往返偏高但还没到拥塞线：保持现状，别再加。窗口也不算「干净」，
        // 坏窗口计数同样清零（它不是「变坏」，只是不能作为回升的依据）。
        if rtt_us > self.policy.rtt_ok_us {
            self.clean_windows = 0;
            self.bad_windows = 0;
            return None;
        }

        // 干净窗口：坏窗口计数清零，干净窗口累加。
        self.bad_windows = 0;
        self.clean_windows = self.clean_windows.saturating_add(1);
        // 第三道闸：连续 N 个干净窗口（升慢）。
        if self.clean_windows < self.policy.clean_windows_before_increase {
            return None;
        }
        // 第四道闸：距上次调整不足 increase_hold_ms 不升。
        if (!increase_hold_ok && !recovering) || !cooldown_ok {
            return None;
        }
        let ratio = if recovering {
            self.policy.increase_ratio.max(0.25)
        } else {
            self.policy.increase_ratio
        };
        let step = self.policy.effective_decrease(ratio);
        let target = (self.current_kbps as f64 * (1.0 + step)) as u32;
        let applied = self.apply(target.min(self.policy.max_kbps));
        if applied.is_some() {
            self.clean_windows = 0;
        }
        applied
    }

    /// Ignore changes below 5%, except the final step to the configured floor/ceiling.
    fn apply(&mut self, target: u32) -> Option<u32> {
        if target == self.current_kbps {
            return None;
        }
        let diff = target.abs_diff(self.current_kbps);
        if (diff as u64) * 20 < self.current_kbps as u64
            && target != self.policy.max_kbps
            && target != self.policy.min_kbps
        {
            return None;
        }
        self.previous_kbps = self.current_kbps;
        self.current_kbps = target;
        self.last_adjust_ms = Some(self.now_ms);
        self.adjustments = self.adjustments.saturating_add(1);
        Some(target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctl(max: u32) -> BitrateController {
        BitrateController::new(BitratePolicy::for_max(max))
    }

    #[test]
    fn starts_at_max_and_never_exceeds_it() {
        let mut c = ctl(8000);
        assert_eq!(c.current_kbps(), 8000);
        // 干净窗口连续出现：一路上升，但到上限就停
        for _ in 0..20 {
            c.update(0, 0, 60, 0, 0);
        }
        assert_eq!(c.current_kbps(), 8000);
        assert_eq!(c.adjustments(), 0, "起步就在上限，不该有任何调整");
    }

    #[test]
    fn loss_triggers_decrease_then_holds() {
        let mut c = ctl(8000);
        // 丢 10% 帧：第一窗只记坏窗口（迟滞），不动手。
        assert_eq!(c.update(6, 0, 54, 0, 0), None, "单个坏窗口不该立刻降");
        // 第二窗仍然坏：降 25%（单次幅度上限），8000 * 0.75 = 6000。
        assert_eq!(c.update(12, 0, 54, 0, 0), Some(6000));
        assert_eq!(c.current_kbps(), 6000);
        assert_eq!(c.adjustments(), 1);
        // 冷却期内继续坏也不动（5 s 冷却）。
        assert_eq!(c.update(18, 0, 54, 0, 0), None);
        assert_eq!(c.update(24, 0, 54, 0, 0), None);
        assert_eq!(c.current_kbps(), 6000);
    }

    #[test]
    fn decode_errors_also_trigger_decrease() {
        let mut c = ctl(4000);
        // 没丢帧但解码失败：说明码流被破坏，同样要降；仍然要连续两窗。
        assert_eq!(c.update(0, 3, 60, 0, 0), None);
        // 4000 * 0.75 = 3000
        assert_eq!(c.update(0, 6, 60, 0, 0), Some(3000));
    }

    #[test]
    fn decrease_respects_floor() {
        let mut c = ctl(1000);
        // 下限是上限的 1/4
        assert_eq!(c.policy().min_kbps, 256);
        // gaps 是累计值：每轮都要继续增长，才表示「这个窗口又丢了帧」。
        // 冷却 5 s + 25% 上限，从 1000 到 256 需要 5 档、至少 20 s。
        let mut gaps = 0u64;
        for _ in 0..40 {
            gaps += 10;
            c.update(gaps, 0, 50, 0, 0);
        }
        assert_eq!(c.current_kbps(), 256);
        // 到下限后不再变化，避免无意义的重复下发
        gaps += 10;
        assert_eq!(c.update(gaps, 0, 50, 0, 0), None);
    }

    #[test]
    fn increase_requires_consecutive_clean_windows() {
        let mut c = ctl(8000);
        // t=1000 坏、t=2000 坏 → 降到 6000
        c.update_at(1000, 6, 0, 54, 0, 0);
        assert_eq!(c.update_at(2000, 12, 0, 54, 0, 0), Some(6000));
        // 之后每窗都干净，但升要同时满足「连续 4 个干净窗口」和「距上次调整 10 s」。
        // t=3000..=11000 共 9 个干净窗口，仍不该升（10 s 那一闸）。
        for t in (3000..=11000).step_by(1000) {
            assert_eq!(c.update_at(t, 12, 0, 60, 0, 0), None, "t={t} 不该升");
        }
        // t=12000：距上次 10 s、干净窗口足够 → 升 10%：6000 * 1.1 = 6600
        assert_eq!(c.update_at(12000, 12, 0, 60, 0, 0), Some(6600));
    }

    #[test]
    fn recovery_reaches_the_selected_cap_without_deadband_stalling() {
        let mut c = ctl(1000);
        // 第一窗只记坏窗口；第二窗降 25%：1000 → 750，差 25% > 5%，应当下发。
        assert!(c.update(6, 0, 54, 0, 0).is_none());
        assert!(c.update(12, 0, 54, 0, 0).is_some());
        // The final 997 → 1000 step must not get stuck inside the deadband.
        for _ in 0..80 {
            c.update(12, 0, 60, 0, 0);
        }
        assert_eq!(c.current_kbps(), 1000);
        assert_eq!(c.update(12, 0, 60, 0, 0), None, "到顶后不该再下发");
    }

    #[test]
    fn measured_clean_recovery_reaches_cap_within_50_seconds_and_resets_on_loss() {
        let mut c = ctl(20000);
        let mut gaps = 0;
        for _ in 0..45 {
            gaps += 10;
            c.update(gaps, 0, 50, 50000, 1000);
        }
        assert_eq!(c.current_kbps(), c.policy().min_kbps);
        let mut previous = c.last_adjust_ms.unwrap();
        for _ in 0..50 {
            if c.update(gaps, 0, 60, 1000, 1000).is_some() {
                assert!(c.elapsed_ms() - previous >= c.policy().min_adjust_interval_ms);
                previous = c.elapsed_ms();
            }
        }
        assert_eq!(c.current_kbps(), 20000);
        gaps += 1;
        c.update(gaps, 0, 59, 1000, 1000);
        assert!(c.healthy_since_ms.is_none());
        for _ in 0..30 {
            c.update(gaps, 0, 60, 0, 1000);
        }
        assert!(
            c.healthy_since_ms.is_none(),
            "unknown RTT must not accelerate recovery"
        );
    }

    #[test]
    fn high_rtt_backs_off_even_without_loss() {
        let mut c = ctl(8000);
        // 400 ms 往返：链路在排队，即便一帧没丢也要让出带宽。
        // 单点尖峰不动手（启动期会给出 500 ms 的假尖峰），连续两窗才降。
        assert_eq!(c.update(0, 0, 60, 400_000, 0), None);
        let target = c
            .update(0, 0, 60, 400_000, 0)
            .expect("持续高 RTT 应当降码率");
        assert_eq!(target, 6800); // 8000 * (1 - 0.3*0.5)
    }

    /// 接收侧积压是独立的拥塞信号：即便 rtt 被本端解码压成了几百微秒，
    /// 帧在链路上排了 150 ms 也必须让出带宽。
    #[test]
    fn receive_backlog_backs_off_even_with_clean_rtt() {
        let mut c = ctl(8000);
        c.observe_backlog(150_000); // 30 fps 下约 4.5 个帧预算
        assert_eq!(
            c.update(0, 0, 60, 300, 0),
            None,
            "单点尖峰不动手：积压可能只是一次突发"
        );
        c.observe_backlog(150_000);
        let target = c.update(0, 0, 60, 300, 0).expect("持续积压应当降码率");
        assert_eq!(target, 6800); // 8000 * (1 - 0.3*0.5)
                                  // 观测是一次性的：平下来之后不再因它降码率。
        assert_eq!(c.update(0, 0, 60, 300, 0), None);
    }

    #[test]
    fn elevated_rtt_blocks_increase() {
        let mut c = ctl(4000);
        // 200 ms：不到拥塞线，但不该再加码率（再推只会把队列排得更长）。
        for _ in 0..6 {
            assert_eq!(c.update(0, 0, 60, 200_000, 0), None);
        }
        assert_eq!(c.current_kbps(), 4000);
    }

    #[test]
    fn encode_overload_backs_off_even_without_loss() {
        let mut c = ctl(8000);
        // 30 fps 的预算是 33333 us；40 ms 的编码耗时说明已经追不上帧率。
        // 同样要连续两窗确认，然后降 20%：8000 * 0.8 = 6400。
        assert_eq!(c.update(0, 0, 30, 0, 40_000), None);
        let target = c.update(0, 0, 30, 0, 40_000).expect("编码过载应当降码率");
        assert_eq!(target, 6400);
        assert_eq!(c.current_kbps(), 6400);
    }

    #[test]
    fn encode_within_budget_still_allows_increase() {
        let mut c = ctl(8000);
        // 先降到 6000（两窗丢帧），再用干净窗口证明「编码没超预算」不会阻止回升。
        c.update_at(1000, 6, 0, 54, 0, 0);
        c.update_at(2000, 12, 0, 54, 0, 0);
        for t in (3000..=12000).step_by(1000) {
            c.update_at(t, 12, 0, 30, 0, 5_000);
        }
        assert!(c.current_kbps() > 6000);
    }

    #[test]
    fn encoder_can_saturate_at_sixty_frames_per_second() {
        let mut c = ctl(8000);
        c.set_frame_budget_us(16_666);
        // 20 ms 在 30 fps 下不算过载，在 60 fps 下已经超预算——但仍要两窗确认。
        assert_eq!(c.update(0, 0, 60, 0, 20_000), None);
        assert!(c.update(0, 0, 60, 0, 20_000).is_some());
    }

    #[test]
    fn sparse_frames_do_not_signal_encoder_overload() {
        let mut c = ctl(8000);
        c.set_frame_budget_us(16_666);
        for _ in 0..20 {
            assert_eq!(c.update(0, 0, 7, 6_000, 25_000), None);
        }
        assert_eq!(c.current_kbps(), 8000);
    }

    #[test]
    fn unknown_rtt_is_ignored() {
        let mut c = ctl(8000);
        // 先降一档，才有上升空间（起步就在上限，无法再升）。
        c.update(0, 0, 60, 400_000, 0);
        let down = c.update(0, 0, 60, 400_000, 0).expect("RTT 过高应当降码率");
        assert_eq!(down, 6800);
        // 0 表示还没测到：退回到只看丢帧/解码失败，不能把它当成「往返 0 秒」、
        // 更不该把它当成「往返无穷大」。冷却与保持期满足后应当开始回升。
        for _ in 0..12 {
            c.update(0, 0, 60, 0, 0);
        }
        assert!(c.current_kbps() > down, "未知 RTT 不应阻止回升");
    }

    // ---- 迟滞专项（ROADMAP §6G：30 分钟 236 次调整）----

    /// 抖动输入：坏一窗好一窗。原实现在这里每两窗降一次，现在一次都不该动。
    #[test]
    fn jittery_input_never_adjusts() {
        let mut c = ctl(20000);
        let mut gaps = 0u64;
        for i in 0..40 {
            // 偶数窗丢 10%，奇数窗干净——真实链路里的「一闪一闪」。
            if i % 2 == 0 {
                gaps += 6;
            }
            c.update(gaps, 0, 60, 0, 0);
        }
        assert_eq!(c.adjustments(), 0, "坏一窗好一窗不该触发任何调整");
        assert_eq!(c.current_kbps(), 20000);
    }

    /// 持续恶化才降：连续坏窗口才动手，且每 5 s 才能下探一档。
    #[test]
    fn sustained_degradation_steps_down_with_cooldown() {
        let mut c = ctl(20000);
        let mut gaps = 0u64;
        let mut times = Vec::new();
        for _ in 0..30 {
            gaps += 12; // 每窗都丢约 17%
            if c.update(gaps, 0, 60, 0, 0).is_some() {
                times.push(c.elapsed_ms());
            }
        }
        // 30 s 里最多 1 + 30/5 = 7 次（首档在 t=2 s）。
        assert!(times.len() <= 7, "冷却没生效：{times:?}");
        assert!(times.len() >= 4, "持续恶化居然没降下去：{times:?}");
        // 相邻两次间隔不小于冷却时间。
        for w in times.windows(2) {
            assert!(
                w[1] - w[0] >= c.policy().min_adjust_interval_ms,
                "相邻调整间隔不足 5 s：{w:?}"
            );
        }
    }

    /// 持续好转才升：干净窗口够多、且距上次调整 10 s 才回升。
    #[test]
    fn sustained_recovery_increases_slowly() {
        let mut c = ctl(20000);
        // 先降一档到 15000
        c.update(12, 0, 60, 0, 0);
        assert_eq!(c.update(24, 0, 60, 0, 0), Some(15000));
        assert_eq!(c.elapsed_ms(), 2000);
        // 干净窗口自 t=3000 起；前 9 秒仍不该升（10 s 保持期）。
        let mut rises = Vec::new();
        for _ in 0..20 {
            if c.update(24, 0, 60, 0, 0).is_some() {
                rises.push(c.elapsed_ms());
            }
        }
        let first = *rises.first().expect("20 s 干净窗口后应当回升");
        assert_eq!(first, 12000, "回升必须等满 10 s 保持期");
        // 连续两次回升之间至少 10 s。
        for w in rises.windows(2) {
            assert!(
                w[1] - w[0] >= c.policy().increase_hold_ms,
                "回升过快：{w:?}"
            );
        }
        // 单次升幅 10%（不是 25%）：15000 → 16500 → 18150。
        assert_eq!(rises.len(), 2, "20 s 里应当刚好回升两次：{rises:?}");
        assert_eq!(c.current_kbps(), 18150);
    }

    /// 冷却期内不调整：连续恶化不会让码率被连砍。
    #[test]
    fn cooldown_blocks_repeated_adjustments() {
        let mut c = ctl(20000);
        let mut gaps = 0u64;
        let mut changes = Vec::new();
        for _ in 0..50 {
            gaps += 12;
            if c.update(gaps, 0, 60, 0, 0).is_some() {
                changes.push((c.elapsed_ms(), c.current_kbps()));
            }
        }
        // 50 s 内最多 1 + 50/5 = 11 档。
        assert!(changes.len() <= 11, "冷却期内又调了：{changes:?}");
        for w in changes.windows(2) {
            assert!(w[1].0 - w[0].0 >= 5000, "间隔不足 5 s：{w:?}");
        }
        // 一路降到底：20000 →(25%) 15000 → 11250 → 8437 → 6327 → 4745 夹到 5000。
        assert_eq!(c.current_kbps(), 5000);
    }

    /// 单次调整幅度上限：20 Mbps 一次最多降到 15 Mbps。
    #[test]
    fn step_is_capped_at_quarter() {
        let mut c = ctl(20000);
        c.update(12, 0, 60, 0, 0);
        assert_eq!(c.update(24, 0, 60, 0, 0), Some(15000));
        assert_eq!(20000 - c.current_kbps(), 5000, "单次降幅必须 <= 25%");
    }

    /// 稳定期不抖：链路已经稳定在容量之下，零星单窗丢包不该让画质来回变。
    #[test]
    fn stable_period_does_not_oscillate() {
        let mut c = ctl(20000);
        // 先降到 15000 建立基线。
        c.update(12, 0, 60, 0, 0);
        c.update(24, 0, 60, 0, 0);
        let after_drop = c.current_kbps();
        // 60 s：每 4 窗有 1 窗丢包（单窗抖动），其余干净。既凑不满 2 个连续坏窗口，
        // 也凑不满 4 个连续干净窗口 → 一次都不该动。
        let mut gaps = 24u64;
        for i in 0..60 {
            if i % 4 == 0 {
                gaps += 8;
            }
            c.update(gaps, 0, 60, 0, 0);
        }
        assert_eq!(c.adjustments(), 1, "稳定期出现了多余调整");
        assert_eq!(c.current_kbps(), after_drop);
    }

    /// 10 分钟长跑轨迹复算：600 个 1 s 窗口，每 12 s 一次 2 s 丢包突发（约 8%），其余窗口干净。
    /// 校验调整次数大幅下降且平均码率不被拖低；刻意 #[ignore]（测证而非回归门）：cargo test -p hrafnspan-client long_run -- --ignored --nocapture
    #[test]
    #[ignore = "长跑轨迹复算，手动按需执行"]
    fn long_run_trace_counts_adjustments() {
        const WINDOWS: u64 = 600;

        fn legacy_apply(current: &mut u32, target: u32) -> bool {
            if target == *current {
                return false;
            }
            let diff = target.abs_diff(*current) as u64;
            if diff * 20 < *current as u64 {
                return false;
            }
            *current = target;
            true
        }

        // 同一轨迹喂给两套实现：每 12 窗一次 2 窗突发，突发里丢 5 帧（约 8%）。
        let burst = |i: u64| (i % 12) < 2;

        // 旧实现
        let (mut old_kbps, mut old_clean, mut old_adj, mut old_sum) = (20000u32, 0u32, 0u32, 0u64);
        for i in 0..WINDOWS {
            if burst(i) {
                old_clean = 0;
                let target = ((old_kbps as f64 * 0.7) as u32).max(5000);
                if legacy_apply(&mut old_kbps, target) {
                    old_adj += 1;
                }
            } else {
                old_clean += 1;
                if old_clean >= 3 {
                    let target = ((old_kbps as f64 * 1.1) as u32).min(20000);
                    if legacy_apply(&mut old_kbps, target) {
                        old_adj += 1;
                        old_clean = 0;
                    }
                }
            }
            old_sum += u64::from(old_kbps);
        }

        // 新实现（每秒采样一次当前目标码率，与旧实现同口径）
        let mut c = ctl(20000);
        let mut gaps = 0u64;
        let mut new_sum = 0u64;
        let mut series = Vec::with_capacity(WINDOWS as usize);
        for i in 0..WINDOWS {
            if burst(i) {
                gaps += 5;
            }
            c.update(gaps, 0, 60, 0, 0);
            series.push(c.current_kbps());
            new_sum += u64::from(c.current_kbps());
        }

        let old_avg = old_sum / WINDOWS;
        let new_avg = new_sum / WINDOWS;
        let (lo, hi) = (
            series.iter().copied().min().unwrap_or(0),
            series.iter().copied().max().unwrap_or(0),
        );
        println!(
            "10 分钟轨迹（600 窗，每 12 s 一次 2 s 的 8% 丢包突发）：
  旧实现：调整 {} 次，平均码率 {} kbps，末值 {} kbps
  新实现：调整 {} 次，平均码率 {} kbps，区间 {}~{} kbps，末值 {} kbps",
            old_adj,
            old_avg,
            old_kbps,
            c.adjustments(),
            new_avg,
            lo,
            hi,
            c.current_kbps()
        );
        // 迟滞的硬要求：调整次数显著下降，且平均码率不被拖低（不闪降）。
        assert!(
            u64::from(c.adjustments()) * 3 < u64::from(old_adj),
            "调整次数下降不足：旧 {} 次 vs 新 {} 次",
            old_adj,
            c.adjustments()
        );
        assert!(
            new_avg >= old_avg,
            "平均码率被拖低：旧 {} kbps vs 新 {} kbps",
            old_avg,
            new_avg
        );
    }
}
