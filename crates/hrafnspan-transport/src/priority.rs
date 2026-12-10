//! One socket owner, bounded queues, urgent messages between bulk packets.
use crate::{TransportError, Writer};
use hrafnspan_proto::{FrameHeader, FrameMeta, Message};
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::AsyncWrite,
    sync::{mpsc, oneshot},
};

struct Request {
    message: Option<Message>,
    batch: Option<Vec<Message>>,
    completed: oneshot::Sender<Result<(), TransportError>>,
}
struct Worker(tokio::task::JoinHandle<()>);
impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}
#[derive(Clone)]
pub struct PriorityWriter {
    urgent: mpsc::Sender<Request>,
    bulk: mpsc::Sender<Request>,
    _worker: Arc<Worker>,
    packet_size: Arc<AtomicUsize>,
}
// Local write pressure, not an estimate of end-to-end path capacity.
// Shrink promptly on slow writes; increase only after sustained fast writes.
struct PacketBudget {
    bytes: usize,
    fast: u8,
    urgent_at: Option<Instant>,
}
impl PacketBudget {
    fn new() -> Self {
        Self {
            bytes: 16 * 1024,
            fast: 0,
            urgent_at: None,
        }
    }
    fn observe(&mut self, elapsed: Duration, urgent: bool, now: Instant) {
        if urgent {
            self.urgent_at = Some(now);
            self.bytes = self.bytes.min(16 * 1024);
            self.fast = 0;
        } else if elapsed >= Duration::from_millis(4) {
            self.bytes = (self.bytes / 2).max(4 * 1024);
            self.fast = 0;
        } else if elapsed <= Duration::from_millis(1) {
            self.fast = self.fast.saturating_add(1);
            if self.fast >= 8
                && self
                    .urgent_at
                    .is_none_or(|at| now.duration_since(at) >= Duration::from_millis(250))
            {
                self.bytes = (self.bytes * 2).min(64 * 1024);
                self.fast = 0;
            }
        } else {
            self.fast = 0;
        }
    }
}
fn urgent(message: &Message) -> bool {
    matches!(
        message,
        Message::Input(_)
            | Message::InputText(_)
            | Message::Ping(_)
            | Message::Pong(_)
            | Message::Bye
            | Message::StopStream
            | Message::Kicked(_)
            | Message::RequestKeyframe
            | Message::SetBitrate(_)
            | Message::SetFps(_)
            | Message::SetFec(_)
            | Message::AudioFormat(_)
            | Message::AudioFrame(_)
            | Message::VoiceFormat(_)
            | Message::VoiceFrame(_)
    )
}
fn fatal(result: &Result<(), TransportError>) -> bool {
    matches!(
        result,
        Err(TransportError::Io(_) | TransportError::Closed | TransportError::Timeout)
    )
}
async fn write_one<W: AsyncWrite + Unpin>(
    writer: &mut Writer<W>,
    message: Option<&Message>,
) -> Result<(), TransportError> {
    match tokio::time::timeout(Duration::from_secs(2), async {
        match message {
            Some(message) => {
                writer.send(message).await?;
                if urgent(message) {
                    writer.flush().await?;
                }
                Ok(())
            }
            None => writer.flush().await,
        }
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(TransportError::Timeout),
    }
}

impl PriorityWriter {
    pub fn packet_budget(&self) -> usize {
        self.packet_size.load(Ordering::Relaxed)
    }
    pub fn new<W: AsyncWrite + Unpin + Send + 'static>(mut writer: Writer<W>) -> Self {
        let (urgent_tx, mut urgent_rx) = mpsc::channel::<Request>(16);
        let (bulk_tx, mut bulk_rx) = mpsc::channel::<Request>(2);
        let packet_size = Arc::new(AtomicUsize::new(16 * 1024));
        let published = packet_size.clone();
        let task = tokio::spawn(async move {
            let mut budget = PacketBudget::new();
            loop {
                let request = tokio::select! { biased;
                    message=urgent_rx.recv()=>message,
                    message=bulk_rx.recv()=>message,
                };
                let Some(request) = request else { break };
                let started = Instant::now();
                let is_urgent = request.message.as_ref().is_some_and(urgent);
                if is_urgent {
                    budget.observe(Duration::ZERO, true, started);
                }
                let file_chunk = matches!(request.message, Some(Message::FileChunk(_)));
                let result = if let Some(messages) = &request.batch {
                    match tokio::time::timeout(Duration::from_secs(2), async {
                        writer.send_batch(messages).await?;
                        writer.flush().await
                    })
                    .await
                    {
                        Ok(result) => result,
                        Err(_) => Err(TransportError::Timeout),
                    }
                } else if let Some(Message::FileChunk(chunk)) = &request.message {
                    async {
                        // The actor owns the ENTIRE original block. Cancelling
                        // its caller cannot drop the remaining sub-blocks.
                        let mut offset = 0;
                        while offset < chunk.data.len() {
                            for _ in 0..16 {
                                let Ok(urgent) = urgent_rx.try_recv() else {
                                    break;
                                };
                                budget.observe(Duration::ZERO, true, Instant::now());
                                published.store(budget.bytes, Ordering::Relaxed);
                                let result = if let Some(messages) = &urgent.batch {
                                    match tokio::time::timeout(Duration::from_secs(2), async {
                                        writer.send_batch(messages).await?;
                                        writer.flush().await
                                    })
                                    .await
                                    {
                                        Ok(result) => result,
                                        Err(_) => Err(TransportError::Timeout),
                                    }
                                } else {
                                    write_one(&mut writer, urgent.message.as_ref()).await
                                };
                                let failed = fatal(&result);
                                let _ = urgent.completed.send(result);
                                if failed {
                                    return Err(TransportError::Closed);
                                }
                            }
                            let end = (offset + budget.bytes).min(chunk.data.len());
                            let started = Instant::now();
                            write_one(
                                &mut writer,
                                Some(&Message::FileChunk(hrafnspan_proto::FileChunk {
                                    transfer_id: chunk.transfer_id,
                                    data: chunk.data[offset..end].to_vec(),
                                })),
                            )
                            .await?;
                            budget.observe(started.elapsed(), false, Instant::now());
                            published.store(budget.bytes, Ordering::Relaxed);
                            offset = end;
                        }
                        if chunk.data.is_empty() {
                            write_one(&mut writer, request.message.as_ref()).await?;
                        }
                        Ok(())
                    }
                    .await
                } else {
                    write_one(&mut writer, request.message.as_ref()).await
                };
                if !file_chunk && !is_urgent && matches!(request.message, Some(Message::Video(_))) {
                    budget.observe(started.elapsed(), false, Instant::now());
                }
                published.store(budget.bytes, Ordering::Relaxed);
                let failed = fatal(&result);
                let _ = request.completed.send(result);
                if failed {
                    break;
                }
            }
        });
        Self {
            urgent: urgent_tx,
            bulk: bulk_tx,
            _worker: Arc::new(Worker(task)),
            packet_size,
        }
    }
    pub async fn send(&self, message: &Message) -> Result<(), TransportError> {
        let (completed, result) = oneshot::channel();
        let queue = if urgent(message) {
            &self.urgent
        } else {
            &self.bulk
        };
        queue
            .send(Request {
                batch: None,
                message: Some(message.clone()),
                completed,
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        result.await.unwrap_or(Err(TransportError::Closed))
    }
    pub async fn send_batch(&self, messages: &[Message]) -> Result<(), TransportError> {
        if messages.is_empty() {
            return Ok(());
        }
        let (completed, result) = oneshot::channel();
        let queue = if messages.iter().all(urgent) {
            &self.urgent
        } else {
            &self.bulk
        };
        queue
            .send(Request {
                message: messages.first().cloned(),
                batch: Some(messages.to_vec()),
                completed,
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        result.await.unwrap_or(Err(TransportError::Closed))
    }
    pub async fn send_frame(
        &self,
        header: &FrameHeader,
        payload: &[u8],
        _: usize,
    ) -> Result<usize, TransportError> {
        // Do not commit a multi-megabyte frame as one non-preemptible write.
        // Preserve fragment limits for unusually large raw frames.
        let size = self
            .packet_size
            .load(Ordering::Relaxed)
            .max(payload.len().div_ceil(hrafnspan_proto::MAX_FRAGMENTS));
        let meta = FrameMeta::new(
            header.width,
            header.height,
            header.codec,
            header.is_keyframe(),
        );
        let fragments = hrafnspan_proto::fragment_frame(
            header.frame_id,
            header.capture_ts_us,
            meta,
            payload,
            size,
        )?;
        let count = fragments.len();
        for fragment in fragments {
            self.send(&Message::Video(fragment)).await?;
        }
        Ok(count)
    }
    pub async fn flush(&self) -> Result<(), TransportError> {
        let (completed, result) = oneshot::channel();
        self.bulk
            .send(Request {
                batch: None,
                message: None,
                completed,
            })
            .await
            .map_err(|_| TransportError::Closed)?;
        result.await.unwrap_or(Err(TransportError::Closed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Connection;
    use hrafnspan_proto::{ClipboardUpdate, CodecId};
    #[tokio::test]
    async fn urgent_single_and_input_batch_flush_a_buffered_transport() {
        let (a, b) = tokio::io::duplex(4096);
        let (_, raw) = Connection::from_stream(tokio::io::BufWriter::new(a)).split();
        let writer = PriorityWriter::new(raw);
        let clone = writer.clone();
        let sent = tokio::spawn(async move { clone.send(&Message::Pong(55)).await });
        let mut peer = Connection::from_stream(b);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), peer.recv())
                .await
                .unwrap()
                .unwrap(),
            Message::Pong(55)
        );
        sent.await.unwrap().unwrap();
        let messages = vec![
            Message::Input(hrafnspan_proto::InputEvent::MouseMove { x: 12, y: 34 }),
            Message::Input(hrafnspan_proto::InputEvent::MouseButtonUp {
                button: 0,
                x: 12,
                y: 34,
            }),
        ];
        let expected = messages.clone();
        let sent = tokio::spawn(async move { writer.send_batch(&messages).await });
        for message in expected {
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(1), peer.recv())
                    .await
                    .unwrap()
                    .unwrap(),
                message
            );
        }
        sent.await.unwrap().unwrap();
    }
    #[test]
    fn packet_budget_grows_shrinks_and_yields_to_urgent_traffic() {
        let mut budget = PacketBudget::new();
        let now = Instant::now();
        for _ in 0..32 {
            budget.observe(Duration::from_micros(100), false, now);
        }
        assert_eq!(budget.bytes, 64 * 1024);
        budget.observe(Duration::from_millis(6), false, now);
        assert_eq!(budget.bytes, 32 * 1024);
        budget.observe(Duration::ZERO, true, now);
        assert_eq!(budget.bytes, 16 * 1024);
        for _ in 0..16 {
            budget.observe(Duration::ZERO, false, now);
        }
        assert_eq!(budget.bytes, 16 * 1024);
        budget.observe(Duration::ZERO, false, now + Duration::from_millis(300));
        assert_eq!(budget.bytes, 32 * 1024);
        for _ in 0..12 {
            budget.observe(Duration::from_millis(10), false, now);
        }
        assert_eq!(budget.bytes, 4 * 1024);
    }
    async fn enqueue(queue: &mpsc::Sender<Request>, message: Message) {
        let (completed, _) = oneshot::channel();
        queue
            .send(Request {
                batch: None,
                message: Some(message),
                completed,
            })
            .await
            .unwrap();
    }
    #[tokio::test]
    async fn urgent_packet_overtakes_queued_bulk_without_corrupting_current_packet() {
        let (a, b) = tokio::io::duplex(1);
        let (_, writer) = Connection::from_stream(a).split();
        let writer = PriorityWriter::new(writer);
        enqueue(
            &writer.bulk,
            Message::Clipboard(ClipboardUpdate::new("first")),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while writer.bulk.capacity() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        enqueue(
            &writer.bulk,
            Message::Clipboard(ClipboardUpdate::new("second")),
        )
        .await;
        enqueue(&writer.urgent, Message::Ping(77)).await;
        let mut peer = Connection::from_stream(b);
        assert!(matches!(peer.recv().await.unwrap(), Message::Clipboard(_)));
        assert_eq!(peer.recv().await.unwrap(), Message::Ping(77));
        assert!(matches!(peer.recv().await.unwrap(), Message::Clipboard(_)));
    }
    #[tokio::test]
    async fn reliable_frame_still_reassembles_after_smaller_packets() {
        let (a, b) = tokio::io::duplex(1024);
        let (_, writer) = Connection::from_stream(a).split();
        let writer = PriorityWriter::new(writer);
        let payload = vec![42; 3 * 1024 * 1024];
        let expected = payload.clone();
        let send = tokio::spawn(async move {
            let header = FrameHeader {
                frame_id: 7,
                capture_ts_us: 123,
                width: 640,
                height: 480,
                codec: CodecId::RawBgra,
                flag_bits: 0,
                frag_index: 0,
                frag_count: 0,
                total_len: payload.len() as u32,
                fec_group: 0,
            };
            writer
                .send_frame(&header, &payload, 1024 * 1024)
                .await
                .unwrap()
        });
        let mut peer = Connection::from_stream(b);
        let mut assembler = hrafnspan_proto::Reassembler::new();
        loop {
            let Message::Video(fragment) = peer.recv().await.unwrap() else {
                panic!("expected video")
            };
            if let Some(frame) = assembler.push(&fragment).unwrap() {
                assert_eq!(frame.payload, expected);
                break;
            }
        }
        assert_eq!(send.await.unwrap(), 192);
    }
    #[tokio::test]
    async fn input_can_preempt_a_large_file_block_at_sub_block_boundaries() {
        let (a, b) = tokio::io::duplex(1);
        let (_, raw) = Connection::from_stream(a).split();
        let writer = PriorityWriter::new(raw);
        let bulk = writer.clone();
        let file = tokio::spawn(async move {
            bulk.send(&Message::FileChunk(hrafnspan_proto::FileChunk {
                transfer_id: 1,
                data: vec![55; 65536],
            }))
            .await
        });
        let mut peer = Connection::from_stream(b);
        let Message::FileChunk(first) = peer.recv().await.unwrap() else {
            panic!("file block expected")
        };
        assert_eq!(first.data.len(), 16384);
        let inputs = vec![
            Message::Input(hrafnspan_proto::InputEvent::MouseMove { x: 10, y: 20 }),
            Message::Input(hrafnspan_proto::InputEvent::MouseButtonUp {
                button: 0,
                x: 10,
                y: 20,
            }),
            Message::Ping(44),
        ];
        let expected = inputs.clone();
        let ping = tokio::spawn(async move { writer.send_batch(&inputs).await });
        let mut bytes = first.data;
        let mut blocks = 1;
        let mut urgent_seen = false;
        let mut received = Vec::new();
        while bytes.len() < 65536 || !urgent_seen {
            match peer.recv().await.unwrap() {
                Message::FileChunk(chunk) => {
                    bytes.extend(chunk.data);
                    blocks += 1;
                }
                Message::Ping(44) => {
                    assert!(blocks <= 2);
                    received.push(Message::Ping(44));
                    assert_eq!(received, expected);
                    urgent_seen = true;
                }
                message @ Message::Input(_) => received.push(message),
                _ => panic!("unexpected packet"),
            }
        }
        assert_eq!(bytes, vec![55; 65536]);
        file.await.unwrap().unwrap();
        ping.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancelled_caller_does_not_leave_a_partial_packet() {
        let (a, b) = tokio::io::duplex(1);
        let (_, raw) = Connection::from_stream(a).split();
        let writer = PriorityWriter::new(raw);
        let clone = writer.clone();
        let (queued, ready) = oneshot::channel();
        let pending = tokio::spawn(async move {
            let (completed, result) = oneshot::channel();
            clone
                .bulk
                .send(Request {
                    batch: None,
                    message: Some(Message::Clipboard(ClipboardUpdate::new("x".repeat(8192)))),
                    completed,
                })
                .await
                .unwrap();
            let _ = queued.send(());
            result.await
        });
        ready.await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while writer.bulk.capacity() != 2 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        pending.abort();
        let ping = tokio::spawn(async move { writer.send(&Message::Ping(9)).await });
        let mut peer = Connection::from_stream(b);
        assert!(matches!(peer.recv().await.unwrap(), Message::Clipboard(_)));
        assert_eq!(peer.recv().await.unwrap(), Message::Ping(9));
        ping.await.unwrap().unwrap();
    }
}
