//! 回声消除（AEC）：把放出去又被麦克风收回来的声音从上行里减掉，否则双向语音会正反馈啸叫。
//!
//! 两层：NLMS 线性滤波估计「扬声器→麦克风」的回声路径并减掉预测值（路径由房间决定，权重必须在线学），
//! 残留抑制再按「模型预测回声能量 / 实际剩余能量」压掉线性模型解释不了的部分。
//!
//! 时间域 NLMS：1024 抽头 @48 kHz ≈ 21 ms，覆盖直达声与早期反射，更长混响交给残留抑制。
//!
//! 先对齐再滤波：互相关估出群延迟（搜索上限默认 200 ms），把参考整段推迟同样样本数再进 NLMS；
//! 估计带滞回（连续 3 帧指向同一处才切换），切换时清空权重，否则会把回声放大。
//!
//! 已知限制：窄带（纯音）参考激励不足、收敛慢；无双讲检测时只能压掉部分本机人声；
//! 同时放别的声音或多路双讲会让互相关峰变糊、估计算子退化为不更新；非线性失真无法线性建模。

use crate::{PcmChunk, CHANNELS};

/// AEC 参数。默认值面向桌面近场：抽头覆盖直达声与早期反射，收敛速度中等。
#[derive(Clone, Copy, Debug)]
pub struct AecConfig {
    /// 自适应滤波抽头数（起点）。越大能吸收越长时延，算力也越高。
    /// adaptive_tail 打开时它只是初始值，运行中会在 [taps_min, taps_max] 之间变化。
    pub taps: usize,
    /// NLMS 步长（0..2）。大一点收敛快但稳态抖动大。
    pub mu: f32,
    /// 归一化分母的下限，防止静音时步长爆炸。
    pub regularization: f32,
    /// 残留抑制强度：0 只做线性消除，1 压得最狠（更容易误伤本机人声）。
    pub suppressor_strength: f32,
    /// 双讲判定门限：误差能量超过回声估计能量的这个倍数就冻结自适应；否则本机人声会被当成未建模回声拟掉。
    pub double_talk_ratio: f32,
    /// 权重泄漏系数：每样本按此比例收缩，抑制长时间无激励时的权重漂移。
    pub leakage: f32,
    /// 是否自动对齐回声时延（推荐开）：1024 抽头 @48 kHz ≈ 21 ms，而蓝牙/HDMI 链路群延迟常 30～150 ms，越界后 AEC 等于没开。
    pub align_delay: bool,
    /// 时延搜索上限（毫秒）。上限越大内存与算力越高（相关计算是线性的）。
    /// 200 ms 覆盖绝大多数蓝牙/投屏/HDMI 路径；再长就不是"房间回声"而是"另一路音频"了。
    pub max_delay_ms: u32,
    /// 是否按残余回声自动增减抽头（自适应尾长）：压不干净就翻倍，压得很干净就减半。
    pub adaptive_tail: bool,
    /// 自适应尾长的下限：再小就连直达声都覆盖不了。
    pub taps_min: usize,
    /// 自适应尾长的上限。2048 抽头 @48 kHz ≈ 42 ms，覆盖绝大多数房间混响的早期部分；
    /// 单核算力约 2 亿次乘加/秒，仍然只占一个核的一小部分。
    pub taps_max: usize,

    /// 权重向量的**均方根增益**上限（即回声路径的能量增益）：物理增益远小于 1，不设上限
    /// 滤波器会去追本机人声。用 L2 而非 L1——长混响尾巴让 Σ|h| 到十几，按 L1 卡等于禁止建模长混响。
    pub max_weight_gain: f32,
}

impl Default for AecConfig {
    fn default() -> Self {
        Self {
            taps: 1024,
            mu: 0.35,
            regularization: 1e-6,
            suppressor_strength: 0.5,
            double_talk_ratio: 4.0,
            leakage: 1e-5,
            max_weight_gain: 1.5,
            align_delay: true,
            max_delay_ms: 200,
            adaptive_tail: true,
            taps_min: 256,
            taps_max: 2048,
        }
    }
}

/// 单通道自适应滤波器（NLMS）。
#[derive(Clone, Debug)]
struct Nlms {
    weights: Vec<f32>,
    history: Vec<f32>,
    /// 环形写入位置。用环形而不是每样本搬移整个数组：1024 抽头每样本搬一次等于白烧一倍算力。
    pos: usize,
}

impl Nlms {
    fn new(taps: usize) -> Self {
        Self {
            weights: vec![0.0; taps],
            history: vec![0.0; taps],
            pos: 0,
        }
    }

    /// 推入一个参考样本并返回"当前参考窗口"的预测输出（即回声估计）。
    fn push_and_estimate(&mut self, reference: f32) -> f32 {
        self.history[self.pos] = reference;
        // 从最新到最旧遍历：历史是环形的，pos 指向刚写入的位置。
        let taps = self.weights.len();
        let mut est = 0.0f32;
        let mut idx = self.pos;
        for w in self.weights.iter() {
            est += w * self.history[idx];
            idx = if idx == 0 { taps - 1 } else { idx - 1 };
        }
        est
    }

    /// 用误差更新权重，然后推进环形指针。
    fn adapt(&mut self, error: f32, mu: f32, regularization: f32, leakage: f32, max_gain: f32) {
        let taps = self.weights.len();
        // 归一化分母：参考信号能量。静音时退化成 regularization，避免除零把权重打飞。
        let mut energy = regularization;
        for v in self.history.iter() {
            energy += v * v;
        }
        let step = mu * error / energy;
        let mut idx = self.pos;
        for w in self.weights.iter_mut() {
            // 泄漏 + 更新：无激励时权重慢慢回零，避免长期漂移成"幽灵回声"。
            *w += step * self.history[idx] - leakage * *w;
            idx = if idx == 0 { taps - 1 } else { idx - 1 };
        }
        // 增益投影：把路径增益限制在物理范围内；用 L2（均方根增益）而非 L1——长混响时 Σ|h| 会很大。
        let gain: f32 = self.weights.iter().map(|w| w * w).sum::<f32>().sqrt();
        if max_gain > 0.0 && gain > max_gain {
            let scale = max_gain / gain;
            self.weights.iter_mut().for_each(|w| *w *= scale);
        }
        self.pos = if self.pos == 0 {
            taps - 1
        } else {
            self.pos - 1
        };
    }

