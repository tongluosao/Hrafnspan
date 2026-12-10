//! 控制端统计：只累加不解释，读取时再算派生值。
//!
//! 端到端延迟流水线：capture_ts（被控端编码完成）→ 到达 → 解码完成 → 呈现完成。
//! 只有「到达」需要帧头的 capture_ts，故需两端时钟偏移估计（见 ClockCalibration）。

use std::time::{Duration, Instant};

/// 每段保留的样本上限。4096 个 u32 是 16 KiB，30 fps 下约两分钟；
/// 比这更长的历史对"当前这条路怎么样"没有意义，但足够算稳定的 p50/p95。
const LATENCY_CAP: usize = 4096;

/// 接收侧积压告警阈值：从 capture_ts 到到达已经花了这么久，
/// 说明帧在链路/内核缓冲里排了队，端到端延迟只会继续累积。
const BACKLOG_WARN_US: u64 = 150_000;

/// 会话建立后的启动窗口（微秒）：期间丢的帧归因于缓冲/解码器初始化。
///
/// 用它把 gaps 拆成启动溢出与稳态丢包两类，处置完全不同（调缓冲 vs 看链路或解码能力）。
pub const STARTUP_WINDOW_US: u64 = 3_000_000;

/// 两条积压告警的最小间隔：一次卡顿会连着来几百帧，不能每帧一条日志。
const BACKLOG_WARN_INTERVAL: Duration = Duration::from_secs(3);

/// 偏移收敛前至少要看这么多帧：太少的话第一帧的排队时间会被当成偏移，
/// 之后所有"积压"都会被算小一个固定值。
const CLOCK_MIN_SAMPLES: u64 = 8;

/// 一组延迟值的统计：p50 / p95 / 最大值 / 最近一次 / 样本数。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spread {
    pub p50_us: u64,
    pub p95_us: u64,
    pub max_us: u64,
    /// 最近一次样本。累计分位看不出"刚才这一下"，它看得出。
    pub last_us: u64,
    pub samples: u64,
}

impl Spread {
    /// 从样本算分位。先复制再排序：样本要保留插入顺序，
    /// 否则环形淘汰会变成"永远丢最小值"，分位会一路虚高。
    fn from_samples(samples: &[u32], last_us: u64) -> Self {
        if samples.is_empty() {
            return Self {
                last_us,
                ..Self::default()
            };
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        // 最近秩法：p 分位取第 ceil(p*n) 个（1 起）。
        let at = |p: f64| -> u64 {
            #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
            let rank = ((p * n as f64).ceil() as usize).clamp(1, n);
            u64::from(sorted[rank - 1])
        };
        Self {
            p50_us: at(0.50),
            p95_us: at(0.95),
            max_us: u64::from(sorted[n - 1]),
            last_us,
            samples: n as u64,
        }
    }
}

/// 一段延迟的样本序列（上限 LATENCY_CAP，超出丢最老的）。
#[derive(Debug, Default)]
struct Series {
    samples: Vec<u32>,
    last: u64,
}

impl Series {
    fn push(&mut self, us: u64) {
        // 微秒数超过 u32 就是 71 分钟，那不是延迟而是"会话卡死了"，截顶即可。
        #[allow(clippy::cast_possible_truncation)]
        let v = us.min(u64::from(u32::MAX)) as u32;
        if self.samples.len() >= LATENCY_CAP {
            // 只丢一个：memmove 16 KiB，一帧一次，代价可以忽略。
            self.samples.remove(0);
        }
        self.samples.push(v);
        self.last = us;
    }

    fn spread(&self) -> Spread {
        Spread::from_samples(&self.samples, self.last)
    }
}

/// 帧最后交到了哪里。两条呈现路径的"解码完成 → 呈现"完全不是一个量级，
/// 必须分开统计，否则混在一起的 p95 既不像窗口也不像共享内存。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PresentSink {
    /// 控制端自己开窗口画（GDI 双缓冲）。
    Window,
    /// 发布到共享内存，由外壳（Qt/QML）上屏。
    ShellIpc,
    /// 没有呈现路径：只收不显示（自动化、录制、诊断）。交付点按解码完成算。
    None,
}

impl PresentSink {
    pub fn name(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::ShellIpc => "ipc",
            Self::None => "none",
        }
    }
}

