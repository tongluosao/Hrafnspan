//! 连接码：把「用户手动递一次信息」压缩成一段可抄、可扫的短字符串，作为两端都在 NAT 后的手动会合点。
//! 文本形态：OR1-XXXXX-XXXXX-...（Base32，5 字符一组，大小写不敏感，分隔符可省略）。
//! 二进制帧（版本 1，小端）：
//!   [0] 版本 = 1；[1] 保留（必须为 0）；[2..10] 设备指纹 = SHA-256(设备公钥) 的前 8 字节；[10..14] 过期时间（Unix 秒，u32）；[14..20] nonce（6 字节，防重放）；[20] 候选地址个数（1..=MAX_ENDPOINTS）
//!   19 起 每个候选：kind(4 或 6) + 地址 + 端口(u16)；末尾 2 字节 CRC16-CCITT（覆盖前面全部字节，手抄错一个字符能被当场发现）

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// 文本前缀。版本也写进前缀，跨版本解析失败时能直接给出人话。
pub const LINK_CODE_PREFIX: &str = "OR1";

/// 一个连接码里最多塞几个候选地址。多了文本会长到没法手抄。
pub const MAX_ENDPOINTS: usize = 4;

/// 文本总长度上限（含前缀与分隔符）。超过这个数就不该让用户抄。
pub const MAX_TEXT_LEN: usize = 160;

const VERSION: u8 = 1;
const FINGERPRINT_LEN: usize = 8;
const NONCE_LEN: usize = 6;
const BASE32_ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// 一个候选地址。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEndpoint {
    V4([u8; 4], u16),
    V6([u8; 16], u16),
}

impl LinkEndpoint {
    /// 还原成 host:port 形式，便于日志与直接连接。
    pub fn to_socket_string(&self) -> String {
        match self {
            LinkEndpoint::V4(ip, port) => {
                format!("{}.{}.{}.{}:{}", ip[0], ip[1], ip[2], ip[3], port)
            }
            LinkEndpoint::V6(ip, port) => {
                let mut groups = [0u16; 8];
                for (i, chunk) in ip.as_chunks::<2>().0.iter().enumerate() {
                    groups[i] = u16::from_be_bytes(*chunk);
                }
                // 逐段打印而不是压缩成 ::，避免两种写法让两端日志对不上。
                format!(
                    "{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{:x}:{}",
                    groups[0],
                    groups[1],
                    groups[2],
                    groups[3],
                    groups[4],
                    groups[5],
                    groups[6],
                    groups[7],
                    port
                )
            }
        }
    }

    fn encoded_len(&self) -> usize {
        match self {
            LinkEndpoint::V4(_, _) => 1 + 4 + 2,
            LinkEndpoint::V6(_, _) => 1 + 16 + 2,
        }
    }

    fn write_to(&self, out: &mut Vec<u8>) {
        match self {
            LinkEndpoint::V4(ip, port) => {
                out.push(4);
                out.extend_from_slice(ip);
                out.extend_from_slice(&port.to_le_bytes());
            }
            LinkEndpoint::V6(ip, port) => {
                out.push(6);
                out.extend_from_slice(ip);
                out.extend_from_slice(&port.to_le_bytes());
            }
        }
    }
}

/// 解析后的连接码。过期判定要显式传「现在」，方便测试与日志复算。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkCode {
    fingerprint: [u8; FINGERPRINT_LEN],
    endpoints: Vec<LinkEndpoint>,
    expires_at: u32,
    nonce: [u8; NONCE_LEN],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkCodeError {
    /// 不是 OR1 开头（可能是别的版本的码）。
    BadPrefix,
    /// 出现 Base32 字母表之外的字符。
    BadAlphabet,
    /// 太短，连定长头部都放不下。
    TooShort,
    /// 中间被截断（地址或端口不完整）。
    Truncated,
    /// 版本号不认识。
    BadVersion,
    /// 保留位不是 0。
    BadReserved,
    /// 候选地址数量非法（0 或超过 MAX_ENDPOINTS）。
    BadEndpointCount,
    /// 校验和对不上（典型原因：手抄错字符）。
    Checksum,
    /// 已经过期。
    Expired,
    /// 编码后的文本超长。
    TooLong,
}

