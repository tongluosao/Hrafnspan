//! Input is merged before socket submission, independently of video decoding.
use hrafnspan_proto::InputEvent;
use std::sync::{Arc, Condvar, Mutex};
use tokio::sync::Notify;
#[derive(Default, Debug)]
struct Pending {
    events: Vec<InputEvent>,
    closed: bool,
}
#[derive(Default, Debug)]
struct Mailbox {
    pending: Mutex<Pending>,
    space: Condvar,
    ready: Notify,
}
impl Mailbox {
    fn push(&self, mut event: InputEvent) -> bool {
        let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if state.closed {
                return false;
            }
            hrafnspan_proto::push_coalesced_input(&mut state.events, event);
            if state.events.len() <= 64 {
                drop(state);
                self.ready.notify_one();
                return true;
            }
            event = state.events.pop().unwrap();
            state = self.space.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
    fn take(&self) -> Vec<InputEvent> {
        let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let events = std::mem::take(&mut state.events);
        self.space.notify_all();
        events
    }
    fn close(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .closed = true;
        self.space.notify_all();
        self.ready.notify_one();
    }
}
#[derive(Default, Debug)]
struct Route {
    live: bool,
    generation: u64,
    mailbox: Option<Arc<Mailbox>>,
}
#[derive(Default, Clone, Debug)]
pub struct InputRouter(Arc<Mutex<Route>>);
pub struct Binding {
    router: InputRouter,
    generation: u64,
    mailbox: Arc<Mailbox>,
    task: tokio::task::JoinHandle<()>,
}
impl InputRouter {
    pub fn live() -> Self {
        Self(Arc::new(Mutex::new(Route {
            live: true,
            ..Route::default()
        })))
    }
    pub fn dispatch(&self, event: InputEvent) -> bool {
        let route = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let mailbox = route.mailbox.clone();
        let live = route.live;
        drop(route);
        if let Some(mailbox) = mailbox {
            // A closed session consumes stale input; never replay it through
            // the normal command queue into a subsequent connection.
            mailbox.push(event);
            true
        } else {
            // Live input only has a destination after authentication/binding.
            live
        }
    }
    pub fn bind(&self, sender: hrafnspan_client::InputSender) -> Binding {
        self.bind_handler(move |events| {
            let sender = sender.clone();
            async move { sender.send(events).await.is_ok() }
        })
    }
    fn bind_handler<F, Fut>(&self, mut send: F) -> Binding
    where
        F: FnMut(Vec<InputEvent>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = bool> + Send,
    {
        let mailbox = Arc::new(Mailbox::default());
        let mut route = self.0.lock().unwrap_or_else(|e| e.into_inner());
        route.generation = route.generation.wrapping_add(1);
        let generation = route.generation;
        if let Some(old) = route.mailbox.replace(mailbox.clone()) {
            old.close();
        }
        drop(route);
        let queue = mailbox.clone();
        let task = tokio::spawn(async move {
            loop {
                queue.ready.notified().await;
                let events = queue.take();
                if events.is_empty() {
                    if queue
                        .pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .closed
                    {
                        break;
                    }
                    continue;
                }
                if !send(events).await {
                    queue.close();
                    break;
                }
            }
        });
        Binding {
            router: self.clone(),
            generation,
            mailbox,
            task,
        }
    }
}
impl Drop for Binding {
    fn drop(&mut self) {
        let mut route = self.router.0.lock().unwrap_or_else(|e| e.into_inner());
        if route.generation == self.generation {
            route.mailbox = None;
        }
        self.mailbox.close();
        self.task.abort();
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn preconnection_and_old_session_input_never_replays_as_commands() {
        let router = InputRouter::live();
        assert!(router.dispatch(InputEvent::MouseMove { x: 1, y: 2 }));
        let binding = router.bind_handler(|_| async { true });
        let mailbox = binding.mailbox.clone();
        drop(binding);
        assert!(!mailbox.push(InputEvent::MouseMove { x: 1, y: 2 }));
        assert!(router.dispatch(InputEvent::MouseMove { x: 3, y: 4 }));
        assert!(!InputRouter::default().dispatch(InputEvent::MouseMove { x: 3, y: 4 }));
    }
    #[tokio::test]
    async fn stalled_sender_retains_latest_move_and_wheel_sum_without_crossing_edges() {
        let router = InputRouter::default();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = Arc::new(Notify::new());
        let wait = gate.clone();
        let mut first = true;
        let _binding = router.bind_handler(move |batch| {
            let wait = wait.clone();
            let tx = tx.clone();
            let block = first;
            first = false;
            async move {
                tx.send(batch).unwrap();
                if block {
                    wait.notified().await;
                }
                true
            }
        });
        assert!(router.dispatch(InputEvent::MouseMove { x: 0, y: 0 }));
        rx.recv().await.unwrap();
        for x in 1..1000 {
            assert!(router.dispatch(InputEvent::MouseMove { x, y: 0 }));
        }
        router.dispatch(InputEvent::MouseButtonDown {
            button: 0,
            x: 999,
            y: 0,
        });
        for _ in 0..10 {
            router.dispatch(InputEvent::Wheel {
                delta: 120,
                x: 999,
                y: 0,
            });
        }
        router.dispatch(InputEvent::MouseButtonUp {
            button: 0,
            x: 999,
            y: 0,
        });
        gate.notify_one();
        let batch = rx.recv().await.unwrap();
        assert_eq!(batch.len(), 4);
        assert_eq!(batch[0], InputEvent::MouseMove { x: 999, y: 0 });
        assert!(matches!(batch[1], InputEvent::MouseButtonDown { .. }));
        assert!(matches!(batch[2], InputEvent::Wheel { delta: 1200, .. }));
        assert!(matches!(batch[3], InputEvent::MouseButtonUp { .. }));
    }
    #[tokio::test]
    async fn stale_binding_cannot_clear_new_session() {
        let router = InputRouter::default();
        let old = router.bind_handler(|_| async { true });
        let new = router.bind_handler(|_| async { true });
        drop(old);
        assert!(router.0.lock().unwrap().mailbox.is_some());
        drop(new);
        assert!(router.0.lock().unwrap().mailbox.is_none());
    }
}
