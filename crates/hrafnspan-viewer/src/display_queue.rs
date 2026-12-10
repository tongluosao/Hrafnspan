//! A slow display must never make the receiver replay old decoded pictures.
use hrafnspan_client::PresentationToken;
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::time::Instant;

type Picture = (u32, u32, Vec<u8>, PresentationToken, Instant);
#[derive(Default)]
struct State {
    latest: Option<Picture>,
    closed: bool,
}
pub struct DisplayQueue {
    shared: Arc<(Mutex<State>, Condvar)>,
    completed: mpsc::Receiver<(PresentationToken, u64, u64)>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl DisplayQueue {
    pub fn new() -> Self {
        let mut shm = crate::ipcshm::FrameShm::new();
        Self::with_publisher(move |w, h, pixels| crate::ipc::publish_frame(&mut shm, w, h, pixels))
    }
    fn with_publisher(mut publish: impl FnMut(u32, u32, &[u8]) + Send + 'static) -> Self {
        let shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        let state = Arc::clone(&shared);
        let (tx, completed) = mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("display-publish".into())
            .spawn(move || {
                loop {
                    let (lock, wake) = &*state;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    while guard.latest.is_none() && !guard.closed {
                        guard = wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                    }
                    let Some((w, h, pixels, token, queued)) = guard.latest.take() else {
                        break;
                    };
                    drop(guard);
                    let start = Instant::now();
                    publish(w, h, &pixels);
                    let copy_us = start.elapsed().as_micros() as u64;
                    // Only the submitter creates work, so completions stay bounded by the
                    // in-flight and pending pictures between drain calls. Preserve every sample.
                    let _ = tx.send((token, queued.elapsed().as_micros() as u64, copy_us));
                }
            })
            .expect("start display publisher");
        Self {
            shared,
            completed,
            worker: Some(worker),
        }
    }
    pub fn submit(&self, w: u32, h: u32, pixels: Vec<u8>, token: PresentationToken) {
        let (lock, wake) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).latest =
            Some((w, h, pixels, token, Instant::now()));
        wake.notify_one();
    }
    pub fn drain(
        &self,
        client: &mut hrafnspan_client::Client,
        segments: &mut crate::segments::Segments,
    ) {
        while let Ok((token, elapsed, copy)) = self.completed.try_recv() {
            segments.on_publish(copy);
            let total = client.finish_presentation(token, elapsed);
            segments.on_presented(total, copy);
        }
    }
}
impl Drop for DisplayQueue {
    fn drop(&mut self) {
        let (lock, wake) = &*self.shared;
        let mut state = lock.lock().unwrap_or_else(|e| e.into_inner());
        state.closed = true;
        state.latest = None;
        drop(state);
        wake.notify_one();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slow_display_keeps_only_latest_decoded_picture() {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (seen_tx, seen_rx) = mpsc::channel();
        let mut first = true;
        let queue = DisplayQueue::with_publisher(move |w, _, pixels| {
            if first {
                first = false;
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            }
            seen_tx.send((w, pixels[0])).unwrap();
        });
        let token = || {
            let mut s = hrafnspan_client::ClientStats::new();
            s.on_frame_decoded(0);
            s.take_presentation().unwrap()
        };
        queue.submit(2, 2, vec![1; 16], token());
        entered_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        queue.submit(2, 2, vec![2; 16], token());
        queue.submit(4, 2, vec![3; 32], token());
        release_tx.send(()).unwrap();
        assert_eq!(
            seen_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            (2, 1)
        );
        assert_eq!(
            seen_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap(),
            (4, 3)
        );
        drop(queue);
        assert!(seen_rx.try_recv().is_err());
    }
}
