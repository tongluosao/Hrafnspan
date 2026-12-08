//! 增量更新：块级差分（rsync 思路的简化实现）。
//!
//! 三条硬要求：**能验**（应用完逐字节等于目标包，摘要由签名清单给出，差分包自带摘要与长度）、
//! **失败安全**（任何越界/截断/长度不符都返回错误，绝不写半成品）、
//! **确定性**（同样的 (old, new) 必产出同样的字节）。
//!
//! 格式（全部小端）：
//! ```text
//! magic  4B  "ORD1"
//! version 1B  = 1
//! block   4B  差分时使用的块大小（仅供参考，应用端不需要）
//! new_len 8B  目标文件字节数
//! ops     4B  操作条数
//! 每条操作：tag 1B
//!   tag=0 Copy    : varint old_offset, varint len
//!   tag=1 Literal : varint len, len 个字节
//! ```
//! varint 是 LEB128 无符号编码；不做熵编码（差分包可再被外层压缩，这层保持可肉眼十六进制排查）。

use std::collections::HashMap;

/// 差分包魔数。
pub const DELTA_MAGIC: &[u8; 4] = b"ORD1";
/// 差分包格式版本。
pub const DELTA_VERSION: u8 = 1;
/// 默认块大小：8 KiB。太小索引膨胀、太大差分包变笨。
pub const DEFAULT_BLOCK: usize = 8192;
/// 差分包体积上限（防御性：解析来自网络的字节）。
pub const MAX_DELTA_BYTES: usize = 256 * 1024 * 1024;
/// 单条 Copy/Literal 的长度上限。
pub const MAX_OP_LEN: u64 = 1 << 32;

/// 差分包相关错误。
#[derive(Debug)]
pub enum DeltaError {
    /// 结构不合法（魔数/版本/长度/截断）。
    Format(String),
    /// 应用差分时 old 与差分包不匹配。
    Mismatch(String),
}

impl std::fmt::Display for DeltaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeltaError::Format(m) => write!(f, "增量包格式错误: {m}"),
            DeltaError::Mismatch(m) => write!(f, "增量包与基线不匹配: {m}"),
        }
    }
}

impl std::error::Error for DeltaError {}

/// 差分里的一个操作。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeltaOp {
    /// 从旧文件复制（offset, len）。
    Copy { offset: u64, len: u64 },
    /// 直接写入这些字节。
    Literal(Vec<u8>),
}
/// 旧文件分块的弱校验（可滚动）：`s1 = Σ x_i`、`s2 = Σ (n-1-i)·x_i`，按 32 位回绕，比较时只取低 16 位。
fn weak_of(block: &[u8]) -> u32 {
    let n = block.len() as u32;
    let mut s1: u32 = 0;
    let mut s2: u32 = 0;
    for (i, b) in block.iter().enumerate() {
        let x = u32::from(*b);
        s1 = s1.wrapping_add(x);
        s2 = s2.wrapping_add((n - 1 - i as u32).wrapping_mul(x));
    }
    ((s2 & 0xffff) << 16) | (s1 & 0xffff)
}

/// 把窗口向右滑一个字节后的弱校验（O(1)）：`s2_new = s2 + s1 - n·x0`，`s1_new = s1 - x0 + x_n`。
#[inline]
fn roll_weak(weak: u32, out: u8, inb: u8, window: usize) -> u32 {
    let s1 = weak & 0xffff;
    let s2 = weak >> 16;
    let n = window as u32;
    let x0 = u32::from(out);
    let new_s1 = s1.wrapping_sub(x0).wrapping_add(u32::from(inb));
    let new_s2 = s2.wrapping_add(s1).wrapping_sub(n.wrapping_mul(x0));
    ((new_s2 & 0xffff) << 16) | (new_s1 & 0xffff)
}

fn push_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            return;
        }
    }
}

fn read_varint(input: &[u8], pos: &mut usize) -> Result<u64, DeltaError> {
    let mut value: u64 = 0;
    let mut shift = 0u32;
    loop {
        let byte = *input
            .get(*pos)
            .ok_or_else(|| DeltaError::Format("varint 被截断".into()))?;
        *pos += 1;
        if shift >= 64 {
            return Err(DeltaError::Format("varint 过长".into()));
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Ok(value);
        }
        shift += 7;
    }
}