/// 端到端分段的一次快照（全部微秒）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LatencySnapshot {
    /// capture_ts → 到达：链路上的传输 + 内核缓冲里的排队。
    ///
    /// 只有两端同一台机器（回环）时才是真实数字；跨机时给的是按最小延迟对齐后的参考值。
    pub net: Spread,
    /// 到达 → 解码完成。
    pub decode: Spread,
    pub present_window: Spread,
    pub present_ipc: Spread,
    pub present_none: Spread,
    pub e2e_window: Spread,
    pub e2e_ipc: Spread,
    pub e2e_none: Spread,
    /// capture_ts → 本机会话时钟的偏移（微秒，已按最小延迟对齐）。
    pub clock_offset_us: i64,
    /// 两端是否同一台机器。
    pub same_host: bool,
}

/// 分段延迟的全部样本与换算状态。
#[derive(Debug, Default)]
pub struct LatencyWindows {
    net: Series,
    decode: Series,
    present_window: Series,
    present_ipc: Series,
    present_none: Series,
    e2e_window: Series,
    e2e_ipc: Series,
    e2e_none: Series,
    clock: ClockCalibration,
    same_host: bool,
    /// 当前这一帧的「网络 + 排队」段与「到达 → 解码」段。
    ///
    /// 端到端 = 这两段 + 呈现段，不必再用 capture_ts 换一次算（换算是整数微秒加减，多换多错）。
    last_net_us: u64,
    last_decode_us: u64,
}

impl LatencyWindows {
    /// 标记两端是否同一台机器（只有回环才是同一个时钟源）。
    pub fn set_same_host(&mut self, same: bool) {
        self.same_host = same;
    }

    /// 一帧到达：更新时钟偏移估计，并记下 capture_ts → 到达这一段。
    ///
    /// 返回这一帧的「积压」（微秒），供调用方判断要不要告警；0 表示还校不准。
    pub fn on_arrival(&mut self, capture_ts_us: u64, arrival_us: u64) -> u64 {
        let net_us = match self.clock.observe(capture_ts_us, arrival_us) {
            Some(us) => us,
            // 偏移还没收敛：这一帧不进 net 段，也不报积压。
            None => {
                self.last_net_us = 0;
                return 0;
            }
        };
        self.net.push(net_us);
        self.last_net_us = net_us;
        net_us
    }

    pub fn on_decode(&mut self, arrival_us: u64, decode_done_us: u64) {
        let decode_us = decode_done_us.saturating_sub(arrival_us);
        self.decode.push(decode_us);
        self.last_decode_us = decode_us;
    }

    /// 一帧呈现完成：decode_done_us 由调用方给出（它才知道这一帧是哪一帧解码出来的）。
    pub fn on_presented(&mut self, sink: PresentSink, decode_done_us: u64, now_us: u64) {
        let present_us = now_us.saturating_sub(decode_done_us);
        // 三段相加就是用户感受到的那一段：capture_ts → 到达 → 解码完成 → 呈现完成。
        let e2e_us = self
            .last_net_us
            .saturating_add(self.last_decode_us)
            .saturating_add(present_us);
        let (present, e2e) = match sink {
            PresentSink::Window => (&mut self.present_window, &mut self.e2e_window),
            PresentSink::ShellIpc => (&mut self.present_ipc, &mut self.e2e_ipc),
            PresentSink::None => (&mut self.present_none, &mut self.e2e_none),
        };
        present.push(present_us);
        e2e.push(e2e_us);
    }

    pub fn snapshot(&self) -> LatencySnapshot {
        LatencySnapshot {
            net: self.net.spread(),
            decode: self.decode.spread(),
            present_window: self.present_window.spread(),
            present_ipc: self.present_ipc.spread(),
            present_none: self.present_none.spread(),
            e2e_window: self.e2e_window.spread(),
            e2e_ipc: self.e2e_ipc.spread(),
            e2e_none: self.e2e_none.spread(),
            clock_offset_us: self.clock.offset_us(),
            same_host: self.same_host,
        }
    }
}

/// 两端时钟的偏移估计：取样本里的**最小值**——最小延迟那一帧几乎没排队，其差值最接近真实偏移（同 NTP 取最短路径）。
/// 回环下的误差就是链路最小单向时延，几十到几百微秒。
#[derive(Debug, Default)]
struct ClockCalibration {
    /// capture_ts → 本机会话时钟的偏移（本机 − 被控端）。
    offset_us: Option<i64>,
    /// 已经观测过的帧数。
    observed: u64,
}

