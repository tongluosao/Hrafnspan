//! 编码追不上帧率时的自适应降分辨率决策：纯逻辑，便于单测。
//! 只按 2 的幂降/升（1/2、1/4）；有滞回（降档 0.75、升档 0.40，各需持续一段时间），否则负载在阈值附近抖动会反复重建编码器，每次重建都是一次黑屏 + 关键帧。

/// 编码耗时超过帧预算的这个比例，就认为编码端跟不上。
pub const DEGRADE_RATIO: f64 = 0.75;

/// 编码耗时低于帧预算的这个比例，并且持续够久，才考虑恢复原生分辨率。
pub const RECOVER_RATIO: f64 = 0.40;
/// 需要持续多久才降档（秒）。一秒的样本太少：偶发一次长帧不该触发重建。
const DEGRADE_HOLD_SECS: f64 = 2.0;

/// 需要持续多久才升档（秒）。恢复比降档保守得多——来回切档比一直降档更伤体验。
const RECOVER_HOLD_SECS: f64 = 5.0;

/// 编码耗时的滑动平均系数（越小越平滑）。
const EMA_ALPHA: f64 = 0.15;

/// 自适应降分辨率决策器。
#[derive(Debug, Clone)]
pub struct AutoScale {
    /// 当前降采样倍数：1 = 原生，2 = 一半边长，4 = 四分之一。
    scale: u32,
    /// 最多降到多少倍（太小就只剩几十个像素，没有可用性）。
    max_scale: u32,
    /// 降档后的画面高度下限（像素）。再低就宁可掉帧也不降——糊到看不清等于不可用。
    min_height: u32,
    /// 编码耗时的指数滑动平均（微秒）。
    ema_us: f64,
    /// 连续超过降档阈值的帧数 / 连续低于升档阈值的帧数。
    over_frames: u32,
    under_frames: u32,
}

impl AutoScale {
    pub fn new(min_height: u32, max_scale: u32) -> Self {
        Self {
            scale: 1,
            max_scale: max_scale.max(1),
            min_height: min_height.max(1),
            ema_us: 0.0,
            over_frames: 0,
            under_frames: 0,
        }
    }

    pub fn scale(&self) -> u32 {
        self.scale
    }

    /// 当前编码耗时估计（微秒）。日志与诊断用。
    pub fn ema_us(&self) -> u64 {
        self.ema_us as u64
    }

    /// 升档前按「面积变 4 倍」估算一次：只看当前倍数下的 ratio 会振荡（540p@120fps 占比 24%，升回原生即 96%）。
    fn recover_is_safe(&self, frame_us: f64) -> bool {
        let predicted = self.ema_us * 4.0;
        predicted <= frame_us * DEGRADE_RATIO
    }

    /// 把档位强制拉回 `scale` 并清零 over/under 计数；调用方按新倍数重建编码器失败时用它回滚，否则下一帧尺寸不符会每帧失败。
    pub fn force_scale(&mut self, scale: u32) {
        self.scale = scale.clamp(1, self.max_scale);
        self.over_frames = 0;
        self.under_frames = 0;
    }

