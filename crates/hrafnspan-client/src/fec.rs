//! 前向纠错强度自适应：强度由接收侧（控制端）按实测丢包率决定，再经 SetFec 推给被控端。
//!
//! 校验片按比例白烧带宽（每 8 片补 1 片即 12.5%），干净链路无收益、固定比例又救不回突发丢包，所以强度跟随丢包率。

/// 分组策略：丢包率落在哪个区间就用多强的校验。
#[derive(Clone, Copy, Debug)]
pub struct FecPolicy {
    /// 低于这个丢包率就完全关闭（校验片纯浪费）。
    pub off_below: f64,
    /// 低于这个丢包率用 8 片一组（开销 12.5%）。
    pub mild_below: f64,
    /// 低于这个丢包率用 4 片一组（开销 25%）。
    pub strong_below: f64,
    /// 更强的一律用 2 片一组（开销 50%，抗连续丢包）。
    pub emergency_group: u8,
    /// 连续多少个干净窗口才允许降低强度（降太快会在「刚恢复又丢」的链路上反复抖）。
    pub clean_windows_before_relax: u32,
    /// 超过这个平均帧大小就算"大帧链路"。1080p 的 H.264 关键帧常在几十 KB 以上。
    pub big_frame_bytes: u64,
    /// 大帧链路上把实测丢包率放大多少倍再查表。
    pub big_frame_scale: f64,
}

impl Default for FecPolicy {
    fn default() -> Self {
        Self {
            // 0.5%：偶发一个包的噪声不值得为它多付 12.5% 带宽。
            off_below: 0.005,
            mild_below: 0.02,
            strong_below: 0.05,
            emergency_group: 2,
            clean_windows_before_relax: 3,
            big_frame_bytes: 48_000,
            big_frame_scale: 3.0,
        }
    }
}

impl FecPolicy {
    /// 按丢包率给出目标强度（0 = 关闭）。
    /// 大帧的等效丢包率：同样比例丢在 100 KB 关键帧上会整屏花，按帧大小放大以便更早加码。
    pub fn effective_loss(&self, loss: f64, avg_frame_bytes: u64) -> f64 {
        if avg_frame_bytes >= self.big_frame_bytes {
            (loss * self.big_frame_scale).min(1.0)
        } else {
            loss
        }
    }

    pub fn group_for(&self, loss: f64) -> u8 {
        if loss <= self.off_below {
            0
        } else if loss <= self.mild_below {
            8
        } else if loss <= self.strong_below {
            4
        } else {
            self.emergency_group
        }
    }
}

/// 把「几片一组」换算成可比的强度序：分组越小（校验片越多）越强，0 表示关闭。
/// 不能直接比数值——8 片一组比 4 片一组弱，但 8 > 4。
fn strength(group: u8) -> i32 {
    if group == 0 {
        0
    } else {
        // 分组上限 16（见 proto 的 MAX_FEC_GROUP），2 片一组最强。
        18 - group as i32
    }
}

/// 跟着丢包率调整 FEC 强度的状态机。
///
/// 输入是累计值（与 `BitrateController` 一致），内部控制算差分，调用方不必关心窗口边界。
pub struct FecController {
    policy: FecPolicy,
    current: u8,
    previous: u8,
    prev_gaps: u64,
    prev_decode_errors: u64,
    prev_recovered: u64,
    clean_windows: u32,
}

impl FecController {
    pub fn new(policy: FecPolicy) -> Self {
        Self {
            policy,
            // 开局先关：干净链路是常态，没必要一上来就付 12.5%。
            current: 0,
            previous: 0,
            prev_gaps: 0,
            prev_decode_errors: 0,
            prev_recovered: 0,
            clean_windows: 0,
        }
    }

    pub fn policy(&self) -> FecPolicy {
        self.policy
    }

    pub fn current_group(&self) -> u8 {
        self.current
    }