impl ClockCalibration {
    /// 观测一帧，返回它相对最小偏移的延迟（即"这一帧排了多久"）。
    ///
    /// None 表示偏移还没收敛，这一段先不发布。
    fn observe(&mut self, capture_ts_us: u64, arrival_us: u64) -> Option<u64> {
        #[allow(clippy::cast_possible_wrap)]
        let diff = arrival_us as i64 - capture_ts_us as i64;
        self.observed = self.observed.saturating_add(1);
        self.offset_us = Some(match self.offset_us {
            Some(prev) if prev <= diff => prev,
            _ => diff,
        });
        if self.observed < CLOCK_MIN_SAMPLES {
            return None;
        }
        let offset = self.offset_us?;
        // 取最小值之后 diff 不会再小于 offset；这里保留 saturating，
        // 免得将来改成滑动窗口时冒出一个巨大的负值。
        Some((diff.saturating_sub(offset)).max(0) as u64)
    }

    fn offset_us(&self) -> i64 {
        self.offset_us.unwrap_or(0)
    }
}

/// 把一次 Ping/Pong 的原始耗时拆成「链路往返」与「本地处理占用」。
///
/// Pong 与视频走同一条有序字节流，收帧循环里同步解码会把 Pong 拖住，原始耗时可达数百 ms。
/// 本地占用取解码+呈现累计耗时之差，扣掉后至少 1 微秒（0 在这个项目里表示「还没测到」）。
pub(crate) fn split_rtt(local_us: u64, raw_us: u64) -> (u64, u64) {
    let rtt = raw_us.saturating_sub(local_us).max(1);
    (rtt, raw_us.saturating_sub(rtt))
}

/// 累计计数器。
#[derive(Debug)]
pub struct ClientStats {
    frames: u64,
    decoded: u64,
    decode_errors: u64,
    bytes: u64,
    gaps: u64,
    /// 启动窗口内丢的帧：PERF §7.7 那 10 帧就属于这一类（会话头 2 秒）。
    gaps_startup: u64,
    /// 启动窗口之后丢的帧：才是真正需要看链路/解码性能的部分。
    gaps_steady: u64,
    last_frame_id: Option<u32>,
    last_frame_timing: Option<(u32, u64, u64)>,
    jitter_us: f64,
    started: Instant,
    window_start: Instant,
    window_frames: u64,
    window_bytes: u64,
    /// 靠 FEC 校验片从丢包中救回来的分片数（累计）。
    fec_recovered: u64,
    /// 最近一次 Ping/Pong 往返（微秒，已扣除本地处理占用）。None 表示还没测到。
    rtt_us: Option<u64>,
    /// 同一次的原始耗时（发出 → 读到回应，含本地处理占用）。
    rtt_raw_us: Option<u64>,
    /// 同一次里花在本地解码/呈现上的时间。
    rtt_local_us: Option<u64>,
    /// 同一次里 write_all 的耗时（发送缓冲满时会很长，属于本地排队）。
    rtt_tx_wait_us: Option<u64>,
    /// 收到的光标位置更新条数（诊断：0 说明被控端没同步光标）。
    cursor_updates: u64,
    /// 解码耗时累加（微秒）与样本数：用平均值判断"到底是不是硬解在干活"。
    ///
    /// 4K 软解码一帧要十几毫秒，硬解一般 1–4 ms；这个数字比任何猜测都可靠。
    decode_sum_us: u64,
    decode_n: u64,
    /// 端到端分段样本。
    latency: LatencyWindows,
    /// 当前这一帧的观测点：到达、解码完成。呈现完成由上层回填。
    pipeline: Option<Pipeline>,
    /// 上次积压告警时刻（限频用）。
    last_backlog_warn: Option<Instant>,
    /// 累计的积压告警条数，会话结束时汇总。
    backlog_warnings: u64,
    /// 因关键帧重排而被丢弃的已排队帧数（累计）：到了但没轮到解码就被更新的关键帧取代。
    ///
    /// 与 gaps 不同：gaps 是「没等到」，这是「等到了但没来得及用」。
    reorder_dropped: u64,
    /// 本窗口内观测到的最大接收积压（微秒）：capture_ts → 到达。
    ///
    /// 与 RTT 的区别：RTT 会被本端解码速度污染（Pong 排在解码后面），它只描述帧在路上排了多久。
    window_backlog_max_us: u64,
    /// 本地处理占用的累计（微秒）：解码、呈现、写发送缓冲时被阻塞的时间。
    ///
    /// Ping 的原始往返减去它才是链路部分——有序字节流上拿不到到达时刻，这是唯一可靠办法。
    busy_us: u64,
}

