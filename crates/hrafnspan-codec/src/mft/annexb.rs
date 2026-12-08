//! H.264 起始码（Annex-B）处理：编码器 MFT 的输出可能是标准 Annex-B（00 00 01 / 00 00 00 01 起始码分隔 NAL），也可能是长度前缀（AVCC，4 字节大端长度 + NAL），这里统一归一化成 Annex-B 并解析 NAL 类型判断关键帧。
//! 所有函数对任意字节序列都不 panic：解析失败返回 None / false。

/// 返回 pos 处的起始码长度（3 或 4 字节）。
pub(crate) fn start_code_len(data: &[u8], pos: usize) -> Option<usize> {
    if data.len() >= pos.saturating_add(4) && data[pos..pos + 4] == [0, 0, 0, 1] {
        Some(4)
    } else if data.len() >= pos.saturating_add(3) && data[pos..pos + 3] == [0, 0, 1] {
        Some(3)
    } else {
        None
    }
}

/// 是否以起始码开头（Annex-B 的判据）。
pub(crate) fn starts_with_start_code(data: &[u8]) -> bool {
    start_code_len(data, 0).is_some()
}

/// 遍历 Annex-B 中的每个 NAL 单元（不含起始码）；遇到非法字节向后跳过不会越界，空 NAL 被忽略。
pub(crate) fn each_nal(data: &[u8], mut f: impl FnMut(&[u8])) {
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(sc) = start_code_len(data, pos) else {
            pos += 1;
            continue;
        };
        let start = pos + sc;
        // 找下一个起始码
        let mut end = data.len();
        let mut probe = start;
        while probe < data.len() {
            if start_code_len(data, probe).is_some() {
                end = probe;
                break;
            }
            probe += 1;
        }
        if end > start && start <= data.len() {
            f(&data[start..end]);
        }
        pos = end;
    }
}

/// NAL 头是否合法（禁止位为 0，类型 1..=23）。
fn valid_nal_header(nal: &[u8]) -> bool {
    match nal.first() {
        Some(byte) => (byte & 0x80) == 0 && (byte & 0x1F) >= 1 && (byte & 0x1F) <= 23,
        None => false,
    }
}

/// 至少包含一个合法 NAL。
pub(crate) fn is_valid(data: &[u8]) -> bool {
    let mut found = false;
    let mut ok = true;
    each_nal(data, |nal| {
        if valid_nal_header(nal) {
            found = true;
        } else {
            ok = false;
        }
    });
    found && ok
}

/// 是否包含指定类型（NAL 头低 5 位）的 NAL 单元。
pub(crate) fn contains_nal_type(data: &[u8], nal_type: u8) -> bool {
    let mut found = false;
    each_nal(data, |nal| {
        if let Some(byte) = nal.first() {
            if (byte & 0x1F) == nal_type {
                found = true;
            }
        }
    });
    found
}

/// 是否包含 IDR（NAL 类型 5）。
pub(crate) fn contains_idr(data: &[u8]) -> bool {
    contains_nal_type(data, 5)
}

/// 归一化为 Annex-B：已是 Annex-B 原样返回；看起来是 4 字节长度前缀则逐段加起始码后返回；其余返回 None（由调用方转成 InvalidStream）。
pub(crate) fn normalize(data: &[u8]) -> Option<Vec<u8>> {
    if data.is_empty() {
        return None;
    }
    if starts_with_start_code(data) {
        return Some(data.to_vec());
    }
    // 按 4 字节大端长度解析 AVCC
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut pos = 0usize;
    while pos < data.len() {
        if pos + 4 > data.len() {
            return None;
        }
        let len =
            u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > data.len() {
            return None;
        }
        if !valid_nal_header(&data[pos..pos + len]) {
            return None;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}
