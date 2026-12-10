use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use hrafnspan_auth::ClientIdentity;
use hrafnspan_client::{
    Client, ClientConfig, ClientError, DecoderFactory, TlsMode, Transport, TrustedPeer,
};
use hrafnspan_proto::message::CAP_NO_AUTH;
use hrafnspan_signal::presence::{PresenceClient, MAX_ENDPOINTS};

const ATTEMPT_TIMEOUT: Duration = Duration::from_millis(2500);
const PRESENCE_LOOKUP_COOLDOWN: Duration = Duration::from_secs(30);

/// 只用于已信任设备，保存的是设备 ID 和固定 TLS 证书摘要。
pub(super) struct Presence {
    server: String,
    peer: TrustedPeer,
    last_lookup: std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>,
}

impl Presence {
    pub(super) fn new(server: String, trust: &str) -> Option<Self> {
        let server = server.trim().trim_end_matches('/');
        if !(server.is_empty() || server.starts_with("https://") || server.starts_with("http://"))
            || trust.len() != 96
            || !trust.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let (id, certificate) = trust.split_at(32);
        Some(Self {
            server: server.to_owned(),
            peer: TrustedPeer {
                device_id: read_hex(id)?,
                certificate: read_hex(certificate)?,
            },
            last_lookup: std::sync::Mutex::new(None),
        })
    }

    pub(super) fn supports(config: &ClientConfig) -> bool {
        config.relay.is_none()
            && (config.transport == Transport::Quic || config.tls != TlsMode::Off)
    }

    pub(super) fn pin(&self, config: &mut ClientConfig) {
        config.trusted_peer = Some(self.peer.clone());
        config.pair_code = None;
    }

    pub(super) async fn connect(
        &self,
        config: &ClientConfig,
        factory: DecoderFactory,
    ) -> Result<(Client, bool), ClientError> {
        let mut attempt = config.clone();
        let primary = match dial(&attempt, &factory).await {
            Ok(client) => return Ok((client, false)),
            Err(error) => error,
        };
        if self.server.is_empty() {
            return Err(primary);
        }
        let Some(path) = attempt.identity_path.clone() else {
            return Err(primary);
        };
        let cached_endpoints = self.last_lookup.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .filter(|(at, _)| at.elapsed() < PRESENCE_LOOKUP_COOLDOWN)
                .map(|(_, eps)| eps.clone())
        });
        let endpoints = if let Some(eps) = cached_endpoints {
            eps
        } else {
            let server = self.server.clone();
            let target = self.peer.device_id;
            let lookup = tokio::task::spawn_blocking(move || {
                let identity = ClientIdentity::from_bytes(&std::fs::read(path).ok()?).ok()?;
                PresenceClient::with_timeout(&server, Duration::from_secs(2))
                    .lookup(&identity, &target)
                    .ok()
            })
            .await;
            let eps = match lookup {
                Ok(Some(reply)) => reply.endpoints,
                _ => Vec::new(),
            };
            if let Ok(mut guard) = self.last_lookup.lock() {
                *guard = Some((std::time::Instant::now(), eps.clone()));
            }
            eps
        };
        if endpoints.is_empty() {
            return Err(primary);
        }

        let old_address = attempt.connect.parse::<SocketAddr>().ok();
        let mut last_error = primary;
        let mut identity_error = None;
        for address in endpoints.iter().take(MAX_ENDPOINTS) {
            let Ok(address) = address.parse::<SocketAddr>() else {
                continue;
            };
            if Some(address) == old_address {
                continue;
            }
            attempt.connect = address.to_string();
            match dial(&attempt, &factory).await {
                Ok(client) => return Ok((client, true)),
                Err(
                    error @ (ClientError::Tls(_) | ClientError::Quic(_) | ClientError::Auth(_)),
                ) => {
                    identity_error = Some(error);
                }
                Err(error) => last_error = error,
            }
        }
        Err(identity_error.unwrap_or(last_error))
    }
}

async fn dial(config: &ClientConfig, factory: &DecoderFactory) -> Result<Client, ClientError> {
    tokio::time::timeout(
        ATTEMPT_TIMEOUT,
        Client::connect_with(config, Some(factory.clone())),
    )
    .await
    .map_err(|_| ClientError::NoRoute("连接已配对设备超时".into()))?
}

pub(super) fn trust_for(client: &Client, config: &ClientConfig) -> String {
    if !Presence::supports(config)
        || client.peer_caps() & CAP_NO_AUTH != 0
        || client.peer_device_id().len() != 16
    {
        return String::new();
    }
    let Some(certificate) = config
        .trusted_peer
        .as_ref()
        .map(|peer| peer.certificate)
        .or_else(|| Client::saved_certificate(config))
    else {
        return String::new();
    };
    let mut trust = String::with_capacity(96);
    for byte in client.peer_device_id().iter().chain(&certificate) {
        let _ = write!(trust, "{byte:02x}");
    }
    trust
}

fn read_hex<const N: usize>(input: &str) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&input[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn certificate_pinning_does_not_require_an_address_server() {
        let trust = format!("{}{}", "01".repeat(16), "ab".repeat(32));
        let pin = Presence::new(String::new(), &trust).unwrap();
        let mut cfg = ClientConfig {
            pair_code: Some("12345678".into()),
            ..Default::default()
        };
        pin.pin(&mut cfg);
        assert_eq!(cfg.trusted_peer.as_ref().unwrap().certificate, [0xab; 32]);
        assert_eq!(cfg.trusted_peer.as_ref().unwrap().device_id, [1; 16]);
        assert!(cfg.pair_code.is_none());
        assert!(Presence::new("file:///tmp".into(), &trust).is_none());
        assert!(Presence::new(String::new(), &trust[..94]).is_none());
    }
}