    fn reset(&mut self) {
        self.weights.iter_mut().for_each(|w| *w = 0.0);
        self.history.iter_mut().for_each(|h| *h = 0.0);
        self.pos = 0;
    }

    fn taps(&self) -> usize {
        self.weights.len()
    }

    /// 改变抽头数并尽量保住已学到的路径：环形历史里 pos 指向最新样本、下标 i 配对第 i 个权重，
    /// 重建须按「由新到旧」取前 min(旧, 新) 个样本，否则等于从头收敛。
    fn resize(&mut self, taps: usize) {
        let old_len = self.weights.len();
        if taps == old_len {
            return;
        }
        let old_pos = self.pos;
        let old_hist = std::mem::take(&mut self.history);
        let keep = taps.min(old_len).min(old_hist.len());
        let mut hist = vec![0.0; taps];
        for (i, slot) in hist.iter_mut().enumerate().take(keep) {
            *slot = old_hist[(old_pos + old_len - i) % old_len];
        }
        self.weights.resize(taps, 0.0);
        self.history = hist;
        self.pos = 0;
    }
}

/// 群延迟估计器：互相关定位直达声，找到后把参考整段推迟同样样本数，NLMS 只需覆盖对齐后的残余。
/// 分块估计（每帧一次）并带滞回：单帧相关峰不可靠（双讲、静音、参考周期性），须连续数帧一致才承认。
struct DelayTracker {
    /// 参考信号的历史长度 = 搜索上限 + 一个相关窗口。
    ref_cap: usize,
    /// 相关窗口长度（一帧的样本数）。
    window: usize,
    ref_hist: Vec<f32>,
    mic_hist: Vec<f32>,
    /// 已写入的样本总数（绝对时间轴，用来算环形下标）。
    total: u64,
    /// 当前采用的延迟（样本）。
    delay: usize,
    /// 连续指向同一候选的帧数。
    agree: u32,
    candidate: usize,
    /// 最近一次估计的相关峰（0..1），用于日志与"这次估计算不算数"。
    last_corr: f32,
    /// 已经做过多少次估计（用于让估计算法前几帧更积极）。
    estimates: u64,
}

/// 相关计算的降采样步长：相邻样本高度相关，隔一个取一个不损失峰位置精度。
const CORR_DECIM: usize = 2;
/// 粗搜索步长（样本）。1 ms 分辨率足够，找到峰后再细搜。
const LAG_STEP: usize = 8;
/// 承认一个延迟所需的相关峰下限（归一化到 0..1）。
const CORR_THRESHOLD: f32 = 0.25;
/// 认为"还是同一个延迟"的容差（样本）。
const AGREE_TOLERANCE: usize = 48;
/// 连续多少帧指向同一个新延迟才切换。
const AGREE_BLOCKS: u32 = 3;
/// 窗口内平均能量低于此值就不估计（静音时相关峰纯属噪声）。
const ENERGY_FLOOR: f32 = 1.0e4;

impl DelayTracker {
    fn new(max_delay: usize, window: usize) -> Self {
        Self {
            ref_cap: max_delay + window,
            window,
            ref_hist: vec![0.0; max_delay + window],
            mic_hist: vec![0.0; window],
            total: 0,
            delay: 0,
            agree: 0,
            candidate: 0,
            last_corr: 0.0,
            estimates: 0,
        }
    }

    /// 推入一对样本，返回按当前估计延迟对齐后的参考样本。
    fn push(&mut self, reference: f32, mic: f32) -> f32 {
        let pos = (self.total as usize) % self.ref_cap;
        self.ref_hist[pos] = reference;
        self.mic_hist[(self.total as usize) % self.window] = mic;
        // 延迟 0 时取到的就是刚写进去的样本（pos - 0 = pos）。
        let lag = self.delay % self.ref_cap;
        let delayed = self.ref_hist[(pos + self.ref_cap - lag) % self.ref_cap];
        self.total += 1;
        delayed
    }

    fn delay(&self) -> usize {
        self.delay
    }

    fn correlation(&self) -> f32 {
        self.last_corr
    }

    /// 在最近一帧的窗口上找互相关峰，返回（延迟样本，归一化相关值）。
    ///
    /// 用方法而不是闭包：闭包要同时借 ref_hist 与 mic_hist，一旦在里面改 self 就借不过编译。
    fn search(&self) -> (usize, f32) {
        let total = self.total as usize;
        let window = self.window;
        let start = total - window;
        let max_lag = self.ref_cap - window;

        let mut mic_energy = 0.0f32;
        let mut count = 0usize;
        for i in (0..window).step_by(CORR_DECIM) {
            let v = self.mic_hist[(start + i) % window];
            mic_energy += v * v;
            count += 1;
        }
        if mic_energy <= ENERGY_FLOOR * count as f32 {
            return (self.delay, 0.0);
        }

        let mut best_lag = 0usize;
        let mut best_corr = 0.0f32;
        let mut lag = 0;
        while lag <= max_lag {
            let (corr, _) = self.correlation_at(lag, start, mic_energy);
            if corr > best_corr {
                best_corr = corr;
                best_lag = lag;
            }
            lag += LAG_STEP;
        }
        // 粗搜索之后在峰附近按样本细搜：延迟差 1 ms 就少吃一截回声。
        let lo = best_lag.saturating_sub(LAG_STEP);
        let hi = (best_lag + LAG_STEP).min(max_lag);
        for fine in lo..=hi {
            let (corr, _) = self.correlation_at(fine, start, mic_energy);
            if corr > best_corr {
                best_corr = corr;
                best_lag = fine;
            }
        }
        (best_lag, best_corr)
    }

