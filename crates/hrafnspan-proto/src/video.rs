//! 媒体帧头、分片与重组：大帧（1080p 裸 BGRA 约 8.3 MB）必须分片，分片是帧内的，重组按 frame_id 聚合。

use std::collections::HashMap;

use crate::error::ProtoError;
use crate::message::CodecId;

/// 帧头魔数：字节 "ORVF"。
pub const FRAME_MAGIC: u32 = 0x4F52_5646;
/// 帧头固定长度。
pub const FRAME_HEADER_LEN: usize = 32;
/// 单片默认载荷大小（1 MiB）。
pub const DEFAULT_FRAGMENT_SIZE: usize = 1024 * 1024;
/// 单帧分片数上限，防止恶意帧耗尽内存：QUIC datagram 分片只有约 1 KiB（受最小 MTU 限制），1080p 关键帧可能有几百片，故放宽到 1024（× 1 KiB ≈ 1 MiB）。
pub const MAX_FRAGMENTS: usize = 1024;
/// 同时缓存的不完整帧上限。
pub const MAX_PENDING_FRAMES: usize = 8;

/// 乱序接受窗口：比已完成的最大帧号早不超过这么多帧的仍然收下；重传补回的帧天生比最新帧旧，窗口为 0 会让补发永远无效（16 帧在 30 fps 下约半秒）。
pub const REORDER_WINDOW: u32 = 16;

/// 前向纠错分组大小：每 8 片生成一个校验片，开销 12.5%；1 KiB 分片下约 8 KiB 一股，接近多数家用链路的突发丢包粒度。
pub const FEC_BLOCK: usize = 8;

/// 帧标志位（手工位常量，避免引入额外依赖）。
pub mod flags {
    pub const KEYFRAME: u8 = 1 << 0;
    pub const LAST_FRAGMENT: u8 = 1 << 1;
    /// 这一片是校验片（异或奇偶校验），不是帧数据；不认识的实现会因 frag 字段对不上而忽略，行为退化为「没有 FEC」。
    pub const FEC_PARITY: u8 = 1 << 2;
}

/// 帧头。字段顺序与字节布局固定，改动即破坏兼容性。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    pub frame_id: u32,
    /// 采集时刻，微秒，相对会话起点。
    pub capture_ts_us: u64,
    pub width: u16,
    pub height: u16,
    pub codec: CodecId,
    pub flag_bits: u8,
    pub frag_index: u16,
    pub frag_count: u16,
    /// 校验片的分组大小（每多少片异或出一个校验片）：分组逐帧动态算，接收端按固定值猜边界会救出错片载荷，故必须随校验片传；数据片填 0。
    pub fec_group: u16,
    /// 整帧（未分片前）的载荷字节数。
    pub total_len: u32,
}

impl FrameHeader {
    pub fn is_keyframe(&self) -> bool {
        self.flag_bits & flags::KEYFRAME != 0
    }
    pub fn is_last_fragment(&self) -> bool {
        self.flag_bits & flags::LAST_FRAGMENT != 0
    }
    pub fn is_parity(&self) -> bool {
        self.flag_bits & flags::FEC_PARITY != 0
    }

    pub fn encode(&self) -> [u8; FRAME_HEADER_LEN] {
        let mut b = [0u8; FRAME_HEADER_LEN];
        b[0..4].copy_from_slice(&FRAME_MAGIC.to_le_bytes());
        b[4..8].copy_from_slice(&self.frame_id.to_le_bytes());
        b[8..16].copy_from_slice(&self.capture_ts_us.to_le_bytes());
        b[16..18].copy_from_slice(&self.width.to_le_bytes());
        b[18..20].copy_from_slice(&self.height.to_le_bytes());
        b[20] = self.codec.as_u8();
        b[21] = self.flag_bits;
        b[22..24].copy_from_slice(&self.frag_index.to_le_bytes());
        b[24..26].copy_from_slice(&self.frag_count.to_le_bytes());
        b[26..28].copy_from_slice(&self.fec_group.to_le_bytes());
        b[28..32].copy_from_slice(&self.total_len.to_le_bytes());
        b
    }

