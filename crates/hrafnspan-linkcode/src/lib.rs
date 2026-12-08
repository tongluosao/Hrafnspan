//! 连接码的业务侧：从本机身份与网卡地址组装出一个码，或把用户抄来的码解析成候选地址。
//! 编解码（不含 IO 与时钟）在 hrafnspan-proto 的 linkcode 模块；这一层定三件事：指纹 = 设备公钥 SHA-256 前 8 字节、
//! 候选来自本机可直连 IPv4、默认有效期。连接动作（谁拨号、指纹要不要走 TOFU）是各端自己的策略。

use hrafnspan_auth::random_bytes;
use hrafnspan_discovery::local_ipv4_addrs;
pub mod invitation;
pub mod offline;
pub mod trust;
pub use invitation::{Invitation, InvitationError};

pub use trust::{fingerprint_hex, KnownDevice, TrustError, TrustStatus, TrustStore};

use hrafnspan_proto::linkcode::{now_unix, LinkCode, LinkCodeError, LinkEndpoint, MAX_ENDPOINTS};
use sha2::{Digest, Sha256};

/// 连接码默认有效期（秒，600）：生成、复制、切设备到点连接正常要一两分钟，10 分钟够走完流程；
/// 泄露风险由「一次性配对 + 设备公钥」承担，而不是靠极短窗口。
pub const DEFAULT_TTL_SECS: u32 = 600;