/// 正在流水线里的那一帧的观测点（本机会话时钟，微秒）。
#[derive(Clone, Copy, Debug)]
struct Pipeline {
    arrival_us: u64,
    decode_done_us: u64,
}

/// Per-frame timing carried through the asynchronous display queue.
#[derive(Debug)]
pub struct PresentationToken {
    net_us: u64,
    decode_us: u64,
    before_queue_us: u64,
}

/// 供上层展示的快照。
#[derive(Clone, Copy, Debug, Default)]
pub struct StatsSnapshot {
    pub stream_settings: Option<hrafnspan_proto::StreamSettings>,
    pub frames: u64,
    pub decoded: u64,
    pub decode_errors: u64,
    pub bytes: u64,
    /// 累计缺失帧数（按帧号跳变推断）。
    pub gaps: u64,
    /// 其中发生在会话启动窗口内的缺帧（缓冲/解码器初始化问题）。
    pub gaps_startup: u64,
    /// 其中发生在启动窗口之后的缺帧（链路丢包或解码跟不上）。
    pub gaps_steady: u64,
    /// 平均每帧字节数。
    pub avg_frame_bytes: u64,
    /// 自窗口起点以来的瞬时帧率。
    pub window_fps: f64,
    /// 自窗口起点以来的瞬时码率（Mbps）。
    pub window_mbps: f64,
    /// 帧间隔相对目标间隔的平均绝对偏差（微秒）。
    pub jitter_us: u64,
    pub elapsed_secs: f64,
    /// 靠 FEC 校验片救回来的分片数。大于 0 说明纠错真的在工作。
    pub fec_recovered: u64,
    /// 最近一次 Ping/Pong 往返（微秒，只含链路部分）。0 表示还没测到。
    pub rtt_us: u64,
    /// 同一次的原始耗时（含本地处理占用）。与 rtt_us 差得越大，
    /// 说明"晚读到 pong"的原因是本机在解码，而不是链路慢。
    pub rtt_raw_us: u64,
    /// 同一次里花在本地处理上的时间。
    pub rtt_local_us: u64,
    /// 同一次里 write_all 的耗时。
    pub rtt_tx_wait_us: u64,
    /// 收到的光标位置更新条数。
    pub cursor_updates: u64,
    /// 每帧解码耗时的平均值（微秒）。0 表示还没有样本。
    pub decode_us: u64,
    /// 因关键帧重排被丢弃的已排队帧数（累计）。
    pub reorder_dropped: u64,
    /// 本窗口内观测到的最大接收积压（微秒）。0 表示这个窗口没有可用样本（还没校准或没收到帧）；它喂给码率决策，替代被污染的 RTT。
    pub rx_backlog_us: u64,
    /// 端到端分段统计。
    pub latency: LatencySnapshot,
}

impl ClientStats {
    pub fn new() -> Self {
        let now = Instant::now();
        Self {
            frames: 0,
            decoded: 0,
            decode_errors: 0,
            bytes: 0,
            gaps: 0,
            gaps_startup: 0,
            gaps_steady: 0,
            last_frame_id: None,
            last_frame_timing: None,
            jitter_us: 0.0,
            started: now,
            window_start: now,
            window_frames: 0,
            window_bytes: 0,
            fec_recovered: 0,
            rtt_us: None,
            rtt_raw_us: None,
            rtt_local_us: None,
            rtt_tx_wait_us: None,
            cursor_updates: 0,
            decode_sum_us: 0,
            decode_n: 0,
            latency: LatencyWindows::default(),
            pipeline: None,
            last_backlog_warn: None,
            backlog_warnings: 0,
            reorder_dropped: 0,
            window_backlog_max_us: 0,
            busy_us: 0,
        }
    }