    pub fn decode(b: &[u8]) -> Result<Self, ProtoError> {
        if b.len() < FRAME_HEADER_LEN {
            return Err(ProtoError::InvalidLength(b.len() as u32));
        }
        let magic = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if magic != FRAME_MAGIC {
            return Err(ProtoError::BadMagic);
        }
        let codec = CodecId::from_u8(b[20])
            .ok_or_else(|| ProtoError::InvalidFragment("未知编码".into()))?;
        Ok(Self {
            frame_id: u32::from_le_bytes([b[4], b[5], b[6], b[7]]),
            capture_ts_us: u64::from_le_bytes([
                b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15],
            ]),
            width: u16::from_le_bytes([b[16], b[17]]),
            height: u16::from_le_bytes([b[18], b[19]]),
            codec,
            flag_bits: b[21],
            frag_index: u16::from_le_bytes([b[22], b[23]]),
            frag_count: u16::from_le_bytes([b[24], b[25]]),
            fec_group: u16::from_le_bytes([b[26], b[27]]),
            total_len: u32::from_le_bytes([b[28], b[29], b[30], b[31]]),
        })
    }
}

/// 一帧在所有分片间共享的元数据。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameMeta {
    pub width: u16,
    pub height: u16,
    pub codec: CodecId,
    pub keyframe: bool,
}

impl FrameMeta {
    pub fn new(width: u16, height: u16, codec: CodecId, keyframe: bool) -> Self {
        Self {
            width,
            height,
            codec,
            keyframe,
        }
    }
}

/// 把一帧切成若干分片，每个元素 = 帧头(32B) + 该片数据，可直接作为 Video 消息载荷。
pub fn fragment_frame(
    frame_id: u32,
    capture_ts_us: u64,
    meta: FrameMeta,
    payload: &[u8],
    frag_size: usize,
) -> Result<Vec<Vec<u8>>, ProtoError> {
    assert!(frag_size > 0, "分片大小必须为正");
    let total = payload.len();
    let frag_count = total.div_ceil(frag_size).max(1);
    if frag_count > MAX_FRAGMENTS {
        return Err(ProtoError::InvalidFragment(format!(
            "分片数 {} 超过上限 {}",
            frag_count, MAX_FRAGMENTS
        )));
    }
    let mut out = Vec::with_capacity(frag_count);
    for i in 0..frag_count {
        let start = i * frag_size;
        let end = (start + frag_size).min(total);
        let mut bits = 0u8;
        if meta.keyframe {
            bits |= flags::KEYFRAME;
        }
        if i + 1 == frag_count {
            bits |= flags::LAST_FRAGMENT;
        }
        let header = FrameHeader {
            frame_id,
            capture_ts_us,
            width: meta.width,
            height: meta.height,
            codec: meta.codec,
            fec_group: 0,
            flag_bits: bits,
            frag_index: i as u16,
            frag_count: frag_count as u16,
            total_len: total as u32,
        };
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + (end - start));
        buf.extend_from_slice(&header.encode());
        buf.extend_from_slice(&payload[start..end]);
        out.push(buf);
    }
    Ok(out)
}

