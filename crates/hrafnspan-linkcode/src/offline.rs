//! Signed, bounded offer/return codes for out-of-band UDP rendezvous.
//! This codec owns no sockets or signaling service. A return code is bound to
//! the complete signed offer; transport still authenticates the eventual peer.

use hrafnspan_proto::linkcode::{base32_decode, base32_encode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

const DOMAIN: &[u8] = b"Hrafnspan offline rendezvous v1\0";
const BOUND_DOMAIN: &[u8] = b"Hrafnspan offline rendezvous v2\0";
const MAX_BODY: usize = 800;
use crate::invitation::TlsBinding;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Offer,
    Return,
}

#[derive(Clone, Serialize, Deserialize)]
struct LegacyPayload {
    version: u8,
    kind: Kind,
    public_key: [u8; 32],
    expires: u32,
    nonce: [u8; 16],
    reply_to: Option<[u8; 32]>,
    candidates: Vec<SocketAddr>,
    pair: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Payload {
    base: LegacyPayload,
    tls: Option<TlsBinding>,
}

impl std::ops::Deref for Payload {
    type Target = LegacyPayload;
    fn deref(&self) -> &Self::Target {
        &self.base
    }
}

impl Payload {
    fn bytes(&self) -> Result<Vec<u8>, ExchangeError> {
        if self.version == 1 {
            postcard::to_allocvec(&self.base)
        } else {
            postcard::to_allocvec(self)
        }
        .map_err(|_| ExchangeError::Format)
    }
    fn parse(bytes: &[u8]) -> Result<Self, ExchangeError> {
        match bytes.first() {
            Some(1) => Ok(Self {
                base: postcard::from_bytes(bytes).map_err(|_| ExchangeError::Format)?,
                tls: None,
            }),
            Some(2) => postcard::from_bytes(bytes).map_err(|_| ExchangeError::Format),
            _ => Err(ExchangeError::Format),
        }
    }
}

#[derive(Clone)]
pub struct Exchange {
    payload: Payload,
    signature: [u8; 64],
}

impl std::fmt::Debug for Exchange {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Exchange")
            .field("kind", &self.payload.kind)
            .field("expires", &self.payload.expires)
            .field("candidates", &self.payload.candidates)
            .field("has_pair", &self.payload.pair.is_some())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExchangeError {
    #[error("离线连接码文件读取或写入失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("离线连接码无效或不完整")]
    Format,
    #[error("离线连接码签名无效")]
    Signature,
    #[error("离线连接码已过期，请重新生成")]
    Expired,
    #[error("回传码不属于当前连接请求")]
    WrongOffer,
}

impl Exchange {
    pub fn offer(
        public_key: [u8; 32],
        candidates: Vec<SocketAddr>,
        expires: u32,
        nonce: [u8; 16],
        pair: Option<String>,
        signer: impl FnOnce(&[u8]) -> [u8; 64],
    ) -> Result<Self, ExchangeError> {
        Self::sign(
            Payload {
                base: LegacyPayload {
                    version: 1,
                    kind: Kind::Offer,
                    public_key,
                    expires,
                    nonce,
                    reply_to: None,
                    candidates,
                    pair,
                },
                tls: None,
            },
            signer,
        )
    }

    pub fn offer_with_tls(
        public_key: [u8; 32],
        tls: TlsBinding,
        candidates: Vec<SocketAddr>,
        expires: u32,
        nonce: [u8; 16],
        pair: Option<String>,
        signer: impl FnOnce(&[u8]) -> [u8; 64],
    ) -> Result<Self, ExchangeError> {
        Self::sign(
            Payload {
                base: LegacyPayload {
                    version: 2,
                    kind: Kind::Offer,
                    public_key,
                    expires,
                    nonce,
                    reply_to: None,
                    candidates,
                    pair,
                },
                tls: Some(tls),
            },
            signer,
        )
    }

    pub fn reply(
        &self,
        public_key: [u8; 32],
        candidates: Vec<SocketAddr>,
        signer: impl FnOnce(&[u8]) -> [u8; 64],
    ) -> Result<Self, ExchangeError> {
        if self.kind() != Kind::Offer {
            return Err(ExchangeError::WrongOffer);
        }
        Self::sign(
            Payload {
                base: LegacyPayload {
                    version: self.payload.version,
                    kind: Kind::Return,
                    public_key,
                    expires: self.payload.expires,
                    nonce: self.payload.nonce,
                    reply_to: Some(self.digest()),
                    candidates,
                    pair: None,
                },
                tls: None,
            },
            signer,
        )
    }

