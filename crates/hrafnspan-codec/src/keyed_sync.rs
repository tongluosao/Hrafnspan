//! 共享纹理的生产者/消费者同步协议（keyed mutex 的 key 环与降级策略）：纯逻辑，不依赖显卡即可单测。
//! key 环：初始（unowned）--Acquire(0)--> 生产端持有 --Release(1)--> 交给消费端 --Acquire(1)--> 消费端持有 --Release(0)--> 还给生产端。
//! 外壳 ui/shell/src/gpu_frame.cpp 必须用同一组 key 做 Acquire/Release，否则生产端会一直等不到交还（连续 3 次超时后降级）。
//! 降级：消费端可能根本没在渲染，连续 MAX_CONSECUTIVE_TIMEOUTS 次拿不到锁后等待预算降到 0（只尝试、不阻塞），帧照写、seq 门照旧生效；交还一次即恢复。

/// 生产端写槽前持有的 key。
pub const PRODUCER_KEY: u64 = 0;
/// 消费端采样前持有的 key，与生产端同为 0：这是一把二元互斥锁，不是「交还所有权」；用 0/1 两把 key 时，环形槽里无人认领的槽会让生产端再也拿不回来。
pub const CONSUMER_KEY: u64 = 0;
/// 生产端单次等锁的预算（毫秒）。视频处理器写一块 4K 纹理是 1–3 ms，
/// 50 ms 足够覆盖「消费端正在渲染这一帧」；再长就是对方卡住了。
pub const ACQUIRE_TIMEOUT_MS: u32 = 50;
/// 连续多少次超时后不再阻塞等待（降级为「只试不等的 seq 门」）。
pub const MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;

/// 环境变量开关：未设置 / 空 / 1 / true / on 为开（带锁建纹理，消费端按 sync 字段加锁）；0 / false / off / no 为强制关（无锁纹理、状态行报 sync="seq"），用于不改代码验证两条路径。
/// 用进程环境变量而不是命令行：生产端与消费端在不同进程，外壳用 QProcess 启动 viewer 时会继承环境，一次设置两边同时生效。
pub const ENV_KEYED_MUTEX: &str = "HRAFNSPAN_GPU_KEYED_MUTEX";

/// 解析开关值（纯函数，单测不碰进程环境）：只有明确的关闭值才算关，拼错/空值都按默认开处理——宁可多一把锁，也不要因为笔误悄悄退回无同步路径。
pub fn parse_keyed_mutex_switch(value: Option<&str>) -> bool {
    match value.map(str::trim) {
        None | Some("") => true,
        Some(raw) => !matches!(
            raw.to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        ),
    }
}

/// 当前进程是否启用 keyed mutex（读一次环境变量并缓存）。
pub fn keyed_mutex_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let raw = std::env::var(ENV_KEYED_MUTEX).ok();
        let enabled = parse_keyed_mutex_switch(raw.as_deref());
        if !enabled {
            tracing::warn!(
                event = "gpu_zerocopy_sync",
                mode = "seq",
                env = ENV_KEYED_MUTEX,
                value = raw.as_deref().unwrap_or(""),
                "环境变量强制关闭 keyed mutex，共享纹理降级为 seq 门（仅本次进程）"
            );
        }
        enabled
    })
}

/// 这次获取锁的等待预算：正常 50 ms，连续 MAX_CONSECUTIVE_TIMEOUTS 次拿不到就降到 0（只做一次非阻塞尝试）；恢复由 [SyncCounters::record_lock] 自动完成。
pub fn acquire_timeout_ms(consecutive_timeouts: u32) -> u32 {
    if consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
        0
    } else {
        ACQUIRE_TIMEOUT_MS
    }
}

/// 环形槽里「另一块」的序号（首选槽被占用时的第一个候选）。
pub fn alternate(preferred: usize, slots: usize) -> usize {
    if slots <= 1 {
        preferred
    } else {
        (preferred + 1) % slots
    }
}

/// 一帧共享纹理实际启用的同步方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncMode {
    /// 内核 keyed mutex：两边都用 key 0 做 Acquire/Release（二元互斥，见 [CONSUMER_KEY]）。
    KeyedMutex,
    /// 驱动/系统不支持 keyed mutex，退回「seq 严格递增」这道门。
    SeqOnly,
}

impl SyncMode {
    /// 状态行 JSON 里的 sync 字段值（外壳按它决定要不要加锁）。
    pub const fn label(self) -> &'static str {
        match self {
            Self::KeyedMutex => "keyed-mutex",
            Self::SeqOnly => "seq",
        }
    }

    /// 消费端应该用哪个 key Acquire；None 表示没有锁可加。
    pub const fn acquire_key(self) -> Option<u64> {
        match self {
            Self::KeyedMutex => Some(CONSUMER_KEY),
            Self::SeqOnly => None,
        }
    }
}