    /// 单个候选延迟的归一化互相关。
    fn correlation_at(&self, lag: usize, start: usize, mic_energy: f32) -> (f32, f32) {
        let window = self.window;
        let mut cross = 0.0f32;
        let mut ref_energy = 0.0f32;
        for i in (0..window).step_by(CORR_DECIM) {
            let mic = self.mic_hist[(start + i) % window];
            let idx = (start + i + self.ref_cap - lag % self.ref_cap) % self.ref_cap;
            let r = self.ref_hist[idx];
            cross += mic * r;
            ref_energy += r * r;
        }
        let denom = (mic_energy * ref_energy).sqrt();
        if denom <= 0.0 {
            return (0.0, ref_energy);
        }
        (cross / denom, ref_energy)
    }

    /// 用最近一帧的相关性重估一次延迟。返回 true 表示延迟发生了变化。
    fn estimate(&mut self) -> bool {
        // 前几帧数据还没填满窗口，估计没有意义。
        if (self.total as usize) < self.ref_cap {
            return false;
        }
        self.estimates += 1;
        let (best_lag, best_corr) = self.search();
        self.last_corr = best_corr;
        if best_corr < CORR_THRESHOLD {
            return false;
        }

        // 滞回：新的峰必须连续几帧都指向同一处才切换。
        if best_lag.abs_diff(self.delay) <= AGREE_TOLERANCE {
            // 同一处就平滑跟随（时延会随系统负载/缓冲慢慢漂）。
            self.delay = (self.delay * 3 + best_lag) / 4;
            self.agree = 0;
            self.candidate = self.delay;
            return false;
        }
        if best_lag.abs_diff(self.candidate) <= AGREE_TOLERANCE {
            self.agree += 1;
        } else {
            self.candidate = best_lag;
            self.agree = 1;
        }
        if self.agree >= AGREE_BLOCKS {
            let previous = self.delay;
            self.delay = self.candidate;
            self.agree = 0;
            return previous != self.delay;
        }
        false
    }
}

/// 双通道回声消除器：参考取左右声道均值——近场两声道的回声高度相关，一条公共参考更稳、少一半参数。
pub struct EchoCanceller {
    config: AecConfig,
    filters: Vec<Nlms>,
    /// 群延迟估计与对齐（关闭时 delay 恒为 0，等价于把原参考直接喂给滤波器）。
    delay: DelayTracker,
    /// 平滑后的能量估计（麦克风 / 回声估计 / 误差），用于双讲判定。
    mic_energy: Vec<f32>,
    est_energy: Vec<f32>,
    err_energy: Vec<f32>,
    /// 参考信号的衰减峰值（Geigel 双讲判定的分母）。
    ref_peak: f32,
    /// 自适应尾长：距上次评估过了多少帧。
    tail_frames: u32,
    /// 连续"压不干净"的评估次数（翻倍依据）。
    tail_up: u32,
    /// 连续"压得很干净"的评估次数（减半依据）。
    tail_down: u32,
    /// 最近一次评估得到的残余回声比例（0..1，越小越好）。
    last_residual: f32,
    /// 当前帧里被 Geigel 判为"近端说话"的样本数（左右声道合计）。
    near_end_hits: u32,
    /// 当前帧参与判定的样本数（左右声道合计）。
    near_end_samples: u32,
}

impl EchoCanceller {
    pub fn new(config: AecConfig) -> Self {
        // 自适应模式下 taps 只是"起始值"：夹到 [taps_min, taps_max]，
        // 否则调用方传一个离谱的起始值会越过上下限、永远回不来。
        let taps = if config.adaptive_tail {
            config
                .taps
                .clamp(config.taps_min.max(16), config.taps_max.max(16))
        } else {
            config.taps.max(16)
        };
        let channels = CHANNELS as usize;
        // 搜索上限换算成样本；关闭对齐时把上限设成 0，DelayTracker 退化成"原样透传"。
        let max_delay = if config.align_delay {
            (config.max_delay_ms as usize * crate::SAMPLE_RATE as usize) / 1000
        } else {
            0
        };
        // 窗口就是一帧：估计每帧做一次，正好与 process 的调用节奏一致。
        let window = crate::FRAME_SAMPLES;
        Self {
            config: AecConfig { taps, ..config },
            filters: (0..channels).map(|_| Nlms::new(taps)).collect(),
            delay: DelayTracker::new(max_delay, window),
            mic_energy: vec![0.0; channels],
            est_energy: vec![0.0; channels],
            err_energy: vec![0.0; channels],
            ref_peak: 0.0,
            tail_frames: 0,
            tail_up: 0,
            tail_down: 0,
            last_residual: 0.0,
            near_end_hits: 0,
            near_end_samples: 0,
        }
    }

    pub fn config(&self) -> AecConfig {
        self.config
    }

