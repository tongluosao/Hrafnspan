//! A bounded, cancellable selection rendezvous for desktop IPC and mobile JNI.
//! Stale frontend replies cannot select a newly reused Windows session.
use crate::{ClientError, SessionSelectionHook};
use hrafnspan_proto::{WindowsSession, WindowsSessionTarget};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc, Mutex,
};
use tokio::sync::oneshot;

#[derive(Clone, Debug, serde::Serialize)]
pub struct SessionSelectionUpdate {
    pub request: u32,
    pub sessions: Vec<WindowsSession>,
}
type Publisher = Arc<dyn Fn(Option<SessionSelectionUpdate>) + Send + Sync>;
struct Pending {
    update: SessionSelectionUpdate,
    reply: Option<oneshot::Sender<WindowsSessionTarget>>,
    publish: Publisher,
}
impl Drop for Pending {
    fn drop(&mut self) {
        (self.publish)(None);
    }
}
#[derive(Default)]
struct State {
    pending: Option<Pending>,
    preferred: Option<WindowsSessionTarget>,
}
#[derive(Clone, Default)]
pub struct SessionSelectionHub {
    state: Arc<Mutex<State>>,
    sequence: Arc<AtomicU32>,
    cancelled: Arc<AtomicBool>,
}

impl SessionSelectionHub {
    pub fn prefer(&self, target: WindowsSessionTarget) {
        if target.valid() {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .preferred = Some(target);
        }
    }
    pub fn cancel(&self) {
        // Terminal for this connection owner: a Stop received before the
        // catalog arrives must also cancel a prompt created afterwards.
        self.cancelled.store(true, Ordering::Release);
        let pending = self
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take();
        drop(pending);
    }
    pub fn submit(&self, request: u32, target: WindowsSessionTarget) -> bool {
        let pending = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(pending) = &state.pending else {
                return false;
            };
            if pending.update.request != request
                || !pending
                    .update
                    .sessions
                    .iter()
                    .any(|row| row.selectable && row.target == target)
            {
                return false;
            }
            state.pending.take()
        };
        if let Some(mut pending) = pending {
            return pending
                .reply
                .take()
                .is_some_and(|reply| reply.send(target).is_ok());
        }
        false
    }
    pub fn selector(
        &self,
        publish: impl Fn(Option<SessionSelectionUpdate>) + Send + Sync + 'static,
    ) -> SessionSelectionHook {
        let publish: Publisher = Arc::new(publish);
        let hub = self.clone();
        SessionSelectionHook::new(move |rows| {
            let hub = hub.clone();
            let publish = publish.clone();
            async move {
                if hub.cancelled.load(Ordering::Acquire) {
                    return Err(ClientError::Closed);
                }
                hrafnspan_proto::windows_sessions::validate_catalog(&rows)?;
                let preferred = hub
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .preferred
                    .clone();
                let had_preference = preferred.is_some();
                if let Some(target) = preferred.filter(|target| {
                    rows.iter()
                        .any(|row| row.selectable && &row.target == target)
                }) {
                    return Ok(target);
                }
                let available: Vec<_> = rows.iter().filter(|row| row.selectable).collect();
                if available.len() == 1 && !had_preference {
                    let target = available[0].target.clone();
                    hub.prefer(target.clone());
                    return Ok(target);
                }
                let request = loop {
                    let value = hub.sequence.load(Ordering::Relaxed);
                    let next = value
                        .checked_add(1)
                        .ok_or_else(|| ClientError::Protocol("会话选择请求编号已耗尽".into()))?;
                    if hub
                        .sequence
                        .compare_exchange_weak(value, next, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                    {
                        break next;
                    }
                };
                let update = SessionSelectionUpdate {
                    request,
                    sessions: rows,
                };
                let (reply, receiver) = oneshot::channel();
                let old = hub
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending
                    .replace(Pending {
                        update: update.clone(),
                        reply: Some(reply),
                        publish: publish.clone(),
                    });
                drop(old);
                let _guard = SelectionGuard {
                    hub: hub.clone(),
                    request,
                    publish: publish.clone(),
                };
                publish(Some(update));
                if hub.cancelled.load(Ordering::Acquire) {
                    hub.cancel();
                }
                let target = receiver.await.map_err(|_| ClientError::Closed)?;
                hub.prefer(target.clone());
                Ok(target)
            }
        })
    }
}
struct SelectionGuard {
    hub: SessionSelectionHub,
    request: u32,
    publish: Publisher,
}
impl Drop for SelectionGuard {
    fn drop(&mut self) {
        let pending = {
            let mut state = self.hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.update.request == self.request)
            {
                state.pending.take()
            } else {
                None
            }
        };
        let already_removed = pending.is_none();
        drop(pending);
        if already_removed && self.hub.cancelled.load(Ordering::Acquire) {
            (self.publish)(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(id: u32) -> WindowsSession {
        WindowsSession {
            target: WindowsSessionTarget {
                id,
                owner: format!("S-1-5-21-{id}"),
                logon_time: 100,
            },
            username: format!("user{id}"),
            domain: "LAB".into(),
            name: "Console".into(),
            state: hrafnspan_proto::WindowsSessionState::Active,
            locked: Some(false),
            selectable: true,
            unavailable: None,
        }
    }
    #[tokio::test]
    async fn stop_before_the_catalog_arrives_is_not_lost() {
        let hub = SessionSelectionHub::default();
        let hook = hub.selector(|_| panic!("cancelled connection must not show a new prompt"));
        hub.cancel();
        assert!(matches!(
            hook.choose(vec![row(1), row(2)]).await,
            Err(ClientError::Closed)
        ));
    }

    #[tokio::test]
    async fn frontend_choices_bind_request_and_logon_and_cancellation_removes_the_pending_prompt() {
        let hub = SessionSelectionHub::default();
        let (updates, mut received) = tokio::sync::mpsc::unbounded_channel();
        let hook = hub.selector(move |update| {
            let _ = updates.send(update);
        });
        let task = tokio::spawn({
            let hook = hook.clone();
            async move { hook.choose(vec![row(1), row(2)]).await }
        });
        let update = received.recv().await.unwrap().unwrap();
        assert!(!hub.submit(update.request + 1, row(1).target));
        let mut reused = row(1).target;
        reused.logon_time += 1;
        assert!(!hub.submit(update.request, reused));
        assert!(hub.submit(update.request, row(2).target));
        assert!(received.recv().await.unwrap().is_none());
        assert_eq!(task.await.unwrap().unwrap(), row(2).target);
        assert_eq!(
            hook.choose(vec![row(1), row(2)]).await.unwrap(),
            row(2).target
        );
        let mut replacement = row(2);
        replacement.target.logon_time += 1;
        let task = tokio::spawn({
            let hook = hook.clone();
            let replacement = replacement.clone();
            async move { hook.choose(vec![replacement]).await }
        });
        let update = received.recv().await.unwrap().unwrap();
        assert_eq!(update.sessions.len(),1,"a reused session ID must require a fresh choice even when it is the only available login");
        assert!(!hub.submit(update.request, row(2).target));
        assert!(hub.submit(update.request, replacement.target.clone()));
        assert!(received.recv().await.unwrap().is_none());
        assert_eq!(task.await.unwrap().unwrap(), replacement.target);
        let task = tokio::spawn({
            let hook = hook.clone();
            async move { hook.choose(vec![row(3), row(4)]).await }
        });
        let update = received.recv().await.unwrap().unwrap();
        task.abort();
        let _ = task.await;
        assert!(received.recv().await.unwrap().is_none());
        assert!(!hub.submit(update.request, row(3).target));
        let task = tokio::spawn(async move { hook.choose(vec![row(3), row(4)]).await });
        let _ = received.recv().await.unwrap().unwrap();
        hub.cancel();
        assert!(matches!(task.await.unwrap(), Err(ClientError::Closed)));
    }
}
