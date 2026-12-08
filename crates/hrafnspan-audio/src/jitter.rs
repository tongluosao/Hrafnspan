//! 播放抖动缓冲：把乱序、迟到、重复的包整理成「按序、按点播放」的序列。
//!
//! 缓冲几个包（默认 60 ms）换取稳定节奏，代价是固定 60 ms 延迟——直接收到就写声卡会让设备缓冲区
//! 一会儿溢出一会儿欠载，听起来是断续爆音。边界行为都是显式的：重复包丢掉、太旧的包丢掉、缺口报成
//! None（由调用方做 PLC）、积压超过上限丢最旧的（宁可丢 20 ms，也不要越放越晚）。

use std::collections::BTreeMap;

use crate::FRAME_MS;

/// 起播前先攒几包：60 ms 能吃掉绝大多数抖动，又不至于让人听出延迟。
pub const DEFAULT_TARGET_FRAMES: usize = 3;
/// 积压上限 300 ms：再多说明链路已经坏到缓冲救不了，丢最旧的保住"现在"。
pub const DEFAULT_MAX_FRAMES: usize = 15;
/// 帧号跳变超过 1 秒视为换了时间轴（对端重启、长时间断流后恢复），直接重新对齐。
pub const RESYNC_JUMP: u32 = 1000 / FRAME_MS;

/// 一包的落点。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushOutcome {
    Queued,
    /// 已经在队列里（网络重复、或补发重复）。
    Duplicate(u32),
    /// 比当前播放位置还旧：再放就会让时间轴倒退。
    TooOld(u32),
}

/// 一次出队的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Popped {
    pub seq: u32,
    /// None 表示这一帧丢了（缺口），调用方要补一帧 PLC 或静音，保持时间轴。
    pub data: Option<Vec<u8>>,
}

pub struct JitterBuffer {
    target: usize,
    max: usize,
    packets: BTreeMap<u32, Vec<u8>>,
    next: Option<u32>,
    started: bool,
    /// 因积压被丢掉的包数：这是唯一会造成"声音缺一小段"的内部丢包。
    dropped: u64,
}

