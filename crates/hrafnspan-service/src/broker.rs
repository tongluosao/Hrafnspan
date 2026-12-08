//! Authenticated device control plane and a TLS-pinned handoff to a verified
//! user's helper. The broker never captures screens or performs user I/O.
use crate::session_registry::SessionRegistry;
use anyhow::{Context, Result};
use hrafnspan_auth_server::{AuthContext, PairingGuard};
use hrafnspan_proto::{
    HelloAck, Management, ManagementAction, ManagementResult, Message, CAP_MANAGEMENT,
    CAP_SESSION_BROKER, SESSION_BROKER_PROTOCOL_VERSION,
};
use hrafnspan_tls::TlsIdentity;
use hrafnspan_transport::{BoxedStream, Connection};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpListener,
    sync::{Notify, Semaphore},
    task::JoinSet,
};

const CONTROL_IDLE: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct BrokerConfig {
    pub listen: SocketAddr,
    pub data_dir: std::path::PathBuf,
}

#[derive(Default)]
struct Controller {
    revoked: AtomicBool,
    notify: Notify,
}
impl Controller {
    async fn revoked(&self) {
        // Register before testing the flag so notify_waiters cannot be missed.
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.revoked.load(Ordering::Acquire) {
            notified.await;
        }
    }
}

struct State {
    auth: Arc<AuthContext>,
    registry: Arc<SessionRegistry>,
    controllers: Mutex<HashMap<Vec<u8>, Weak<Controller>>>,
    limits: Mutex<HashMap<IpAddr, (PairingGuard, Instant)>>,
}

impl State {
    fn attach(&self, id: &[u8]) -> Arc<Controller> {
        let mut entries = self.controllers.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, entry| entry.strong_count() != 0);
        if let Some(existing) = entries
            .get(id)
            .and_then(Weak::upgrade)
            .filter(|entry| !entry.revoked.load(Ordering::Acquire))
        {
            return existing;
        }
        let controller = Arc::new(Controller::default());
        entries.insert(id.to_vec(), Arc::downgrade(&controller));
        controller
    }
    fn revoke(&self, id: &[u8], key: &[u8]) -> Result<()> {
        self.auth.revoke_pairing(id, key)?;
        if let Some(controller) = self
            .controllers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .and_then(Weak::upgrade)
        {
            controller.revoked.store(true, Ordering::Release);
            controller.notify.notify_waiters();
        }
        Ok(())
    }
    fn allow_attempt(&self, ip: IpAddr) -> bool {
        let mut entries = self.limits.lock().unwrap_or_else(|e| e.into_inner());
        entries.retain(|_, (_, last)| last.elapsed() < Duration::from_secs(300));
        if !entries.contains_key(&ip) && entries.len() >= 1024 {
            return false;
        }
        let entry = entries
            .entry(ip)
            .or_insert_with(|| (PairingGuard::default(), Instant::now()));
        entry.1 = Instant::now();
        entry.0.wait_for("peer").is_none()
    }
    fn authenticated(&self, ip: IpAddr, ok: bool) {
        if let Some((guard, _)) = self
            .limits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&ip)
        {
            if ok {
                guard.on_success("peer")
            } else {
                guard.on_failure("peer")
            }
        }
    }
}

/// The caller owns identity storage and must provision a protected machine data
/// directory before loading SYSTEM's identity. This listener is opt-in; it does
/// not replace any existing per-user agent identity or listener.
pub struct SessionBroker {
    listener: TcpListener,
    tls: Arc<rustls::ServerConfig>,
    state: Arc<State>,
    invitation: Option<InvitationFile>,
}

struct InvitationFile {
    directory: std::path::PathBuf,
    renew_at: Instant,
}