/// 为一帧的分片生成校验片（异或 FEC），输入是 fragment_frame 的产物，输出可直接作为 datagram 载荷。
/// 满尺寸分片按 group 个一块（尾块 ≥2 片仍有意义），最后那个变长的尾片不参与，否则重建需要额外传长度表。
/// 校验片的帧头：frag_index = 块号，frag_count = 块数，载荷 = 异或结果；接收端靠载荷长度反推分片大小。
pub fn fec_parity(fragments: &[Vec<u8>], group: usize) -> Result<Vec<Vec<u8>>, ProtoError> {
    if group < 2 || fragments.len() < 2 {
        return Ok(Vec::new());
    }
    let first = FrameHeader::decode(&fragments[0])?;
    let frag_size = fragments[0].len() - FRAME_HEADER_LEN;
    // 满尺寸分片的个数：最后一个分片可能更短，不参与校验。
    let covered = fragments
        .iter()
        .filter(|f| f.len() - FRAME_HEADER_LEN == frag_size)
        .count();
    let blocks = covered.div_ceil(group);
    let mut out = Vec::with_capacity(blocks);
    for block in 0..blocks {
        let start = block * group;
        let end = (start + group).min(covered);
        if end - start < 2 {
            // 单片的块：xor 只是一个拷贝，白占带宽。
            continue;
        }
        let mut parity = vec![0u8; frag_size];
        for f in &fragments[start..end] {
            for (dst, src) in parity.iter_mut().zip(&f[FRAME_HEADER_LEN..]) {
                *dst ^= *src;
            }
        }
        let header = FrameHeader {
            frame_id: first.frame_id,
            capture_ts_us: first.capture_ts_us,
            width: first.width,
            height: first.height,
            codec: first.codec,
            flag_bits: (if first.is_keyframe() {
                flags::KEYFRAME
            } else {
                0
            }) | flags::FEC_PARITY,
            frag_index: block as u16,
            frag_count: blocks as u16,
            fec_group: group as u16,
            total_len: first.total_len,
        };
        let mut buf = Vec::with_capacity(FRAME_HEADER_LEN + frag_size);
        buf.extend_from_slice(&header.encode());
        buf.extend_from_slice(&parity);
        out.push(buf);
    }
    Ok(out)
}

/// 关键帧的校验片分组上限：4 片一校验（25% 开销）是划算折中，关键帧丢了要等一整个 GOP 才恢复画面。
pub const KEYFRAME_FEC_GROUP: usize = 4;

/// 按「这一帧到底多脆」加权后的校验分组：关键帧压到 [KEYFRAME_FEC_GROUP]（固定开销换丢包自愈），分组不超过分片数，避免剩余碎片单独成块白占带宽。
/// 返回 0 表示这一帧不做 FEC（分片太少，一块里的单片没有重建价值）。
pub fn weighted_fec_group(base: u8, frag_count: usize, keyframe: bool) -> u8 {
    if base < 2 || frag_count < 2 {
        return 0;
    }
    let mut group = base as usize;
    if keyframe {
        group = group.min(KEYFRAME_FEC_GROUP);
    }
    group = group.min(frag_count);
    if group < 2 {
        0
    } else {
        group as u8
    }
}

/// 组装完成的一帧。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub payload: Vec<u8>,
}

#[derive(Debug)]
struct Pending {
    header: FrameHeader,
    parts: Vec<Option<Vec<u8>>>,
    received: usize,
}

/// 一帧的校验片：分组大小 + 每块的异或结果；分组必须随校验片一起传（[`FrameHeader::fec_group`]），接收端拿固定值切边界只会救出错片载荷。
#[derive(Debug)]
struct ParitySet {
    group: usize,
    blocks: Vec<Option<Vec<u8>>>,
}

/// 分片重组器。按 frame_id 聚合，超时/超量的旧帧被丢弃（延迟优先）。
#[derive(Debug, Default)]
pub struct Reassembler {
    pending: HashMap<u32, Pending>,
    /// 每帧的校验片，按块号索引。帧完成或淘汰时一起清掉。
    parity: HashMap<u32, ParitySet>,
    /// 靠校验片补回来的分片数（诊断）。
    recovered: u64,
    /// 已完成的最大 frame_id，用于界定乱序窗口；它记的是「见过的最新帧」，不是按序交付到的位置——排序与丢帧判断由上层做。
    last_delivered: Option<u32>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    fn is_stale(&self, frame_id: u32) -> bool {
        match self.last_delivered {
            // 已完成的最高帧号往前留一个窗口，窗口内的乱序帧照收（重传靠它生效）。
            Some(last) => last > frame_id.saturating_add(REORDER_WINDOW),
            None => false,
        }
    }