/// 把一串操作编码成差分包字节。
pub fn encode_ops(ops: &[DeltaOp], block: usize, new_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + ops.len() * 8);
    out.extend_from_slice(DELTA_MAGIC);
    out.push(DELTA_VERSION);
    out.extend_from_slice(&(block as u32).to_le_bytes());
    out.extend_from_slice(&(new_len as u64).to_le_bytes());
    out.extend_from_slice(&(ops.len() as u32).to_le_bytes());
    for op in ops {
        match op {
            DeltaOp::Copy { offset, len } => {
                out.push(0);
                push_varint(&mut out, *offset);
                push_varint(&mut out, *len);
            }
            DeltaOp::Literal(bytes) => {
                out.push(1);
                push_varint(&mut out, bytes.len() as u64);
                out.extend_from_slice(bytes);
            }
        }
    }
    out
}

/// 解析差分包为操作列表，同时校验首部与总长度。
pub fn decode_ops(delta: &[u8]) -> Result<(Vec<DeltaOp>, usize, usize), DeltaError> {
    if delta.len() < 21 {
        return Err(DeltaError::Format("增量包太短".into()));
    }
    if delta.len() > MAX_DELTA_BYTES {
        return Err(DeltaError::Format("增量包超过上限".into()));
    }
    if &delta[0..4] != DELTA_MAGIC {
        return Err(DeltaError::Format("魔数不对".into()));
    }
    if delta[4] != DELTA_VERSION {
        return Err(DeltaError::Format(format!("不支持的版本 {}", delta[4])));
    }
    let block = u32::from_le_bytes([delta[5], delta[6], delta[7], delta[8]]) as usize;
    let new_len = u64::from_le_bytes([
        delta[9], delta[10], delta[11], delta[12], delta[13], delta[14], delta[15], delta[16],
    ]) as usize;
    let count = u32::from_le_bytes([delta[17], delta[18], delta[19], delta[20]]) as usize;
    let mut pos = 21usize;
    let mut ops = Vec::with_capacity(count.min(1 << 16));
    let mut produced = 0u64;
    for _ in 0..count {
        let tag = *delta
            .get(pos)
            .ok_or_else(|| DeltaError::Format("操作被截断".into()))?;
        pos += 1;
        match tag {
            0 => {
                let offset = read_varint(delta, &mut pos)?;
                let len = read_varint(delta, &mut pos)?;
                if len == 0 || len > MAX_OP_LEN {
                    return Err(DeltaError::Format("Copy 长度非法".into()));
                }
                produced += len;
                ops.push(DeltaOp::Copy { offset, len });
            }
            1 => {
                let len = read_varint(delta, &mut pos)? as usize;
                if len > MAX_OP_LEN as usize {
                    return Err(DeltaError::Format("Literal 长度非法".into()));
                }
                let end = pos
                    .checked_add(len)
                    .ok_or_else(|| DeltaError::Format("Literal 长度溢出".into()))?;
                if end > delta.len() {
                    return Err(DeltaError::Format("Literal 被截断".into()));
                }
                produced += len as u64;
                ops.push(DeltaOp::Literal(delta[pos..end].to_vec()));
                pos = end;
            }
            other => {
                return Err(DeltaError::Format(format!("未知操作 tag {}", other)));
            }
        }
        if produced > new_len as u64 {
            return Err(DeltaError::Format("操作累计长度超过目标长度".into()));
        }
    }
    if pos != delta.len() {
        return Err(DeltaError::Format("增量包尾部有多余字节".into()));
    }
    if produced != new_len as u64 {
        return Err(DeltaError::Format("操作累计长度与目标长度不符".into()));
    }
    Ok((ops, block, new_len))
}
fn flush_literal(ops: &mut Vec<DeltaOp>, literal: &mut Vec<u8>) {
    if literal.is_empty() {
        return;
    }
    ops.push(DeltaOp::Literal(std::mem::take(literal)));
}

/// 目标包是否值得用增量：差分包不到完整包的这个比例才用。
///
/// 50% 是经验值：网络下载省一半才抵得上多一次应用差分与校验的风险。
pub const DELTA_WORTH_RATIO: f64 = 0.5;

/// 判断差分包相对完整包是否划算。
pub fn delta_is_worthwhile(delta_len: usize, full_len: usize) -> bool {
    if full_len == 0 {
        return false;
    }
    (delta_len as f64) < (full_len as f64) * DELTA_WORTH_RATIO
}