    /// 处理一帧：参考是"我们要放出去的声音"，mic 是"麦克风收到的声音"。
    ///
    /// 帧长必须一致（都是 20 ms），否则对齐关系就错了。
    pub fn process(&mut self, reference: &PcmChunk, mic: &PcmChunk) -> PcmChunk {
        let channels = CHANNELS as usize;
        let frames = mic.samples.len() / channels;
        let ref_frames = reference.samples.len() / channels;
        let mut out = Vec::with_capacity(mic.samples.len());
        // 这一帧里"近端有人说话"的样本占比（Geigel 判据）：尾长评估用它而不是完整双讲判定，
        // 否则"建模不够长、残差大"会被当成双讲，最需要加抽头时反而不动。
        self.near_end_hits = 0;
        self.near_end_samples = 0;
        for n in 0..frames {
            // 参考帧比麦克风帧短时按 0 处理（不是静音丢帧，而是这一样本确实没参考）。
            let (rl, rr) = if n < ref_frames {
                (
                    reference.samples[n * channels] as f32,
                    reference.samples[n * channels + 1] as f32,
                )
            } else {
                (0.0, 0.0)
            };
            let ref_mono = 0.5 * (rl + rr);
            // 先把麦克风样本取出来：延迟估计要用"未对齐"的参考与这一时刻的麦克风对齐。
            let mic_mono =
                0.5 * (mic.samples[n * channels] as f32 + mic.samples[n * channels + 1] as f32);
            // 对齐后的参考才是"产生当前回声的那段声音"。
            let aligned = self.delay.push(ref_mono, mic_mono);
            // 峰值包络（每秒衰减约 5%）：Geigel 判定要的是"最近这段时间扬声器最响到多少"。
            self.ref_peak = aligned.abs().max(self.ref_peak * 0.999);
            for ch in 0..channels {
                let mic_sample = mic.samples[n * channels + ch] as f32;
                let filter = &mut self.filters[ch];
                let est = filter.push_and_estimate(aligned);
                let mut err = mic_sample - est;

                // 双讲检测：误差能量远大于模型预测的回声能量，说明麦克风里主要是本机人声，必须冻结自适应。
                // 用一阶平滑（约 10 ms 时间常数），避免逐样本抖动。
                const SMOOTH: f32 = 0.02;
                self.mic_energy[ch] += SMOOTH * (mic_sample * mic_sample - self.mic_energy[ch]);
                self.est_energy[ch] += SMOOTH * (est * est - self.est_energy[ch]);
                self.err_energy[ch] += SMOOTH * (err * err - self.err_energy[ch]);
                let echo_floor = self.est_energy[ch].max(100.0);
                // 只有模型确实已在预测回声时才能判双讲：收敛初期 est≈0，此时判双讲会永久冻结，滤波器永远学不会。
                // 判据是「模型已解释掉麦克风一半以上能量」（阈值 0.5）：房间尾巴比抽头长时 est 不小，但离 mic 还远。
                let converged =
                    self.est_energy[ch] > 1.0e5 && self.est_energy[ch] > self.mic_energy[ch] * 0.5;
                // Geigel 判据：麦克风瞬时幅度超过参考峰值的一半（+300 底噪）只能是近端在说话——物理回声增益远小于 1。
                let geigel = mic_sample.abs() > self.ref_peak * 0.5 + 300.0;
                // 冻结的前提是模型已解释掉一半以上麦克风能量：否则被冻掉的正是 NLMS 收敛所需的激励，ERLE 会掉到 1 dB 以下。
                // 顺序：先用自适应尾长把路径学出来，Geigel 与能量判据才生效。
                let double_talk = converged
                    && (geigel || self.err_energy[ch] > echo_floor * self.config.double_talk_ratio);
                if geigel {
                    self.near_end_hits += 1;
                }
                self.near_end_samples += 1;
                // 双讲时不做硬冻结，而是把步长压到 2%：硬冻结会挡掉 NLMS 收敛最需要的回声峰值样本。
                let mu = if double_talk {
                    self.config.mu * 0.02
                } else {
                    self.config.mu
                };
                filter.adapt(
                    err,
                    mu,
                    self.config.regularization,
                    self.config.leakage,
                    self.config.max_weight_gain,
                );

                // 残留抑制：estimate 能量大而误差能量小时，说明这一样本主要是回声，
                // 继续压；双讲时误差本身就大，增益接近 1，不会把人声一起压没。
                let echo_e = est * est;
                let err_e = err * err;
                let strength = self.config.suppressor_strength.clamp(0.0, 1.0);
                if strength > 0.0 && !double_talk && echo_e > 1.0 {
                    let residual = err_e / (err_e + echo_e * (0.5 + strength));
                    // residual 是"剩余能量占的比例"，开方后作为幅度增益。
                    let gain = residual.clamp(0.05, 1.0).sqrt();
                    err *= gain;
                }
                out.push(err.clamp(-32768.0, 32767.0) as i16);
            }
        }
        // 每帧重估一次群延迟。切换对齐点时滤波器过去学到的权重全部作废：
        // 那些权重描述的是"另一条对齐关系"下的残余，继续用反而会把回声放大。
        if self.config.adaptive_tail {
            self.maybe_adapt_tail();
        }
        if self.delay.estimate() {
            self.filters.iter_mut().for_each(|f| f.reset());
            self.mic_energy.iter_mut().for_each(|e| *e = 0.0);
            self.est_energy.iter_mut().for_each(|e| *e = 0.0);
            self.err_energy.iter_mut().for_each(|e| *e = 0.0);
        }
        PcmChunk {
            sample_rate: mic.sample_rate,
            channels: mic.channels,
            samples: out,
        }
    }

    /// 当前自适应滤波的抽头数（自适应打开时会随残余回声变化）。
    pub fn tail_taps(&self) -> usize {
        self.filters.first().map(Nlms::taps).unwrap_or(0)
    }

    /// 最近一次尾长评估的残余回声比例（0..1）。0 表示还没评估过。
    pub fn last_residual(&self) -> f32 {
        self.last_residual
    }

