//! Annex-B NAL 解析（H.264 与 HEVC 的 NAL 头规则不同，必须按格式分派，两种规则互不借用）。
//! H.264：1 字节头，`type = b & 0x1F`，合法类型 1..=23；HEVC：2 字节头，`type = (b0 >> 1) & 0x3F`（forbidden 位在最高位），`nuh_layer_id` 低 1 位在 b0 最低位、高 5 位在 b1 高 5 位，`nuh_temporal_id_plus1` 在 b1 低 3 位。
//! 用 H.264 规则读 HEVC 会把 VPS/SPS/PPS(32/33/34) 读成 0/1/2、把 IRAP(16..=23) 读成 0..=7，既认不出关键帧，也会把参数集当成普通切片。
//! 所有函数对任意字节序列都不 panic：解析失败返回空列表 / false。

use std::borrow::Cow;

/// 码流里的 Annex-B 格式（决定 NAL 头怎么读）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NalFormat {
    H264,
    Hevc,
}

impl NalFormat {
    /// 日志/诊断里的短名。
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
        }
    }
}

/// 一个 NAL 单元（不含起始码）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalUnit<'a> {
    /// NAL 头里的类型字段（H.264 低 5 位；HEVC 的 6 位 nal_unit_type）。
    pub nal_type: u8,
    /// 含 NAL 头的完整字节。
    pub data: &'a [u8],
}

/// 返回 pos 处的起始码长度（3 或 4 字节）。4 字节优先，避免把 00 00 00 01 误判成 3 字节。
pub fn start_code_len(data: &[u8], pos: usize) -> Option<usize> {
    if data.len() >= pos.saturating_add(4) && data[pos..pos + 4] == [0, 0, 0, 1] {
        Some(4)
    } else if data.len() >= pos.saturating_add(3) && data[pos..pos + 3] == [0, 0, 1] {
        Some(3)
    } else {
        None
    }
}

/// 是否以起始码开头（Annex-B 的判据）。
pub fn starts_with_start_code(data: &[u8]) -> bool {
    start_code_len(data, 0).is_some()
}

/// 读一个 NAL 的类型。数据不足一个头时返回 None。
pub fn nal_type(nal: &[u8], format: NalFormat) -> Option<u8> {
    match format {
        NalFormat::H264 => nal.first().map(|b| b & 0x1F),
        NalFormat::Hevc => {
            if nal.len() < 2 {
                return None;
            }
            Some((nal[0] >> 1) & 0x3F)
        }
    }
}

/// NAL 头是否合法。
pub fn header_is_valid(nal: &[u8], format: NalFormat) -> bool {
    match format {
        NalFormat::H264 => match nal.first() {
            // 禁止位必须为 0；类型 0（未指定）与 24 以上（RTP 聚合包）不是码流里的 NAL。
            Some(byte) => (byte & 0x80) == 0 && (1..=23).contains(&(byte & 0x1F)),
            None => false,
        },
        NalFormat::Hevc => {
            if nal.len() < 2 {
                return false;
            }
            let forbidden = nal[0] & 0x80;
            let t = (nal[0] >> 1) & 0x3F;
            // 32..=34 是 VPS/SPS/PPS；41 以上保留给非 VCL/DV 等，仍可出现。
            forbidden == 0 && !(t == 0 || t == 31 || t == 63)
        }
    }
}

/// 遍历 Annex-B 中的每个 NAL 单元（不含起始码）。空 NAL 被忽略；非法字节向后跳过。
pub fn split<'a>(data: &'a [u8], format: NalFormat) -> Vec<NalUnit<'a>> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    // 当前 NAL 的起点（起始码之后）；遇到下一个起始码时结算。
    let mut pending: Option<usize> = None;
    while pos < data.len() {
        if let Some(sc) = start_code_len(data, pos) {
            if let Some(start) = pending.take() {
                push_nal(&mut out, &data[start..pos], format);
            }
            pending = Some(pos + sc);
            pos += sc;
            continue;
        }
        pos += 1;
    }
    if let Some(start) = pending {
        if start < data.len() {
            push_nal(&mut out, &data[start..], format);
        }
    }
    out
}

fn push_nal<'a>(out: &mut Vec<NalUnit<'a>>, nal: &'a [u8], format: NalFormat) {
    if nal.is_empty() {
        return;
    }
    if let Some(nal_type) = nal_type(nal, format) {
        out.push(NalUnit {
            nal_type,
            data: nal,
        });
    }
}

/// 是否是随机接入点：H.264 只有 IDR(5)；HEVC 的 16..=23 都是 IRAP（BLA/IDR/CRA）。
pub fn is_keyframe(data: &[u8], format: NalFormat) -> bool {
    split(data, format).into_iter().any(|nal| match format {
        NalFormat::H264 => nal.nal_type == 5,
        NalFormat::Hevc => (16..=23).contains(&nal.nal_type),
    })
}

