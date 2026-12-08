//! Explicit v6 device-broker negotiation. Ordinary agent streams remain v5.
use crate::{Client, ClientConfig, ClientError};
use hrafnspan_auth::ClientIdentity;
use hrafnspan_proto::{
    Hello, HelloAck, Management, ManagementAction, ManagementRequest, ManagementResult, Message,
    WindowsSession, WindowsSessionTarget, CAP_MANAGEMENT, CAP_NO_AUTH, CAP_SESSION_BROKER,
    SESSION_BROKER_PROTOCOL_VERSION,
};
use hrafnspan_transport::{BoxedStream, Connection};
use std::{future::Future, pin::Pin, sync::Arc};

type Choice = Pin<Box<dyn Future<Output = Result<WindowsSessionTarget, ClientError>> + Send>>;

#[derive(Clone)]
pub struct SessionSelectionHook(Arc<dyn Fn(Vec<WindowsSession>) -> Choice + Send + Sync>);
impl std::fmt::Debug for SessionSelectionHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SessionSelectionHook(..)")
    }
}
impl SessionSelectionHook {
    pub(crate) async fn choose(
        &self,
        rows: Vec<WindowsSession>,
    ) -> Result<WindowsSessionTarget, ClientError> {
        (self.0)(rows).await
    }
    pub fn new<F, Fut>(choose: F) -> Self
    where
        F: Fn(Vec<WindowsSession>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<WindowsSessionTarget, ClientError>> + Send + 'static,
    {
        Self(Arc::new(move |rows| Box::pin(choose(rows))))
    }
}

async fn request(
    conn: &mut Connection<BoxedStream>,
    id: u32,
    action: ManagementAction,
) -> Result<ManagementResult, ClientError> {
    conn.send(&Message::Management(Management::Request(
        ManagementRequest { id, action },
    )))
    .await?;
    let incoming = tokio::time::timeout(std::time::Duration::from_secs(10), conn.recv())
        .await
        .map_err(|_| ClientError::NoRoute("等待 Windows 会话响应超时".into()))??;
    match incoming {
        Message::Management(Management::Reply { id: reply, result }) if reply == id => match result
        {
            ManagementResult::Error(reason) => Err(ClientError::Protocol(reason)),
            result => Ok(result),
        },
        _ => Err(ClientError::Protocol("Windows 会话响应不匹配".into())),
    }
}

async fn root(
    conn: &mut Connection<BoxedStream>,
    cfg: &ClientConfig,
    identity: &ClientIdentity,
    hello: &Hello,
) -> Result<HelloAck, ClientError> {
    let mut hello = hello.clone();
    hello.protocol_version = SESSION_BROKER_PROTOCOL_VERSION;
    hello.caps = CAP_SESSION_BROKER | CAP_MANAGEMENT;
    conn.send(&Message::Hello(hello)).await?;
    let ack = Client::handshake_version(
        conn,
        identity,
        cfg.pair_code.as_deref(),
        SESSION_BROKER_PROTOCOL_VERSION,
    )
    .await?;
    if ack.caps & CAP_SESSION_BROKER == 0
        || ack.caps & CAP_NO_AUTH != 0
        || ack.device_id.len() != 16
        || ack.device_pubkey.len() != 32
    {
        return Err(ClientError::Auth("对端未提供经过认证的设备会话代理".into()));
    }
    if cfg
        .trusted_peer
        .as_ref()
        .is_some_and(|peer| ack.device_id.as_slice() != peer.device_id)
    {
        return Err(ClientError::Auth("会话代理与已配对设备不符".into()));
    }
    Ok(ack)
}

pub(crate) async fn handoff(
    conn: &mut Connection<BoxedStream>,
    cfg: &ClientConfig,
    identity: &ClientIdentity,
    hello: &Hello,
) -> Result<(HelloAck, WindowsSession), ClientError> {
    let root = root(conn, cfg, identity, hello).await?;
    let ManagementResult::WindowsSessions(mut rows) =
        request(conn, 1, ManagementAction::WindowsSessions).await?
    else {
        return Err(ClientError::Protocol("缺少 Windows 会话目录".into()));
    };
    let target = if let Some(choose) = &cfg.session_selector {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(180);
        'catalog: loop {
            let choice = choose.choose(rows.clone());
            tokio::pin!(choice);
            loop {
                tokio::select! {
                    chosen=&mut choice=>break 'catalog chosen?,
                    _=tokio::time::sleep_until(deadline)=>return Err(ClientError::NoRoute("等待会话选择超时".into())),
                    _=tokio::time::sleep(std::time::Duration::from_secs(2))=>{
                        let ManagementResult::WindowsSessions(updated)=request(conn,1,ManagementAction::WindowsSessions).await? else {
                            return Err(ClientError::Protocol("Windows 会话目录响应无效".into()));
                        };
                        if updated!=rows {rows=updated;continue 'catalog;}
                    }
                }
            }
        }
    } else {
        let available: Vec<_> = rows.iter().filter(|row| row.selectable).collect();
        if available.len() != 1 {
            return Err(ClientError::SessionSelectionRequired(rows));
        }
        available[0].target.clone()
    };
    let selected = rows
        .into_iter()
        .find(|row| row.selectable && row.target == target)
        .ok_or_else(|| ClientError::Protocol("所选 Windows 会话已失效".into()))?;
    let ManagementResult::WindowsSessionSelected(offer) = request(
        conn,
        2,
        ManagementAction::SelectWindowsSession(target.clone()),
    )
    .await?
    else {
        return Err(ClientError::Protocol("缺少已认证的会话转交信息".into()));
    };
    if offer.target != target {
        return Err(ClientError::Auth("被控会话与选择不一致".into()));
    }
    conn.send(&Message::Hello(hello.clone())).await?;
    let mut ack = Client::handshake(conn, identity, None).await?;
    if ack.device_id.as_slice() != offer.device_id
        || ack.device_pubkey.as_slice() != offer.public_key
        || ack.session_id != target.id
        || ack.caps & CAP_NO_AUTH != 0
    {
        return Err(ClientError::Auth(
            "辅助进程身份与已认证的会话转交不一致".into(),
        ));
    }
    // Device trust and the saved address belong to the machine broker. Media
    // dimensions, capabilities and the actual session ID belong to the helper.
    ack.device_id = root.device_id;
    ack.device_pubkey = root.device_pubkey;
    ack.device_name = root.device_name;
    ack.caps |= CAP_MANAGEMENT;
    Ok((ack, selected))
}

pub(crate) async fn revoke(
    cfg: &ClientConfig,
    identity: &ClientIdentity,
    device_id: &[u8],
    public_key: &[u8],
    id: u32,
) -> Result<ManagementResult, ClientError> {
    let report = |_| {};
    let mut control = Client::open_channel(cfg, &report, true).await?.conn;
    let hello = Hello {
        protocol_version: SESSION_BROKER_PROTOCOL_VERSION,
        client_name: cfg.client_name.clone(),
        caps: CAP_SESSION_BROKER | CAP_MANAGEMENT,
        client_id: identity.client_id().to_vec(),
        client_pubkey: identity.public_key().to_vec(),
    };
    let ack = root(&mut control, cfg, identity, &hello).await?;
    if ack.device_id != device_id || ack.device_pubkey != public_key {
        return Err(ClientError::Auth("撤销目标设备身份不符".into()));
    }
    let result = request(&mut control, id, ManagementAction::RevokePairing).await?;
    if result != ManagementResult::PairingRevoked {
        return Err(ClientError::Protocol("设备未确认撤销配对".into()));
    }
    Ok(result)
}

pub(crate) async fn revoke_saved(cfg: &ClientConfig) -> Result<(), ClientError> {
    let peer = cfg
        .trusted_peer
        .as_ref()
        .ok_or_else(|| ClientError::Auth("撤销配对需要已保存的设备身份与证书".into()))?;
    let path = cfg
        .identity_path
        .as_ref()
        .ok_or_else(|| ClientError::Auth("缺少原控制端身份，不能撤销配对".into()))?;
    let bytes = std::fs::read(path)
        .map_err(|_| ClientError::Auth("无法读取原控制端身份，已保留配对记录".into()))?;
    let identity = ClientIdentity::from_bytes(&bytes)
        .map_err(|_| ClientError::Auth("原控制端身份损坏，已保留配对记录".into()))?;
    let mut config = cfg.clone();
    if config
        .connect
        .get(..10)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("session://"))
    {
        config.connect = config.connect[10..].to_string();
        config.session_broker = true;
    }
    config.pair_code = None;
    config.session_selector = None;
    config.tls = crate::TlsMode::Require;
    if config.session_broker {
        config.transport = crate::Transport::Tcp;
        config.punch = None;
    }
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let report = |_| {};
        // Keep the QUIC endpoint alive until the durable revocation reply arrives.
        let mut channel = Client::open_channel(&config, &report, true).await?;
        let hello = Hello {
            protocol_version: if config.session_broker {
                SESSION_BROKER_PROTOCOL_VERSION
            } else {
                hrafnspan_proto::PROTOCOL_VERSION
            },
            client_name: config.client_name.clone(),
            caps: CAP_MANAGEMENT
                | if config.session_broker {
                    CAP_SESSION_BROKER
                } else {
                    0
                },
            client_id: identity.client_id().to_vec(),
            client_pubkey: identity.public_key().to_vec(),
        };
        channel.conn.send(&Message::Hello(hello.clone())).await?;
        let ack =
            Client::handshake_version(&mut channel.conn, &identity, None, hello.protocol_version)
                .await?;
        if ack.device_id.as_slice() != peer.device_id
            || ack.device_pubkey.len() != 32
            || ack.caps & CAP_NO_AUTH != 0
            || ack.caps & CAP_MANAGEMENT == 0
            || (config.session_broker && ack.caps & CAP_SESSION_BROKER == 0)
        {
            return Err(ClientError::Auth("撤销目标与已保存的设备身份不符".into()));
        }
        if request(&mut channel.conn, 1, ManagementAction::RevokePairing).await?
            != ManagementResult::PairingRevoked
        {
            return Err(ClientError::Protocol("设备未确认撤销配对".into()));
        }
        Ok(())
    })
    .await
    .map_err(|_| ClientError::NoRoute("撤销配对超时，已保留记录以便重试".into()))?
}
