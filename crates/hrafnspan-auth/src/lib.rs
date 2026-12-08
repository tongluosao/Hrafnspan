//! 配对与鉴权原语：只放纯逻辑（密钥生成、配对码派生、证明计算与校验），持久化、UI 展示与传输层握手都在调用方，便于单独测试。
//! 约束：配对码永不明文上线，只参与 Argon2id 派生（每次握手新 salt）；免码登录用 Ed25519 挑战签名，被控端只存公钥；所有比较走常量时间实现。

use std::fmt;

use argon2::{Algorithm, Argon2, Params, Version};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;
use thiserror::Error;
use zeroize::Zeroize;

/// 配对码长度（数字位数）。8 位 ≈ 26.6 bit，配合 Argon2id 与限速足以抵御在线爆破。
pub const PAIR_CODE_DIGITS: usize = 8;
/// 设备标识长度。
pub const DEVICE_ID_LEN: usize = 16;
/// 挑战随机数长度。
pub const NONCE_LEN: usize = 32;
/// 配对盐长度。
pub const SALT_LEN: usize = 16;
/// 派生密钥长度。
pub const KEY_LEN: usize = 32;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Error)]
pub enum AuthError {
    #[error("配对码必须是 {PAIR_CODE_DIGITS} 位数字")]
    InvalidPairCode,
    #[error("身份数据长度或版本不对（期望 {expected} 字节，实际 {actual}）")]
    InvalidIdentity { expected: usize, actual: usize },
    #[error("身份数据版本不支持：{0}")]
    UnsupportedIdentityVersion(u8),
    #[error("密钥派生失败：{0}")]
    Derive(String),
    #[error("公钥格式非法")]
    InvalidPublicKey,
    #[error("签名格式非法")]
    InvalidSignature,
}

/// Argon2id 参数。默认值按桌面机约 50–100 ms 设计。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Argon2Params {
    pub m_kib: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for Argon2Params {
    fn default() -> Self {
        Self {
            m_kib: 64 * 1024,
            t_cost: 3,
            p_cost: 1,
        }
    }
}

impl Argon2Params {
    /// 测试用的小参数（快，但不足以抵御离线爆破）。
    pub fn fast_for_tests() -> Self {
        Self {
            m_kib: 8 * 1024,
            t_cost: 1,
            p_cost: 1,
        }
    }

    fn build(&self) -> Result<Argon2<'static>, AuthError> {
        let params = Params::new(self.m_kib, self.t_cost, self.p_cost, Some(KEY_LEN))
            .map_err(|e| AuthError::Derive(e.to_string()))?;
        Ok(Argon2::new(Algorithm::Argon2id, Version::V0x13, params))
    }
}

/// 设备身份：稳定 id + Ed25519 长期密钥；私钥由 `SigningKey` 在自己的 `Drop` 里擦除（ed25519-dalek 的 zeroize 特性）。
pub struct DeviceIdentity {
    device_id: [u8; DEVICE_ID_LEN],
    signing_key: SigningKey,
}

impl fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 私钥绝不进日志。
        f.debug_struct("DeviceIdentity")
            .field("device_id", &hex(&self.device_id))
            .field("public_key", &hex(&self.public_key()))
            .finish_non_exhaustive()
    }
}

const IDENTITY_MAGIC: &[u8; 4] = b"ORA1";
/// 序列化长度：magic(4) + device_id(16) + seed(32)。
pub const IDENTITY_LEN: usize = 4 + DEVICE_ID_LEN + 32;

impl DeviceIdentity {
    /// 生成新身份（首次启动时调用一次）。
    pub fn generate() -> Self {
        let mut device_id = [0u8; DEVICE_ID_LEN];
        OsRng.fill_bytes(&mut device_id);
        Self {
            device_id,
            signing_key: SigningKey::generate(&mut OsRng),
        }
    }