    /// 本机会话时钟（微秒）。所有分段计时都用它，绝不用墙上时间。
    pub fn now_us(&self) -> u64 {
        self.started.elapsed().as_micros() as u64
    }

    /// 标记两端是否同一台机器。
    pub fn set_same_host(&mut self, same: bool) {
        self.latency.set_same_host(same);
    }

    /// 两端是否同一台机器（决定延迟数字能不能当真）。
    pub fn same_host(&self) -> bool {
        self.latency.same_host
    }

    /// 记录一条光标位置更新。
    pub fn on_cursor_update(&mut self) {
        self.cursor_updates += 1;
    }

    /// 记录一次 Ping/Pong 往返。
    ///
    /// 不做平滑：码率决策需要的是"现在这条路怎么样"，EWMA 会把突发拥塞抹平，
    /// 等到它反映出来时 bufferbloat 已经持续好几秒了。
    /// 是否已经测到过一次往返时延（测到之前界面上显示「—」，Ping 会加密采样）。
    pub fn has_rtt(&self) -> bool {
        self.rtt_us.is_some()
    }

    pub(crate) fn latest_rtt_us(&self) -> u64 {
        self.rtt_us.unwrap_or(0)
    }

    pub fn on_rtt(&mut self, rtt_us: u64) {
        self.rtt_us = Some(rtt_us);
    }

    /// 记账：本机又忙了 us 微秒（解码、呈现，或写发送缓冲被阻塞）。
    pub fn note_busy(&mut self, us: u64) {
        self.busy_us = self.busy_us.saturating_add(us);
    }

    /// 当前本地占用累计值。发 Ping 时取快照，回应到了再取差值。
    pub fn busy_us(&self) -> u64 {
        self.busy_us
    }

    /// 自某个快照以来本机忙了多久（微秒）。
    pub fn busy_since(&self, snapshot_us: u64) -> u64 {
        self.busy_us.saturating_sub(snapshot_us)
    }

    /// 记录一次完整的 Ping/Pong 观测（链路往返 + 本地占用 + 发送等待）。
    pub fn on_rtt_measured(&mut self, rtt_us: u64, raw_us: u64, local_us: u64, tx_wait_us: u64) {
        self.rtt_us = Some(rtt_us);
        self.rtt_raw_us = Some(raw_us);
        self.rtt_local_us = Some(local_us);
        self.rtt_tx_wait_us = Some(tx_wait_us);
    }

    /// 同步重组器里「靠校验片救回来」的分片计数（用同步而非累加：重组器自己就是权威计数）。
    pub fn set_fec_recovered(&mut self, n: u64) {
        self.fec_recovered = n;
    }

    /// 记录一帧到达（含乱序到达），只累加体量与时延。
    ///
    /// 缺口不在这里算：控制端会重排与补发，晚到不等于丢；判丢在排序环节，由 on_lost 记账。
    /// 返回整帧到达的时刻（本机会话时钟，微秒），调用方须存进待解码队列，否则「到达 → 解码」只能瞎猜。
    pub fn on_frame_arrival(&mut self, frame_id: u32, bytes: usize, capture_ts_us: u64) -> u64 {
        self.frames += 1;
        self.bytes += bytes as u64;
        self.window_frames += 1;
        self.window_bytes += bytes as u64;

        // 只推进不回退：乱序帧不能把"见过的最大帧号"打回去。
        self.last_frame_id = Some(match self.last_frame_id {
            Some(prev) if prev > frame_id => prev,
            _ => frame_id,
        });

        let arrival_us = self.now_us();
        if capture_ts_us != 0
            && self.last_frame_timing.is_none_or(|(prev, sent, _)| {
                frame_id.wrapping_sub(prev) < (1 << 31) && frame_id != prev && capture_ts_us > sent
            })
        {
            if let Some((_, sent, arrived)) = self.last_frame_timing {
                // Remove sender cadence, including intentional static-frame skips.
                let variation = (arrival_us - arrived).abs_diff(capture_ts_us - sent);
                self.jitter_us += (variation as f64 - self.jitter_us) / 16.0;
            }
            self.last_frame_timing = Some((frame_id, capture_ts_us, arrival_us));
        }
        let backlog_us = self.latency.on_arrival(capture_ts_us, arrival_us);
        self.window_backlog_max_us = self.window_backlog_max_us.max(backlog_us);
        self.note_backlog(backlog_us);
        arrival_us
    }