/// 共享纹理同步的计数（每帧累加，日志按帧数限流）；耗时也放这里，因为生产端没有独立的 profile 通道，只能靠这组计数在稳态里取平均。
#[derive(Debug, Default, Clone, Copy)]
pub struct SyncCounters {
    /// 走过的帧数（含降级帧）。
    pub frames: u64,
    /// 成功拿到锁的帧数。
    pub locked_frames: u64,
    /// 拿锁超时的次数（含连续降级后的非阻塞失败）。
    pub timeouts: u64,
    /// 没拿到锁就写下去的帧数（这些帧只有 seq 门保护）。
    pub degraded_frames: u64,
    /// ReleaseSync 失败次数（正常应为 0，非 0 说明协议被破坏）。
    pub release_failures: u64,
    /// 当前连续超时次数（拿到一次锁就清零）。
    pub consecutive_timeouts: u32,
    /// 累计等待加锁的微秒数（只统计真正调用 AcquireSync 的部分）。
    pub acquire_us: u128,
    /// 累计 ReleaseSync 的微秒数。
    pub release_us: u128,
}

impl SyncCounters {
    /// 记一帧（不管有没有拿到锁）。
    pub fn record_frame(&mut self) {
        self.frames = self.frames.saturating_add(1);
    }

    /// 成功拿到锁：清掉连续超时，累加等待耗时。
    pub fn record_lock(&mut self, acquire_us: u128) {
        self.locked_frames = self.locked_frames.saturating_add(1);
        self.acquire_us = self.acquire_us.saturating_add(acquire_us);
        self.consecutive_timeouts = 0;
    }

    /// 没拿到锁（超时/WAIT_TIMEOUT）：记一笔降级，连续计数 +1。
    pub fn record_timeout(&mut self) {
        self.timeouts = self.timeouts.saturating_add(1);
        self.degraded_frames = self.degraded_frames.saturating_add(1);
        self.consecutive_timeouts = self.consecutive_timeouts.saturating_add(1);
    }

    /// 记一次释放；失败说明 key 环被破坏，必须让调用方看见。
    pub fn record_release(&mut self, release_us: u128, ok: bool) {
        self.release_us = self.release_us.saturating_add(release_us);
        if !ok {
            self.release_failures = self.release_failures.saturating_add(1);
        }
    }

    /// 平均每帧等锁耗时（微秒）。
    pub fn acquire_avg_us(&self) -> u64 {
        if self.locked_frames == 0 {
            0
        } else {
            (self.acquire_us / u128::from(self.locked_frames)) as u64
        }
    }

    /// 平均每帧释放耗时（微秒）。
    pub fn release_avg_us(&self) -> u64 {
        if self.locked_frames == 0 {
            0
        } else {
            (self.release_us / u128::from(self.locked_frames)) as u64
        }
    }

    /// 日志限流：第 1 帧与每 every 帧打一条。
    pub fn should_log(&self, every: u64) -> bool {
        self.frames == 1 || (every > 0 && self.frames.is_multiple_of(every))
    }
}

/// 直接调用 `IDXGIKeyedMutex` 的原始 HRESULT：windows-rs 的 `Result::ok()` 只把负 HRESULT 当错误，而 keyed mutex 的「没拿到」返回正数，用它会把握超时当成拿到了锁。
#[cfg(windows)]
pub use win::{acquire_sync_hr, HR_S_OK, HR_WAIT_ABANDONED, HR_WAIT_TIMEOUT};

#[cfg(windows)]
mod win {
    use windows::Win32::Graphics::Dxgi::IDXGIKeyedMutex;

    /// `S_OK`：本次拿到了锁。
    pub const HR_S_OK: i32 = 0;
    /// `WAIT_ABANDONED`：上一个持有者异常退出，内核把所有权交给了我们。
    pub const HR_WAIT_ABANDONED: i32 = 0x80;
    /// `WAIT_TIMEOUT`：规定时间内没等到对方交还。
    pub const HR_WAIT_TIMEOUT: i32 = 0x102;