impl fmt::Display for LinkCodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = match self {
            LinkCodeError::BadPrefix => "不是连接码（应以 OR1- 开头）",
            LinkCodeError::BadAlphabet => "连接码里有非法字符",
            LinkCodeError::TooShort => "连接码太短",
            LinkCodeError::Truncated => "连接码不完整（可能少抄了一段）",
            LinkCodeError::BadVersion => "连接码版本不认识",
            LinkCodeError::BadReserved => "连接码保留位非 0",
            LinkCodeError::BadEndpointCount => "连接码里的地址数量不合法",
            LinkCodeError::Checksum => "连接码校验失败（可能抄错了字符）",
            LinkCodeError::Expired => "连接码已过期，请让对方重新生成",
            LinkCodeError::TooLong => "连接码太长",
        };
        f.write_str(text)
    }
}

impl std::error::Error for LinkCodeError {}

impl LinkCode {
    /// 组一个新的连接码。endpoints 为空的码没有意义，直接拒绝。
    pub fn new(
        fingerprint: [u8; FINGERPRINT_LEN],
        endpoints: Vec<LinkEndpoint>,
        expires_at: u32,
        nonce: [u8; NONCE_LEN],
    ) -> Result<Self, LinkCodeError> {
        if endpoints.is_empty() || endpoints.len() > MAX_ENDPOINTS {
            return Err(LinkCodeError::BadEndpointCount);
        }
        Ok(Self {
            fingerprint,
            endpoints,
            expires_at,
            nonce,
        })
    }

    pub fn fingerprint(&self) -> &[u8; FINGERPRINT_LEN] {
        &self.fingerprint
    }

    pub fn endpoints(&self) -> &[LinkEndpoint] {
        &self.endpoints
    }

    pub fn expires_at(&self) -> u32 {
        self.expires_at
    }

    pub fn nonce(&self) -> &[u8; NONCE_LEN] {
        &self.nonce
    }

    /// 指到指定时刻是否已经过期。
    pub fn is_expired(&self, now_unix: u32) -> bool {
        now_unix >= self.expires_at
    }

    fn body(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(
            32 + self
                .endpoints
                .iter()
                .map(|e| e.encoded_len())
                .sum::<usize>(),
        );
        out.push(VERSION);
        out.push(0);
        out.extend_from_slice(&self.fingerprint);
        out.extend_from_slice(&self.expires_at.to_le_bytes());
        out.extend_from_slice(&self.nonce);
        out.push(self.endpoints.len() as u8);
        for ep in &self.endpoints {
            ep.write_to(&mut out);
        }
        out
    }

    /// 编码成可抄写的文本。
    pub fn encode(&self) -> String {
        let mut bytes = self.body();
        let crc = crc16_ccitt(&bytes);
        bytes.extend_from_slice(&crc.to_le_bytes());
        let mut text = String::with_capacity(MAX_TEXT_LEN);
        text.push_str(LINK_CODE_PREFIX);
        text.push('-');
        for (i, ch) in base32_encode(&bytes).chars().enumerate() {
            if i > 0 && i % 5 == 0 {
                text.push('-');
            }
            text.push(ch);
        }
        text
    }