    pub(crate) fn reset_frame_timing(&mut self) {
        self.last_frame_timing = None;
        self.jitter_us = 0.0;
    }

    /// 积压告警：延迟开始累积时把它记在日志里，而不是等用户说"卡"。
    pub fn last_video_backlog_us(&self) -> u64 {
        self.latency.last_net_us
    }

    fn note_backlog(&mut self, backlog_us: u64) {
        if backlog_us < BACKLOG_WARN_US {
            return;
        }
        let now = Instant::now();
        if let Some(last) = self.last_backlog_warn {
            if now.duration_since(last) < BACKLOG_WARN_INTERVAL {
                return;
            }
        }
        self.last_backlog_warn = Some(now);
        self.backlog_warnings = self.backlog_warnings.saturating_add(1);
        tracing::warn!(
            event = "rx_backlog",
            backlog_us,
            same_host = self.latency.same_host,
            "接收侧积压：帧从建立到现在已经过去这么久，解码/呈现跟不上，端到端延迟会持续累积"
        );
    }

    /// 记录这一帧"到达 → 解码完成"这一段（解码完成时刻取当前时刻）。
    pub fn on_frame_decoded(&mut self, arrival_us: u64) {
        let decode_done_us = self.now_us();
        self.latency.on_decode(arrival_us, decode_done_us);
        self.pipeline = Some(Pipeline {
            arrival_us,
            decode_done_us,
        });
    }

    pub fn take_presentation(&mut self) -> Option<PresentationToken> {
        let pipeline = self.pipeline.take()?;
        Some(PresentationToken {
            net_us: self.latency.last_net_us,
            decode_us: self.latency.last_decode_us,
            before_queue_us: self.now_us().saturating_sub(pipeline.decode_done_us),
        })
    }
    pub fn finish_presentation(&mut self, token: PresentationToken, elapsed_us: u64) -> u64 {
        let present_us = token.before_queue_us.saturating_add(elapsed_us);
        self.latency.present_ipc.push(present_us);
        self.latency.e2e_ipc.push(
            token
                .net_us
                .saturating_add(token.decode_us)
                .saturating_add(present_us),
        );
        present_us
    }

    /// 呈现完成：由上层在真正把帧交给屏幕（或发布到共享内存）之后调用。
    ///
    /// 返回（解码完成 → 呈现, 到达 → 呈现）微秒；没有待回填的帧时返回 None。
    pub fn on_frame_presented(&mut self, sink: PresentSink) -> Option<(u64, u64)> {
        let p = self.pipeline.take()?;
        let now = self.now_us();
        self.latency.on_presented(sink, p.decode_done_us, now);
        // 呈现期间同样读不到 Pong，计入本地占用。
        self.note_busy(now.saturating_sub(p.decode_done_us));
        let present = now.saturating_sub(p.decode_done_us);
        let since_arrival = now.saturating_sub(p.arrival_us);
        Some((present, since_arrival))
    }

    /// 记账：n 帧最终没等到（排序环节跳过）——只有走过「等一会儿还没来」的帧才算丢，与用户观感一致。
    pub fn on_lost(&mut self, n: u64) {
        self.on_lost_at(n, self.now_us());
    }

    /// 同 [`ClientStats::on_lost`]，但由调用方给出会话时钟（微秒）。
    ///
    /// 抽出来是为了让单测能直接喂时间点，不必真的等过启动窗口。
    fn on_lost_at(&mut self, n: u64, at_us: u64) {
        self.gaps += n;
        if at_us < STARTUP_WINDOW_US {
            self.gaps_startup += n;
        } else {
            self.gaps_steady += n;
        }
        // 每丢一段就留一条带归因的记录：事后只看总数分不清"启动溢出"
        // 与"稳态丢包"，而这两种情况该调的东西完全不同。
        tracing::warn!(
            event = "rx_gap",
            lost = n,
            total = self.gaps,
            startup = self.gaps_startup,
            steady = self.gaps_steady,
            at_us,
            "缺帧归因：启动窗口内算缓冲/初始化，之后算链路或解码能力"
        );
    }

    /// 记账：n 帧因关键帧重排被丢弃（已到达、未解码）。
    pub fn on_reorder_drop(&mut self, n: u64) {
        self.reorder_dropped += n;
    }