    pub fn device_id(&self) -> [u8; DEVICE_ID_LEN] {
        self.device_id
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// 序列化为可持久化的字节串（调用方负责加密存储）。
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(IDENTITY_LEN);
        out.extend_from_slice(IDENTITY_MAGIC);
        out.extend_from_slice(&self.device_id);
        out.extend_from_slice(&self.signing_key.to_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AuthError> {
        if bytes.len() != IDENTITY_LEN {
            return Err(AuthError::InvalidIdentity {
                expected: IDENTITY_LEN,
                actual: bytes.len(),
            });
        }
        if &bytes[..4] != IDENTITY_MAGIC {
            return Err(AuthError::UnsupportedIdentityVersion(bytes[0]));
        }
        let mut device_id = [0u8; DEVICE_ID_LEN];
        device_id.copy_from_slice(&bytes[4..4 + DEVICE_ID_LEN]);
        let seed_start = 4 + DEVICE_ID_LEN;
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes[seed_start..seed_start + 32]);
        let signing_key = SigningKey::from_bytes(&seed);
        seed.zeroize();
        Ok(Self {
            device_id,
            signing_key,
        })
    }

    /// 用长期私钥签名（免码登录的挑战响应）。
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

/// 生成配对码：定长数字，拒绝采样以避免取模偏差。
pub fn random_pair_code() -> String {
    let modulus: u32 = 10u32.pow(PAIR_CODE_DIGITS as u32);
    // 拒绝采样上界：只接受小于 limit 的值，保证均匀分布。
    let limit = u32::MAX - (u32::MAX % modulus);
    let value = loop {
        let candidate = OsRng.next_u32();
        if candidate < limit {
            break candidate % modulus;
        }
    };
    format!("{value:0width$}", width = PAIR_CODE_DIGITS)
}

/// 校验配对码格式（不做任何哈希，纯格式检查）。
pub fn is_valid_pair_code(code: &str) -> bool {
    code.len() == PAIR_CODE_DIGITS && code.bytes().all(|b| b.is_ascii_digit())
}

/// 由配对码派生证明密钥（Argon2id）。
pub fn derive_pair_key(
    code: &str,
    salt: &[u8],
    params: &Argon2Params,
) -> Result<[u8; KEY_LEN], AuthError> {
    if !is_valid_pair_code(code) {
        return Err(AuthError::InvalidPairCode);
    }
    let mut out = [0u8; KEY_LEN];
    params
        .build()?
        .hash_password_into(code.as_bytes(), salt, &mut out)
        .map_err(|e| AuthError::Derive(e.to_string()))?;
    Ok(out)
}

/// 计算配对证明：HMAC-SHA256(K_pair, nonce || client_id || device_id)。
pub fn pair_proof(
    pair_key: &[u8; KEY_LEN],
    nonce: &[u8],
    client_id: &[u8],
    device_id: &[u8],
) -> [u8; KEY_LEN] {
    let mut mac = HmacSha256::new_from_slice(pair_key).expect("HMAC 接受任意长度密钥");
    mac.update(nonce);
    mac.update(client_id);
    mac.update(device_id);
    mac.finalize().into_bytes().into()
}

/// 常量时间校验配对证明。
pub fn verify_pair_proof(
    pair_key: &[u8; KEY_LEN],
    nonce: &[u8],
    client_id: &[u8],
    device_id: &[u8],
    proof: &[u8],
) -> bool {
    // 对方给的长度可能不对，先挡住再比较，避免常量时间比较里出现越界逻辑。
    if proof.len() != KEY_LEN {
        return false;
    }
    let expected = pair_proof(pair_key, nonce, client_id, device_id);
    constant_time_eq(&expected, proof)
}

/// 对任意字节消息校验 Ed25519 签名（严格校验，不接受弱公钥/可塑性签名）；与 [`verify_client_signature`] 的区别是消息布局由调用方给出，供自带域前缀的场景复用同一把长期公钥。
pub fn verify_signature(public_key: &[u8; 32], message: &[u8], signature: &[u8]) -> bool {
    let Ok(verifying) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    if signature.len() != 64 {
        return false;
    }
    let Ok(sig_bytes): Result<[u8; 64], _> = signature.try_into() else {
        return false;
    };
    verifying
        .verify_strict(message, &Signature::from_bytes(&sig_bytes))
        .is_ok()
}

/// 免码登录：校验客户端对挑战的签名（消息布局 `nonce ‖ device_id`）。
pub fn verify_client_signature(
    client_public_key: &[u8; 32],
    nonce: &[u8],
    device_id: &[u8],
    signature: &[u8],
) -> bool {
    let mut message = Vec::with_capacity(nonce.len() + device_id.len());
    message.extend_from_slice(nonce);
    message.extend_from_slice(device_id);
    verify_signature(client_public_key, &message, signature)
}

/// 控制端身份（免码登录时用私钥签名）。
pub struct ClientIdentity {
    client_id: [u8; DEVICE_ID_LEN],
    signing_key: SigningKey,
}

impl ClientIdentity {
    pub fn generate() -> Self {
        let mut client_id = [0u8; DEVICE_ID_LEN];
        OsRng.fill_bytes(&mut client_id);
        Self {
            client_id,
            signing_key: SigningKey::generate(&mut OsRng),
        }
    }

    pub fn client_id(&self) -> [u8; DEVICE_ID_LEN] {
        self.client_id
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    /// 对 (nonce || device_id) 签名。
    pub fn sign_challenge(&self, nonce: &[u8], device_id: &[u8]) -> [u8; 64] {
        let mut message = Vec::with_capacity(nonce.len() + device_id.len());
        message.extend_from_slice(nonce);
        message.extend_from_slice(device_id);
        self.signing_key.sign(&message).to_bytes()
    }

    /// 对任意字节消息签名，调用方负责消息域（前缀、字段顺序），密钥仍是本身份这把；与 [`DeviceIdentity::sign`] 对称。
    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(IDENTITY_LEN);
        out.extend_from_slice(IDENTITY_MAGIC);
        out.extend_from_slice(&self.client_id);
        out.extend_from_slice(&self.signing_key.to_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, AuthError> {
        if bytes.len() != IDENTITY_LEN {
            return Err(AuthError::InvalidIdentity {
                expected: IDENTITY_LEN,
                actual: bytes.len(),
            });
        }
        if &bytes[..4] != IDENTITY_MAGIC {
            return Err(AuthError::UnsupportedIdentityVersion(bytes[0]));
        }
        let mut client_id = [0u8; DEVICE_ID_LEN];
        client_id.copy_from_slice(&bytes[4..4 + DEVICE_ID_LEN]);
        let seed_start = 4 + DEVICE_ID_LEN;
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes[seed_start..seed_start + 32]);
        let signing_key = SigningKey::from_bytes(&seed);
        seed.zeroize();
        Ok(Self {
            client_id,
            signing_key,
        })
    }
}

/// 生成指定长度的随机字节。
pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut out = [0u8; N];
    OsRng.fill_bytes(&mut out);
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_code_is_digits_and_fixed_length() {
        for _ in 0..50 {
            let code = random_pair_code();
            assert!(is_valid_pair_code(&code), "生成的配对码非法：{code}");
        }
    }

    #[test]
    fn pair_code_rejects_bad_input() {
        assert!(!is_valid_pair_code("1234567"));
        assert!(!is_valid_pair_code("123456789"));
        assert!(!is_valid_pair_code("1234567a"));
        assert!(!is_valid_pair_code(""));
    }

    #[test]
    fn derive_pair_key_is_deterministic_per_salt() {
        let params = Argon2Params::fast_for_tests();
        let salt = [7u8; SALT_LEN];
        let a = derive_pair_key("12345678", &salt, &params).unwrap();
        let b = derive_pair_key("12345678", &salt, &params).unwrap();
        assert_eq!(a, b);

        let other_salt = [9u8; SALT_LEN];
        let c = derive_pair_key("12345678", &other_salt, &params).unwrap();
        assert_ne!(a, c, "不同盐必须派生不同密钥");
    }

    #[test]
    fn derive_pair_key_rejects_bad_code() {
        let params = Argon2Params::fast_for_tests();
        assert!(matches!(
            derive_pair_key("1234", &[0u8; 16], &params),
            Err(AuthError::InvalidPairCode)
        ));
    }

    #[test]
    fn pair_proof_roundtrip_and_rejects_tampering() {
        let key = [3u8; KEY_LEN];
        let nonce = [1u8; NONCE_LEN];
        let client_id = [2u8; DEVICE_ID_LEN];
        let device_id = [4u8; DEVICE_ID_LEN];
        let proof = pair_proof(&key, &nonce, &client_id, &device_id);
        assert!(verify_pair_proof(
            &key, &nonce, &client_id, &device_id, &proof
        ));

        // 任意一个输入变化都必须失败。
        assert!(!verify_pair_proof(
            &key,
            &[9u8; NONCE_LEN],
            &client_id,
            &device_id,
            &proof
        ));
        assert!(!verify_pair_proof(
            &key,
            &nonce,
            &[9u8; DEVICE_ID_LEN],
            &device_id,
            &proof
        ));
        let mut wrong = proof;
        wrong[0] ^= 0xff;
        assert!(!verify_pair_proof(
            &key, &nonce, &client_id, &device_id, &wrong
        ));
        assert!(!verify_pair_proof(
            &key,
            &nonce,
            &client_id,
            &device_id,
            &proof[..8]
        ));
    }

    #[test]
    fn device_identity_roundtrip_keeps_keys() {
        let id = DeviceIdentity::generate();
        let bytes = id.to_bytes();
        assert_eq!(bytes.len(), IDENTITY_LEN);
        let restored = DeviceIdentity::from_bytes(&bytes).unwrap();
        assert_eq!(restored.device_id(), id.device_id());
        assert_eq!(restored.public_key(), id.public_key());
    }

    #[test]
    fn identity_rejects_wrong_length_and_magic() {
        assert!(matches!(
            DeviceIdentity::from_bytes(&[0u8; 10]),
            Err(AuthError::InvalidIdentity { .. })
        ));
        let mut bytes = DeviceIdentity::generate().to_bytes();
        bytes[0] = b'X';
        assert!(matches!(
            DeviceIdentity::from_bytes(&bytes),
            Err(AuthError::UnsupportedIdentityVersion(_))
        ));
    }

    #[test]
    fn debug_does_not_leak_private_key() {
        let id = DeviceIdentity::generate();
        let text = format!("{id:?}");
        let secret = hex(&id.to_bytes()[IDENTITY_LEN - 32..]);
        assert!(!text.contains(&secret), "Debug 输出泄露了私钥：{text}");
    }

    #[test]
    fn client_signature_verifies_and_rejects_wrong_nonce() {
        let client = ClientIdentity::generate();
        let nonce = [5u8; NONCE_LEN];
        let device_id = [6u8; DEVICE_ID_LEN];
        let sig = client.sign_challenge(&nonce, &device_id);
        assert!(verify_client_signature(
            &client.public_key(),
            &nonce,
            &device_id,
            &sig
        ));
        assert!(!verify_client_signature(
            &client.public_key(),
            &[7u8; NONCE_LEN],
            &device_id,
            &sig
        ));
        assert!(!verify_client_signature(
            &[0u8; 32], &nonce, &device_id, &sig
        ));
        assert!(!verify_client_signature(
            &client.public_key(),
            &nonce,
            &device_id,
            &sig[..10]
        ));
    }

    #[test]
    fn arbitrary_message_signature_roundtrips() {
        // presence 这类自带域前缀的调用方只该复用这把长期私钥，不该自己拼密码学。
        let client = ClientIdentity::generate();
        let message = b"ORP1-PRESENCE-QUERY\nPOST\n/api/presence/lookup";
        let signature = client.sign(message);
        assert!(verify_signature(&client.public_key(), message, &signature));
        assert!(!verify_signature(
            &client.public_key(),
            b"ORP1-PRESENCE-REPORT",
            &signature
        ));
        assert!(!verify_signature(&[0u8; 32], message, &signature));
        assert!(!verify_signature(
            &client.public_key(),
            message,
            &signature[..10]
        ));
    }

    #[test]
    fn client_identity_roundtrip_keeps_keys() {
        let c = ClientIdentity::generate();
        let restored = ClientIdentity::from_bytes(&c.to_bytes()).unwrap();
        assert_eq!(restored.client_id(), c.client_id());
        assert_eq!(restored.public_key(), c.public_key());
    }
}