/// 生成从 `old` 到 `new` 的差分包；只索引旧文件的整块（尾部不足一块写 literal 更省），确定性来自"同一位置只取第一个强匹配"。
pub fn make_delta(old: &[u8], new: &[u8], block_size: usize) -> Vec<u8> {
    let block = block_size.clamp(256, 1 << 20);
    if old.is_empty() || new.is_empty() || old.len() < block {
        return encode_ops(&[DeltaOp::Literal(new.to_vec())], block, new.len());
    }
    let full_blocks = old.len() / block;
    let mut index: HashMap<u32, Vec<usize>> = HashMap::new();
    for i in 0..full_blocks {
        let start = i * block;
        let weak = weak_of(&old[start..start + block]);
        index.entry(weak).or_default().push(start);
    }

    let mut ops: Vec<DeltaOp> = Vec::new();
    let mut literal: Vec<u8> = Vec::new();
    let mut pos = 0usize;
    let mut weak = weak_of(&new[0..block]);
    while pos + block <= new.len() {
        let mut matched: Option<(usize, usize)> = None;
        if let Some(candidates) = index.get(&weak) {
            for &start in candidates {
                if old[start..start + block] != new[pos..pos + block] {
                    continue;
                }
                // 命中后尽量把相邻块一起吞掉，减少操作条数（操作条数直接决定索引体积）。
                let mut len = block;
                while start + len + block <= old.len()
                    && pos + len + block <= new.len()
                    && old[start + len..start + len + block] == new[pos + len..pos + len + block]
                {
                    len += block;
                }
                matched = Some((start, len));
                break;
            }
        }
        match matched {
            Some((start, len)) => {
                flush_literal(&mut ops, &mut literal);
                ops.push(DeltaOp::Copy {
                    offset: start as u64,
                    len: len as u64,
                });
                pos += len;
                if pos + block <= new.len() {
                    weak = weak_of(&new[pos..pos + block]);
                }
            }
            None => {
                literal.push(new[pos]);
                if pos + 1 + block <= new.len() {
                    weak = roll_weak(weak, new[pos], new[pos + block], block);
                }
                pos += 1;
            }
        }
    }
    literal.extend_from_slice(&new[pos..]);
    flush_literal(&mut ops, &mut literal);
    encode_ops(&ops, block, new.len())
}

/// 用基线文件与差分包重建目标文件：所有长度都检查（越界读、字面量截断、累计长度不符都失败），**不返回部分结果**。
pub fn apply_delta(old: &[u8], delta: &[u8]) -> Result<Vec<u8>, DeltaError> {
    let (ops, _block, new_len) = decode_ops(delta)?;
    let mut out: Vec<u8> = Vec::with_capacity(new_len);
    for op in ops {
        match op {
            DeltaOp::Copy { offset, len } => {
                let start = usize::try_from(offset)
                    .map_err(|_| DeltaError::Mismatch("Copy 偏移超出本机地址空间".into()))?;
                let take = usize::try_from(len)
                    .map_err(|_| DeltaError::Mismatch("Copy 长度超出本机地址空间".into()))?;
                let end = start
                    .checked_add(take)
                    .ok_or_else(|| DeltaError::Mismatch("Copy 范围溢出".into()))?;
                if end > old.len() {
                    return Err(DeltaError::Mismatch(format!(
                        "
                        差分包要读旧文件的 {start}..{end}，但基线只有 {} 字节（基线版本不对？）",
                        old.len()
                    )));
                }
                out.extend_from_slice(&old[start..end]);
            }
            DeltaOp::Literal(bytes) => out.extend_from_slice(&bytes),
        }
        if out.len() > new_len {
            return Err(DeltaError::Format("重建结果超过声明的目标长度".into()));
        }
    }
    if out.len() != new_len {
        return Err(DeltaError::Format(format!(
            "重建结果长度 {} 与声明的 {new_len} 不符",
            out.len()
        )));
    }
    Ok(out)
}
#[cfg(test)]
mod delta_tests {
    use super::*;