/// 该类型是不是参数集（H.264: SPS/PPS；HEVC: VPS/SPS/PPS）。
pub fn is_parameter_set(format: NalFormat, nal_type: u8) -> bool {
    match format {
        NalFormat::H264 => nal_type == 7 || nal_type == 8,
        NalFormat::Hevc => (32..=34).contains(&nal_type),
    }
}

/// 码流里是否带齐了开始解码所需的参数集：H.264 要 SPS(7) + PPS(8)，HEVC 要 VPS(32) + SPS(33) + PPS(34)——HEVC 的 VPS 不是可选的，缺 VPS 的码流多数解码器直接拒绝。
pub fn has_parameter_sets(data: &[u8], format: NalFormat) -> bool {
    let mut h264_sps = false;
    let mut h264_pps = false;
    let mut vps = false;
    let mut sps = false;
    let mut pps = false;
    for nal in split(data, format) {
        match format {
            NalFormat::H264 => match nal.nal_type {
                7 => h264_sps = true,
                8 => h264_pps = true,
                _ => {}
            },
            NalFormat::Hevc => match nal.nal_type {
                32 => vps = true,
                33 => sps = true,
                34 => pps = true,
                _ => {}
            },
        }
    }
    match format {
        NalFormat::H264 => h264_sps && h264_pps,
        NalFormat::Hevc => vps && sps && pps,
    }
}

/// 码流里缺少的参数集（按格式的固定顺序），全部齐全时返回空。
pub fn missing_parameter_sets(data: &[u8], format: NalFormat) -> Vec<&'static str> {
    let mut vps = false;
    let mut sps = false;
    let mut pps = false;
    for nal in split(data, format) {
        match format {
            NalFormat::H264 => match nal.nal_type {
                7 => sps = true,
                8 => pps = true,
                _ => {}
            },
            NalFormat::Hevc => match nal.nal_type {
                32 => vps = true,
                33 => sps = true,
                34 => pps = true,
                _ => {}
            },
        }
    }
    let mut missing = Vec::new();
    if format == NalFormat::Hevc && !vps {
        missing.push("VPS(32)");
    }
    if !sps {
        missing.push("SPS");
    }
    if !pps {
        missing.push("PPS");
    }
    missing
}

/// 按首次出现顺序统计 NAL 类型与次数（诊断输出用）。
pub fn nal_type_counts(data: &[u8], format: NalFormat) -> Vec<(u8, usize)> {
    let mut counts: Vec<(u8, usize)> = Vec::new();
    for nal in split(data, format) {
        match counts.iter_mut().find(|(t, _)| *t == nal.nal_type) {
            Some((_, n)) => *n += 1,
            None => counts.push((nal.nal_type, 1)),
        }
    }
    counts
}

