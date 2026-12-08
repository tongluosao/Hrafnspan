//! key 环与降级路径的集成测试（不需要显卡）：`sync`/`key` 是跨进程协议（Rust 生产端 ↔ Qt 外壳），这里的断言就是那份 wire 合同的锁版。

use hrafnspan_codec::keyed_sync::{
    acquire_timeout_ms, alternate, SyncCounters, SyncMode, ACQUIRE_TIMEOUT_MS, CONSUMER_KEY,
    MAX_CONSECUTIVE_TIMEOUTS, PRODUCER_KEY,
};
use hrafnspan_codec::GpuSync;

/// key 协议必须和外壳（ui/shell/src/gpu_frame.cpp）一致：两边都用 key 0 的二元互斥；`sync` 的字符串就是外壳分支用的字面量。
#[test]
fn key_ring_matches_the_shell_protocol() {
    assert_eq!(PRODUCER_KEY, 0, "初始 unowned 状态只接受 key 0");
    assert_eq!(CONSUMER_KEY, 0, "一把二元锁，两边同 key");

    assert_eq!(SyncMode::KeyedMutex.label(), "keyed-mutex");
    assert_eq!(SyncMode::SeqOnly.label(), "seq");
    assert_eq!(SyncMode::KeyedMutex.acquire_key(), Some(CONSUMER_KEY));
    assert_eq!(SyncMode::SeqOnly.acquire_key(), None);

    // GpuFrame 上携带的那份协议（状态行 JSON 的 sync/key 就是它）。
    let keyed = GpuSync::KeyedMutex { key: CONSUMER_KEY };
    assert_eq!(keyed.as_str(), "keyed-mutex");
    assert_eq!(keyed.acquire_key(), Some(CONSUMER_KEY));
    assert_eq!(GpuSync::SeqOnly.as_str(), "seq");
    assert_eq!(GpuSync::SeqOnly.acquire_key(), None);
}

/// 消费端连续缺席：前 MAX_CONSECUTIVE_TIMEOUTS 帧还愿意阻塞等待，之后降级为「只试不等」；消费端回来一次，握手与等待预算都恢复。
#[test]
fn producer_degrades_after_consecutive_absences_then_recovers() {
    let mut counters = SyncCounters::default();
    for frame in 0..u64::from(MAX_CONSECUTIVE_TIMEOUTS) {
        assert_eq!(
            acquire_timeout_ms(counters.consecutive_timeouts),
            ACQUIRE_TIMEOUT_MS,
            "第 {frame} 帧仍应愿意等一次"
        );
        counters.record_frame();
        counters.record_timeout();
    }
    // 第三次超时之后：预算降到 0，每帧不再白等 50 ms。
    assert_eq!(acquire_timeout_ms(counters.consecutive_timeouts), 0);
    assert_eq!(
        counters.degraded_frames,
        u64::from(MAX_CONSECUTIVE_TIMEOUTS)
    );
    // 帧数照走：降级的是保护强度，不是出帧。
    assert_eq!(counters.frames, u64::from(MAX_CONSECUTIVE_TIMEOUTS));

    // 消费端回来一次：连续计数清零，预算恢复。
    counters.record_lock(7);
    assert_eq!(counters.consecutive_timeouts, 0);
    assert_eq!(
        acquire_timeout_ms(counters.consecutive_timeouts),
        ACQUIRE_TIMEOUT_MS
    );
}

/// 降级帧不能混进「加锁耗时」的平均值：否则验收里那个每帧开销会被算小。
/// Release 失败单独计数（非 0 说明 key 环被破坏）。
#[test]
fn degraded_frames_do_not_pollute_lock_overhead() {
    let mut counters = SyncCounters::default();
    counters.record_frame();
    counters.record_lock(10);
    counters.record_frame();
    counters.record_timeout();
    counters.record_frame();
    counters.record_timeout();
    counters.record_frame();
    counters.record_lock(30);

    assert_eq!(counters.locked_frames, 2);
    assert_eq!(counters.degraded_frames, 2);
    assert_eq!(counters.acquire_avg_us(), 20); // (10+30)/2，不含降级帧
    assert_eq!(counters.release_failures, 0);

    counters.record_release(4, true);
    counters.record_release(6, false);
    assert_eq!(counters.release_failures, 1);
    assert_eq!(counters.release_avg_us(), 5);
}

/// 备选槽必须留在环里；连续调用会走遍所有槽（不会卡在同一块上）。
#[test]
fn alternate_stays_inside_the_ring() {
    for slots in 1..=4usize {
        for preferred in 0..slots {
            let other = alternate(preferred, slots);
            assert!(
                other < slots,
                "slots={slots} preferred={preferred} other={other}"
            );
        }
        // 从 0 开始连续取备选：走 slots 步必须回到起点，且中途不越界。
        let mut current = 0usize;
        let mut visited = vec![current];
        for _ in 0..slots {
            current = alternate(current, slots);
            assert!(current < slots);
            if !visited.contains(&current) {
                visited.push(current);
            }
        }
        assert_eq!(current, 0, "slots={slots} 绕一圈应回到起点");
        assert_eq!(
            visited.len(),
            slots,
            "slots={slots} 应走遍每一块槽: {visited:?}"
        );
    }
}

/// 日志限流：首帧一条，之后每 300 帧一条（10 秒 @30fps），不能逐帧刷。
#[test]
fn sync_statistics_log_is_throttled() {
    let mut counters = SyncCounters::default();
    counters.record_frame(); // 第 1 帧
    assert!(counters.should_log(300));
    for _ in 1..299 {
        counters.record_frame(); // 到第 299 帧
    }
    assert!(!counters.should_log(300));
    counters.record_frame(); // 第 300 帧
    assert!(counters.should_log(300));
}
