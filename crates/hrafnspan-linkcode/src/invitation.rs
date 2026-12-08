//! OR2 authenticates an OR1 rendezvous payload and its optional first-use secret.
//! The invitation is temporary; the authenticated device identity stays stable.

use hrafnspan_proto::linkcode::{base32_decode, base32_encode, LinkCode, LinkCodeError};

const DOMAIN: &[u8] = b"Hrafnspan invitation v2\0";
const BOUND_DOMAIN: &[u8] = b"Hrafnspan invitation v3\0";
const MAX_TEXT: usize = 640;
const SIGNATURE: usize = 64;

/// A signed invitation pins the actual encrypted endpoint before authentication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TlsBinding {
    pub device_id: [u8; 16],
    pub certificate: [u8; 32],
}

#[derive(Clone)]
pub struct Invitation {
    pub code: LinkCode,
    pub pair_code: Option<String>,
    pub public_key: Option<[u8; 32]>,
    pub tls: Option<TlsBinding>,
    /// OR3 binds its listener transport too; older formats have no hint.
    pub quic: Option<bool>,
    /// A signed device-session broker route; older decoders reject this flag.
    pub session_broker: bool,
}

impl std::fmt::Debug for Invitation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Invitation")
            .field("code", &self.code)
            .field("has_pair_code", &self.pair_code.is_some())
            .field("signed", &self.public_key.is_some())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvitationError {
    #[error("连接码格式无效或不完整")]
    Format,
    #[error("连接码签名校验失败，请重新复制或扫码")]
    Signature,
    #[error("连接码签名与设备身份不匹配")]
    Identity,
    #[error("{0}")]
    Code(#[from] LinkCodeError),
}

fn canonical(raw: &str) -> Result<(u8, String), InvitationError> {
    // Bound the raw input as well as the cleaned body before allocating buffers.
    if raw.len() > MAX_TEXT * 2 {
        return Err(InvitationError::Format);
    }
    let text: String = raw
        .chars()
        .filter(|c| !c.is_whitespace() && !['\u{200b}', '\u{feff}'].contains(c))
        .flat_map(char::to_uppercase)
        .collect();
    let (version, body) = if let Some(body) = text.strip_prefix("OR3") {
        (3, body)
    } else if let Some(body) = text.strip_prefix("OR2") {
        (2, body)
    } else {
        return Err(InvitationError::Format);
    };
    let body = body.replace('-', "");
    if body.len() > MAX_TEXT || body.is_empty() {
        return Err(InvitationError::Format);
    }
    Ok((version, body))
}

pub fn is_signed(text: &str) -> bool {
    text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{200b}' || c == '\u{feff}')
        .get(..3)
        .is_some_and(|p| p.eq_ignore_ascii_case("OR2") || p.eq_ignore_ascii_case("OR3"))
}

fn signable(payload: &[u8]) -> Vec<u8> {
    let domain = if payload.first() == Some(&3) {
        BOUND_DOMAIN
    } else {
        DOMAIN
    };
    let mut message = Vec::with_capacity(domain.len() + payload.len());
    message.extend_from_slice(domain);
    message.extend_from_slice(payload);
    message
}

/// The signer retains ownership of its private key; only signatures cross this API.
pub fn encode(
    public_key: &[u8; 32],
    code: &LinkCode,
    pair_code: Option<&str>,
    signer: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<String, InvitationError> {
    encode_inner(public_key, None, false, false, code, pair_code, signer)
}

pub fn encode_bound(
    public_key: &[u8; 32],
    tls: TlsBinding,
    code: &LinkCode,
    pair_code: Option<&str>,
    signer: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<String, InvitationError> {
    encode_bound_transport(public_key, tls, false, code, pair_code, signer)
}

pub fn encode_bound_transport(
    public_key: &[u8; 32],
    tls: TlsBinding,
    quic: bool,
    code: &LinkCode,
    pair_code: Option<&str>,
    signer: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<String, InvitationError> {
    encode_inner(public_key, Some(tls), quic, false, code, pair_code, signer)
}

pub fn encode_session_broker(
    public_key: &[u8; 32],
    tls: TlsBinding,
    code: &LinkCode,
    pair_code: Option<&str>,
    signer: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<String, InvitationError> {
    encode_inner(public_key, Some(tls), false, true, code, pair_code, signer)
}

fn encode_inner(
    public_key: &[u8; 32],
    tls: Option<TlsBinding>,
    quic: bool,
    session_broker: bool,
    code: &LinkCode,
    pair_code: Option<&str>,
    signer: impl FnOnce(&[u8]) -> [u8; 64],
) -> Result<String, InvitationError> {
    if code.fingerprint() != &crate::fingerprint_of(public_key) {
        return Err(InvitationError::Identity);
    }
    if pair_code.is_some_and(|p| p.len() != 8 || !p.bytes().all(|c| c.is_ascii_digit())) {
        return Err(InvitationError::Format);
    }
    let inner = code.encode();
    if inner.len() > hrafnspan_proto::linkcode::MAX_TEXT_LEN {
        return Err(InvitationError::Format);
    }
    let pair = pair_code.unwrap_or("");
    let mut payload = Vec::new();
    let version = if tls.is_some() { 3 } else { 2 };
    payload.extend_from_slice(&[version, if session_broker { 2 } else { u8::from(quic) }]);
    payload.extend_from_slice(public_key);
    if let Some(tls) = tls {
        payload.extend_from_slice(&tls.device_id);
        payload.extend_from_slice(&tls.certificate);
    }
    payload.push(pair.len() as u8);
    payload.extend_from_slice(pair.as_bytes());
    payload.extend_from_slice(&(inner.len() as u16).to_le_bytes());
    payload.extend_from_slice(inner.as_bytes());
    let signature = signer(&signable(&payload));
    if !hrafnspan_auth::verify_signature(public_key, &signable(&payload), &signature) {
        return Err(InvitationError::Signature);
    }
    payload.extend_from_slice(&signature);
    let body = base32_encode(&payload);
    if body.len() > MAX_TEXT {
        return Err(InvitationError::Format);
    }
    Ok(format!("OR{version}-{body}"))
}

pub fn decode(text: &str, now: u32) -> Result<Invitation, InvitationError> {
    let (version, body) = canonical(text)?;
    let bytes = base32_decode(&body)?;
    // Reject nonzero trailing bits and alternate textual encodings of one nonce.
    if base32_encode(&bytes) != body || bytes.len() < 37 + SIGNATURE {
        return Err(InvitationError::Format);
    }
    if bytes[0] != version || bytes[1] > if version == 3 { 2 } else { 0 } {
        return Err(InvitationError::Format);
    }
    let public_key: [u8; 32] = bytes[2..34]
        .try_into()
        .map_err(|_| InvitationError::Format)?;
    let (tls, pair_at) = if version == 3 {
        if bytes.len() < 85 + SIGNATURE {
            return Err(InvitationError::Format);
        }
        (
            Some(TlsBinding {
                device_id: bytes[34..50].try_into().unwrap(),
                certificate: bytes[50..82].try_into().unwrap(),
            }),
            82,
        )
    } else {
        (None, 34)
    };
    let pair_len = bytes[pair_at] as usize;
    if pair_len != 0 && pair_len != 8 {
        return Err(InvitationError::Format);
    }
    let pair_end = pair_at + 1 + pair_len;
    let length_bytes = bytes
        .get(pair_end..pair_end + 2)
        .ok_or(InvitationError::Format)?;
    let inner_len = u16::from_le_bytes([length_bytes[0], length_bytes[1]]) as usize;
    if inner_len > hrafnspan_proto::linkcode::MAX_TEXT_LEN {
        return Err(InvitationError::Format);
    }
    let payload_end = pair_end + 2 + inner_len;
    if payload_end + SIGNATURE != bytes.len() {
        return Err(InvitationError::Format);
    }
    if !hrafnspan_auth::verify_signature(
        &public_key,
        &signable(&bytes[..payload_end]),
        &bytes[payload_end..],
    ) {
        return Err(InvitationError::Signature);
    }
    let inner = std::str::from_utf8(&bytes[pair_end + 2..payload_end])
        .map_err(|_| InvitationError::Format)?;
    let code = LinkCode::decode_at(inner, now)?;
    if code.fingerprint() != &crate::fingerprint_of(&public_key) {
        return Err(InvitationError::Identity);
    }
    let pair_code = if pair_len == 0 {
        None
    } else {
        let pair = &bytes[pair_at + 1..pair_end];
        if !pair.iter().all(u8::is_ascii_digit) {
            return Err(InvitationError::Format);
        }
        Some(String::from_utf8(pair.to_vec()).map_err(|_| InvitationError::Format)?)
    };
    Ok(Invitation {
        code,
        pair_code,
        public_key: Some(public_key),
        tls,
        quic: (version == 3).then_some(bytes[1] == 1),
        session_broker: version == 3 && bytes[1] == 2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrafnspan_auth::DeviceIdentity;
    use hrafnspan_proto::linkcode::LinkEndpoint;

    fn sample() -> (DeviceIdentity, LinkCode) {
        let identity = DeviceIdentity::generate();
        let code = LinkCode::new(
            crate::fingerprint_of(&identity.public_key()),
            vec![
                LinkEndpoint::V4([203, 0, 113, 3], 9500),
                LinkEndpoint::V6([1; 16], 9500),
            ],
            1600,
            [9; 6],
        )
        .unwrap();
        (identity, code)
    }

    #[test]
    fn session_broker_role_is_signed_and_cannot_be_downgraded_to_an_ordinary_agent() {
        let (identity, code) = sample();
        let tls = TlsBinding {
            device_id: [7; 16],
            certificate: [8; 32],
        };
        let text =
            encode_session_broker(&identity.public_key(), tls, &code, Some("12345678"), |m| {
                identity.sign(m)
            })
            .unwrap();
        let parsed = decode(&text, 1000).unwrap();
        assert!(parsed.session_broker);
        assert_eq!(parsed.quic, Some(false));
        assert_eq!(parsed.tls, Some(tls));
        let mut bytes = base32_decode(text.strip_prefix("OR3-").unwrap()).unwrap();
        bytes[1] = 0;
        assert_eq!(
            decode(&format!("OR3-{}", base32_encode(&bytes)), 1000).unwrap_err(),
            InvitationError::Signature
        );
        bytes[1] = 3;
        assert_eq!(
            decode(&format!("OR3-{}", base32_encode(&bytes)), 1000).unwrap_err(),
            InvitationError::Format
        );
    }

    #[test]
    fn one_signed_invitation_preserves_pairing_candidates_identity_and_expiry() {
        let (identity, code) = sample();
        let text = encode(&identity.public_key(), &code, Some("12345678"), |m| {
            identity.sign(m)
        })
        .unwrap();
        let parsed = decode(&text.to_lowercase(), 1000).unwrap();
        assert_eq!(parsed.pair_code.as_deref(), Some("12345678"));
        assert!(!format!("{parsed:?}").contains("12345678"));
        assert_eq!(parsed.public_key, Some(identity.public_key()));
        assert_eq!(parsed.code.endpoints(), code.endpoints());
        assert!(matches!(
            decode(&text, 1601),
            Err(InvitationError::Code(LinkCodeError::Expired))
        ));
    }

    #[test]
    fn signed_tls_binding_cannot_be_changed_or_downgraded() {
        let (identity, code) = sample();
        let tls = TlsBinding {
            device_id: [7; 16],
            certificate: [8; 32],
        };
        let text = encode_bound(&identity.public_key(), tls, &code, Some("12345678"), |m| {
            identity.sign(m)
        })
        .unwrap();
        assert!(is_signed(&text.to_lowercase()));
        let parsed = decode(&text, 1000).unwrap();
        assert_eq!(parsed.tls, Some(tls));
        assert_eq!(parsed.quic, Some(false));
        assert_eq!(parsed.public_key, Some(identity.public_key()));
        assert!(decode(&text.replacen("OR3", "OR2", 1), 1000).is_err());
        let mut bytes = base32_decode(text.strip_prefix("OR3-").unwrap()).unwrap();
        bytes[50] ^= 1;
        assert!(matches!(
            decode(&format!("OR3-{}", base32_encode(&bytes)), 1000),
            Err(InvitationError::Signature)
        ));
        let quic = encode_bound_transport(&identity.public_key(), tls, true, &code, None, |m| {
            identity.sign(m)
        })
        .unwrap();
        assert_eq!(decode(&quic, 1000).unwrap().quic, Some(true));
        let mut bytes = base32_decode(quic.strip_prefix("OR3-").unwrap()).unwrap();
        bytes[1] = 0;
        assert!(matches!(
            decode(&format!("OR3-{}", base32_encode(&bytes)), 1000),
            Err(InvitationError::Signature)
        ));
    }

    #[test]
    fn changed_signature_payload_and_truncation_are_rejected() {
        let (identity, code) = sample();
        let text = encode(&identity.public_key(), &code, None, |m| identity.sign(m)).unwrap();
        let mut bytes = base32_decode(text.strip_prefix("OR2-").unwrap()).unwrap();
        bytes[38] ^= 1;
        assert!(decode(&format!("OR2-{}", base32_encode(&bytes)), 1000).is_err());
        assert!(decode(&text[..text.len() - 5], 1000).is_err());
        assert!(decode(&"OR2-A".repeat(1000), 1000).is_err());
        let impostor = DeviceIdentity::generate();
        assert_eq!(
            encode(&identity.public_key(), &code, None, |m| impostor.sign(m)),
            Err(InvitationError::Signature)
        );
    }
}