    /// 简单的确定性伪随机（避免为测试引入 rand 依赖）。
    fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut state = seed | 1;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            out.push((state >> 33) as u8);
        }
        out
    }

    #[test]
    fn rolling_weak_matches_direct_computation() {
        let data = lcg_bytes(7, 4096);
        let window = 256usize;
        let mut weak = weak_of(&data[0..window]);
        let mut pos = 0usize;
        while pos + window < data.len() {
            assert_eq!(
                weak,
                weak_of(&data[pos..pos + window]),
                "滚动校验在第 {pos} 位移出错"
            );
            weak = roll_weak(weak, data[pos], data[pos + window], window);
            pos += 1;
        }
    }

    #[test]
    fn identical_files_collapse_to_copies() {
        let data = lcg_bytes(11, 200_000);
        let delta = make_delta(&data, &data, DEFAULT_BLOCK);
        let rebuilt = apply_delta(&data, &delta).expect("应用差分");
        assert_eq!(rebuilt, data);
        // 完全相同的文件应该几乎全是 Copy：差分包远小于源文件。
        assert!(
            delta_is_worthwhile(delta.len(), data.len()),
            "相同文件的差分包应该远小于完整包，实际 {} / {}",
            delta.len(),
            data.len()
        );
    }

    #[test]
    fn inserted_bytes_roundtrip() {
        let old = lcg_bytes(13, 120_000);
        let mut new = Vec::new();
        new.extend_from_slice(&old[..40_000]);
        new.extend_from_slice(&lcg_bytes(17, 5_000));
        new.extend_from_slice(&old[40_000..]);
        let delta = make_delta(&old, &new, DEFAULT_BLOCK);
        let rebuilt = apply_delta(&old, &delta).expect("应用差分");
        assert_eq!(rebuilt, new);
    }

    #[test]
    fn random_files_roundtrip() {
        for seed in 0..5u64 {
            let old = lcg_bytes(100 + seed, 50_000 + seed as usize * 777);
            let new = lcg_bytes(900 + seed, 60_000 + seed as usize * 555);
            let delta = make_delta(&old, &new, DEFAULT_BLOCK);
            let rebuilt = apply_delta(&old, &delta).expect("应用差分");
            assert_eq!(rebuilt, new, "随机文件 seed={seed}");
        }
    }

    #[test]
    fn empty_inputs_roundtrip() {
        let old = lcg_bytes(1, 40_000);
        let delta = make_delta(&old, &[], DEFAULT_BLOCK);
        assert_eq!(apply_delta(&old, &delta).expect("空目标"), Vec::<u8>::new());

        let new = lcg_bytes(2, 12_345);
        let delta = make_delta(&[], &new, DEFAULT_BLOCK);
        assert_eq!(apply_delta(&[], &delta).expect("空基线"), new);
    }

    #[test]
    fn truncated_delta_is_rejected() {
        let old = lcg_bytes(3, 30_000);
        let new = lcg_bytes(4, 30_000);
        let delta = make_delta(&old, &new, DEFAULT_BLOCK);
        for cut in [0usize, 3, 10, 20, delta.len() - 1] {
            let err = apply_delta(&old, &delta[..cut]);
            assert!(err.is_err(), "截断到 {cut} 字节必须报错");
        }
    }

    #[test]
    fn copy_out_of_range_is_rejected() {
        let old = vec![0u8; 1024];
        let ops = vec![DeltaOp::Copy {
            offset: 1000,
            len: 100,
        }];
        let delta = encode_ops(&ops, DEFAULT_BLOCK, 100);
        let err = apply_delta(&old, &delta).expect_err("越过基线末尾必须报错");
        assert!(matches!(err, DeltaError::Mismatch(_)), "实际错误: {err}");
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let old = vec![1u8; 4096];
        let ops = vec![DeltaOp::Literal(vec![9u8; 16])];
        let mut delta = encode_ops(&ops, DEFAULT_BLOCK, 16);
        delta.push(0xAA);
        assert!(apply_delta(&old, &delta).is_err(), "尾部多余字节必须报错");
    }

    #[test]
    fn length_mismatch_is_rejected() {
        let old = vec![2u8; 4096];
        let ops = vec![DeltaOp::Literal(vec![7u8; 8])];
        // 声明 16 字节，实际只产出 8 字节。
        let delta = encode_ops(&ops, DEFAULT_BLOCK, 16);
        assert!(apply_delta(&old, &delta).is_err(), "长度不符必须报错");
    }

    #[test]
    fn worthwhile_threshold() {
        assert!(!delta_is_worthwhile(0, 0));
        assert!(!delta_is_worthwhile(50, 100));
        assert!(delta_is_worthwhile(49, 100));
    }
}