    /// 送入一片。返回 Ok(Some(frame)) 表示该帧已完整。
    /// 过时帧、重复片、元数据非法一律返回 Ok(None) 并静默丢弃。
    pub fn push(&mut self, data: &[u8]) -> Result<Option<Frame>, ProtoError> {
        let header = FrameHeader::decode(data)?;
        if header.is_parity() {
            return self.push_parity(&header, data);
        }
        if header.frag_count == 0 || header.frag_count as usize > MAX_FRAGMENTS {
            return Ok(None);
        }
        if header.frag_index >= header.frag_count {
            return Ok(None);
        }
        if self.is_stale(header.frame_id) {
            return Ok(None);
        }

        let frame_id = header.frame_id;
        let idx = header.frag_index as usize;
        // 分片数必须与这一帧第一片带来的一致：同一帧号上报两套 frag_count 时 parts 长度与 index 对不上，直接索引会 panic，丢弃整帧是唯一安全的处理。
        let mut mismatch = false;
        {
            let entry = match self.pending.get_mut(&frame_id) {
                Some(e) => e,
                None => {
                    if self.pending.len() >= MAX_PENDING_FRAMES {
                        // 丢最旧的（frame_id 最小），它的校验片也一起丢掉。
                        if let Some(oldest) = self.pending.keys().copied().min() {
                            self.pending.remove(&oldest);
                            self.parity.remove(&oldest);
                        }
                    }
                    let parts = vec![None; header.frag_count as usize];
                    self.pending.entry(frame_id).or_insert(Pending {
                        header,
                        parts,
                        received: 0,
                    })
                }
            };
            if entry.parts.len() != header.frag_count as usize {
                mismatch = true;
            } else if entry.parts[idx].is_none() {
                entry.received += 1;
                entry.parts[idx] = Some(data[FRAME_HEADER_LEN..].to_vec());
            }
        }
        if mismatch {
            self.pending.remove(&frame_id);
            return Ok(None);
        }

        // 校验片可能已经把缺口补上了，先试着重建再判断是否完整。
        self.try_fec(frame_id);
        self.finish_if_complete(frame_id)
    }

    /// 送入一个校验片：它可能比数据片早到（同一块里排最后发，UDP 不保证顺序），所以先存下来，等数据片到齐到「只差一个」时再重建。
    fn push_parity(
        &mut self,
        header: &FrameHeader,
        data: &[u8],
    ) -> Result<Option<Frame>, ProtoError> {
        let frame_id = header.frame_id;
        if self.is_stale(frame_id) {
            return Ok(None);
        }
        if header.frag_index as usize >= MAX_FRAGMENTS {
            return Ok(None);
        }
        // 老发送端不填 fec_group，按历史默认的 8 片一组处理（那时也只有这一种分组）。
        let group = if header.fec_group >= 2 {
            header.fec_group as usize
        } else {
            FEC_BLOCK
        };
        let set = self.parity.entry(frame_id).or_insert_with(|| ParitySet {
            group,
            blocks: Vec::new(),
        });
        let idx = header.frag_index as usize;
        if set.blocks.len() <= idx {
            set.blocks.resize(idx + 1, None);
        }
        if set.blocks[idx].is_none() {
            set.blocks[idx] = Some(data[FRAME_HEADER_LEN..].to_vec());
        }
        // 校验片自己不会让帧变完整（它不占数据位），但可能触发一次重建。
        self.try_fec(frame_id);
        self.finish_if_complete(frame_id)
    }

