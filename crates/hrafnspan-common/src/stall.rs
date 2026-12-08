//! 出帧停滞检测：连续若干秒没有新帧就报告一次，恢复时再报告一次。
//! 采集后端（尤其 DXGI 桌面复制）可能既不报错也不出帧，此判定把「多少秒没出帧」变成明确告警；只做判定不打日志，级别与字段由调用方决定。

/// 一个统计周期（通常 1 秒）的观测结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StallEvent {
    /// 本周期没有需要记录的事情。
    None,
    /// 首次达到阈值：本次停滞已经持续 `after_secs` 秒。
    Stalled { after_secs: u64 },
    /// 停滞结束后的第一个出帧周期，`after_secs` 是刚刚过去的停滞时长。
    Resumed { after_secs: u64 },
}

/// 只有连续 `threshold_secs` 个周期都没有新帧才报告一次；阈值内的短暂停顿（静态画面跳帧、编码器预热）不算停滞。
#[derive(Debug)]
pub struct StallWatch {
    threshold_secs: u64,
    stalled_secs: u64,
    reported: bool,
}

impl StallWatch {
    /// `threshold_secs` 至少为 1：0 秒阈值会把每个空周期都当成停滞。
    pub fn new(threshold_secs: u64) -> Self {
        Self {
            threshold_secs: threshold_secs.max(1),
            stalled_secs: 0,
            reported: false,
        }
    }

    /// 推进一个周期：`frames` 是该周期内新增的帧数。
    pub fn observe(&mut self, frames: u64) -> StallEvent {
        if frames > 0 {
            let after_secs = self.stalled_secs;
            let recovered = self.reported;
            self.stalled_secs = 0;
            self.reported = false;
            return if recovered {
                StallEvent::Resumed { after_secs }
            } else {
                StallEvent::None
            };
        }
        self.stalled_secs = self.stalled_secs.saturating_add(1);
        if !self.reported && self.stalled_secs >= self.threshold_secs {
            self.reported = true;
            return StallEvent::Stalled {
                after_secs: self.stalled_secs,
            };
        }
        StallEvent::None
    }

    /// 当前已经连续多少个周期没有出帧。
    pub fn stalled_secs(&self) -> u64 {
        self.stalled_secs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_is_reported_once_after_threshold() {
        let mut watch = StallWatch::new(3);
        assert_eq!(watch.observe(0), StallEvent::None);
        assert_eq!(watch.observe(0), StallEvent::None);
        assert_eq!(watch.observe(0), StallEvent::Stalled { after_secs: 3 });
        // 继续不出帧也不再重复报告。
        assert_eq!(watch.observe(0), StallEvent::None);
        assert_eq!(watch.stalled_secs(), 4);
    }

    #[test]
    fn resume_reports_how_long_it_lasted() {
        let mut watch = StallWatch::new(2);
        watch.observe(0);
        watch.observe(0);
        assert_eq!(watch.observe(5), StallEvent::Resumed { after_secs: 2 });
        // 恢复之后再停顿，要重新计时、重新报告。
        assert_eq!(watch.observe(0), StallEvent::None);
        assert_eq!(watch.observe(0), StallEvent::Stalled { after_secs: 2 });
    }

    #[test]
    fn short_gaps_are_not_stalls() {
        let mut watch = StallWatch::new(5);
        assert_eq!(watch.observe(0), StallEvent::None);
        assert_eq!(watch.observe(3), StallEvent::None);
        assert_eq!(watch.stalled_secs(), 0);
        assert_eq!(watch.observe(0), StallEvent::None);
        assert_eq!(watch.stalled_secs(), 1);
    }

    #[test]
    fn zero_threshold_is_clamped_to_one() {
        let mut watch = StallWatch::new(0);
        assert_eq!(watch.observe(0), StallEvent::Stalled { after_secs: 1 });
    }
}