    /// 上一档强度，用于日志里写清"从哪变到哪"。
    pub fn previous_group(&self) -> u8 {
        self.previous
    }

    /// 喂一秒的累计统计，返回需要下发的新强度（无变化返回 None）。
    ///
    /// 丢包率分母用「收到 + 丢弃」；`recovered` 是这一秒 FEC 救回的分片数，虽不出现在 lost 里，也说明链路在丢包。
    pub fn update(
        &mut self,
        gaps: u64,
        decode_errors: u64,
        frames: u64,
        recovered: u64,
        avg_frame_bytes: u64,
    ) -> Option<u8> {
        let dg = gaps.saturating_sub(self.prev_gaps);
        let de = decode_errors.saturating_sub(self.prev_decode_errors);
        let dr = recovered.saturating_sub(self.prev_recovered);
        self.prev_gaps = gaps;
        self.prev_decode_errors = decode_errors;
        self.prev_recovered = recovered;

        // 解码失败与丢帧一样会花屏，一律计入"这一秒坏了多少"。
        let bad = dg.saturating_add(de);
        let total = frames.saturating_add(bad);
        if total == 0 {
            return None;
        }
        let loss = bad as f64 / total as f64;
        let loss = self.policy.effective_loss(loss, avg_frame_bytes);
        let target = self.policy.group_for(loss);

        if strength(target) > strength(self.current) {
            // 变差立刻加码：等几个窗口再反应，用户已经花屏好几秒了。
            self.previous = self.current;
            self.current = target;
            self.clean_windows = 0;
            return Some(target);
        }
        if strength(target) == strength(self.current) {
            self.clean_windows = 0;
            return None;
        }

        // 目标比现在弱：连续干净够久才降，避免在阈值附近来回抖；
        // 有丢包或 FEC 救回过分片都不算干净窗口，否则小幅抖动会靠攒窗口把强度降下去。
        if bad > 0 || dr > 0 {
            self.clean_windows = 0;
            return None;
        }
        self.clean_windows = self.clean_windows.saturating_add(1);
        if self.clean_windows >= self.policy.clean_windows_before_relax {
            self.previous = self.current;
            self.current = target;
            self.clean_windows = 0;
            return Some(target);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_link_keeps_fec_off() {
        let mut c = FecController::new(FecPolicy::default());
        assert_eq!(c.update(0, 0, 60, 0, 12_000), None);
        assert_eq!(c.update(0, 0, 120, 0, 12_000), None);
        assert_eq!(c.current_group(), 0);
    }

    #[test]
    fn mild_loss_turns_on_group_eight() {
        let mut c = FecController::new(FecPolicy::default());
        // 60 帧里坏 1 帧 = 1.6%，落在「轻微」区间（0.5% ~ 2%）。
        assert_eq!(c.update(1, 0, 60, 0, 12_000), Some(8));
        assert_eq!(c.current_group(), 8);
    }

    #[test]
    fn heavier_loss_escalates_immediately() {
        let mut c = FecController::new(FecPolicy::default());
        // 2/62 = 3.2%：越过 2%，用 4 片一组。
        assert_eq!(c.update(2, 0, 60, 0, 12_000), Some(4));
        // 3/63 = 4.8%，还在 5% 以下，不升级。
        assert_eq!(c.update(5, 0, 60, 0, 12_000), None);
        // 10/70 = 14%，直接上最抗连续丢包的 2 片一组。
        assert_eq!(c.update(15, 0, 60, 0, 12_000), Some(2));
    }

    #[test]
    fn decode_errors_count_as_loss() {
        let mut c = FecController::new(FecPolicy::default());
        // 链路没丢帧，但解码失败 2 次同样会花屏，不能当成干净窗口。
        assert_eq!(c.update(0, 2, 60, 0, 12_000), Some(4));
    }

    #[test]
    fn relaxation_waits_for_clean_windows() {
        let mut c = FecController::new(FecPolicy::default());
        assert_eq!(c.update(10, 0, 60, 0, 12_000), Some(2));
        // 之后三秒干净：前两秒保持不变，第三秒才降回关闭。
        assert_eq!(c.update(10, 0, 60, 0, 12_000), None);
        assert_eq!(c.update(10, 0, 60, 0, 12_000), None);
        assert_eq!(c.update(10, 0, 60, 0, 12_000), Some(0));
        assert_eq!(c.current_group(), 0);
    }

    #[test]
    fn new_loss_resets_relax_counter() {
        let mut c = FecController::new(FecPolicy::default());
        assert_eq!(c.update(2, 0, 60, 0, 12_000), Some(4));
        assert_eq!(c.update(2, 0, 60, 0, 12_000), None); // 干净 1
                                                         // 又来一次丢包（1/61 = 1.6%）：目标变弱，但这一秒不干净，计数必须清零。
        assert_eq!(c.update(3, 0, 60, 0, 12_000), None);
        assert_eq!(c.update(3, 0, 60, 0, 12_000), None); // 干净 1
        assert_eq!(c.update(3, 0, 60, 0, 12_000), None); // 干净 2
        assert_eq!(c.update(3, 0, 60, 0, 12_000), Some(0)); // 干净 3 才降
    }

    #[test]
    fn zero_traffic_window_is_ignored() {
        let mut c = FecController::new(FecPolicy::default());
        // 静止画面会连续多秒没有帧：此时不该把「没数据」当成「没丢包」而降低强度。
        assert_eq!(c.update(5, 0, 0, 0, 12_000), Some(2));
        let before = c.current_group();
        assert_eq!(c.update(5, 0, 0, 0, 12_000), None);
        assert_eq!(c.current_group(), before);
    }

    #[test]
    fn recovered_fragments_keep_the_strength_up() {
        let mut c = FecController::new(FecPolicy::default());
        // 先制造一次真丢帧，把强度抬起来。
        assert_eq!(c.update(1, 0, 60, 0, 12_000), Some(8));
        // 每秒都有分片被 FEC 救回：帧数一个不少，但链路仍在丢包，这种窗口不能算干净。
        // recovered 是累计值，每秒都要涨：涨 12 表示这一秒救回 12 片。
        for i in 1..=5u64 {
            assert_eq!(c.update(1, 0, 60, i * 12, 12_000), None);
            assert_eq!(c.current_group(), 8);
        }
        // 救回数不再增长之后才开始攒干净窗口：三个窗口才降。
        assert_eq!(c.update(1, 0, 60, 60, 12_000), None);
        assert_eq!(c.update(1, 0, 60, 60, 12_000), None);
        assert_eq!(c.update(1, 0, 60, 60, 12_000), Some(0));
    }

    #[test]
    fn weaker_group_never_counts_as_escalation() {
        // 8 片一组比 4 片一组弱。按数值比较会把它判成升级，强度就再也降不下来。
        assert!(strength(4) > strength(8));
        assert!(strength(2) > strength(4));
        assert!(strength(8) > strength(0));
    }

    #[test]
    fn large_frames_escalate_earlier() {
        // 同样的 0.33% 丢包：小帧链路判干净，大帧链路必须加码。
        let mut small = FecController::new(FecPolicy::default());
        assert_eq!(small.update(1, 0, 300, 0, 3_000), None);

        let mut large = FecController::new(FecPolicy::default());
        assert_eq!(large.update(1, 0, 300, 0, 120_000), Some(8));
    }

    #[test]
    fn frame_size_scaling_is_capped() {
        // 放大后不能超过 1.0：否则极端组合会算出 > 100% 的"等效丢包率"，
        // 虽然查表结果一样，但日志里会出现荒谬的数字。
        let policy = FecPolicy::default();
        assert!((policy.effective_loss(0.9, 200_000) - 1.0).abs() < f64::EPSILON);
        assert!((policy.effective_loss(0.01, 10_000) - 0.01).abs() < f64::EPSILON);
    }
}