    pub fn on_decoded(&mut self, n: usize) {
        self.decoded += n as u64;
    }

    /// 记录一次解码耗时（微秒），只累加，快照里给平均值。
    ///
    /// 同时计入本地占用：解码期间读不到 Pong，那段时间不是链路的账。
    pub fn on_decode_time(&mut self, us: u64) {
        self.decode_sum_us += us;
        self.decode_n += 1;
        self.note_busy(us);
    }

    pub fn on_decode_error(&mut self) {
        self.decode_errors += 1;
    }

    /// 取快照，同时推进统计窗口（调用即「报告一次」）。
    ///
    /// 分段延迟是累计的（最多保留 4096 帧）：一秒的 p95 样本太少，卡顿深度要看 max 与累计分位。
    pub fn snapshot(&mut self) -> StatsSnapshot {
        let now = Instant::now();
        let win = now
            .duration_since(self.window_start)
            .as_secs_f64()
            .max(1e-9);
        let snap = StatsSnapshot {
            frames: self.frames,
            decoded: self.decoded,
            decode_errors: self.decode_errors,
            bytes: self.bytes,
            gaps: self.gaps,
            gaps_startup: self.gaps_startup,
            gaps_steady: self.gaps_steady,
            avg_frame_bytes: self.bytes.checked_div(self.frames).unwrap_or(0),
            window_fps: self.window_frames as f64 / win,
            window_mbps: self.window_bytes as f64 * 8.0 / 1e6 / win,
            jitter_us: self.jitter_us.round() as u64,
            elapsed_secs: now.duration_since(self.started).as_secs_f64(),
            fec_recovered: self.fec_recovered,
            rtt_us: self.rtt_us.unwrap_or(0),
            rtt_raw_us: self.rtt_raw_us.unwrap_or(0),
            rtt_local_us: self.rtt_local_us.unwrap_or(0),
            rtt_tx_wait_us: self.rtt_tx_wait_us.unwrap_or(0),
            cursor_updates: self.cursor_updates,
            decode_us: self.decode_sum_us.checked_div(self.decode_n).unwrap_or(0),
            reorder_dropped: self.reorder_dropped,
            rx_backlog_us: self.window_backlog_max_us,
            latency: self.latency.snapshot(),
            stream_settings: None,
        };
        self.window_start = now;
        self.window_frames = 0;
        self.window_bytes = 0;
        self.window_backlog_max_us = 0;
        snap
    }
}

impl Default for ClientStats {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn asynchronous_presentation_retains_its_own_frame_timings() {
        let mut stats = super::ClientStats::new();
        stats.latency.last_net_us = 100;
        stats.latency.last_decode_us = 200;
        stats.on_frame_decoded(0);
        let mut token = stats.take_presentation().unwrap();
        token.decode_us = 200;
        token.before_queue_us = 0;
        stats.latency.last_net_us = 9000;
        stats.latency.last_decode_us = 8000;
        stats.finish_presentation(token, 300);
        assert_eq!(stats.latency.snapshot().e2e_ipc.last_us, 600);
        assert_eq!(stats.latency.snapshot().present_ipc.last_us, 300);
    }

    use super::*;

    #[test]
    fn startup_gaps_are_split_from_steady_state_gaps() {
        let mut s = ClientStats::new();
        // 启动窗口内（含边界前 1 微秒）的缺帧算启动溢出。
        s.on_lost_at(4, 0);
        s.on_lost_at(2, STARTUP_WINDOW_US - 1);
        assert_eq!((s.gaps, s.gaps_startup, s.gaps_steady), (6, 6, 0));
        // 到点之后算稳态：总数照旧累加，两个分项各自归位。
        s.on_lost_at(3, STARTUP_WINDOW_US);
        assert_eq!((s.gaps, s.gaps_startup, s.gaps_steady), (9, 6, 3));
        let snap = s.snapshot();
        assert_eq!(
            (snap.gaps, snap.gaps_startup, snap.gaps_steady),
            (9, 6, 3),
            "快照必须把两类缺帧一起带出去"
        );
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        // 1..=100 微秒：p50=50、p95=95、max=100，最近秩法没有插值。
        let samples: Vec<u32> = (1..=100).collect();
        let s = Spread::from_samples(&samples, 7);
        assert_eq!(s.p50_us, 50, "p50 应取第 50 个");
        assert_eq!(s.p95_us, 95, "p95 应取第 95 个");
        assert_eq!(s.max_us, 100);
        assert_eq!(s.last_us, 7, "last 是独立记录的最近值，不受排序影响");
        assert_eq!(s.samples, 100);
    }

