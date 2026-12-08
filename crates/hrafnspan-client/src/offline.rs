//! Explicit two-way pairing without a signaling/relay service. Preparation
//! retains the STUN socket until the same socket is handed to QUIC.
use crate::{auth, Client, ClientConfig, ClientError, DecoderFactory, Transport};
use hrafnspan_linkcode::offline::{Exchange, Kind};
use std::{
    net::UdpSocket,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub struct Prepared {
    cfg: ClientConfig,
    offer: Exchange,
    socket: UdpSocket,
    reply: Exchange,
}

/// Keep the QUIC endpoint alive between reconnect attempts so NAT's UDP
/// binding does not disappear merely because a media connection was closed.
#[derive(Clone)]
pub struct RetainedRoute {
    endpoint: hrafnspan_quic::quinn::Endpoint,
    peer: std::net::SocketAddr,
    host_key: [u8; 32],
    trusted_peer: Option<crate::TrustedPeer>,
}

impl RetainedRoute {
    pub(crate) fn from_client(client: &Client) -> Option<Self> {
        Some(Self {
            endpoint: client.endpoint.clone()?,
            peer: client.quic.as_ref()?.remote_address(),
            host_key: client.peer_pubkey().try_into().ok()?,
            trusted_peer: client.cfg.trusted_peer.clone(),
        })
    }

    pub async fn connect(
        &self,
        cfg: &ClientConfig,
        factory: Option<DecoderFactory>,
    ) -> Result<Client, ClientError> {
        let mut cfg = cfg.clone();
        cfg.connect = self.peer.to_string();
        cfg.transport = Transport::Quic;
        cfg.relay = None;
        cfg.punch = None;
        cfg.punch_only = false;
        cfg.pair_code = None;
        cfg.trusted_peer = self.trusted_peer.clone().or(cfg.trusted_peer);
        let mut client = Client::connect_full_on(
            &cfg,
            factory,
            None,
            false,
            Some((self.endpoint.clone(), self.peer, None)),
            None,
        )
        .await?;
        if client.peer_pubkey() != self.host_key.as_slice() {
            client.shutdown().await;
            return Err(ClientError::Auth("重连设备身份已变化".into()));
        }
        client.set_direct_relink_enabled(false);
        Ok(client)
    }
}

impl Client {
    pub fn retained_quic_route(&self) -> Option<RetainedRoute> {
        RetainedRoute::from_client(self)
    }
}

impl Prepared {
    pub fn return_code(&self) -> String {
        self.reply.encode()
    }
    pub fn write_return(&self, path: &std::path::Path) -> Result<(), ClientError> {
        self.reply
            .write_file(path)
            .map_err(|e| ClientError::LinkCode(e.to_string()))
    }

    pub async fn connect(self, timeout: Duration) -> Result<Client, ClientError> {
        self.connect_with(timeout, None).await
    }

    /// Mobile clients supply their passthrough decoder just as for a direct
    /// connection; cancellation stops the retained-socket punch worker too.
    pub async fn connect_with(
        self,
        timeout: Duration,
        factory: Option<DecoderFactory>,
    ) -> Result<Client, ClientError> {
        let Prepared {
            mut cfg,
            offer,
            socket,
            ..
        } = self;
        if offer.expires() <= hrafnspan_proto::linkcode::now_unix() {
            return Err(ClientError::LinkCode("离线连接码已过期".into()));
        }
        let candidates: Vec<_> = offer
            .candidates()
            .iter()
            .copied()
            .filter(|addr| !cfg.punch_only || crate::offline::is_public_candidate(addr.ip()))
            .collect();
        let nonce = offer.punch_nonce();
        let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
        let cancelled = Arc::clone(&cancel.0);
        let (socket, peer) = tokio::task::spawn_blocking(move || {
            let peer = hrafnspan_punch::punch_with_prediction_cancellable(
                &socket,
                &candidates,
                nonce,
                timeout,
                &cancelled,
            )?;
            Ok::<_, hrafnspan_punch::PunchError>((socket, peer))
        })
        .await
        .map_err(|e| ClientError::Quic(e.to_string()))?
        .map_err(|e| ClientError::NoRoute(e.to_string()))?;
        cfg.connect = peer.to_string();
        cfg.transport = Transport::Quic;
        cfg.relay = None;
        cfg.punch = None;
        cfg.punch_only = false;
        if cfg.pair_code.is_none() {
            cfg.pair_code = offer.pair().map(str::to_owned);
        }
        if let Some(tls) = offer.tls() {
            cfg.trusted_peer = Some(crate::TrustedPeer {
                device_id: tls.device_id,
                certificate: tls.certificate,
            });
            cfg.tls = crate::TlsMode::Require;
        }
        let endpoint = hrafnspan_quic::client_endpoint_on(socket)
            .map_err(|e| ClientError::Quic(e.to_string()))?;
        let mut client = Client::connect_full_on(
            &cfg,
            factory,
            None,
            false,
            Some((endpoint, peer, None)),
            None,
        )
        .await?;
        if client.peer_pubkey() != offer.public_key() {
            client.shutdown().await;
            return Err(ClientError::Auth("被控端身份与离线连接码不一致".into()));
        }
        client.set_direct_relink_enabled(false);
        Ok(client)
    }
}

pub async fn prepare(cfg: &ClientConfig, text: &str, stun: &str) -> Result<Prepared, ClientError> {
    prepare_with_bind(cfg, text, stun, None).await
}

pub async fn prepare_with_bind(
    cfg: &ClientConfig,
    text: &str,
    stun: &str,
    bind: Option<std::net::Ipv4Addr>,
) -> Result<Prepared, ClientError> {
    prepare_with_egress(cfg, text, stun, bind, &[], None).await
}

pub async fn prepare_with_egress(
    cfg: &ClientConfig,
    text: &str,
    stun: &str,
    bind: Option<std::net::Ipv4Addr>,
    extra: &[hrafnspan_punch::ExtraEgress],
    stun_alt: Option<&str>,
) -> Result<Prepared, ClientError> {
    let offer = Exchange::decode(text, hrafnspan_proto::linkcode::now_unix())
        .map_err(|e| ClientError::LinkCode(e.to_string()))?;
    if offer.kind() != Kind::Offer {
        return Err(ClientError::LinkCode("需要被控端的离线连接码".into()));
    }
    let identity_path = cfg
        .identity_path
        .as_ref()
        .ok_or_else(|| ClientError::Auth("离线配对需要保存控制端身份".into()))?;
    let identity = auth::load_or_create_identity(identity_path)?;
    let stun = stun.to_string();
    let stun_alt = stun_alt.map(str::to_owned);
    let (socket, mapped) = tokio::task::spawn_blocking(move || {
        let socket = hrafnspan_punch::bind_socket_family_on(0, hrafnspan_punch::AddrFamily::V4, bind)?;
        let mapped=match hrafnspan_punch::stun_reflexive_hosts(&socket,&stun,stun_alt.as_deref(),Duration::from_secs(5)) {
            Ok(mapped)=>Some(mapped),
            Err(error)=>{tracing::warn!(event="offline_stun_unavailable",error=%error,"公网映射未确认，按手填出口与本机端口尝试");None}
        };
        Ok::<_, hrafnspan_punch::PunchError>((socket, mapped))
    }).await.map_err(|e| ClientError::Quic(e.to_string()))?
        .map_err(|e| ClientError::NoRoute(e.to_string()))?;
    let bound = socket
        .local_addr()
        .map_err(|e| ClientError::NoRoute(e.to_string()))?;
    let local_ip = if cfg.punch_only {
        None
    } else if bound.ip().is_unspecified() {
        hrafnspan_punch::physical_iface().map(|iface| std::net::IpAddr::V4(iface.ip))
    } else {
        Some(bound.ip())
    };
    let collected = hrafnspan_punch::invitation::collect(mapped, bound, local_ip, extra, 4);
    tracing::info!(
        event = "offline_candidates",
        manual_entries = extra.len(),
        candidates = collected.addresses.len(),
        omitted = collected.omitted,
        unsupported_family = collected.unsupported_family,
        "回传邀请已合并用户填写的出口"
    );
    let mut candidates = collected.addresses;
    if cfg.punch_only {
        candidates.retain(|addr| is_public_candidate(addr.ip()));
    }
    if candidates.is_empty() {
        return Err(ClientError::NoRoute(
            "STUN 无响应，且没有可用的手填公网出口".into(),
        ));
    }
    let reply = offer
        .reply(identity.public_key(), candidates, |m| identity.sign(m))
        .map_err(|e| ClientError::LinkCode(e.to_string()))?;
    Ok(Prepared {
        cfg: cfg.clone(),
        offer,
        socket,
        reply,
    })
}

pub fn is_public_candidate(ip: std::net::IpAddr) -> bool {
    hrafnspan_relay::sym_punch::public_candidate_ip(ip)
}