    fn validate(payload: &Payload) -> Result<(), ExchangeError> {
        if !matches!(payload.version, 1 | 2)
            || payload.candidates.is_empty()
            || payload.candidates.len() > 4
            || payload
                .candidates
                .iter()
                .any(|a| a.port() == 0 || a.ip().is_unspecified() || a.ip().is_multicast())
            || payload.nonce == [0; 16]
            || payload
                .pair
                .as_ref()
                .is_some_and(|p| p.len() != 8 || !p.bytes().all(|b| b.is_ascii_digit()))
            || (payload.kind == Kind::Offer && payload.reply_to.is_some())
            || (payload.version == 1 && payload.tls.is_some())
            || (payload.version == 2 && payload.kind == Kind::Offer && payload.tls.is_none())
            || (payload.kind == Kind::Return
                && (payload.reply_to.is_none() || payload.pair.is_some() || payload.tls.is_some()))
        {
            return Err(ExchangeError::Format);
        }
        Ok(())
    }

    fn sign(
        payload: Payload,
        signer: impl FnOnce(&[u8]) -> [u8; 64],
    ) -> Result<Self, ExchangeError> {
        Self::validate(&payload)?;
        let bytes = payload.bytes()?;
        let signature = signer(&signable(&bytes));
        if !hrafnspan_auth::verify_signature(&payload.public_key, &signable(&bytes), &signature) {
            return Err(ExchangeError::Signature);
        }
        let exchange = Self { payload, signature };
        if exchange.encode().len() > MAX_BODY + 8 {
            return Err(ExchangeError::Format);
        }
        Ok(exchange)
    }

    pub fn encode(&self) -> String {
        let mut bytes = self
            .payload
            .bytes()
            .expect("bounded exchange is serializable");
        bytes.extend_from_slice(&self.signature);
        format!(
            "{}-{}",
            if self.kind() == Kind::Offer {
                "ORP1"
            } else {
                "ORR1"
            },
            base32_encode(&bytes)
        )
    }

    pub fn decode(raw: &str, now: u32) -> Result<Self, ExchangeError> {
        if raw.len() > 2 * MAX_BODY {
            return Err(ExchangeError::Format);
        }
        let clean: String = raw
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .flat_map(char::to_uppercase)
            .collect();
        let (kind, body) = if let Some(body) = clean.strip_prefix("ORP1") {
            (Kind::Offer, body)
        } else if let Some(body) = clean.strip_prefix("ORR1") {
            (Kind::Return, body)
        } else {
            return Err(ExchangeError::Format);
        };
        if body.is_empty() || body.len() > MAX_BODY {
            return Err(ExchangeError::Format);
        }
        let bytes = base32_decode(body).map_err(|_| ExchangeError::Format)?;
        if bytes.len() <= 64 || base32_encode(&bytes) != body {
            return Err(ExchangeError::Format);
        }
        let (payload_bytes, signature_bytes) = bytes.split_at(bytes.len() - 64);
        // Verify against a bounded parsed payload, then require its canonical
        // serialization: no trailing values or alternative encodings are accepted.
        let payload = Payload::parse(payload_bytes)?;
        Self::validate(&payload)?;
        if payload.kind != kind || payload.bytes()? != payload_bytes {
            return Err(ExchangeError::Format);
        }
        let signature: [u8; 64] = signature_bytes
            .try_into()
            .map_err(|_| ExchangeError::Format)?;
        if !hrafnspan_auth::verify_signature(
            &payload.public_key,
            &signable(payload_bytes),
            &signature,
        ) {
            return Err(ExchangeError::Signature);
        }
        if payload.expires <= now {
            return Err(ExchangeError::Expired);
        }
        Ok(Self { payload, signature })
    }

    pub fn check_reply(&self, reply: &Self) -> Result<(), ExchangeError> {
        if self.kind() != Kind::Offer
            || reply.kind() != Kind::Return
            || reply.payload.reply_to != Some(self.digest())
            || reply.payload.nonce != self.payload.nonce
            || reply.payload.expires != self.payload.expires
            || reply.payload.version != self.payload.version
        {
            return Err(ExchangeError::WrongOffer);
        }
        Ok(())
    }