    /// 每 500 ms 看一次残余回声，必要时翻倍或减半抽头；只在有参考、近端无人说话（Geigel）且已收敛时评估，
    /// 否则残差会被误读成「建模不够长」，抽头白涨。
    fn maybe_adapt_tail(&mut self) {
        const EVAL_FRAMES: u32 = 25;
        const UP_RATIO: f32 = 0.35;
        const DOWN_RATIO: f32 = 0.06;
        const CONFIRM: u32 = 2;
        // 近端说话样本超过 10% 就整帧不算：这时候的残差既可能是没建模到的回声，
        // 也可能是本机人声，分不清就不动。
        let near_end_ratio = if self.near_end_samples == 0 {
            1.0
        } else {
            self.near_end_hits as f32 / self.near_end_samples as f32
        };
        if self.ref_peak < 300.0 || near_end_ratio > 0.1 {
            self.tail_frames = 0;
            self.tail_up = 0;
            self.tail_down = 0;
            return;
        }
        self.tail_frames += 1;
        if self.tail_frames < EVAL_FRAMES {
            return;
        }
        self.tail_frames = 0;
        let mut sum = 0.0f32;
        let mut counted = 0u32;
        for ch in 0..self.filters.len() {
            let err = self.err_energy[ch];
            let est = self.est_energy[ch];
            // est 太小说明还没收敛，此时的残差比例没有意义。
            if est < 1.0e5 {
                continue;
            }
            sum += err / (err + est + 1.0);
            counted += 1;
        }
        if counted == 0 {
            self.tail_up = 0;
            self.tail_down = 0;
            return;
        }
        let residual = sum / counted as f32;
        self.last_residual = residual;
        if residual > UP_RATIO {
            self.tail_up += 1;
            self.tail_down = 0;
        } else if residual < DOWN_RATIO {
            self.tail_down += 1;
            self.tail_up = 0;
        } else {
            self.tail_up = 0;
            self.tail_down = 0;
        }
        let taps = self.tail_taps();
        if self.tail_up >= CONFIRM && taps < self.config.taps_max {
            self.set_taps((taps * 2).min(self.config.taps_max), residual);
            self.tail_up = 0;
        } else if self.tail_down >= CONFIRM && taps > self.config.taps_min {
            self.set_taps((taps / 2).max(self.config.taps_min), residual);
            self.tail_down = 0;
        }
    }

    fn set_taps(&mut self, taps: usize, residual: f32) {
        let previous = self.tail_taps();
        if previous == taps {
            return;
        }
        self.filters.iter_mut().for_each(|f| f.resize(taps));
        tracing::info!(
            event = "aec_tail",
            from = previous,
            to = taps,
            residual,
            "按残余回声调整自适应尾长"
        );
    }

    /// 当前估计的群延迟（样本）。0 表示没估出来或者关闭了对齐。
    pub fn delay_samples(&self) -> usize {
        self.delay.delay()
    }

    /// 当前估计的群延迟（毫秒），用于日志与界面显示。
    pub fn delay_millis(&self) -> f32 {
        self.delay_samples() as f32 * 1000.0 / crate::SAMPLE_RATE as f32
    }

    /// 最近一次延迟估计的相关峰（0..1）：太低说明这次估计不可信。
    pub fn delay_correlation(&self) -> f32 {
        self.delay.correlation()
    }

    /// 重新开始学习（换设备、切会话时调用，避免拿旧的房间路径继续误差）。
    pub fn reset(&mut self) {
        // 只清滤波器，不清延迟估计：延迟是"扬声器到麦克风"的物理事实，
        // 换会话时它并没有变，重新估一遍反而要多等几帧才有对齐。
        self.filters.iter_mut().for_each(|f| f.reset());
        self.mic_energy.iter_mut().for_each(|e| *e = 0.0);
        self.est_energy.iter_mut().for_each(|e| *e = 0.0);
        self.err_energy.iter_mut().for_each(|e| *e = 0.0);
        self.ref_peak = 0.0;
        self.tail_frames = 0;
        self.tail_up = 0;
        self.tail_down = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FRAME_INTERLEAVED, FRAME_SAMPLES};