    /// 解析文本（不判过期）。分隔符、空格、大小写都不敏感。
    pub fn decode(text: &str) -> Result<Self, LinkCodeError> {
        let mut compact = String::with_capacity(text.len());
        for ch in text.chars() {
            if ch == '-' || ch == ' ' || ch == '\t' || ch == '\n' || ch == '\r' {
                continue;
            }
            compact.extend(ch.to_uppercase());
        }
        if !compact.starts_with(LINK_CODE_PREFIX) {
            return Err(LinkCodeError::BadPrefix);
        }
        let payload = compact[LINK_CODE_PREFIX.len()..].trim_start_matches('-');
        if payload.len() > MAX_TEXT_LEN {
            return Err(LinkCodeError::TooLong);
        }
        let bytes = base32_decode(payload)?;
        if bytes.len() < 2 + FINGERPRINT_LEN + 4 + NONCE_LEN + 1 + 2 {
            return Err(LinkCodeError::TooShort);
        }
        let (body, crc_bytes) = bytes.split_at(bytes.len() - 2);
        let expect = u16::from_le_bytes([crc_bytes[0], crc_bytes[1]]);
        if crc16_ccitt(body) != expect {
            return Err(LinkCodeError::Checksum);
        }
        if body[0] != VERSION {
            return Err(LinkCodeError::BadVersion);
        }
        if body[1] != 0 {
            return Err(LinkCodeError::BadReserved);
        }
        let mut fingerprint = [0u8; FINGERPRINT_LEN];
        fingerprint.copy_from_slice(&body[2..2 + FINGERPRINT_LEN]);
        let off = 2 + FINGERPRINT_LEN;
        let expires_at =
            u32::from_le_bytes([body[off], body[off + 1], body[off + 2], body[off + 3]]);
        let nonce_off = off + 4;
        let mut nonce = [0u8; NONCE_LEN];
        nonce.copy_from_slice(&body[nonce_off..nonce_off + NONCE_LEN]);
        let count_off = nonce_off + NONCE_LEN;
        let count = body[count_off] as usize;
        if count == 0 || count > MAX_ENDPOINTS {
            return Err(LinkCodeError::BadEndpointCount);
        }
        let mut pos = count_off + 1;
        let mut endpoints = Vec::with_capacity(count);
        for _ in 0..count {
            if pos >= body.len() {
                return Err(LinkCodeError::Truncated);
            }
            let kind = body[pos];
            pos += 1;
            match kind {
                4 => {
                    if pos + 4 + 2 > body.len() {
                        return Err(LinkCodeError::Truncated);
                    }
                    let mut ip = [0u8; 4];
                    ip.copy_from_slice(&body[pos..pos + 4]);
                    pos += 4;
                    let port = u16::from_le_bytes([body[pos], body[pos + 1]]);
                    pos += 2;
                    endpoints.push(LinkEndpoint::V4(ip, port));
                }
                6 => {
                    if pos + 16 + 2 > body.len() {
                        return Err(LinkCodeError::Truncated);
                    }
                    let mut ip = [0u8; 16];
                    ip.copy_from_slice(&body[pos..pos + 16]);
                    pos += 16;
                    let port = u16::from_le_bytes([body[pos], body[pos + 1]]);
                    pos += 2;
                    endpoints.push(LinkEndpoint::V6(ip, port));
                }
                _ => return Err(LinkCodeError::Truncated),
            }
        }
        if pos != body.len() {
            return Err(LinkCodeError::Truncated);
        }
        Ok(Self {
            fingerprint,
            endpoints,
            expires_at,
            nonce,
        })
    }

    /// 解析并判过期，给真实调用路径用。
    pub fn decode_at(text: &str, now_unix: u32) -> Result<Self, LinkCodeError> {
        let code = Self::decode(text)?;
        if code.is_expired(now_unix) {
            return Err(LinkCodeError::Expired);
        }
        Ok(code)
    }
}

/// 当前 Unix 秒。系统时钟回拨到 1970 之前时返回 0（不会 panic）。
pub fn now_unix() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

pub fn base32_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for &b in bytes {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            let idx = ((buffer >> bits) & 0x1f) as usize;
            out.push(BASE32_ALPHABET[idx] as char);
        }
    }
    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1f) as usize;
        out.push(BASE32_ALPHABET[idx] as char);
    }
    out
}