    #[test]
    fn empty_spread_is_all_zero() {
        let s = Spread::from_samples(&[], 0);
        assert_eq!(s, Spread::default());
    }

    /// 两端时钟不同源：偏移取样本最小值，其余观测都相对它折算成"排队多久"。
    #[test]
    fn clock_offset_uses_the_minimum_sample() {
        let mut w = LatencyWindows::default();
        let mut published = Vec::new();
        for i in 0..8u64 {
            // 每帧排队 500 微秒，第 5 帧几乎没排队（差 100 微秒）。
            let queue = if i == 4 { 100 } else { 500 };
            let arrival = 1_000_000 + i * 33_000 + queue;
            let capture = i * 33_000;
            published.push(w.on_arrival(capture, arrival));
        }
        assert!(
            published[..7].iter().all(|v| *v == 0),
            "偏移收敛前不应发布 net 段，实际 {published:?}"
        );
        assert_eq!(
            published[7], 400,
            "相对最小延迟（100）的排队时间，实际 {}",
            published[7]
        );
        let snap = w.snapshot();
        assert_eq!(snap.clock_offset_us, 1_000_100, "偏移必须是最小差值");
        assert!(snap.net.samples >= 1);
        assert_eq!(snap.net.last_us, 400);
    }

    /// 积压场景的 RTT 拆分：632 ms 原始耗时里本地解码占大头，扣掉后剩 12 ms 才是链路真实往返量级。
    #[test]
    fn rtt_excludes_local_processing() {
        let (rtt, local) = split_rtt(620_712, 632_000);
        assert_eq!(rtt, 11_288, "扣掉本地解码/呈现占用后才是链路往返");
        assert_eq!(local, 620_712);

        // 空闲链路：没有本地占用，原始耗时就是往返。
        let (rtt, local) = split_rtt(0, 180);
        assert_eq!(rtt, 180);
        assert_eq!(local, 0);
    }

    /// 防御：本地占用可能比总耗时还大（记账跨了两次采样），也不能算出 0 往返。
    #[test]
    fn rtt_split_is_defensive() {
        let (rtt, local) = split_rtt(900, 100);
        assert_eq!(rtt, 1, "本地占用超过总耗时时按下界给 1 微秒");
        assert_eq!(local, 99);

        let (rtt, local) = split_rtt(0, 0);
        assert_eq!(rtt, 1, "0 在这个项目里表示还没测到，不能用来表示 0 延迟");
        assert_eq!(local, 0);
    }

    /// 端到端：capture_ts → 到达 → 解码 → 呈现，三段相加等于总时长。
    #[test]
    fn e2e_segments_add_up() {
        let mut w = LatencyWindows::default();
        w.set_same_host(true);
        for _ in 0..9 {
            w.on_arrival(0, 1_000);
        }
        w.on_decode(1_000, 1_040);
        w.on_presented(PresentSink::Window, 1_040, 1_075);

        let s = w.snapshot();
        assert_eq!(s.decode.last_us, 40);
        assert_eq!(s.present_window.last_us, 35);
        assert_eq!(s.e2e_window.last_us, 75, "端到端 = 0 排队 + 40 + 35");
        assert!(s.same_host);
    }

    /// 没有呈现路径时单独记一档，不要混进窗口/共享内存的统计里。
    #[test]
    fn sinks_are_kept_apart() {
        let mut w = LatencyWindows::default();
        w.set_same_host(true);
        for _ in 0..9 {
            w.on_arrival(0, 0);
        }
        w.on_decode(0, 10);
        w.on_presented(PresentSink::ShellIpc, 10, 60);

        let s = w.snapshot();
        assert_eq!(s.present_ipc.last_us, 50);
        assert_eq!(s.present_window.samples, 0, "窗口路径不该被污染");
        assert_eq!(s.e2e_window.samples, 0);
        assert_eq!(s.e2e_ipc.samples, 1);
    }
}
