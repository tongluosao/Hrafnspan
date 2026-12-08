//! 控制端侧鉴权：身份持久化与挑战应答。
//!
//! `challenge.salt` 为 Some：首次配对，用配对码经 Argon2id 派生密钥做 HMAC 证明；为 None：已被信任，用 Ed25519 私钥对挑战签名。
//! 身份文件只存私钥种子，**不上传任何明文凭据**。

use std::path::Path;

use hrafnspan_auth::{derive_pair_key, pair_proof, Argon2Params, ClientIdentity};
use hrafnspan_proto::{AuthChallenge, AuthResponse};

use crate::ClientError;

/// 读取身份文件；不存在或损坏时生成新身份并写回。
///
/// 损坏时直接覆盖：控制端身份丢了只影响免码登录（需要重新配对），
/// 不像被控端身份那样会改变设备 id，因此不做备份。
pub fn load_or_create_identity(path: &Path) -> Result<ClientIdentity, ClientError> {
    if let Ok(bytes) = std::fs::read(path) {
        match ClientIdentity::from_bytes(&bytes) {
            Ok(id) => return Ok(id),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "控制端身份文件损坏，重新生成")
            }
        }
    }
    let identity = ClientIdentity::generate();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            ClientError::Auth(format!("无法创建身份目录 {}: {e}", parent.display()))
        })?;
    }
    std::fs::write(path, identity.to_bytes())
        .map_err(|e| ClientError::Auth(format!("无法写入身份文件 {}: {e}", path.display())))?;
    Ok(identity)
}

/// 按挑战构造响应。
pub fn build_response(
    identity: &ClientIdentity,
    challenge: &AuthChallenge,
    pair_code: Option<&str>,
) -> Result<AuthResponse, ClientError> {
    if challenge.nonce.is_empty() || challenge.device_id.is_empty() {
        return Err(ClientError::Auth("挑战缺少 nonce 或 device_id".into()));
    }

    if let Some(salt) = &challenge.salt {
        let code = pair_code
            .filter(|code| !code.is_empty())
            .ok_or(ClientError::PairCodeRequired)?;
        let params = challenge
            .argon2
            .map(|a| Argon2Params {
                m_kib: a.m_kib,
                t_cost: a.t_cost,
                p_cost: a.p_cost,
            })
            .unwrap_or_default();
        let key = derive_pair_key(code, salt, &params)
            .map_err(|e| ClientError::Auth(format!("配对码派生失败: {e}")))?;
        let proof = pair_proof(
            &key,
            &challenge.nonce,
            &identity.client_id(),
            &challenge.device_id,
        );
        Ok(AuthResponse {
            client_id: identity.client_id().to_vec(),
            proof: proof.to_vec(),
        })
    } else {
        let signature = identity.sign_challenge(&challenge.nonce, &challenge.device_id);
        Ok(AuthResponse {
            client_id: identity.client_id().to_vec(),
            proof: signature.to_vec(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrafnspan_auth::verify_pair_proof;
    use hrafnspan_proto::Argon2Wire;

    fn challenge_with_salt(salt: Vec<u8>) -> AuthChallenge {
        AuthChallenge {
            nonce: vec![1u8; 32],
            device_id: vec![2u8; 16],
            salt: Some(salt),
            argon2: Some(Argon2Wire {
                m_kib: 8,
                t_cost: 1,
                p_cost: 1,
            }),
        }
    }

    #[test]
    fn pairing_response_uses_same_key_as_agent() {
        let id = ClientIdentity::generate();
        let salt = vec![5u8; 16];
        let challenge = challenge_with_salt(salt.clone());
        let resp = build_response(&id, &challenge, Some("12345678")).unwrap();
        assert_eq!(resp.client_id, id.client_id());

        // 被控端侧用同样参数重算，必须一致
        let params = Argon2Params {
            m_kib: 8,
            t_cost: 1,
            p_cost: 1,
        };
        let key = derive_pair_key("12345678", &salt, &params).unwrap();
        assert!(verify_pair_proof(
            &key,
            &challenge.nonce,
            &id.client_id(),
            &challenge.device_id,
            &resp.proof
        ));
    }

    #[test]
    fn pairing_without_code_is_an_error() {
        let id = ClientIdentity::generate();
        let challenge = challenge_with_salt(vec![0u8; 16]);
        for code in [None, Some("")] {
            assert!(matches!(
                build_response(&id, &challenge, code),
                Err(ClientError::PairCodeRequired)
            ));
        }
    }

    #[test]
    fn trusted_response_is_a_signature_over_challenge() {
        let id = ClientIdentity::generate();
        let challenge = AuthChallenge {
            nonce: vec![7u8; 32],
            device_id: vec![8u8; 16],
            salt: None,
            argon2: None,
        };
        let resp = build_response(&id, &challenge, None).unwrap();
        assert!(hrafnspan_auth::verify_client_signature(
            &id.public_key(),
            &challenge.nonce,
            &challenge.device_id,
            &resp.proof
        ));
    }

    #[test]
    fn rejects_empty_challenge() {
        let id = ClientIdentity::generate();
        let challenge = AuthChallenge {
            nonce: vec![],
            device_id: vec![9u8; 16],
            salt: None,
            argon2: None,
        };
        assert!(matches!(
            build_response(&id, &challenge, None),
            Err(ClientError::Auth(_))
        ));
    }
}
