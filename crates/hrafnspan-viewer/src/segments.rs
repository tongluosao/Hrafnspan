//! 六段性能计时里控制端自己那两段：共享内存拷贝与「呈现净耗时」。
//!
//! `sharemem`：把整帧写进共享内存的那一次 memcpy（4K 一帧 33 MB，毫秒级）；`present`：present_total − sharemem。
//! 采集与编码两段发生在被控端，只能读每秒上报的均值（AgentStats.capture_us_avg / encode_us_avg），没有分位。
//! 端到端仍以 net + decode + present_total 为准（同一时钟下的观测）。

use hrafnspan_client::Spread;

/// 每段保留的样本上限。和 client 里的 LATENCY_CAP 一致：30 fps 约两分钟。
const CAP: usize = 4096;

/// 一段耗时的样本窗口（环形淘汰，分位按最近秩法）。
#[derive(Debug, Default)]
pub struct Window {
    samples: Vec<u32>,
    last_us: u64,
}

impl Window {
    pub fn push(&mut self, us: u64) {
        #[allow(clippy::cast_possible_truncation)]
        let v = us.min(u64::from(u32::MAX)) as u32;
        if self.samples.len() >= CAP {
            self.samples.remove(0);
        }
        self.samples.push(v);
        self.last_us = us;
    }

    pub fn spread(&self) -> Spread {
        if self.samples.is_empty() {
            return Spread::default();
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let n = sorted.len();
        let at = |p: f64| -> u64 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rank = ((p * n as f64).ceil() as usize).clamp(1, n);
            u64::from(sorted[rank - 1])
        };
        Spread {
            p50_us: at(0.50),
            p95_us: at(0.95),
            max_us: u64::from(sorted[n - 1]),
            last_us: self.last_us,
            samples: n as u64,
        }
    }
}

/// 被控端上报的采集/编码耗时。只有每秒均值，没有逐帧样本，所以只留均值与峰值。
#[derive(Debug, Default, Clone, Copy)]
pub struct AgentSide {
    /// 最近一次上报的单帧采集均值（微秒）。
    pub capture_us: u64,
    /// 最近一次上报的单帧编码均值（微秒）。
    pub encode_us: u64,
    pub capture_max_us: u64,
    pub encode_max_us: u64,
    /// 收到过几次上报（0 表示被控端没报，界面显示 "—"）。
    pub reports: u64,
    capture_sum_us: u128,
    encode_sum_us: u128,
}

impl AgentSide {
    pub fn on_stats(&mut self, capture_us: u32, encode_us: u32) {
        self.reports = self.reports.saturating_add(1);
        self.capture_us = u64::from(capture_us);
        self.encode_us = u64::from(encode_us);
        self.capture_sum_us += u128::from(capture_us);
        self.encode_sum_us += u128::from(encode_us);
        self.capture_max_us = self.capture_max_us.max(u64::from(capture_us));
        self.encode_max_us = self.encode_max_us.max(u64::from(encode_us));
    }

    pub fn capture_avg_us(&self) -> u64 {
        self.capture_sum_us
            .checked_div(u128::from(self.reports))
            .map_or(0, |v| v as u64)
    }

    pub fn encode_avg_us(&self) -> u64 {
        self.encode_sum_us
            .checked_div(u128::from(self.reports))
            .map_or(0, |v| v as u64)
    }
}

/// 六段里的控制端两段 + 被控端两段的均值。
#[derive(Debug, Default)]
pub struct Segments {
    pub sharemem: Window,
    /// 呈现净耗时：present_total − sharemem。
    pub present: Window,
    /// 解码完成 → 发布完成（含拷贝）。和 client 的 present 段同口径，便于对账。
    pub present_total: Window,
    pub agent: AgentSide,
}

impl Segments {
    /// 每次会话开始清零：统计只描述"这一段连接"，重连不把上一段的样本混进来。
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// 一次共享内存发布完成。
    pub fn on_publish(&mut self, copy_us: u64) {
        self.sharemem.push(copy_us);
    }

    /// 一帧呈现完成。`present_total_us` 由 client 给出（decode_done → 现在）。
    pub fn on_presented(&mut self, present_total_us: u64, sharemem_us: u64) {
        let net = present_total_us.saturating_sub(sharemem_us);
        self.present_total.push(present_total_us);
        self.present.push(net);
    }

    pub fn on_agent_stats(&mut self, capture_us: u32, encode_us: u32) {
        self.agent.on_stats(capture_us, encode_us);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_nearest_rank() {
        let mut w = Window::default();
        for v in 1..=100u64 {
            w.push(v);
        }
        let s = w.spread();
        assert_eq!(s.p50_us, 50);
        assert_eq!(s.p95_us, 95);
        assert_eq!(s.max_us, 100);
        assert_eq!(s.last_us, 100);
        assert_eq!(s.samples, 100);
    }

    #[test]
    fn empty_window_is_all_zero() {
        assert_eq!(Window::default().spread(), Spread::default());
    }

    /// 拷贝段从呈现里扣掉：两者相加必须还原 client 的 present 段。
    #[test]
    fn present_is_split_out_of_publish() {
        let mut s = Segments::default();
        s.on_publish(4_000);
        s.on_presented(4_500, 4_000);
        assert_eq!(s.sharemem.spread().last_us, 4_000);
        assert_eq!(s.present.spread().last_us, 500);
        assert_eq!(s.present_total.spread().last_us, 4_500);
    }

    /// 拷贝比呈现还长（时钟抖动/统计错位）时不能借位成一个巨大的数。
    #[test]
    fn present_never_underflows() {
        let mut s = Segments::default();
        s.on_publish(5_000);
        s.on_presented(4_000, 5_000);
        assert_eq!(s.present.spread().last_us, 0);
    }

    #[test]
    fn agent_averages_skip_nothing() {
        let mut a = AgentSide::default();
        a.on_stats(2_000, 10_000);
        a.on_stats(4_000, 20_000);
        assert_eq!(a.capture_avg_us(), 3_000);
        assert_eq!(a.encode_avg_us(), 15_000);
        assert_eq!(a.encode_max_us, 20_000);
        assert_eq!(a.reports, 2);
    }
}