    /// 每成功编码一帧调用一次：`enc_us` 是本帧编码耗时，`frame_us` 是当前帧率对应的预算（30 fps = 33333），`height` 是当前采集画面高度。
    /// 返回 `Some(新倍数)` 表示档位变了，调用方需按新尺寸重建编码器并请求关键帧。
    pub fn observe(&mut self, enc_us: u64, frame_us: f64, height: u32) -> Option<u32> {
        if frame_us <= 0.0 {
            return None;
        }
        let sample = enc_us as f64;
        self.ema_us = if self.ema_us <= 0.0 {
            sample
        } else {
            self.ema_us * (1.0 - EMA_ALPHA) + sample * EMA_ALPHA
        };
        let ratio = self.ema_us / frame_us;
        let fps = 1_000_000.0 / frame_us;
        if ratio >= DEGRADE_RATIO {
            self.under_frames = 0;
            self.over_frames = self.over_frames.saturating_add(1);
            if (self.over_frames as f64) < fps * DEGRADE_HOLD_SECS {
                return None;
            }
            let next = self.scale.saturating_mul(2);
            if next > self.max_scale {
                return None;
            }
            // 降完还剩多少行：低于下限就不降了，宁可掉帧也不给用户一张糊图。
            if height / next < self.min_height {
                return None;
            }
            self.scale = next;
            self.over_frames = 0;
            Some(self.scale)
        } else if ratio <= RECOVER_RATIO && self.scale > 1 && self.recover_is_safe(frame_us) {
            self.over_frames = 0;
            self.under_frames = self.under_frames.saturating_add(1);
            if (self.under_frames as f64) < fps * RECOVER_HOLD_SECS {
                return None;
            }
            self.scale /= 2;
            self.under_frames = 0;
            Some(self.scale)
        } else {
            // 处在两个阈值之间（滞回区）：计数清零，不做任何决定。
            self.over_frames = 0;
            self.under_frames = 0;
            None
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// 30 fps 的帧预算（微秒）。
    const FRAME_30: f64 = 33_333.0;

    /// 持续编码 30 ms（预算 33 ms 的 90%），2 秒内必须降一档。
    #[test]
    fn sustained_overload_degrades_once() {
        let mut a = AutoScale::new(480, 8);
        let mut changes = Vec::new();
        // 3 秒 x 30 fps = 90 帧，足够跨过 2 秒的门槛。
        for _ in 0..90 {
            if let Some(s) = a.observe(30_000, FRAME_30, 1080) {
                changes.push(s);
            }
        }
        assert_eq!(changes.first().copied(), Some(2), "负载持续超标应当降一档");
    }

    /// 一次长帧不该触发降档：偶发 GC/调度抖动很常见。
    #[test]
    fn single_spike_does_not_degrade() {
        let mut a = AutoScale::new(480, 8);
        assert_eq!(a.observe(60_000, FRAME_30, 1080), None);
        for _ in 0..30 {
            assert_eq!(a.observe(3_000, FRAME_30, 1080), None);
        }
        assert_eq!(a.scale(), 1);
    }

    /// 降到 480 行以下就不再降：糊到看不清等于不可用。
    #[test]
    fn never_degrades_below_min_height() {
        let mut a = AutoScale::new(480, 8);
        // 1080 -> 540 可以（>= 480）。
        let mut got = Vec::new();
        for _ in 0..600 {
            if let Some(s) = a.observe(32_000, FRAME_30, 1080) {
                got.push(s);
            }
        }
        assert_eq!(got, vec![2], "1080 只允许降一档（540 行），再降就低于 480");
    }

    /// 负载恢复正常并持续 5 秒，才升回原生分辨率。
    #[test]
    fn recovers_after_sustained_headroom() {
        let mut a = AutoScale::new(480, 8);
        for _ in 0..120 {
            a.observe(32_000, FRAME_30, 1080);
        }
        assert_eq!(a.scale(), 2);
        let mut changes = Vec::new();
        for _ in 0..300 {
            if let Some(s) = a.observe(4_000, FRAME_30, 1080) {
                changes.push(s);
            }
        }
        assert_eq!(changes, vec![1], "负载降到 12% 并持续 5 秒后应恢复原生");
    }

    /// 高帧率场景下不能「降了又升、升了又降」：升档前必须估算升回去之后会不会更糟。
    #[test]
    fn does_not_oscillate_on_high_fps() {
        let mut a = AutoScale::new(480, 8);
        // 120 fps：帧预算只有 8333 us。1080p 一帧要 8 ms，占比 95% → 必然降档。
        const FRAME_120: f64 = 8_333.0;
        for _ in 0..600 {
            a.observe(7_900, FRAME_120, 1080);
        }
        assert_eq!(a.scale(), 2);
        // 降到 540p 后每帧 2 ms（占比 24%，看着很闲），但升回原生会变回 8 ms（占比 95%）。
        let mut changes = Vec::new();
        for _ in 0..600 {
            if let Some(s) = a.observe(2_000, FRAME_120, 1080) {
                changes.push(s);
            }
        }
        assert!(
            changes.is_empty(),
            "升回去立刻又超载，不该升档: {changes:?}"
        );
        assert_eq!(a.scale(), 2);
    }

    /// 处在滞回区（50%）时既不该降也不该升，计数必须清零。
    #[test]
    fn hysteresis_zone_keeps_state() {
        let mut a = AutoScale::new(480, 8);
        for _ in 0..300 {
            assert_eq!(a.observe(16_500, FRAME_30, 1080), None);
        }
        assert_eq!(a.scale(), 1);
    }

    /// 帧预算为 0（异常输入）时不能除零 panic。
    #[test]
    fn zero_frame_budget_is_ignored() {
        let mut a = AutoScale::new(480, 8);
        assert_eq!(a.observe(1_000, 0.0, 1080), None);
        assert_eq!(a.scale(), 1);
    }

    /// 重建失败回滚后，不能下一帧立刻又触发一次同样的降档（否则就是每秒重建一次编码器）。
    #[test]
    fn force_scale_rollback_does_not_retry_immediately() {
        let mut a = AutoScale::new(480, 8);
        let mut first = None;
        for _ in 0..90 {
            if let Some(s) = a.observe(30_000, FRAME_30, 1080) {
                first = Some(s);
                break;
            }
        }
        assert_eq!(first, Some(2));
        // 调用方重建失败：回滚到 1 倍，计数清零。
        a.force_scale(1);
        assert_eq!(a.scale(), 1);
        // 回滚后的第一帧还在滞回区上方，但计数刚清零，不该立刻再降。
        assert_eq!(a.observe(30_000, FRAME_30, 1080), None);
    }

    /// 回滚值必须被夹到合法范围，不能被外部传入的 0 或超大值带偏。
    #[test]
    fn force_scale_clamps_input() {
        let mut a = AutoScale::new(480, 2);
        a.force_scale(0);
        assert_eq!(a.scale(), 1);
        a.force_scale(99);
        assert_eq!(a.scale(), 2);
    }
}