    /// 用已到的校验片补回缺口：每块最多救一片（异或只能抵消一个未知数），多片同块丢失时交给上层的关键帧请求与按帧号补发。
    fn try_fec(&mut self, frame_id: u32) {
        let Some(set) = self.parity.remove(&frame_id) else {
            return;
        };
        if set.blocks.iter().all(|p| p.is_none()) {
            self.parity.insert(frame_id, set);
            return;
        }
        let group = set.group.max(2);
        let (recovered, incomplete) = {
            let Some(pending) = self.pending.get_mut(&frame_id) else {
                self.parity.insert(frame_id, set);
                return;
            };
            // 分片大小取自已收到的满片；一片都没到就退而用校验片长度
            // （校验片长度恒等于分片大小，这是它能自描述的关键）。
            let frag_size = pending
                .parts
                .iter()
                .flatten()
                .map(|p| p.len())
                .max()
                .or_else(|| set.blocks.iter().flatten().map(|p| p.len()).max())
                .unwrap_or(0);
            let mut recovered = 0usize;
            let parts_len = pending.parts.len();
            // checked_div 顺手挡掉 frag_size == 0（数据片与校验片都还没到，无从推断分片大小）。
            if let Some(raw_count) = (pending.header.total_len as usize).checked_div(frag_size) {
                // 算出的片数必须夹到 parts 长度：frag_size 与 total_len 都被改坏时会除出比实际分片表更长的片数，直接切片就越界。
                let full_count = raw_count.min(parts_len);
                for (block, parity) in set.blocks.iter().enumerate() {
                    let Some(parity) = parity else { continue };
                    // 块边界必须用发送端写在帧头里的分组，不能拿常量 FEC_BLOCK 猜：
                    // 分组逐帧变化（关键帧 4、自适应后可到 2），猜错就会把别的片异或进来。
                    let start = block * group;
                    let end = (start + group).min(full_count);
                    if start >= end {
                        continue;
                    }
                    let span = &pending.parts[start..end];
                    let missing: Vec<usize> = span
                        .iter()
                        .enumerate()
                        .filter(|(_, p)| p.is_none())
                        .map(|(i, _)| start + i)
                        .collect();
                    if missing.len() != 1 {
                        continue;
                    }
                    let idx = missing[0];
                    let mut buf = parity.clone();
                    for (i, part) in span.iter().enumerate() {
                        if start + i == idx {
                            continue;
                        }
                        if let Some(v) = part {
                            for (dst, src) in buf.iter_mut().zip(v.iter()) {
                                *dst ^= *src;
                            }
                        }
                    }
                    pending.parts[idx] = Some(buf);
                    pending.received += 1;
                    recovered += 1;
                }
            }
            (recovered, pending.received < pending.parts.len())
        };
        self.recovered += recovered as u64;
        if incomplete {
            // 还没齐：校验片留着，后面的数据片到了可能又凑出"只差一个"。
            self.parity.insert(frame_id, set);
        }
    }
    /// 若该帧已齐全则交付，并清掉它的校验片与缓存。
    fn finish_if_complete(&mut self, frame_id: u32) -> Result<Option<Frame>, ProtoError> {
        let complete = self
            .pending
            .get(&frame_id)
            .map(|p| p.received >= p.parts.len())
            .unwrap_or(false);
        if !complete {
            return Ok(None);
        }
        self.parity.remove(&frame_id);
        let done = self.pending.remove(&frame_id).expect("刚查过存在");
        let mut payload = Vec::with_capacity(done.header.total_len as usize);
        for p in done.parts {
            match p {
                Some(v) => payload.extend_from_slice(&v),
                None => return Ok(None),
            }
        }
        if payload.len() != done.header.total_len as usize {
            return Err(ProtoError::InvalidFragment(format!(
                "整帧长度不符: 期望 {} 实际 {}",
                done.header.total_len,
                payload.len()
            )));
        }
        self.last_delivered = Some(done.header.frame_id);
        Ok(Some(Frame {
            header: done.header,
            payload,
        }))
    }

    /// 靠校验片救回来的分片总数（诊断用：证明 FEC 真的在工作，而不是碰巧没丢）。
    pub fn recovered(&self) -> u64 {
        self.recovered
    }