/// NAL 类型的中文短名，日志/诊断直接打印；未列出的报"其他"。
pub fn nal_type_name(format: NalFormat, nal_type: u8) -> Cow<'static, str> {
    let name = match format {
        NalFormat::H264 => match nal_type {
            1 => "非IDR切片",
            5 => "IDR",
            6 => "SEI",
            7 => "SPS",
            8 => "PPS",
            9 => "AUD",
            10 => "结束序列",
            11 => "结束流",
            _ => return Cow::Borrowed("其他"),
        },
        NalFormat::Hevc => match nal_type {
            0 => "TRAIL_N",
            1 => "TRAIL_R",
            19 => "IDR_W_RADL",
            20 => "IDR_N_LP",
            21 => "CRA",
            32 => "VPS",
            33 => "SPS",
            34 => "PPS",
            35 => "AUD",
            39 => "前缀SEI",
            40 => "后缀SEI",
            16..=23 => "IRAP",
            _ => return Cow::Borrowed("其他"),
        },
    };
    Cow::Borrowed(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn annexb(nals: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, nal) in nals.iter().enumerate() {
            // 混用 3/4 字节起始码：真实码流里两种都会出现（第一帧常带 4 字节）。
            if i % 2 == 0 {
                out.extend_from_slice(&[0, 0, 0, 1]);
            } else {
                out.extend_from_slice(&[0, 0, 1]);
            }
            out.extend_from_slice(nal);
        }
        out
    }

    // ---- H.264 合成码流：SPS(0x67) / PPS(0x68) / IDR(0x65) / 非IDR(0x41) ----
    const H264_SPS: &[u8] = &[0x67, 0x42, 0x00, 0x1e];
    const H264_PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
    const H264_IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00];
    const H264_P: &[u8] = &[0x41, 0x9a, 0x22];

    // ---- HEVC 合成码流：VPS(32→0x40) / SPS(33→0x42) / PPS(34→0x44) / IDR_W_RADL(19→0x26) ----
    const HEVC_VPS: &[u8] = &[0x40, 0x01, 0xaa];
    const HEVC_SPS: &[u8] = &[0x42, 0x01, 0xbb];
    const HEVC_PPS: &[u8] = &[0x44, 0x01, 0xcc];
    const HEVC_IDR: &[u8] = &[0x26, 0x01, 0xdd];
    const HEVC_TRAIL: &[u8] = &[0x02, 0x01, 0xee];

    #[test]
    fn h264_nal_types_and_parameter_sets() {
        let stream = annexb(&[H264_SPS, H264_PPS, H264_IDR, H264_P]);
        let nals = split(&stream, NalFormat::H264);
        assert_eq!(
            nals.iter().map(|n| n.nal_type).collect::<Vec<_>>(),
            vec![7, 8, 5, 1]
        );
        assert!(is_keyframe(&stream, NalFormat::H264));
        assert!(has_parameter_sets(&stream, NalFormat::H264));
        assert!(missing_parameter_sets(&stream, NalFormat::H264).is_empty());
        assert_eq!(
            nal_type_counts(&stream, NalFormat::H264),
            vec![(7, 1), (8, 1), (5, 1), (1, 1)]
        );
        // 去掉 SPS：H.264 只缺 SPS，不要求 VPS。
        let without_sps = annexb(&[H264_PPS, H264_IDR]);
        assert_eq!(
            missing_parameter_sets(&without_sps, NalFormat::H264),
            vec!["SPS"]
        );
        assert!(!has_parameter_sets(&without_sps, NalFormat::H264));
    }

    #[test]
    fn hevc_nal_types_and_parameter_sets() {
        let stream = annexb(&[HEVC_VPS, HEVC_SPS, HEVC_PPS, HEVC_IDR, HEVC_TRAIL]);
        let nals = split(&stream, NalFormat::Hevc);
        assert_eq!(
            nals.iter().map(|n| n.nal_type).collect::<Vec<_>>(),
            vec![32, 33, 34, 19, 1]
        );
        // HEVC 的 VCL 头是 2 字节：第二个字节的 layer/tid 不能影响类型。
        assert_eq!(nals[3].data, HEVC_IDR);
        assert!(is_keyframe(&stream, NalFormat::Hevc));
        assert!(has_parameter_sets(&stream, NalFormat::Hevc));
        assert!(missing_parameter_sets(&stream, NalFormat::Hevc).is_empty());
        assert_eq!(
            nal_type_counts(&stream, NalFormat::Hevc),
            vec![(32, 1), (33, 1), (34, 1), (19, 1), (1, 1)]
        );
        // 缺 VPS：HEVC 必须报 VPS 缺失（VPS 不是可选项）。
        let without_vps = annexb(&[HEVC_SPS, HEVC_PPS, HEVC_IDR]);
        assert_eq!(
            missing_parameter_sets(&without_vps, NalFormat::Hevc),
            vec!["VPS(32)"]
        );
        assert!(!has_parameter_sets(&without_vps, NalFormat::Hevc));
    }

    /// 关键回归：把同一段 HEVC 码流按 H.264 规则解析必须得到错误结论，
    /// 证明两套 NAL 头规则不能共用（否则会把 VPS 当"类型 0"、把 IDR 当"类型 6"）。
    #[test]
    fn hevc_stream_is_misread_by_h264_rules() {
        let stream = annexb(&[HEVC_VPS, HEVC_SPS, HEVC_PPS, HEVC_IDR]);
        let as_h264 = split(&stream, NalFormat::H264);
        assert_eq!(
            as_h264.iter().map(|n| n.nal_type).collect::<Vec<_>>(),
            vec![0, 2, 4, 6]
        );
        assert!(!is_keyframe(&stream, NalFormat::H264));
        assert!(!has_parameter_sets(&stream, NalFormat::H264));
        // 反过来：H.264 码流按 HEVC 规则也读不出 7/8。
        let h264 = annexb(&[H264_SPS, H264_PPS, H264_IDR]);
        assert!(!has_parameter_sets(&h264, NalFormat::Hevc));
        assert!(!is_keyframe(&h264, NalFormat::Hevc));
    }

    #[test]
    fn arbitrary_bytes_do_not_panic() {
        assert!(split(&[], NalFormat::Hevc).is_empty());
        assert!(split(&[0, 1, 2, 3], NalFormat::H264).is_empty());
        assert!(split(&[0, 0, 1], NalFormat::Hevc).is_empty());
        // 只有一个起始码、后面是半截 NAL 头：HEVC 两字节头不足，不产出。
        assert!(split(&[0, 0, 0, 1, 0x40], NalFormat::Hevc).is_empty());
        assert!(!is_keyframe(&[0xff; 8], NalFormat::H264));
        assert!(!has_parameter_sets(&[0; 5], NalFormat::Hevc));
        assert_eq!(nal_type(&[], NalFormat::Hevc), None);
        assert_eq!(nal_type(&[0x40], NalFormat::Hevc), None);
    }

    #[test]
    fn starts_with_start_code_and_lengths() {
        assert!(starts_with_start_code(&[0, 0, 1, 0x67]));
        assert!(starts_with_start_code(&[0, 0, 0, 1, 0x67]));
        assert!(!starts_with_start_code(&[0, 1, 0, 0]));
        assert_eq!(start_code_len(&[0, 0, 0, 1, 0], 0), Some(4));
        assert_eq!(start_code_len(&[0, 0, 1, 0], 0), Some(3));
    }
}