impl JitterBuffer {
    pub fn new(target_frames: usize, max_frames: usize) -> Self {
        Self {
            target: target_frames.max(1),
            max: max_frames.max(target_frames).max(1),
            packets: BTreeMap::new(),
            next: None,
            started: false,
            dropped: 0,
        }
    }

    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_TARGET_FRAMES, DEFAULT_MAX_FRAMES)
    }

    pub fn buffered(&self) -> usize {
        self.packets.len()
    }

    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// 攒够 target 帧才能起播；否则每来一包就播一包，缓冲等于没有。
    pub fn can_start(&self) -> bool {
        self.started || self.packets.len() >= self.target
    }

    /// 强制起播：流已经结束（对端 Bye）时不能一直等攒够 target。
    pub fn start(&mut self) {
        self.started = true;
    }

    pub fn push(&mut self, seq: u32, data: Vec<u8>) -> PushOutcome {
        if let Some(next) = self.next {
            if seq < next {
                return PushOutcome::TooOld(seq);
            }
            if seq > next.saturating_add(RESYNC_JUMP) {
                // 时间轴跳了一大截：旧队列里的包已经过时，清掉重新对齐。
                self.packets.clear();
                self.next = Some(seq);
            }
        } else {
            self.next = Some(seq);
        }
        if self.packets.contains_key(&seq) {
            return PushOutcome::Duplicate(seq);
        }
        self.packets.insert(seq, data);
        // 积压超限：丢最旧的。丢新的会让播放位置卡住，丢旧的只损失已经过时的内容。
        while self.packets.len() > self.max {
            if let Some(oldest) = self.packets.keys().next().copied() {
                self.packets.remove(&oldest);
                self.dropped += 1;
                if let Some(next) = self.next {
                    if oldest >= next {
                        // 被丢的正是下一个要放的包：播放位置越过它，由调用方补 PLC。
                        self.next = Some(oldest.saturating_add(1));
                    }
                }
            } else {
                break;
            }
        }
        PushOutcome::Queued
    }

    /// 看一眼「下一个要放的包」的字节（不改队列）。
    /// 只用于带内 FEC：它只对紧随其后的那一帧有效，所以只暴露紧邻的一包，不做任意回看。
    pub fn peek_next(&self) -> Option<&[u8]> {
        let next = self.next?;
        self.packets.get(&next).map(|v| v.as_slice())
    }

    /// 取出下一帧。返回 None 表示队列空（欠载），Some 里 data 为 None 表示缺口。
    pub fn pop(&mut self) -> Option<Popped> {
        if !self.started {
            if !self.can_start() {
                return None;
            }
            self.started = true;
        }
        let next = self.next?;
        if let Some(data) = self.packets.remove(&next) {
            self.next = Some(next.wrapping_add(1));
            return Some(Popped {
                seq: next,
                data: Some(data),
            });
        }
        let Some(&smallest) = self.packets.keys().next() else {
            // 队列空：欠载。时间轴由调用方补一帧，不在这里推进 next。
            return None;
        };
        // 有更靠前的包却缺了 next：报一次缺口（调用方补一帧），把播放位置推到
        // 最近的可播包。跳跃过大也走同一条路——反正已经被丢光了，继续等只会越放越晚。
        self.next = Some(smallest);
        Some(Popped {
            seq: next,
            data: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(tag: u8) -> Vec<u8> {
        vec![tag]
    }

    #[test]
    fn waits_for_target_before_playing() {
        let mut buf = JitterBuffer::new(3, 10);
        buf.push(0, data(0));
        assert!(!buf.can_start());
        assert_eq!(buf.pop(), None);
        buf.push(1, data(1));
        buf.push(2, data(2));
        assert!(buf.can_start());
        assert_eq!(
            buf.pop(),
            Some(Popped {
                seq: 0,
                data: Some(data(0))
            })
        );
        assert_eq!(
            buf.pop(),
            Some(Popped {
                seq: 1,
                data: Some(data(1))
            })
        );
        assert_eq!(
            buf.pop(),
            Some(Popped {
                seq: 2,
                data: Some(data(2))
            })
        );
        assert_eq!(buf.pop(), None);
    }

    #[test]
    fn reorders_out_of_order_packets() {
        let mut buf = JitterBuffer::new(2, 10);
        assert_eq!(buf.push(0, data(0)), PushOutcome::Queued);
        assert_eq!(buf.push(2, data(2)), PushOutcome::Queued);
        assert_eq!(buf.push(1, data(1)), PushOutcome::Queued);
        buf.start();
        assert_eq!(buf.pop().unwrap().data, Some(data(0)));
        assert_eq!(buf.pop().unwrap().data, Some(data(1)));
        assert_eq!(buf.pop().unwrap().data, Some(data(2)));
    }

    #[test]
    fn duplicate_is_rejected() {
        let mut buf = JitterBuffer::new(1, 10);
        buf.push(0, data(0));
        assert_eq!(buf.push(0, data(9)), PushOutcome::Duplicate(0));
        buf.start();
        assert_eq!(buf.pop().unwrap().data, Some(data(0)));
    }

    #[test]
    fn too_old_packet_is_dropped() {
        let mut buf = JitterBuffer::new(1, 10);
        buf.push(0, data(0));
        buf.push(1, data(1));
        buf.start();
        assert_eq!(buf.pop().unwrap().data, Some(data(0)));
        assert_eq!(buf.push(0, data(0)), PushOutcome::TooOld(0));
    }

    #[test]
    fn gap_is_reported_once_then_playback_continues() {
        let mut buf = JitterBuffer::new(1, 10);
        buf.push(0, data(0));
        buf.push(2, data(2));
        buf.start();
        assert_eq!(buf.pop().unwrap().data, Some(data(0)));
        // 缺 1：报一次缺口，让调用方补一帧 PLC。
        assert_eq!(buf.pop(), Some(Popped { seq: 1, data: None }));
        assert_eq!(buf.pop().unwrap().data, Some(data(2)));
    }

    #[test]
    fn overflow_drops_oldest_and_keeps_playing() {
        let mut buf = JitterBuffer::new(1, 3);
        for seq in 0..6u32 {
            buf.push(seq, data(seq as u8));
        }
        assert_eq!(buf.buffered(), 3);
        assert_eq!(buf.dropped(), 3);
        buf.start();
        // 丢的是最旧的三包：播放从 3 开始，不会倒退也不会卡住。
        assert_eq!(buf.pop().unwrap().seq, 3);
    }

    #[test]
    fn peek_next_shows_the_packet_after_a_gap() {
        let mut buf = JitterBuffer::new(1, 10);
        buf.push(0, data(0));
        buf.push(2, data(2));
        buf.start();
        assert_eq!(buf.pop().unwrap().data, Some(data(0)));
        // 缺口刚报出来，播放位置已经推到 2：peek 必须是那一包，而且不能把它取走。
        assert_eq!(buf.pop(), Some(Popped { seq: 1, data: None }));
        assert_eq!(buf.peek_next(), Some(&data(2)[..]));
        assert_eq!(buf.pop().unwrap().data, Some(data(2)));
        assert_eq!(buf.peek_next(), None);
    }

    #[test]
    fn big_jump_resyncs_instead_of_stalling() {
        let mut buf = JitterBuffer::new(1, 10);
        buf.push(0, data(0));
        buf.push(RESYNC_JUMP + 100, data(7));
        buf.start();
        assert_eq!(buf.pop().unwrap().data, Some(data(7)));
    }
}