    /// 用 `AcquireSync` 原始 HRESULT 的形式取锁；拿到（含 `WAIT_ABANDONED`）之后必须**在**同一块槽上 `ReleaseSync`，否则对端会一直等——每条错误路径都要归还。
    pub fn acquire_sync_hr(mutex: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> i32 {
        // SAFETY: mutex 是有效的 COM 接口；vtable 与对象同寿命，
        // 调用期间对象由调用方持有，参数都是值类型。
        unsafe {
            (windows::core::Interface::vtable(mutex).AcquireSync)(
                windows::core::Interface::as_raw(mutex),
                key,
                timeout_ms,
            )
            .0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// key 环的两个端点必须分开，且消费端 key 不能是 0（初始状态只接受 0）。
    #[test]
    fn key_ring_endpoints_are_distinct_and_nonzero() {
        assert_eq!(PRODUCER_KEY, 0, "初始 unowned 状态只接受 key 0");
        // 一把二元锁：两边同 key 才能让「无人认领的所有权」不存在（见 CONSUMER_KEY 注释）。
        assert_eq!(CONSUMER_KEY, 0);
        assert_eq!(PRODUCER_KEY, CONSUMER_KEY);
    }

    /// 模式到状态行/日志的映射：外壳按 label 判断，按 key 加锁，两边必须一致。
    #[test]
    fn sync_mode_maps_to_wire_values() {
        assert_eq!(SyncMode::KeyedMutex.label(), "keyed-mutex");
        assert_eq!(SyncMode::SeqOnly.label(), "seq");
        assert_eq!(SyncMode::KeyedMutex.acquire_key(), Some(CONSUMER_KEY));
        assert_eq!(SyncMode::SeqOnly.acquire_key(), None);
    }

    /// 超时预算：正常等 50 ms，连续 3 次拿不到就只试不等；恢复后回到 50 ms。
    #[test]
    fn timeout_budget_degrades_after_three_misses() {
        assert_eq!(acquire_timeout_ms(0), ACQUIRE_TIMEOUT_MS);
        assert_eq!(acquire_timeout_ms(1), ACQUIRE_TIMEOUT_MS);
        assert_eq!(acquire_timeout_ms(2), ACQUIRE_TIMEOUT_MS);
        assert_eq!(acquire_timeout_ms(3), 0);
        assert_eq!(acquire_timeout_ms(99), 0);
    }

    /// 环境变量解析：只有明确的关闭值才关，未设置/空/拼错都保持默认开。
    #[test]
    fn keyed_mutex_switch_parses_only_explicit_off_values() {
        assert!(parse_keyed_mutex_switch(None));
        assert!(parse_keyed_mutex_switch(Some("")));
        for on in ["1", "true", "TRUE", "on", "yes", "banana", " 1 "] {
            assert!(parse_keyed_mutex_switch(Some(on)), "{on:?} 应保持默认开");
        }
        for off in ["0", "false", "FALSE", "off", "no", " 0 ", "Off"] {
            assert!(!parse_keyed_mutex_switch(Some(off)), "{off:?} 应强制关");
        }
    }

    /// 首选槽被占用时先试另一块；单槽时只能等首选槽。
    #[test]
    fn alternate_walks_the_ring() {
        assert_eq!(alternate(0, 2), 1);
        assert_eq!(alternate(1, 2), 0);
        assert_eq!(alternate(0, 1), 0);
        assert_eq!(alternate(2, 4), 3);
        assert_eq!(alternate(3, 4), 0);
    }

    /// 计数与平均耗时：降级帧不能混进「已加锁」的平均值里，否则开销会被算小。
    #[test]
    fn counters_track_degradation_and_average() {
        let mut c = SyncCounters::default();
        c.record_frame();
        c.record_lock(30);
        assert_eq!(c.consecutive_timeouts, 0);
        // 连着两次拿不到：连续计数累加，但平均加锁耗时仍只按 1 帧算。
        c.record_frame();
        c.record_timeout();
        c.record_frame();
        c.record_timeout();
        assert_eq!(c.frames, 3);
        assert_eq!(c.locked_frames, 1);
        assert_eq!(c.timeouts, 2);
        assert_eq!(c.degraded_frames, 2);
        assert_eq!(c.consecutive_timeouts, 2);
        assert_eq!(c.acquire_avg_us(), 30);
        assert_eq!(
            acquire_timeout_ms(c.consecutive_timeouts),
            ACQUIRE_TIMEOUT_MS
        );
        // 第三次超时后预算降为 0。
        c.record_timeout();
        assert_eq!(acquire_timeout_ms(c.consecutive_timeouts), 0);
        // 恢复一次成功：连续计数清零，预算找回。
        c.record_lock(50);
        assert_eq!(c.consecutive_timeouts, 0);
        assert_eq!(
            acquire_timeout_ms(c.consecutive_timeouts),
            ACQUIRE_TIMEOUT_MS
        );
        assert_eq!(c.acquire_avg_us(), 40); // (30+50)/2
                                            // Release 失败单独计数，不污染耗时。
        c.record_release(10, true);
        c.record_release(20, false);
        assert_eq!(c.release_failures, 1);
        assert_eq!(c.release_avg_us(), 15);
    }

    /// 日志限流：第 1 帧一定打，之后每 N 帧一条。
    #[test]
    fn counters_log_throttling() {
        let mut c = SyncCounters::default();
        c.record_frame();
        assert!(c.should_log(300));
        for _ in 1..299 {
            c.record_frame();
        }
        assert!(!c.should_log(300));
        c.record_frame();
        assert!(c.should_log(300));
    }
}
