use std::net::{SocketAddr, UdpSocket};
use std::time::Duration;

use hrafnspan_client::{Client, ClientConfig, ClientError, DecoderFactory};

pub(crate) struct Prepared {
    pub(crate) socket: UdpSocket,
    pub(crate) peers: Vec<SocketAddr>,
    pub(crate) session_id: String,
    pub(crate) certificate: [u8; 32],
    pub(crate) peer_key: [u8; 32],
    pub(crate) direct_addr: Option<SocketAddr>,
}

impl Prepared {
    pub(crate) async fn connect(
        self,
        cfg: &ClientConfig,
        factory: DecoderFactory,
    ) -> Result<Client, ClientError> {
        let Some(direct_addr) = self.direct_addr.filter(|_| !cfg.punch_only) else {
            return self.connect_udp(cfg, factory).await;
        };
        let mut direct_cfg = cfg.clone();
        direct_cfg.connect = direct_addr.to_string();
        let direct = tokio::time::timeout(
            Duration::from_secs(2),
            Client::connect_account_tcp(&direct_cfg, self.peer_key, factory.clone()),
        );
        let udp = self.connect_udp(cfg, factory);
        tokio::pin!(direct, udp);
        tokio::select! {
            biased;
            result = &mut direct => match result {
                Ok(Ok(client)) => Ok(client),
                _ => udp.await,
            },
            result = &mut udp => match result {
                Ok(client) => Ok(client),
                Err(error) => direct.await.ok().and_then(Result::ok).ok_or(error),
            },
        }
    }

    async fn connect_udp(
        self,
        cfg: &ClientConfig,
        factory: DecoderFactory,
    ) -> Result<Client, ClientError> {
        let Self {
            socket,
            mut peers,
            session_id,
            certificate,
            peer_key,
            ..
        } = self;
        if cfg.punch_only {
            peers.retain(|address| hrafnspan_client::offline::is_public_candidate(address.ip()));
        }
        let nonce = hrafnspan_punch::nonce_for(&session_id);
        let (socket, peer) = tokio::task::spawn_blocking(move || {
            let peer = hrafnspan_punch::punch_with_prediction(
                &socket,
                &peers,
                nonce,
                hrafnspan_punch::invitation::ACCOUNT_BUDGET,
            )?;
            Ok::<_, hrafnspan_punch::PunchError>((socket, peer))
        })
        .await
        .map_err(|error| ClientError::NoRoute(error.to_string()))?
        .map_err(|error| ClientError::NoRoute(error.to_string()))?;
        tokio::time::timeout(
            Duration::from_secs(3),
            Client::connect_account_udp(
                cfg,
                socket,
                peer,
                certificate,
                peer_key,
                None,
                Some(factory),
            ),
        )
        .await
        .map_err(|_| ClientError::NoRoute("账号 UDP 握手超时".into()))?
    }
}