/// 组码或解析时可能出的错。协议错误原样透出，额外只有「本机没有可用地址」一种新情况。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LinkCodeFlowError {
    #[error("{0}")]
    Invitation(#[from] InvitationError),
    #[error("{0}")]
    Code(#[from] LinkCodeError),
    #[error("本机没有可用的 IPv4 地址（未连网或只有回环），无法生成连接码")]
    NoCandidate,
}

/// 设备指纹 = SHA-256(公钥) 前 8 字节。
pub fn fingerprint_of(public_key: &[u8; 32]) -> [u8; 8] {
    let digest = Sha256::digest(public_key);
    let mut out = [0u8; 8];
    out.copy_from_slice(&digest[..8]);
    out
}

/// 生成结果。text 给用户抄/扫，code 给程序用，expires_at 用来显示倒计时。
#[derive(Debug, Clone)]
pub struct GeneratedCode {
    pub text: String,
    pub code: LinkCode,
    pub expires_at: u32,
}

impl GeneratedCode {
    /// 距离过期还有多少秒（已过期返回 0）。
    pub fn remaining_secs(&self, now: u32) -> u32 {
        self.expires_at.saturating_sub(now)
    }
}

/// 用本机网卡地址组一个连接码。port 是被控端正在监听的端口。
pub fn generate(
    public_key: &[u8; 32],
    port: u16,
    ttl_secs: u32,
) -> Result<GeneratedCode, LinkCodeFlowError> {
    let endpoints: Vec<LinkEndpoint> = local_ipv4_addrs()
        .into_iter()
        .take(MAX_ENDPOINTS)
        .map(|ip| LinkEndpoint::V4(ip.octets(), port))
        .collect();
    generate_with_endpoints(public_key, endpoints, ttl_secs)
}

/// 显式给候选地址（测试、或调用方想自己排序时用）。超过 MAX_ENDPOINTS 会被截断。
pub fn generate_with_endpoints(
    public_key: &[u8; 32],
    endpoints: Vec<LinkEndpoint>,
    ttl_secs: u32,
) -> Result<GeneratedCode, LinkCodeFlowError> {
    if endpoints.is_empty() {
        return Err(LinkCodeFlowError::NoCandidate);
    }
    let endpoints: Vec<LinkEndpoint> = endpoints.into_iter().take(MAX_ENDPOINTS).collect();
    let now = now_unix();
    let expires_at = now.saturating_add(ttl_secs.max(1));
    let code = LinkCode::new(
        fingerprint_of(public_key),
        endpoints,
        expires_at,
        random_bytes::<6>(),
    )?;
    let text = code.encode();
    // 文本长度是可用性的一部分：超过上限就不该让用户抄。
    if text.len() > hrafnspan_proto::linkcode::MAX_TEXT_LEN {
        return Err(LinkCodeError::TooLong.into());
    }
    tracing::info!(
        event = "linkcode_generated",
        endpoints = code.endpoints().len(),
        ttl_secs,
        "已生成连接码"
    );
    Ok(GeneratedCode {
        text,
        code,
        expires_at,
    })
}

/// 解析用户输入的连接码（含过期判定，时钟取系统时间）。
pub fn parse_invitation(text: &str) -> Result<Invitation, LinkCodeFlowError> {
    if invitation::is_signed(text) {
        return Ok(invitation::decode(text, now_unix())?);
    }
    let code = LinkCode::decode_at(text, now_unix())?;
    Ok(Invitation {
        code,
        pair_code: None,
        public_key: None,
        tls: None,
        quic: None,
        session_broker: false,
    })
}

pub fn parse(text: &str) -> Result<LinkCode, LinkCodeFlowError> {
    Ok(parse_invitation(text)?.code)
}

/// 把码里的候选地址转成可直接拨号的 host:port，保持被控端给的顺序。
pub fn candidates(code: &LinkCode) -> Vec<String> {
    code.endpoints()
        .iter()
        .map(|ep| ep.to_socket_string())
        .collect()
}

/// 指纹是否在已信任列表里。首次配对走 TOFU，之后必须命中。
pub fn is_trusted(code: &LinkCode, trusted: &[[u8; 8]]) -> bool {
    let fp = code.fingerprint();
    trusted.iter().any(|t| t == fp)
}

/// 指纹展示成 AB12-CD34，够人眼比对又不至于太长。
pub fn short_fingerprint(fp: &[u8; 8]) -> String {
    format!("{:02X}{:02X}-{:02X}{:02X}", fp[0], fp[1], fp[2], fp[3])
}

/// 重放缓存：同一个 (指纹, nonce) 在有效期内只允许用一次——连接码明文传递，旁观者抄走后可在窗口内重放；
/// 只存在控制端内存里，进程重启即清空（重放窗口本来就短，持久化没有收益）。
#[derive(Debug, Default)]
pub struct ReplayCache {
    seen: std::collections::HashMap<([u8; 8], [u8; 6]), u32>,
}

impl ReplayCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记一次使用。返回 true 表示可以继续（首次见到），false 表示这段时间内重复了。
    pub fn admit(&mut self, code: &LinkCode, now: u32) -> bool {
        // 先清掉已经过期的条目，缓存不会随进程寿命无限长。
        self.seen.retain(|_, expires_at| *expires_at > now);
        let key = (*code.fingerprint(), *code.nonce());
        if self.seen.contains_key(&key) {
            tracing::warn!(event = "linkcode_replayed", "连接码在有效期内被重复使用");
            return false;
        }
        self.seen.insert(key, code.expires_at());
        true
    }

    /// 当前缓存条目数（测试与指标用）。
    pub fn len(&self) -> usize {
        self.seen.len()
    }

    pub fn is_empty(&self) -> bool {
        self.seen.is_empty()
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;

    fn code(identity: &hrafnspan_auth::DeviceIdentity, port: u16, ttl: u32) -> LinkCode {
        generate_with_endpoints(
            &identity.public_key(),
            vec![LinkEndpoint::V4([10, 0, 0, 2], port)],
            ttl,
        )
        .expect("generate")
        .code
    }

    #[test]
    fn same_code_is_admitted_only_once() {
        let id = hrafnspan_auth::DeviceIdentity::generate();
        let c = code(&id, 9700, DEFAULT_TTL_SECS);
        let now = now_unix();
        let mut cache = ReplayCache::new();
        assert!(cache.admit(&c, now));
        assert!(!cache.admit(&c, now));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn different_codes_are_independent() {
        let id = hrafnspan_auth::DeviceIdentity::generate();
        let a = code(&id, 9700, DEFAULT_TTL_SECS);
        let b = code(&id, 9701, DEFAULT_TTL_SECS);
        let now = now_unix();
        let mut cache = ReplayCache::new();
        assert!(cache.admit(&a, now));
        assert!(cache.admit(&b, now));
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn expired_entries_are_pruned_and_code_reusable() {
        let id = hrafnspan_auth::DeviceIdentity::generate();
        let c = code(&id, 9700, 10);
        let now = now_unix();
        let mut cache = ReplayCache::new();
        assert!(cache.admit(&c, now));
        assert!(!cache.admit(&c, now));
        // 过期之后再登记：旧条目被清掉，缓存不会误判为重复。
        let later = c.expires_at() + 1;
        assert!(cache.admit(&c, later));
        assert_eq!(cache.len(), 1);
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn identity() -> hrafnspan_auth::DeviceIdentity {
        hrafnspan_auth::DeviceIdentity::generate()
    }

    #[test]
    fn fingerprint_is_stable_and_eight_bytes() {
        let id = identity();
        let a = fingerprint_of(&id.public_key());
        let b = fingerprint_of(&id.public_key());
        assert_eq!(a, b);
        assert_eq!(a.len(), 8);
    }

    #[test]
    fn different_identities_have_different_fingerprints() {
        assert_ne!(
            fingerprint_of(&identity().public_key()),
            fingerprint_of(&identity().public_key())
        );
    }

    #[test]
    fn generate_and_parse_roundtrip() {
        let id = identity();
        let gen = generate_with_endpoints(
            &id.public_key(),
            vec![LinkEndpoint::V4([192, 168, 1, 10], 9700)],
            DEFAULT_TTL_SECS,
        )
        .expect("generate");
        assert!(gen.text.starts_with("OR1-"));
        assert!(gen.remaining_secs(now_unix()) <= DEFAULT_TTL_SECS);
        let back = parse(&gen.text).expect("parse");
        assert_eq!(back.fingerprint(), gen.code.fingerprint());
        assert_eq!(candidates(&back), vec!["192.168.1.10:9700".to_string()]);
    }

    #[test]
    fn generate_without_candidates_is_rejected() {
        let err = generate_with_endpoints(&identity().public_key(), Vec::new(), DEFAULT_TTL_SECS);
        assert_eq!(err.unwrap_err(), LinkCodeFlowError::NoCandidate);
    }

    #[test]
    fn generated_code_is_trusted_after_first_use() {
        let id = identity();
        let gen = generate_with_endpoints(
            &id.public_key(),
            vec![LinkEndpoint::V4([10, 0, 0, 2], 9710)],
            DEFAULT_TTL_SECS,
        )
        .expect("generate");
        let trusted = [fingerprint_of(&id.public_key())];
        assert!(is_trusted(&gen.code, &trusted));
        assert!(!is_trusted(&gen.code, &[[0u8; 8]]));
    }

    #[test]
    fn expired_code_is_rejected() {
        let id = identity();
        let mut gen = generate_with_endpoints(
            &id.public_key(),
            vec![LinkEndpoint::V4([10, 0, 0, 2], 9710)],
            DEFAULT_TTL_SECS,
        )
        .expect("generate");
        // 把过期时间挪到过去，再走一遍解析。
        gen.code = LinkCode::new(
            *gen.code.fingerprint(),
            gen.code.endpoints().to_vec(),
            1,
            *gen.code.nonce(),
        )
        .expect("rewrite expiry");
        let text = gen.code.encode();
        assert_eq!(
            parse(&text).unwrap_err(),
            LinkCodeFlowError::Code(LinkCodeError::Expired)
        );
    }

    #[test]
    fn four_local_endpoints_stay_within_length_limit() {
        let id = identity();
        let endpoints = vec![
            LinkEndpoint::V4([192, 168, 1, 10], 9700),
            LinkEndpoint::V4([10, 0, 0, 2], 9700),
            LinkEndpoint::V4([172, 16, 0, 5], 9700),
            LinkEndpoint::V4([203, 0, 113, 7], 9700),
        ];
        let gen = generate_with_endpoints(&id.public_key(), endpoints, DEFAULT_TTL_SECS)
            .expect("generate");
        assert!(
            gen.text.len() <= 120,
            "len={} text={}",
            gen.text.len(),
            gen.text
        );
        assert_eq!(candidates(&gen.code).len(), 4);
    }

    #[test]
    fn short_fingerprint_matches_display_format() {
        let fp = [0xAB, 0x12, 0xCD, 0x34, 0, 0, 0, 0];
        assert_eq!(short_fingerprint(&fp), "AB12-CD34");
    }
}
