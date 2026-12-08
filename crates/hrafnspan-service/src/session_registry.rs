//! Service-owned routes to verified helpers. Network clients never supply a
//! backend address, certificate, user SID, or helper process identity.
use crate::session::{SessionDetails, SessionState};
use anyhow::{Context, Result};
use hrafnspan_proto::{
    ServiceBrokerMessage, WindowsSession, WindowsSessionOffer, WindowsSessionState,
    WindowsSessionTarget, WindowsSessionUnavailable, MAX_WINDOWS_SESSIONS,
};
use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, oneshot};

pub(crate) enum HelperCommand {
    Authorize {
        message: ServiceBrokerMessage,
        result: oneshot::Sender<bool>,
    },
    Revoke {
        request: u64,
    },
}

#[derive(Clone)]
struct Entry {
    generation: u64,
    offer: WindowsSessionOffer,
    endpoint: SocketAddr,
    certificate: [u8; 32],
    commands: mpsc::Sender<HelperCommand>,
    busy: Arc<AtomicBool>,
}

type Provider = Arc<dyn Fn() -> Result<Vec<SessionDetails>> + Send + Sync>;

pub struct SessionRegistry {
    entries: Mutex<HashMap<u32, Entry>>,
    sequence: AtomicU64,
    provider: Provider,
}

impl std::fmt::Debug for SessionRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRegistry")
            .field(
                "helpers",
                &self.entries.lock().unwrap_or_else(|e| e.into_inner()).len(),
            )
            .finish_non_exhaustive()
    }
}

pub(crate) struct Registration {
    registry: Arc<SessionRegistry>,
    session: u32,
    generation: u64,
}
impl Drop for Registration {
    fn drop(&mut self) {
        let mut entries = self
            .registry
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if entries
            .get(&self.session)
            .is_some_and(|entry| entry.generation == self.generation)
        {
            entries.remove(&self.session);
        }
    }
}

pub(crate) struct SessionLease {
    pub offer: WindowsSessionOffer,
    pub endpoint: SocketAddr,
    pub certificate: [u8; 32],
    commands: mpsc::Sender<HelperCommand>,
    request: u64,
    busy: Arc<AtomicBool>,
    registry: Arc<SessionRegistry>,
    generation: u64,
    authorization_queued: bool,
}
impl Drop for SessionLease {
    fn drop(&mut self) {
        if self.authorization_queued {
            let _ = self.commands.try_send(HelperCommand::Revoke {
                request: self.request,
            });
        }
        self.busy.store(false, Ordering::Release);
    }
}

impl SessionLease {
    pub(crate) fn is_current(&self) -> bool {
        self.registry
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&self.offer.target.id)
            .is_some_and(|entry| entry.generation == self.generation && !entry.commands.is_closed())
            && (self.registry.provider)().is_ok_and(|entries| {
                entries.iter().any(|entry| {
                    entry.session.wants_helper()
                        && target(entry).as_ref() == Some(&self.offer.target)
                })
            })
    }
    /// Called only after connecting to the registered, pinned TLS backend.
    /// The exporter is private to that exact service/helper connection.
    pub(crate) async fn authorize(
        &mut self,
        client_id: [u8; 16],
        public_key: [u8; 32],
        channel_binding: [u8; 32],
    ) -> Result<()> {
        anyhow::ensure!(!self.authorization_queued, "会话授权已提交");
        let expires = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 30;
        let message = ServiceBrokerMessage::Authorize {
            request: self.request,
            target: self.offer.target.clone(),
            client_id,
            public_key,
            channel_binding,
            expires,
        };
        message.validate()?;
        let (result, receiver) = oneshot::channel();
        self.commands
            .try_send(HelperCommand::Authorize { message, result })
            .context("辅助进程控制队列繁忙")?;
        self.authorization_queued = true;
        anyhow::ensure!(
            tokio::time::timeout(Duration::from_secs(3), receiver)
                .await
                .context("等待会话授权超时")?
                .context("辅助进程已退出")?,
            "辅助进程拒绝了会话授权"
        );
        anyhow::ensure!(
            self.registry
                .catalog()?
                .iter()
                .any(|entry| entry.state == WindowsSessionState::Active
                    && entry.locked != Some(true)
                    && entry.target == self.offer.target),
            "授权期间目标会话已变化"
        );
        anyhow::ensure!(
            self.registry
                .entries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&self.offer.target.id)
                .is_some_and(|entry| entry.generation == self.generation),
            "授权期间辅助进程已重新启动"
        );
        Ok(())
    }
}

fn target(entry: &SessionDetails) -> Option<WindowsSessionTarget> {
    let target = WindowsSessionTarget {
        id: entry.session.id,
        owner: entry.owner.clone()?,
        logon_time: entry.logon_time?,
    };
    target.valid().then_some(target)
}