    /// 确定性伪随机（LCG）：测试要可复现，不能用真随机。
    struct Lcg(u64);

    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            // 取高 53 位做 [-1, 1) 的均匀浮点：直接拿 31 位再除会得到几乎恒为 -1 的
            // 退化序列（高位几乎不随乘加变化），回声因此退化成"常数 × 低通"，
            // 根本不是白噪声激励。
            let unit = (self.0 >> 11) as f64 / (1u64 << 53) as f64;
            (unit * 2.0 - 1.0) as f32
        }
    }

    /// 简单的回声路径：延迟 + 衰减 + 一阶低通（模拟扬声器/房间的频响）。
    struct EchoPath {
        gain: f32,
        history: Vec<f32>,
        pos: usize,
        lp: f32,
    }

    impl EchoPath {
        fn new(delay: usize, gain: f32) -> Self {
            Self {
                gain,
                history: vec![0.0; delay + 1],
                pos: 0,
                lp: 0.0,
            }
        }

        fn push(&mut self, x: f32) -> f32 {
            self.history[self.pos] = x;
            let delayed = if self.pos + 1 >= self.history.len() {
                self.history[0]
            } else {
                self.history[self.pos + 1]
            };
            self.pos = (self.pos + 1) % self.history.len();
            // 低通让回声不再是"参考的一个缩放"，更接近真实房间。
            self.lp = 0.7 * self.lp + 0.3 * delayed;
            self.gain * self.lp
        }
    }

    fn rms(samples: &[i16]) -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = samples.iter().map(|v| (*v as f64) * (*v as f64)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    /// 跑一段"参考 = 白噪声、麦克风 = 回声 + 底噪"的会话，返回（收敛前 ERLE 参考值, 稳态 ERLE dB, 估计延迟样本）。
    fn measure_erle(
        path_delay: usize,
        taps: usize,
        align: bool,
        max_delay_ms: u32,
    ) -> (f64, usize) {
        let mut rng = Lcg(0x5EED);
        let mut path = EchoPath::new(path_delay, 0.4);
        let mut aec = EchoCanceller::new(AecConfig {
            taps,
            mu: 0.4,
            suppressor_strength: 0.3,
            align_delay: align,
            max_delay_ms,
            ..AecConfig::default()
        });
        let frames = 80;
        // 对齐需要先攒满一个搜索窗口，滤波器在切换对齐点后还会被重置，
        // 所以稳态只统计后半段。
        let settle = frames / 2;
        let mut before = Vec::new();
        let mut after = Vec::new();
        for f in 0..frames {
            let mut reference = Vec::with_capacity(FRAME_INTERLEAVED);
            let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
            for _ in 0..FRAME_SAMPLES {
                let x = rng.next_f32() * 8000.0;
                let echo = path.push(x);
                let n = rng.next_f32() * 30.0;
                let mic_v = (echo + n).clamp(-32768.0, 32767.0) as i16;
                for _ in 0..CHANNELS {
                    reference.push(x as i16);
                    mic.push(mic_v);
                }
            }
            let mic_chunk = PcmChunk::new(mic);
            let out = aec.process(&PcmChunk::new(reference), &mic_chunk);
            if f >= settle {
                before.extend(mic_chunk.samples.iter().copied());
                after.extend(out.samples.iter().copied());
            }
        }
        let erle = 20.0 * (rms(&before) / rms(&after).max(1e-9)).log10();
        (erle, aec.delay_samples())
    }

    /// 40 ms 的群延迟（蓝牙耳机量级）超过 1024 抽头的覆盖范围，靠对齐才能消掉。
    #[test]
    fn cancels_echo_with_long_delay() {
        let delay = 1920; // 40 ms @48 kHz
        let (erle, estimate) = measure_erle(delay, 1024, true, 200);
        assert!(
            erle > 10.0,
            "对齐后长时延回声抑制只有 {erle:.1} dB（估计延迟 {estimate} 样本）"
        );
        assert!(
            estimate.abs_diff(delay) < 192,
            "延迟估计偏差过大：估计 {estimate}，实际 {delay}"
        );
    }

    /// 同一场景关掉对齐效果明显变差（40 ms 延迟超出抽头覆盖）：证明提升来自对齐而非抽头数碰巧够。
    /// 断言的是「变差」而非「完全消不掉」——关掉后剩余衰减来自残留抑制硬压，双讲会连本机人声一起压掉。
    #[test]
    fn long_delay_needs_alignment() {
        let (erle_aligned, estimate) = measure_erle(1920, 1024, true, 200);
        let (erle_unaligned, unaligned_estimate) = measure_erle(1920, 1024, false, 0);
        assert_eq!(unaligned_estimate, 0, "关掉对齐后延迟估计应恒为 0");
        assert!(estimate.abs_diff(1920) < 192, "开对齐时应估出真实延迟");
        assert!(
            erle_aligned > erle_unaligned + 10.0,
            "对齐只多出 {:.1} dB（{erle_aligned:.1} vs {erle_unaligned:.1}）",
            erle_aligned - erle_unaligned
        );
    }
    /// 线性回声必须被显著压掉（ERLE > 10 dB）。
    #[test]
    fn cancels_linear_echo() {
        let mut rng = Lcg(0x5EED);
        let mut path = EchoPath::new(96, 0.4);
        let mut aec = EchoCanceller::new(AecConfig {
            taps: 512,
            mu: 0.4,
            regularization: 1e-6,
            double_talk_ratio: 4.0,
            leakage: 1e-5,
            max_weight_gain: 1.5,
            suppressor_strength: 0.3,
            ..AecConfig::default()
        });

        // 参考：白噪声，模拟远端人声的能量分布（激励足够，收敛快）。
        let mut ref_samples = Vec::new();
        let mut mic_samples = Vec::new();
        let mut out_samples = Vec::new();
        let frames = 60;
        for f in 0..frames {
            let mut reference = Vec::with_capacity(FRAME_INTERLEAVED);
            let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
            for _ in 0..FRAME_SAMPLES {
                let x = rng.next_f32() * 8000.0;
                let echo = path.push(x);
                let n = rng.next_f32() * 30.0; // 很小的底噪
                let mic_v = (echo + n).clamp(-32768.0, 32767.0) as i16;
                for _ in 0..CHANNELS {
                    reference.push(x as i16);
                    mic.push(mic_v);
                }
            }
            let reference_chunk = PcmChunk::new(reference);
            let mic_chunk = PcmChunk::new(mic);
            let out = aec.process(&reference_chunk, &mic_chunk);
            // 只统计后 2/3：前段是收敛过程，把它算进去会低估真实效果。
            if f >= frames / 3 {
                ref_samples.extend(mic_chunk.samples.iter().copied());
                mic_samples.extend(mic_chunk.samples.iter().copied());
                out_samples.extend(out.samples.iter().copied());
            }
            let _ = &mut ref_samples;
        }
        let before = rms(&mic_samples);
        let after = rms(&out_samples);
        let erle = 20.0 * (before / after.max(1e-9)).log10();
        assert!(
            erle > 10.0,
            "回声抑制只有 {erle:.1} dB（{before:.1} -> {after:.1}）"
        );
    }

    /// 混响房间：延迟 delay 个样本后接一段指数衰减的 FIR 反射（长度 tail），尾巴真的长。
    struct ReverbPath {
        h: Vec<f32>,
        hist: Vec<f32>,
        pos: usize,
    }

    impl ReverbPath {
        fn new(delay: usize, tail: usize, decay: f32) -> Self {
            let mut rng = Lcg(0xA11CE);
            let mut h = vec![0.0f32; delay + tail];
            for k in 0..tail {
                let sign = if rng.next_f32() > 0.0 { 1.0 } else { -1.0 };
                let amp = (-(k as f32) / decay).exp();
                h[delay + k] = amp * sign;
            }
            // 按"白噪声下的均方根增益"归一化到 0.30：能量上相当于约 -10 dB 的耦合，
            // 现实中扬声器到麦克风就是这个量级。不能按 L1 范数归一化——长尾会被摊得
            // 极弱，回声几乎不存在，测出来的 ERLE 全是噪声在起作用。
            let energy: f32 = h.iter().map(|v| v * v).sum();
            if energy > 0.0 {
                let scale = 0.30 / energy.sqrt();
                h.iter_mut().for_each(|v| *v *= scale);
            }
            Self {
                hist: vec![0.0; h.len()],
                h,
                pos: 0,
            }
        }

        fn push(&mut self, x: f32) -> f32 {
            let len = self.hist.len();
            self.hist[self.pos] = x;
            let mut acc = 0.0;
            for (k, h) in self.h.iter().enumerate() {
                acc += h * self.hist[(self.pos + len - k) % len];
            }
            self.pos = (self.pos + 1) % len;
            acc
        }
    }

    /// 跑长混响场景，返回（稳态 ERLE dB, 结束时的抽头数, 残余比例）。
    fn measure_reverb_erle(adaptive: bool, start_taps: usize) -> (f64, usize, f32) {
        let mut rng = Lcg(0x5EED);
        let mut path = ReverbPath::new(96, 1200, 400.0);
        let mut aec = EchoCanceller::new(AecConfig {
            taps: start_taps,
            mu: 0.4,
            suppressor_strength: 0.3,
            align_delay: false,
            adaptive_tail: adaptive,
            taps_min: 256,
            taps_max: 2048,
            ..AecConfig::default()
        });
        // 尾长每 500 ms 评估一次，翻倍需要连续两次"压不干净"，所以要给它足够时间
        // 长大并重新收敛：8 s 音频，稳态只看最后 2 s。
        let frames = 400;
        let settle = 300;
        let mut before = Vec::new();
        let mut after = Vec::new();
        for f in 0..frames {
            let mut reference = Vec::with_capacity(FRAME_INTERLEAVED);
            let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
            for _ in 0..FRAME_SAMPLES {
                let x = rng.next_f32() * 8000.0;
                let echo = path.push(x);
                let n = rng.next_f32() * 30.0;
                let mic_v = (echo + n).clamp(-32768.0, 32767.0) as i16;
                for _ in 0..CHANNELS {
                    reference.push(x as i16);
                    mic.push(mic_v);
                }
            }
            let mic_chunk = PcmChunk::new(mic);
            let out = aec.process(&PcmChunk::new(reference), &mic_chunk);
            if f >= settle {
                before.extend(mic_chunk.samples.iter().copied());
                after.extend(out.samples.iter().copied());
            }
        }
        let erle = 20.0 * (rms(&before) / rms(&after).max(1e-9)).log10();
        (erle, aec.tail_taps(), aec.last_residual())
    }

    /// 直接验证 NLMS 本身：给定一条已知路径，权重必须收敛过去。
    #[test]
    fn nlms_converges_to_known_path() {
        let mut rng = Lcg(7);
        let mut f = Nlms::new(64);
        // 路径：0.5 * x[n] + 0.25 * x[n-7]
        let mut tail = [0.0f32; 8];
        let mut first_err = None;
        let mut final_err = 0.0f32;
        for n in 0..20000 {
            let x = rng.next_f32() * 8000.0;
            tail.rotate_right(1);
            tail[0] = x;
            let y = 0.5 * tail[0] + 0.25 * tail[7];
            let est = f.push_and_estimate(x);
            let err = y - est;
            if n == 100 {
                first_err = Some(err * err);
            }
            f.adapt(err, 0.4, 1e-6, 1e-5, 1.5);
            if n > 19000 {
                final_err += err * err;
            }
        }
        assert!(
            final_err / 1000.0 < first_err.unwrap() * 0.01,
            "NLMS 没有收敛：初期误差平方 {:?}，末期均值 {:.1}",
            first_err,
            final_err / 1000.0
        );
    }

    /// 长混响下自适应尾长必须真的变长，并且比固定 256 抽头压得更干净。
    #[test]
    fn adaptive_tail_grows_for_long_reverb() {
        let (fixed_erle, fixed_taps, _) = measure_reverb_erle(false, 256);
        let (adaptive_erle, adaptive_taps, residual) = measure_reverb_erle(true, 256);
        assert_eq!(fixed_taps, 256, "关闭自适应时抽头不该变");
        assert!(
            adaptive_taps > 256,
            "长混响下抽头没有增长（仍是 {adaptive_taps}，残余比例 {residual:.2}）"
        );
        assert!(
            adaptive_erle > fixed_erle + 3.0,
            "自适应只多出 {:.1} dB（自适应 {adaptive_erle:.1} dB / {adaptive_taps} 抽头，固定 {fixed_erle:.1} dB）",
            adaptive_erle - fixed_erle
        );
    }

    /// 房间很"干"（尾巴只有几十个样本）时不该一直加抽头：够用就减半，省算力。
    #[test]
    fn adaptive_tail_shrinks_for_dry_room() {
        let mut rng = Lcg(0x5EED);
        let mut path = EchoPath::new(96, 0.4);
        let mut aec = EchoCanceller::new(AecConfig {
            taps: 2048,
            mu: 0.4,
            suppressor_strength: 0.3,
            adaptive_tail: true,
            taps_min: 256,
            taps_max: 2048,
            ..AecConfig::default()
        });
        for _ in 0..60 {
            let mut reference = Vec::with_capacity(FRAME_INTERLEAVED);
            let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
            for _ in 0..FRAME_SAMPLES {
                let x = rng.next_f32() * 8000.0;
                let echo = path.push(x);
                let mic_v = (echo + rng.next_f32() * 30.0).clamp(-32768.0, 32767.0) as i16;
                for _ in 0..CHANNELS {
                    reference.push(x as i16);
                    mic.push(mic_v);
                }
            }
            let _ = aec.process(&PcmChunk::new(reference), &PcmChunk::new(mic));
        }
        assert!(
            aec.tail_taps() < 2048,
            "干房间也一直保持最大抽头（{}），自适应没有起作用",
            aec.tail_taps()
        );
        assert!(aec.tail_taps() >= 256, "抽头不该跌破下限");
    }

    /// 抽头变化必须保住已经学到的路径权重（否则每次调整都要从头收敛）。
    #[test]
    fn resize_keeps_learned_weights() {
        let mut f = Nlms::new(4);
        f.weights[0] = 1.0;
        f.weights[3] = 0.5;
        let taps = f.taps();
        assert_eq!(taps, 4);
        f.resize(8);
        assert_eq!(f.taps(), 8);
        assert_eq!(f.weights[0], 1.0, "最近的权重必须保留");
        assert_eq!(f.weights[3], 0.5);
        assert_eq!(f.weights[7], 0.0, "新加的长尾抽头从 0 开始学");
        f.resize(2);
        assert_eq!(f.taps(), 2);
        assert_eq!(f.weights, vec![1.0, 0.0]);
    }

    /// 没有参考信号时不能动麦克风信号（否则等于给上行装了个静音开关）。
    #[test]
    fn passes_mic_through_when_reference_is_silent() {
        let mut aec = EchoCanceller::new(AecConfig::default());
        let reference = PcmChunk::new(vec![0i16; FRAME_INTERLEAVED]);
        let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
        for n in 0..FRAME_SAMPLES {
            let v = ((n as f32 * 0.05).sin() * 8000.0) as i16;
            for _ in 0..CHANNELS {
                mic.push(v);
            }
        }
        let mic_chunk = PcmChunk::new(mic);
        let out = aec.process(&reference, &mic_chunk);
        assert_eq!(out.samples, mic_chunk.samples, "没有参考时必须原样透传");
    }

    /// 双讲：本机人声不能被压没。
    #[test]
    fn keeps_near_end_speech_during_double_talk() {
        let mut rng = Lcg(0xC0FFEE);
        let mut path = EchoPath::new(96, 0.4);
        let mut aec = EchoCanceller::new(AecConfig {
            taps: 512,
            mu: 0.4,
            regularization: 1e-6,
            double_talk_ratio: 4.0,
            leakage: 1e-5,
            max_weight_gain: 1.5,
            suppressor_strength: 0.0,
            ..AecConfig::default()
        });
        let mut local_power = 0.0f64;
        let mut out_power = 0.0f64;
        let mut cross = 0.0f64;
        // 前 20 帧只有回声（让滤波器收敛），之后叠加本机人声。
        for f in 0..60 {
            let mut reference = Vec::with_capacity(FRAME_INTERLEAVED);
            let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
            for n in 0..FRAME_SAMPLES {
                let x = rng.next_f32() * 6000.0;
                let echo = path.push(x);
                let t = f * FRAME_SAMPLES + n;
                // 本机人声用 220 Hz + 直流的类语音包络，和参考（白噪声）不相关。
                let speech = if f >= 20 {
                    ((t as f32 * 2.0 * std::f32::consts::PI * 220.0 / 48000.0).sin()) * 7000.0
                } else {
                    0.0
                };
                let mic_v = (echo + speech).clamp(-32768.0, 32767.0) as i16;
                for _ in 0..CHANNELS {
                    reference.push(x as i16);
                    mic.push(mic_v);
                }
            }
            let out = aec.process(&PcmChunk::new(reference), &PcmChunk::new(mic));
            if f >= 40 {
                for n in 0..FRAME_SAMPLES {
                    let t = f * FRAME_SAMPLES + n;
                    let speech =
                        ((t as f32 * 2.0 * std::f32::consts::PI * 220.0 / 48000.0).sin()) * 7000.0;
                    let o = out.samples[n * CHANNELS as usize] as f64;
                    local_power += (speech as f64).powi(2);
                    out_power += o * o;
                    cross += o * speech as f64;
                }
            }
        }
        // 输出能量不应远低于人声能量（不能被残留抑制压没）。
        let ratio = (out_power / local_power.max(1.0)).sqrt();
        assert!(ratio > 0.5, "双讲时本机人声被压得太狠（幅度比 {ratio:.2}）");
        // 且输出与人声仍然高度相关（说明留下的是人声，不是噪声）。
        let corr = cross / (out_power.sqrt() * local_power.sqrt()).max(1e-9);
        assert!(corr > 0.6, "输出与本机人声相关性不足（{corr:.2}）");
    }

    /// 关闭对齐、且抽头数远小于时延时的稳定性：不发散、不放大（最坏情况下的底线）。
    #[test]
    fn too_few_taps_cannot_cancel_long_delay() {
        let mut rng = Lcg(0x1234);
        // 延迟 10 ms ≈ 480 样本，远超 64 抽头（1.3 ms）能覆盖的范围。
        let mut path = EchoPath::new(480, 0.4);
        let mut aec = EchoCanceller::new(AecConfig {
            taps: 64,
            mu: 0.4,
            regularization: 1e-6,
            double_talk_ratio: 4.0,
            leakage: 1e-5,
            max_weight_gain: 1.5,
            suppressor_strength: 0.0,
            align_delay: false,
            max_delay_ms: 0,
            // 这条测试验证的就是"抽头给少了会怎样"，所以显式关掉自适应。
            adaptive_tail: false,
            taps_min: 64,
            taps_max: 64,
        });
        let mut out_samples = Vec::new();
        let mut mic_samples = Vec::new();
        for _ in 0..40 {
            let mut reference = Vec::with_capacity(FRAME_INTERLEAVED);
            let mut mic = Vec::with_capacity(FRAME_INTERLEAVED);
            for _ in 0..FRAME_SAMPLES {
                let x = rng.next_f32() * 8000.0;
                let echo = path.push(x);
                for _ in 0..CHANNELS {
                    reference.push(x as i16);
                    mic.push(echo as i16);
                }
            }
            mic_samples.extend(mic.iter().copied());
            let out = aec.process(&PcmChunk::new(reference), &PcmChunk::new(mic));
            out_samples.extend(out.samples.iter().copied());
        }
        // 抽头数不够时模型不可能很好地描述这条路径，此时唯一可接受的行为是：
        // 保持稳定（不发散、不爆音）、也不要把麦克风信号弄坏。
        let before = rms(&mic_samples);
        let after = rms(&out_samples);
        assert!(
            out_samples.iter().all(|v| *v != i16::MIN),
            "输出不应出现极端值（说明权重发散了）"
        );
        assert!(
            after < before * 2.0,
            "抽头不足时不该把信号放大（{before:.1} -> {after:.1}）"
        );
    }
}