impl SessionBroker {
    pub async fn from_config(
        config: &BrokerConfig,
        registry: Arc<SessionRegistry>,
    ) -> Result<Self> {
        crate::private_data::prepare(&config.data_dir)?;
        let auth = Arc::new(AuthContext::load(&config.data_dir, None, true)?);
        let identity = TlsIdentity::load_or_create(&config.data_dir.join("tls"))?;
        let mut broker = Self::bind(config.listen, registry, auth.clone(), &identity).await?;
        broker.invitation = Some(InvitationFile {
            directory: config.data_dir.clone(),
            renew_at: Instant::now(),
        });
        broker.refresh_invitation(true)?;
        std::fs::write(
            config.data_dir.join("device.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "protocol":SESSION_BROKER_PROTOCOL_VERSION,"address":broker.local_addr()?.to_string(),
                "deviceId":auth.device_id(),"publicKey":auth.public_key(),"certificate":identity.fingerprint,
            }))?,
        )?;
        Ok(broker)
    }
    pub async fn bind(
        listen: SocketAddr,
        registry: Arc<SessionRegistry>,
        auth: Arc<AuthContext>,
        identity: &TlsIdentity,
    ) -> Result<Self> {
        anyhow::ensure!(
            auth.enabled() && !auth.pair_each_time(),
            "设备会话代理要求长期设备鉴权"
        );
        auth.set_tls_certificate(identity.fingerprint, false);
        Ok(Self {
            listener: TcpListener::bind(listen).await?,
            tls: hrafnspan_tls::server_config(identity)?,
            invitation: None,
            state: Arc::new(State {
                auth,
                registry,
                controllers: Mutex::new(HashMap::new()),
                limits: Mutex::new(HashMap::new()),
            }),
        })
    }
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }
    fn refresh_invitation(&mut self, rotate: bool) -> Result<()> {
        let address = self.local_addr()?;
        let public_key = self.state.auth.public_key();
        let generated = if address.ip().is_unspecified() {
            hrafnspan_linkcode::generate(
                &public_key,
                address.port(),
                hrafnspan_linkcode::DEFAULT_TTL_SECS,
            )?
        } else {
            let endpoint = match address {
                SocketAddr::V4(addr) => {
                    hrafnspan_proto::linkcode::LinkEndpoint::V4(addr.ip().octets(), addr.port())
                }
                SocketAddr::V6(addr) => {
                    hrafnspan_proto::linkcode::LinkEndpoint::V6(addr.ip().octets(), addr.port())
                }
            };
            hrafnspan_linkcode::generate_with_endpoints(
                &public_key,
                vec![endpoint],
                hrafnspan_linkcode::DEFAULT_TTL_SECS,
            )?
        };
        let (code, pair) = self
            .state
            .auth
            .signed_session_invitation(&generated.code, rotate)?;
        let file = self.invitation.as_mut().context("未配置会话邀请目录")?;
        let temporary = file.directory.join("session-code.tmp");
        std::fs::write(&temporary, code + "\n")?;
        std::fs::rename(&temporary, file.directory.join("session-code.txt"))?;
        std::fs::write(
            file.directory.join("pair-code.txt"),
            pair.context("缺少首次配对码")?,
        )?;
        file.renew_at =
            Instant::now() + Duration::from_secs(hrafnspan_linkcode::DEFAULT_TTL_SECS as u64);
        Ok(())
    }

    pub async fn run(mut self, stopping: Arc<AtomicBool>) -> Result<()> {
        let slots = Arc::new(Semaphore::new(64));
        let mut tasks = JoinSet::new();
        loop {
            if stopping.load(Ordering::Acquire) {
                return Ok(());
            }
            if self
                .invitation
                .as_ref()
                .is_some_and(|file| Instant::now() >= file.renew_at)
            {
                if let Err(error) = self.refresh_invitation(true) {
                    tracing::warn!(%error,"无法更新设备会话邀请，稍后重试");
                    if let Some(file) = self.invitation.as_mut() {
                        file.renew_at = Instant::now() + Duration::from_secs(5);
                    }
                }
            }
            tokio::select! {
                accepted=self.listener.accept() => {
                    let (stream,peer)=accepted?;
                    let Ok(slot)=slots.clone().try_acquire_owned() else {continue;};
                    if !self.state.allow_attempt(peer.ip()) {continue;}
                    let _=stream.set_nodelay(true);
                    let tls=self.tls.clone();let state=self.state.clone();
                    tasks.spawn(async move {
                        let _slot=slot;
                        if let Err(error)=handle(stream,tls,state,peer.ip()).await {
                            tracing::debug!(%peer,error=%error,"会话代理连接已结束");
                        }
                    });
                }
                _=tokio::time::sleep(Duration::from_millis(200)) => {
                    if stopping.load(Ordering::Acquire) {return Ok(());}
                }
                Some(_)=tasks.join_next(),if !tasks.is_empty()=>{}
            }
        }
    }
}