fn loopback_backend(listen: &str) -> Result<SocketAddr> {
    let mut endpoint: SocketAddr = listen.parse().context("辅助进程监听地址无效")?;
    anyhow::ensure!(endpoint.port() != 0, "辅助进程端口尚未确定");
    if endpoint.ip().is_unspecified() {
        endpoint.set_ip(match endpoint.ip() {
            IpAddr::V4(_) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(_) => Ipv6Addr::LOCALHOST.into(),
        });
    }
    anyhow::ensure!(
        endpoint.ip().is_loopback(),
        "会话代理要求辅助进程使用本机或通配监听地址"
    );
    Ok(endpoint)
}

impl SessionRegistry {
    pub fn new() -> Arc<Self> {
        Self::with_provider(Arc::new(|| Ok(crate::session::list_session_details()?)))
    }
    pub(crate) fn with_provider(provider: Provider) -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(HashMap::new()),
            sequence: AtomicU64::new(1),
            provider,
        })
    }
    pub(crate) fn register(
        self: &Arc<Self>,
        expected_session: u32,
        message: ServiceBrokerMessage,
        listen: &str,
        commands: mpsc::Sender<HelperCommand>,
    ) -> Result<Registration> {
        let ServiceBrokerMessage::Identity {
            target: announced,
            public_key,
            device_id,
            certificate,
        } = message
        else {
            anyhow::bail!("辅助进程尚未上报身份");
        };
        anyhow::ensure!(announced.id == expected_session, "辅助进程会话归属不一致");
        let snapshots = (self.provider)()?;
        let current = snapshots
            .iter()
            .find(|entry| entry.session.id == expected_session)
            .context("目标会话已退出")?;
        anyhow::ensure!(
            target(current).as_ref() == Some(&announced),
            "辅助进程登录归属已变化"
        );
        anyhow::ensure!(current.session.wants_helper(), "目标会话当前不可用");
        ServiceBrokerMessage::Identity {
            target: announced.clone(),
            public_key,
            device_id,
            certificate,
        }
        .validate()?;
        let entry = Entry {
            generation: self.sequence.fetch_add(1, Ordering::Relaxed),
            offer: WindowsSessionOffer {
                target: announced,
                public_key,
                device_id,
            },
            endpoint: loopback_backend(listen)?,
            certificate,
            commands,
            busy: Arc::new(AtomicBool::new(false)),
        };
        let generation = entry.generation;
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(expected_session, entry);
        Ok(Registration {
            registry: self.clone(),
            session: expected_session,
            generation,
        })
    }
    pub(crate) fn catalog(&self) -> Result<Vec<WindowsSession>> {
        let snapshots = (self.provider)()?;
        let entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut catalog = Vec::new();
        for snapshot in snapshots {
            let Some(target) = target(&snapshot) else {
                continue;
            };
            let Some(username) = snapshot.username else {
                continue;
            };
            let state = match snapshot.session.state {
                SessionState::Active => WindowsSessionState::Active,
                SessionState::Disconnected => WindowsSessionState::Disconnected,
                _ => WindowsSessionState::Unavailable,
            };
            let registered = entries
                .get(&target.id)
                .filter(|entry| entry.offer.target == target && !entry.commands.is_closed());
            let unavailable = if state != WindowsSessionState::Active {
                Some(WindowsSessionUnavailable::Inactive)
            } else if snapshot.locked == Some(true) {
                Some(WindowsSessionUnavailable::Locked)
            } else if registered.is_none() {
                Some(WindowsSessionUnavailable::Starting)
            } else if registered.is_some_and(|entry| entry.busy.load(Ordering::Acquire)) {
                Some(WindowsSessionUnavailable::Busy)
            } else {
                None
            };
            let selectable = unavailable.is_none();
            let row = WindowsSession {
                target,
                username,
                domain: snapshot.domain.unwrap_or_default(),
                name: snapshot.session.name,
                state,
                locked: snapshot.locked,
                selectable,
                unavailable,
            };
            if row.valid() {
                catalog.push(row);
            }
            if catalog.len() == MAX_WINDOWS_SESSIONS {
                break;
            }
        }
        catalog.sort_by_key(|entry| entry.target.id);
        hrafnspan_proto::windows_sessions::validate_catalog(&catalog)?;
        Ok(catalog)
    }
    pub(crate) fn reserve(
        self: &Arc<Self>,
        selected: &WindowsSessionTarget,
    ) -> Result<SessionLease> {
        anyhow::ensure!(
            self.catalog()?
                .iter()
                .any(|entry| entry.selectable && &entry.target == selected),
            "目标会话已变化，请重新选择"
        );
        let entry = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&selected.id)
            .cloned()
            .context("辅助进程正在重新启动")?;
        anyhow::ensure!(&entry.offer.target == selected, "目标登录会话已更换");
        anyhow::ensure!(
            entry
                .busy
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok(),
            "目标会话正在使用"
        );
        let request = self.sequence.fetch_add(1, Ordering::Relaxed);
        Ok(SessionLease {
            offer: entry.offer,
            endpoint: entry.endpoint,
            certificate: entry.certificate,
            commands: entry.commands,
            request,
            busy: entry.busy,
            registry: self.clone(),
            generation: entry.generation,
            authorization_queued: false,
        })
    }
    #[cfg(test)]
    async fn select(
        self: &Arc<Self>,
        selected: &WindowsSessionTarget,
        client_id: [u8; 16],
        public_key: [u8; 32],
    ) -> Result<SessionLease> {
        let mut lease = self.reserve(selected)?;
        lease.authorize(client_id, public_key, [8; 32]).await?;
        Ok(lease)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionInfo;
    fn snapshot(id: u32) -> SessionDetails {
        SessionDetails {
            session: SessionInfo {
                id,
                name: "Console".into(),
                state: SessionState::Active,
            },
            username: Some("user".into()),
            domain: Some("LAB".into()),
            locked: Some(false),
            owner: Some(format!("S-1-5-21-{id}")),
            logon_time: Some(100),
        }
    }
    #[tokio::test]
    async fn verified_registration_selection_revocation_and_session_reuse_are_scoped() {
        let snapshots = Arc::new(Mutex::new(vec![snapshot(1), snapshot(2)]));
        let source = snapshots.clone();
        let registry =
            SessionRegistry::with_provider(Arc::new(move || Ok(source.lock().unwrap().clone())));
        let selected = target(&snapshot(1)).unwrap();
        let identity = ServiceBrokerMessage::Identity {
            target: selected.clone(),
            public_key: [1; 32],
            device_id: [2; 16],
            certificate: [3; 32],
        };
        let (commands, mut receiver) = mpsc::channel(16);
        assert!(registry
            .register(2, identity.clone(), "127.0.0.1:9501", commands.clone())
            .is_err());
        assert!(registry
            .register(1, identity.clone(), "8.8.8.8:9501", commands.clone())
            .is_err());
        let _registration = registry
            .register(1, identity, "0.0.0.0:9501", commands)
            .unwrap();
        let rows = registry.catalog().unwrap();
        assert!(rows[0].selectable);
        assert!(!rows[1].selectable);
        let choosing = tokio::spawn({
            let registry = registry.clone();
            let selected = selected.clone();
            async move { registry.select(&selected, [4; 16], [5; 32]).await }
        });
        let HelperCommand::Authorize { message, result } = receiver.recv().await.unwrap() else {
            panic!("authorize")
        };
        let ServiceBrokerMessage::Authorize {
            request, target, ..
        } = message
        else {
            panic!("grant")
        };
        assert_eq!(target, selected);
        result.send(true).unwrap();
        let lease = choosing.await.unwrap().unwrap();
        assert_eq!(lease.endpoint, "127.0.0.1:9501".parse().unwrap());
        assert_eq!(
            registry.catalog().unwrap()[0].unavailable,
            Some(WindowsSessionUnavailable::Busy)
        );
        assert!(registry.select(&selected, [6; 16], [7; 32]).await.is_err());
        drop(lease);
        assert!(
            matches!(receiver.recv().await,Some(HelperCommand::Revoke {request:id}) if id==request)
        );
        snapshots.lock().unwrap()[0].logon_time = Some(101);
        assert!(!registry.catalog().unwrap()[0].selectable);
        assert!(registry.select(&selected, [4; 16], [5; 32]).await.is_err());
    }
    #[tokio::test]
    async fn cancelling_an_unacknowledged_selection_revokes_its_grant() {
        let registry = SessionRegistry::with_provider(Arc::new(|| Ok(vec![snapshot(1)])));
        let selected = target(&snapshot(1)).unwrap();
        let (commands, mut receiver) = mpsc::channel(16);
        let _registration = registry
            .register(
                1,
                ServiceBrokerMessage::Identity {
                    target: selected.clone(),
                    public_key: [1; 32],
                    device_id: [2; 16],
                    certificate: [3; 32],
                },
                "[::]:9501",
                commands,
            )
            .unwrap();
        let choosing = tokio::spawn({
            let registry = registry.clone();
            async move { registry.select(&selected, [4; 16], [5; 32]).await }
        });
        let Some(HelperCommand::Authorize { result, .. }) = receiver.recv().await else {
            panic!("grant")
        };
        choosing.abort();
        let _ = choosing.await;
        drop(result);
        assert!(matches!(
            receiver.recv().await,
            Some(HelperCommand::Revoke { .. })
        ));
    }
}