    /// 当前缓存的不完整帧数量（用于诊断）。
    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_payload(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8).collect()
    }

    fn frags_for(payload: &[u8], frag: usize) -> (Vec<Vec<u8>>, FrameMeta) {
        let meta = FrameMeta::new(64, 64, CodecId::RawBgra, true);
        let frags = fragment_frame(7, 0, meta, payload, frag).expect("分片失败");
        (frags, meta)
    }

    /// 分组大小必须跟着校验片走：块边界一错，救回来的就是别的片异或出的垃圾，拼出的帧头合法而载荷是坏的。
    #[test]
    fn fec_honours_the_group_size_written_in_the_parity_header() {
        for group in [2usize, 4, 8] {
            let payload = make_payload(16 * 1024);
            let (frags, _) = frags_for(&payload, 1024);
            assert_eq!(frags.len(), 16);
            let parity = fec_parity(&frags, group).expect("生成校验片失败");
            assert_eq!(parity.len(), 16usize.div_ceil(group));
            // 每个块丢第一个片：分组对齐时每块都能救回来。
            let mut reasm = Reassembler::new();
            let mut done = None;
            for (i, f) in frags.iter().enumerate() {
                if i % group == 0 {
                    continue;
                }
                if let Some(frame) = reasm.push(f).expect("推送分片失败") {
                    done = Some(frame);
                    break;
                }
            }
            for p in &parity {
                if let Some(frame) = reasm.push(p).expect("推送校验片失败") {
                    done = Some(frame);
                    break;
                }
            }
            let frame = done.unwrap_or_else(|| panic!("group={group} 时没有把帧救回来"));
            assert_eq!(
                frame.payload, payload,
                "group={group} 救回来的载荷必须逐字节相同"
            );
        }
    }
    #[test]
    fn fec_recovers_single_lost_fragment() {
        let payload = make_payload(20 * 1024);
        let (frags, _) = frags_for(&payload, 1024);
        assert_eq!(frags.len(), 20);
        let parity = fec_parity(&frags, FEC_BLOCK).expect("生成校验片失败");
        // 20 片 / 每块 8 片 → 3 块（8、8、4），第三块 4 片也值得救。
        assert_eq!(parity.len(), 3);

        let mut re = Reassembler::new();
        // 先送校验片：它比数据片早到也必须能工作。
        for q in &parity[..1] {
            assert!(re.push(q).expect("送校验片失败").is_none());
        }
        let mut done = None;
        for (i, f) in frags.iter().enumerate() {
            if i == 5 {
                continue; // 丢掉第 5 片（落在第 0 块）
            }
            if let Some(frame) = re.push(f).expect("送分片失败") {
                done = Some(frame);
            }
        }
        let frame = done.expect("校验片应该补回丢的那一片");
        assert_eq!(frame.payload, payload);
        assert_eq!(re.recovered(), 1);
    }

    #[test]
    fn weighted_fec_group_protects_keyframes_and_small_frames() {
        // 关键帧：分组压到 4，一帧几十片也按 4 片一块（25% 开销换"丢一片能自愈"）。
        assert_eq!(weighted_fec_group(FEC_BLOCK as u8, 60, true), 4);
        // P 帧：完全按控制端下发的强度走。
        assert_eq!(weighted_fec_group(FEC_BLOCK as u8, 60, false), 8);
        // 小帧：分组收敛到分片数，整帧一块校验，不留"单片的块"。
        assert_eq!(weighted_fec_group(FEC_BLOCK as u8, 3, false), 3);
        // 只是一片：xor 等于拷贝，不做校验。
        assert_eq!(weighted_fec_group(FEC_BLOCK as u8, 1, false), 0);
        // 关闭（0）或非法的 1 都当关闭处理。
        assert_eq!(weighted_fec_group(0, 60, true), 0);
        assert_eq!(weighted_fec_group(1, 60, false), 0);
        // 关键帧本身很小：也不能把分组撑到片数之上。
        assert_eq!(weighted_fec_group(FEC_BLOCK as u8, 3, true), 3);
    }

    #[test]
    fn fec_gives_up_when_two_in_one_block_lost() {
        let payload = make_payload(20 * 1024);
        let (frags, _) = frags_for(&payload, 1024);
        let parity = fec_parity(&frags, FEC_BLOCK).expect("生成校验片失败");
        let mut re = Reassembler::new();
        let mut done = None;
        for (i, f) in frags.iter().enumerate() {
            // 同一块里丢两片：异或无法解出两个未知数。
            if i == 2 || i == 6 {
                continue;
            }
            if let Some(frame) = re.push(f).expect("送分片失败") {
                done = Some(frame);
            }
        }
        for q in &parity {
            if let Some(frame) = re.push(q).expect("送校验片失败") {
                done = Some(frame);
            }
        }
        assert!(done.is_none(), "一块丢两片不该被救回来");
        assert_eq!(re.recovered(), 0);
    }

    #[test]
    fn fec_skips_tail_fragment_and_single_fragment_frames() {
        // 单片帧没有校验片：异或一个拷贝等于白占带宽。
        let (one, _) = frags_for(&make_payload(100), 1024);
        assert_eq!(one.len(), 1);
        assert!(fec_parity(&one, FEC_BLOCK).expect("生成校验片").is_empty());

        // 2500 字节 = 1024 + 1024 + 452：尾片不参与校验，前两片同块出 1 个校验片。
        let (frags, _) = frags_for(&make_payload(2500), 1024);
        assert_eq!(frags.len(), 3);
        let parity = fec_parity(&frags, FEC_BLOCK).expect("生成校验片");
        assert_eq!(parity.len(), 1);
        assert_eq!(parity[0].len(), FRAME_HEADER_LEN + 1024);
    }

    #[test]
    fn header_roundtrip() {
        let h = FrameHeader {
            frame_id: 42,
            capture_ts_us: 123_456_789,
            width: 1920,
            height: 1080,
            codec: CodecId::H264AnnexB,
            flag_bits: flags::KEYFRAME | flags::LAST_FRAGMENT,
            frag_index: 3,
            frag_count: 9,
            total_len: 8_294_400,
            fec_group: 0,
        };
        let decoded = FrameHeader::decode(&h.encode()).expect("解码失败");
        assert_eq!(h, decoded);
        assert!(decoded.is_keyframe());
    }

    #[test]
    fn bad_magic_rejected() {
        let mut b = [0u8; FRAME_HEADER_LEN];
        b[0] = 0xFF;
        assert_eq!(FrameHeader::decode(&b), Err(ProtoError::BadMagic));
    }

    #[test]
    fn short_header_rejected() {
        assert!(matches!(
            FrameHeader::decode(&[0u8; 10]),
            Err(ProtoError::InvalidLength(_))
        ));
    }

    #[test]
    fn fragment_and_reassemble_single() {
        let payload = make_payload(100);
        let frags = fragment_frame(
            1,
            0,
            FrameMeta::new(1920, 1080, CodecId::RawBgra, true),
            &payload,
            1024,
        )
        .expect("分片失败");
        assert_eq!(frags.len(), 1);
        let mut re = Reassembler::new();
        let frame = re.push(&frags[0]).expect("重组失败").expect("应当完整");
        assert_eq!(frame.payload, payload);
        assert!(frame.header.is_keyframe());
    }

    #[test]
    fn fragment_and_reassemble_multi_out_of_order() {
        let payload = make_payload(5_000);
        let mut frags = fragment_frame(
            7,
            999,
            FrameMeta::new(2560, 1440, CodecId::H264AnnexB, false),
            &payload,
            1024,
        )
        .expect("分片失败");
        assert_eq!(frags.len(), 5);
        frags.reverse();
        let mut re = Reassembler::new();
        let mut result = None;
        for f in &frags {
            if let Some(frame) = re.push(f).expect("重组失败") {
                result = Some(frame);
            }
        }
        let frame = result.expect("乱序也必须能重组");
        assert_eq!(frame.payload, payload);
        assert_eq!(frame.header.width, 2560);
    }

    #[test]
    fn stale_frame_dropped() {
        let payload = make_payload(64);
        let mut re = Reassembler::new();
        let f1 = fragment_frame(
            10,
            0,
            FrameMeta::new(8, 8, CodecId::RawBgra, true),
            &payload,
            1024,
        )
        .unwrap();
        assert!(re.push(&f1[0]).unwrap().is_some());
        // 窗口内的乱序帧仍要收下：重传补回来的帧天生比最新帧旧
        let f9 = fragment_frame(
            9,
            0,
            FrameMeta::new(8, 8, CodecId::RawBgra, true),
            &payload,
            1024,
        )
        .unwrap();
        assert!(
            re.push(&f9[0]).unwrap().is_some(),
            "窗口内的乱序帧必须能被重组（否则重传永远无效）"
        );

        // 窗口外（落后超过 REORDER_WINDOW 帧）才是真的过时
        let mut re = Reassembler::new();
        let newest = fragment_frame(
            100,
            0,
            FrameMeta::new(8, 8, CodecId::RawBgra, true),
            &payload,
            1024,
        )
        .unwrap();
        assert!(re.push(&newest[0]).unwrap().is_some());
        let ancient = fragment_frame(
            100 - REORDER_WINDOW - 1,
            0,
            FrameMeta::new(8, 8, CodecId::RawBgra, true),
            &payload,
            1024,
        )
        .unwrap();
        assert!(
            re.push(&ancient[0]).unwrap().is_none(),
            "落后超过窗口的帧必须被丢弃"
        );
    }

    #[test]
    fn zero_length_payload_still_produces_one_fragment() {
        let frags = fragment_frame(
            1,
            0,
            FrameMeta::new(8, 8, CodecId::RawBgra, true),
            &[],
            1024,
        )
        .unwrap();
        assert_eq!(frags.len(), 1);
        let mut re = Reassembler::new();
        let frame = re.push(&frags[0]).unwrap().unwrap();
        assert!(frame.payload.is_empty());
    }

    #[test]
    fn too_many_fragments_rejected() {
        let payload = make_payload(MAX_FRAGMENTS * 16 + 1);
        let err = fragment_frame(
            1,
            0,
            FrameMeta::new(8, 8, CodecId::RawBgra, true),
            &payload,
            16,
        )
        .unwrap_err();
        assert!(matches!(err, ProtoError::InvalidFragment(_)));
    }

    #[test]
    fn fec_block_beyond_parts_is_not_indexed() {
        // total_len 与 frag_count 被改坏时，除出的片数或 index 会超出 parts 长度：必须夹到声明片数并按「整帧长度不符」拒绝，而不是 panic。
        let base = FrameHeader {
            frame_id: 11,
            capture_ts_us: 0,
            width: 64,
            height: 64,
            codec: CodecId::RawBgra,
            flag_bits: 0,
            frag_index: 0,
            frag_count: 2,
            total_len: 4000,
            fec_group: 0,
        };
        let mut data = base.encode().to_vec();
        data.extend_from_slice(&[1, 2, 3, 4]);
        let parity_header = FrameHeader {
            flag_bits: flags::FEC_PARITY,
            ..base
        };
        let mut parity = parity_header.encode().to_vec();
        parity.extend_from_slice(&[9, 9, 9, 9]);

        let mut re = Reassembler::new();
        assert!(re.push(&data).unwrap().is_none());
        let result = re.push(&parity);
        assert!(
            result.is_err(),
            "拼出来的长度对不上声明，必须拒绝而不是交付"
        );
    }

    #[test]
    fn mixed_fragment_counts_are_dropped_instead_of_panicking() {
        // 同一帧号先声明 frag_count=2，再来一片声明 frag_count=9 / index=8：直接拿 index 索引 parts 会越界，必须丢弃整帧。
        let base = FrameHeader {
            frame_id: 9,
            capture_ts_us: 0,
            width: 64,
            height: 64,
            codec: CodecId::RawBgra,
            flag_bits: 0,
            frag_index: 0,
            frag_count: 2,
            total_len: 8,
            fec_group: 0,
        };
        let mut first = base.encode().to_vec();
        first.extend_from_slice(&[1, 2, 3, 4]);
        let hostile_header = FrameHeader {
            frag_index: 8,
            frag_count: 9,
            ..base
        };
        let mut hostile = hostile_header.encode().to_vec();
        hostile.extend_from_slice(&[5, 6, 7, 8]);

        let mut re = Reassembler::new();
        assert!(re.push(&first).unwrap().is_none());
        assert!(
            re.push(&hostile).unwrap().is_none(),
            "分片数对不上的帧必须整帧丢弃"
        );
        assert_eq!(re.pending_count(), 0, "丢弃后不该留下半成品");
    }

    #[test]
    fn garbage_does_not_panic() {
        let mut re = Reassembler::new();
        for seed in 0u8..=255 {
            let junk = vec![seed; 40];
            let _ = re.push(&junk);
        }
    }
}