    pub fn kind(&self) -> Kind {
        self.payload.kind
    }
    pub fn read_file(path: &std::path::Path, now: u32) -> Result<Self, ExchangeError> {
        use std::io::Read;
        let file = std::fs::File::open(path)?;
        let mut bytes = Vec::new();
        file.take((2 * MAX_BODY + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 2 * MAX_BODY {
            return Err(ExchangeError::Format);
        }
        Self::decode(
            std::str::from_utf8(&bytes).map_err(|_| ExchangeError::Format)?,
            now,
        )
    }
    pub fn write_file(&self, path: &std::path::Path) -> Result<(), ExchangeError> {
        use std::io::Write;
        // Never overwrite another offer, return code or unrelated file.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(self.encode().as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    }
    pub fn public_key(&self) -> &[u8; 32] {
        &self.payload.public_key
    }
    pub fn tls(&self) -> Option<TlsBinding> {
        self.payload.tls
    }
    pub fn candidates(&self) -> &[SocketAddr] {
        &self.payload.candidates
    }
    pub fn pair(&self) -> Option<&str> {
        self.payload.pair.as_deref()
    }
    pub fn expires(&self) -> u32 {
        self.payload.expires
    }
    pub fn digest(&self) -> [u8; 32] {
        Sha256::digest(self.encode().as_bytes()).into()
    }
    pub fn punch_nonce(&self) -> [u8; 8] {
        self.digest()[..8].try_into().expect("fixed digest")
    }
}

fn signable(bytes: &[u8]) -> Vec<u8> {
    let domain = if bytes.first() == Some(&2) {
        BOUND_DOMAIN
    } else {
        DOMAIN
    };
    let mut result = Vec::with_capacity(domain.len() + bytes.len());
    result.extend_from_slice(domain);
    result.extend_from_slice(bytes);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrafnspan_auth::{ClientIdentity, DeviceIdentity};

    #[test]
    fn signed_return_is_bound_to_one_complete_offer_and_redacts_pair_secret() {
        let host = DeviceIdentity::generate();
        let controller = ClientIdentity::generate();
        let offer = Exchange::offer(
            host.public_key(),
            vec!["203.0.113.1:9800".parse().unwrap()],
            1600,
            [1; 16],
            Some("12345678".into()),
            |m| host.sign(m),
        )
        .unwrap();
        let decoded = Exchange::decode(&offer.encode().to_lowercase(), 1000).unwrap();
        assert_eq!(decoded.pair(), Some("12345678"));
        assert!(!format!("{decoded:?}").contains("12345678"));
        let reply = decoded
            .reply(
                controller.public_key(),
                vec!["[2001:db8::1]:9988".parse().unwrap()],
                |m| controller.sign(m),
            )
            .unwrap();
        decoded
            .check_reply(&Exchange::decode(&reply.encode(), 1000).unwrap())
            .unwrap();
        let other = Exchange::offer(
            host.public_key(),
            vec!["203.0.113.1:9800".parse().unwrap()],
            1600,
            [2; 16],
            None,
            |m| host.sign(m),
        )
        .unwrap();
        assert!(matches!(
            other.check_reply(&reply),
            Err(ExchangeError::WrongOffer)
        ));
        assert!(matches!(
            Exchange::decode(&offer.encode(), 1600),
            Err(ExchangeError::Expired)
        ));
    }

    #[test]
    fn bound_offer_roundtrips_and_reply_covers_the_tls_certificate() {
        let host = DeviceIdentity::generate();
        let controller = ClientIdentity::generate();
        let tls = TlsBinding {
            device_id: [9; 16],
            certificate: [3; 32],
        };
        let offer = Exchange::offer_with_tls(
            host.public_key(),
            tls,
            vec!["203.0.113.1:9800".parse().unwrap()],
            1600,
            [1; 16],
            Some("12345678".into()),
            |m| host.sign(m),
        )
        .unwrap();
        let parsed = Exchange::decode(&offer.encode(), 1000).unwrap();
        assert_eq!(parsed.tls(), Some(tls));
        let reply = parsed
            .reply(
                controller.public_key(),
                vec!["203.0.113.2:9988".parse().unwrap()],
                |m| controller.sign(m),
            )
            .unwrap();
        parsed
            .check_reply(&Exchange::decode(&reply.encode(), 1000).unwrap())
            .unwrap();
        let changed = Exchange::offer_with_tls(
            host.public_key(),
            TlsBinding {
                certificate: [4; 32],
                ..tls
            },
            parsed.candidates().to_vec(),
            1600,
            [1; 16],
            Some("12345678".into()),
            |m| host.sign(m),
        )
        .unwrap();
        assert!(matches!(
            changed.check_reply(&reply),
            Err(ExchangeError::WrongOffer)
        ));
        let mut bytes = base32_decode(offer.encode().strip_prefix("ORP1-").unwrap()).unwrap();
        let at = bytes.len() - 65;
        bytes[at] ^= 1;
        assert!(Exchange::decode(&format!("ORP1-{}", base32_encode(&bytes)), 1000).is_err());
    }

    #[test]
    fn changed_prefix_signature_or_oversized_candidates_fail_closed() {
        let host = DeviceIdentity::generate();
        let offer = Exchange::offer(
            host.public_key(),
            vec!["127.0.0.1:9800".parse().unwrap()],
            1600,
            [1; 16],
            None,
            |m| host.sign(m),
        )
        .unwrap();
        assert!(Exchange::decode(&offer.encode().replacen("ORP1", "ORR1", 1), 1000).is_err());
        let mut text = offer.encode().into_bytes();
        let at = text.len() - 5;
        text[at] = if text[at] == b'A' { b'B' } else { b'A' };
        assert!(Exchange::decode(std::str::from_utf8(&text).unwrap(), 1000).is_err());
        assert!(Exchange::decode(&"ORP1-A".repeat(1000), 1000).is_err());
        assert!(Exchange::offer(
            host.public_key(),
            vec!["127.0.0.1:9800".parse().unwrap(); 5],
            1600,
            [1; 16],
            None,
            |m| host.sign(m)
        )
        .is_err());
    }
}