pub fn base32_decode(text: &str) -> Result<Vec<u8>, LinkCodeError> {
    if text.len() > 4096 {
        return Err(LinkCodeError::TooLong);
    }
    let mut out = Vec::with_capacity(text.len() * 5 / 8);
    let mut buffer: u32 = 0;
    let mut bits = 0u32;
    for ch in text.bytes() {
        let val = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'2'..=b'7' => ch - b'2' + 26,
            _ => return Err(LinkCodeError::BadAlphabet),
        };
        buffer = (buffer << 5) | val as u32;
        bits += 5;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn crc16_ccitt(data: &[u8]) -> u16 {
    let mut crc: u16 = 0xffff;
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(endpoints: Vec<LinkEndpoint>) -> LinkCode {
        LinkCode::new(
            [1, 2, 3, 4, 5, 6, 7, 8],
            endpoints,
            1_900_000_000,
            [9, 8, 7, 6, 5, 4],
        )
        .expect("sample code")
    }

    #[test]
    fn roundtrip_ipv4() {
        let code = sample(vec![LinkEndpoint::V4([192, 168, 1, 10], 9700)]);
        let text = code.encode();
        assert!(text.starts_with("OR1-"));
        let back = LinkCode::decode(&text).expect("decode");
        assert_eq!(back, code);
        assert_eq!(back.endpoints()[0].to_socket_string(), "192.168.1.10:9700");
    }

    #[test]
    fn roundtrip_ipv6_and_multiple_endpoints() {
        let mut v6 = [0u8; 16];
        v6[0] = 0x20;
        v6[1] = 0x01;
        v6[15] = 0x42;
        let code = sample(vec![
            LinkEndpoint::V4([10, 0, 0, 2], 9710),
            LinkEndpoint::V6(v6, 9711),
        ]);
        let back = LinkCode::decode(&code.encode()).expect("decode");
        assert_eq!(back, code);
        assert_eq!(back.endpoints().len(), 2);
    }

    #[test]
    fn decode_is_case_and_separator_insensitive() {
        let code = sample(vec![LinkEndpoint::V4([127, 0, 0, 1], 9700)]);
        let text = code.encode();
        let mangled = text.to_lowercase().replace('-', " ");
        assert_eq!(LinkCode::decode(&mangled).expect("decode"), code);
    }

    #[test]
    fn rejects_wrong_prefix() {
        assert_eq!(LinkCode::decode("OR2-AAAAA"), Err(LinkCodeError::BadPrefix));
        assert_eq!(LinkCode::decode("hello"), Err(LinkCodeError::BadPrefix));
    }

    #[test]
    fn rejects_flipped_character() {
        let code = sample(vec![LinkEndpoint::V4([192, 168, 1, 10], 9700)]);
        let text = code.encode();
        let mut chars: Vec<char> = text.chars().collect();
        // 改中间一个字符（避开前缀与分隔符）。
        let pos = chars.len() / 2;
        chars[pos] = if chars[pos] == 'A' { 'B' } else { 'A' };
        let broken: String = chars.into_iter().collect();
        assert!(matches!(
            LinkCode::decode(&broken),
            Err(LinkCodeError::Checksum) | Err(LinkCodeError::BadAlphabet)
        ));
    }

    #[test]
    fn rejects_expired() {
        let code = sample(vec![LinkEndpoint::V4([192, 168, 1, 10], 9700)]);
        let text = code.encode();
        assert!(LinkCode::decode_at(&text, 1_899_999_999).is_ok());
        assert_eq!(
            LinkCode::decode_at(&text, 1_900_000_000),
            Err(LinkCodeError::Expired)
        );
    }

    #[test]
    fn rejects_bad_endpoint_counts() {
        assert_eq!(
            LinkCode::new([0; 8], Vec::new(), 1, [0; 6]),
            Err(LinkCodeError::BadEndpointCount)
        );
        let many = vec![LinkEndpoint::V4([1, 1, 1, 1], 1); MAX_ENDPOINTS + 1];
        assert_eq!(
            LinkCode::new([0; 8], many, 1, [0; 6]),
            Err(LinkCodeError::BadEndpointCount)
        );
    }

    #[test]
    fn rejects_truncated_text() {
        let code = sample(vec![LinkEndpoint::V4([192, 168, 1, 10], 9700)]);
        let text = code.encode();
        let cut = &text[..text.len() - 6];
        assert!(LinkCode::decode(cut).is_err());
    }

    #[test]
    fn text_stays_short_enough_to_copy() {
        let code = sample(vec![
            LinkEndpoint::V4([192, 168, 1, 10], 9700),
            LinkEndpoint::V4([203, 0, 113, 7], 9700),
        ]);
        let text = code.encode();
        assert!(text.len() <= 120, "len={} text={}", text.len(), text);
    }

    #[test]
    fn ipv6_printing_is_not_ambiguous() {
        let ep = LinkEndpoint::V6([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], 443);
        assert_eq!(ep.to_socket_string(), "0:0:0:0:0:0:0:1:443");
    }
}