async fn reply(
    conn: &mut Connection<BoxedStream>,
    id: u32,
    result: ManagementResult,
) -> Result<()> {
    conn.send(&Message::Management(Management::Reply { id, result }))
        .await?;
    Ok(())
}

async fn handle(
    stream: tokio::net::TcpStream,
    tls: Arc<rustls::ServerConfig>,
    state: Arc<State>,
    ip: IpAddr,
) -> Result<()> {
    let tls =
        tokio::time::timeout(Duration::from_secs(5), hrafnspan_tls::accept(stream, tls)).await??;
    let mut conn = Connection::from_stream(Box::new(tls) as BoxedStream);
    let Message::Hello(hello) = tokio::time::timeout(Duration::from_secs(5), conn.recv()).await??
    else {
        anyhow::bail!("缺少设备握手")
    };
    anyhow::ensure!(
        hello.protocol_version == SESSION_BROKER_PROTOCOL_VERSION
            && hello.caps & CAP_SESSION_BROKER != 0,
        "需要明确协商会话代理协议"
    );
    let authenticated = tokio::time::timeout(
        Duration::from_secs(15),
        state.auth.authenticate(&mut conn, &hello, ip),
    )
    .await;
    let ok = matches!(&authenticated, Ok(Ok(true)));
    state.authenticated(ip, ok);
    anyhow::ensure!(authenticated??, "设备认证未通过");
    anyhow::ensure!(
        state
            .auth
            .is_trusted(&hello.client_id, &hello.client_pubkey),
        "设备配对已撤销"
    );
    let controller = state.attach(&hello.client_id);
    conn.send(&Message::HelloAck(HelloAck {
        protocol_version: SESSION_BROKER_PROTOCOL_VERSION,
        server_name: "Hrafnspan Windows".into(),
        device_name: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "Windows".into()),
        session_id: 0,
        width: 0,
        height: 0,
        caps: CAP_SESSION_BROKER | CAP_MANAGEMENT,
        device_pubkey: state.auth.public_key().to_vec(),
        device_id: state.auth.device_id().to_vec(),
    }))
    .await?;
    loop {
        let incoming = tokio::select! {
            _=controller.revoked()=>return Ok(()),
            result=tokio::time::timeout(CONTROL_IDLE,conn.recv())=>result??,
        };
        anyhow::ensure!(
            state
                .auth
                .is_trusted(&hello.client_id, &hello.client_pubkey),
            "设备配对已撤销"
        );
        let Message::Management(Management::Request(request)) = incoming else {
            if matches!(incoming, Message::Bye) {
                return Ok(());
            }
            anyhow::bail!("选择会话前不能执行用户操作");
        };
        match request.action {
            ManagementAction::WindowsSessions => {
                let rows = state.registry.catalog()?;
                reply(
                    &mut conn,
                    request.id,
                    ManagementResult::WindowsSessions(rows),
                )
                .await?;
            }
            ManagementAction::SelectWindowsSession(target) => {
                let prepared = async {
                    let mut lease = state.registry.reserve(&target)?;
                    let tcp = hrafnspan_transport::connect_tcp(&lease.endpoint.to_string()).await?;
                    let (cfg, _) = hrafnspan_tls::client_config(Some(lease.certificate))?;
                    let backend = hrafnspan_tls::connect(tcp, cfg).await?;
                    let binding = hrafnspan_tls::client_channel_binding(&backend)?;
                    lease
                        .authorize(
                            hello.client_id.as_slice().try_into()?,
                            hello.client_pubkey.as_slice().try_into()?,
                            binding,
                        )
                        .await?;
                    anyhow::ensure!(
                        !controller.revoked.load(Ordering::Acquire)
                            && state
                                .auth
                                .is_trusted(&hello.client_id, &hello.client_pubkey),
                        "授权期间设备配对已撤销"
                    );
                    Ok::<_, anyhow::Error>((lease, backend))
                };
                let result = tokio::select! {
                    _=controller.revoked()=>return Ok(()),
                    result=tokio::time::timeout(Duration::from_secs(8),prepared)=>result.context("连接目标会话超时").and_then(|value|value),
                };
                match result {
                    Ok((lease, mut backend)) => {
                        reply(
                            &mut conn,
                            request.id,
                            ManagementResult::WindowsSessionSelected(lease.offer.clone()),
                        )
                        .await?;
                        let mut stream = conn.into_stream()?;
                        let copy = tokio::io::copy_bidirectional(&mut stream, &mut backend);
                        tokio::pin!(copy);
                        loop {
                            tokio::select! {
                                _=controller.revoked()=>return Ok(()),
                                result=&mut copy=>{result?;return Ok(());}
                                _=tokio::time::sleep(Duration::from_secs(2))=>{
                                    if !lease.is_current() || !state.auth.is_trusted(&hello.client_id,&hello.client_pubkey) {return Ok(());}
                                }
                            }
                        }
                    }
                    Err(error) => {
                        reply(
                            &mut conn,
                            request.id,
                            ManagementResult::Error(error.to_string().chars().take(160).collect()),
                        )
                        .await?;
                    }
                }
            }
            ManagementAction::RevokePairing => {
                state.revoke(&hello.client_id, &hello.client_pubkey)?;
                reply(&mut conn, request.id, ManagementResult::PairingRevoked).await?;
                return Ok(());
            }
            _ => {
                reply(
                    &mut conn,
                    request.id,
                    ManagementResult::Error("请先选择 Windows 会话".into()),
                )
                .await?
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        session::{SessionDetails, SessionInfo, SessionState},
        ServiceConn, SessionOptions,
    };
    use hrafnspan_proto::{
        CodecId, ServiceBrokerMessage, ServiceHello, ServiceMessage, WindowsSessionTarget,
    };

    #[tokio::test]
    async fn saved_pairing_revokes_without_a_logged_in_user_or_new_identity() {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-broker-revoke-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root =
            Arc::new(AuthContext::load(&dir.join("root"), Some("12345678".into()), true).unwrap());
        let tls = TlsIdentity::load_or_create(&dir.join("tls")).unwrap();
        let identity = hrafnspan_auth::ClientIdentity::generate();
        let name: String = identity
            .client_id()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        std::fs::write(
            dir.join("root/trusted").join(name + ".bin"),
            identity.public_key(),
        )
        .unwrap();
        let catalog_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = catalog_calls.clone();
        let registry = SessionRegistry::with_provider(Arc::new(move || {
            calls.fetch_add(1, Ordering::Relaxed);
            Ok(Vec::new())
        }));
        let broker =
            SessionBroker::bind("127.0.0.1:0".parse().unwrap(), registry, root.clone(), &tls)
                .await
                .unwrap();
        let mut cfg = hrafnspan_client::ClientConfig {
            connect: format!("SESSION://{}", broker.local_addr().unwrap()),
            identity_path: Some(dir.join("missing-identity.bin")),
            pair_code: Some("12345678".into()),
            trusted_peer: Some(hrafnspan_client::TrustedPeer {
                device_id: root.device_id(),
                certificate: tls.fingerprint,
            }),
            session_selector: Some(hrafnspan_client::SessionSelectionHook::new(|_| async {
                panic!("revocation cannot choose a desktop")
            })),
            ..Default::default()
        };
        assert!(hrafnspan_client::Client::revoke_saved_pairing(&cfg)
            .await
            .is_err());
        assert!(
            !cfg.identity_path.as_ref().unwrap().exists(),
            "must not replace a missing identity"
        );
        std::fs::write(dir.join("client.bin"), identity.to_bytes()).unwrap();
        cfg.identity_path = Some(dir.join("client.bin"));
        let stopping = Arc::new(AtomicBool::new(false));
        let running = tokio::spawn(broker.run(stopping.clone()));
        cfg.trusted_peer.as_mut().unwrap().device_id = [9; 16];
        assert!(hrafnspan_client::Client::revoke_saved_pairing(&cfg)
            .await
            .is_err());
        assert!(root.is_trusted(&identity.client_id(), &identity.public_key()));
        cfg.trusted_peer.as_mut().unwrap().device_id = root.device_id();
        hrafnspan_client::Client::revoke_saved_pairing(&cfg)
            .await
            .unwrap();
        assert!(!root.is_trusted(&identity.client_id(), &identity.public_key()));
        assert_eq!(catalog_calls.load(Ordering::Relaxed), 0);
        assert!(
            matches!(
                hrafnspan_client::Client::revoke_saved_pairing(&cfg).await,
                Err(hrafnspan_client::ClientError::PairCodeRequired)
            ),
            "must not pair again even with a supplied code"
        );
        stopping.store(true, Ordering::Release);
        running.await.unwrap().unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn protected_invitation_renews_atomically_without_rotating_machine_identity_or_trust() {
        let directory = std::env::temp_dir().join(format!(
            "hrafnspan-broker-code-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let registry = SessionRegistry::with_provider(Arc::new(|| Ok(Vec::new())));
        let mut broker = SessionBroker::from_config(
            &BrokerConfig {
                listen: "127.0.0.1:0".parse().unwrap(),
                data_dir: directory.clone(),
            },
            registry,
        )
        .await
        .unwrap();
        let original = std::fs::read_to_string(directory.join("session-code.txt")).unwrap();
        let before = hrafnspan_linkcode::parse_invitation(&original).unwrap();
        assert!(before.session_broker);
        let key = broker.state.auth.public_key();
        let controller = hrafnspan_auth::ClientIdentity::generate();
        let name: String = controller
            .client_id()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        std::fs::write(
            directory.join("trusted").join(name + ".bin"),
            controller.public_key(),
        )
        .unwrap();
        broker.invitation.as_mut().unwrap().renew_at = Instant::now() - Duration::from_secs(1);
        let auth = broker.state.auth.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let run = tokio::spawn(broker.run(stopping.clone()));
        let renewed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let code = std::fs::read_to_string(directory.join("session-code.txt")).unwrap();
                if code != original {
                    break code;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let after = hrafnspan_linkcode::parse_invitation(&renewed).unwrap();
        assert!(after.session_broker);
        assert_eq!(before.public_key, Some(key));
        assert_eq!(before.public_key, after.public_key);
        assert_ne!(before.pair_code, after.pair_code);
        assert_eq!(before.tls, after.tls);
        assert!(auth.is_trusted(&controller.client_id(), &controller.public_key()));
        stopping.store(true, Ordering::Release);
        run.await.unwrap().unwrap();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn authenticated_handoff_keeps_machine_trust_and_root_revocation_closes_the_stream() {
        tokio::time::timeout(Duration::from_secs(30), roundtrip())
            .await
            .expect("broker test timed out");
    }

    async fn roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-broker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let root =
            Arc::new(AuthContext::load(&dir.join("root"), Some("12345678".into()), true).unwrap());
        let helper = Arc::new(
            AuthContext::load(&dir.join("helper"), Some("87654321".into()), true).unwrap(),
        );
        let root_tls = TlsIdentity::load_or_create(&dir.join("root-tls")).unwrap();
        let helper_tls = TlsIdentity::load_or_create(&dir.join("helper-tls")).unwrap();
        let helper_cert = helper_tls.fingerprint;
        let target = WindowsSessionTarget {
            id: 17,
            owner: "S-1-5-21-17".into(),
            logon_time: 100,
        };
        let snapshot = SessionDetails {
            session: SessionInfo {
                id: 17,
                name: "Console".into(),
                state: SessionState::Active,
            },
            username: Some("测试用户".into()),
            domain: Some("LAB".into()),
            locked: Some(false),
            owner: Some(target.owner.clone()),
            logon_time: Some(target.logon_time),
        };
        let mut other = snapshot.clone();
        other.session.id = 18;
        other.owner = Some("S-1-5-21-18".into());
        other.username = Some("其他用户".into());
        let other_target = WindowsSessionTarget {
            id: 18,
            owner: other.owner.clone().unwrap(),
            logon_time: 100,
        };
        let registry = SessionRegistry::with_provider(Arc::new(move || {
            Ok(vec![snapshot.clone(), other.clone()])
        }));
        let (other_commands, mut unused_commands) = tokio::sync::mpsc::channel(8);
        let _other_registration = registry
            .register(
                18,
                ServiceBrokerMessage::Identity {
                    target: other_target,
                    public_key: [9; 32],
                    device_id: [8; 16],
                    certificate: [7; 32],
                },
                "127.0.0.1:9",
                other_commands,
            )
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let helper_addr = listener.local_addr().unwrap();
        let helper_config = hrafnspan_tls::server_config(&helper_tls).unwrap();
        let helper_auth = helper.clone();
        let media = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let tls = hrafnspan_tls::accept(stream, helper_config).await.unwrap();
            let binding = hrafnspan_tls::server_channel_binding(&tls).unwrap();
            let mut conn =
                Connection::from_stream(Box::new(tls) as BoxedStream).with_channel_binding(binding);
            let Message::Hello(hello) = conn.recv().await.unwrap() else {
                panic!("inner hello")
            };
            assert_eq!(hello.protocol_version, hrafnspan_proto::PROTOCOL_VERSION);
            assert!(helper_auth
                .authenticate(&mut conn, &hello, "127.0.0.1".parse().unwrap())
                .await
                .unwrap());
            conn.send(&Message::HelloAck(HelloAck {
                protocol_version: hrafnspan_proto::PROTOCOL_VERSION,
                server_name: "helper".into(),
                device_name: "用户桌面".into(),
                session_id: 17,
                width: 2,
                height: 2,
                caps: 0,
                device_id: helper_auth.device_id().to_vec(),
                device_pubkey: helper_auth.public_key().to_vec(),
            }))
            .await
            .unwrap();
            assert!(matches!(
                conn.recv().await.unwrap(),
                Message::StartStream(_)
            ));
            assert!(
                conn.recv().await.is_err(),
                "root revocation must close the active backend, not only delete a file"
            );
        });
        let (service_io, helper_io) = tokio::io::duplex(8192);
        let registry_copy = registry.clone();
        let service = tokio::spawn(async move {
            crate::serve::handle_helper(
                ServiceConn::new(service_io),
                SessionOptions {
                    registry: Some(registry_copy),
                    expected_pid: Some(42),
                    listen: &helper_addr.to_string(),
                    expected_session: Some(17),
                    deadline: None,
                    stopping: None,
                },
            )
            .await
            .unwrap()
        });
        let helper_control = helper.clone();
        let target_copy = target.clone();
        let control = tokio::spawn(async move {
            let mut conn = ServiceConn::new(helper_io);
            conn.send(&ServiceMessage::Hello(ServiceHello::new(17, 42, "test")))
                .await
                .unwrap();
            assert!(matches!(
                conn.recv().await.unwrap(),
                ServiceMessage::StartSession(_)
            ));
            conn.send(&ServiceMessage::Broker(ServiceBrokerMessage::Identity {
                target: target_copy.clone(),
                public_key: helper_control.public_key(),
                device_id: helper_control.device_id(),
                certificate: helper_cert,
            }))
            .await
            .unwrap();
            while let Ok(message) = conn.recv().await {
                match message {
                    ServiceMessage::Broker(ServiceBrokerMessage::Authorize {
                        request,
                        target,
                        client_id,
                        public_key,
                        channel_binding,
                        expires,
                    }) => {
                        assert_eq!(target, target_copy);
                        assert!(
                            expires
                                > std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap()
                                    .as_secs()
                        );
                        helper_control
                            .vouch_session_peer(
                                request,
                                client_id,
                                public_key,
                                channel_binding,
                                Duration::from_secs(30),
                            )
                            .unwrap();
                        conn.send(&ServiceMessage::Broker(ServiceBrokerMessage::Authorized {
                            request,
                            accepted: true,
                        }))
                        .await
                        .unwrap();
                    }
                    ServiceMessage::Broker(ServiceBrokerMessage::Revoke { request }) => {
                        helper_control.revoke_session_grant(request)
                    }
                    _ => panic!("unexpected helper command"),
                }
            }
        });
        while !registry.catalog().unwrap()[0].selectable {
            tokio::task::yield_now().await;
        }
        let broker = SessionBroker::bind(
            "127.0.0.1:0".parse().unwrap(),
            registry.clone(),
            root.clone(),
            &root_tls,
        )
        .await
        .unwrap();
        let addr = broker.local_addr().unwrap();
        let SocketAddr::V4(ipv4) = addr else {
            panic!("IPv4 fixture")
        };
        let generated = hrafnspan_linkcode::generate_with_endpoints(
            &root.public_key(),
            vec![hrafnspan_proto::linkcode::LinkEndpoint::V4(
                ipv4.ip().octets(),
                ipv4.port(),
            )],
            600,
        )
        .unwrap();
        let invitation = root
            .signed_session_invitation(&generated.code, false)
            .unwrap()
            .0;
        let stopping = Arc::new(AtomicBool::new(false));
        let running = tokio::spawn(broker.run(stopping.clone()));
        let selection = hrafnspan_client::SessionSelectionHub::default();
        let (updates, mut prompts) = tokio::sync::mpsc::unbounded_channel();
        let mut cfg = hrafnspan_client::ClientConfig {
            connect: addr.to_string(),
            codec: CodecId::RawBgra,
            session_broker: false,
            session_selector: Some(selection.selector(move |update| {
                let _ = updates.send(update);
            })),
            tls: hrafnspan_client::TlsMode::Require,
            identity_path: Some(dir.join("client.bin")),
            trusted_peer: None,
            pair_code: None,
            pin_dir: Some(dir.join("pins")),
            ..Default::default()
        };
        let connecting = tokio::spawn({
            let cfg = cfg.clone();
            async move {
                hrafnspan_client::Client::connect_code(&cfg, &invitation, Duration::from_secs(3))
                    .await
            }
        });
        let prompt = prompts.recv().await.unwrap().unwrap();
        assert_eq!(
            prompt.sessions.iter().filter(|row| row.selectable).count(),
            2
        );
        assert!(selection.submit(prompt.request, target.clone()));
        let (mut client, _, address) = connecting.await.unwrap().unwrap();
        assert_eq!(address, format!("session://{addr}"));
        cfg.connect = address;
        assert!(
            unused_commands.try_recv().is_err(),
            "the unselected user's helper must never receive a grant"
        );
        assert_eq!(client.peer_device_id(), root.device_id());
        assert_eq!(client.peer_pubkey(), root.public_key());
        assert_eq!(client.peer_session_id(), 17);
        assert_eq!(client.selected_windows_session().unwrap().target, target);
        assert!(
            std::fs::read_dir(dir.join("helper/trusted"))
                .unwrap()
                .next()
                .is_none(),
            "a session grant must not become permanent user trust"
        );
        let identity = hrafnspan_auth::ClientIdentity::from_bytes(
            &std::fs::read(dir.join("client.bin")).unwrap(),
        )
        .unwrap();
        assert!(root.is_trusted(&identity.client_id(), &identity.public_key()));
        client
            .manage(hrafnspan_proto::ManagementRequest {
                id: 77,
                action: ManagementAction::RevokePairing,
            })
            .await
            .unwrap();
        assert!(matches!(
            client.next_event().await.unwrap(),
            hrafnspan_client::ClientEvent::Management {
                id: 77,
                result: ManagementResult::PairingRevoked
            }
        ));
        assert!(!root.is_trusted(&identity.client_id(), &identity.public_key()));
        media.await.unwrap();
        cfg.pair_code = None;
        assert!(
            matches!(
                hrafnspan_client::Client::connect(&cfg).await,
                Err(hrafnspan_client::ClientError::PairCodeRequired)
            ),
            "a revoked controller must not establish another session"
        );
        drop(client);
        stopping.store(true, Ordering::Release);
        running.await.unwrap().unwrap();
        control.abort();
        let _ = control.await;
        let _ = service.await;
        std::fs::remove_dir_all(dir).unwrap();
    }
}
