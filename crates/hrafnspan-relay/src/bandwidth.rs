//! Bounded, cancellation-safe pacing of opaque encrypted relay traffic.
use std::{io, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Mutex,
    time::Instant,
};

struct Limiter {
    bytes_per_sec: u64,
    next: Mutex<Instant>,
}

impl Limiter {
    fn new(kbps: u32) -> Self {
        Self {
            bytes_per_sec: u64::from(kbps) * 125,
            next: Mutex::new(Instant::now()),
        }
    }

    async fn acquire(&self, bytes: usize) {
        if self.bytes_per_sec == 0 {
            return;
        }
        // Keep the reservation inside the cancellable lock scope: an aborted
        // tunnel cannot leave minutes of future reservations in the global cap.
        let mut next = self.next.lock().await;
        tokio::time::sleep_until(*next).await;
        *next = Instant::now() + Duration::from_secs_f64(bytes as f64 / self.bytes_per_sec as f64);
    }

    fn chunk_size(&self) -> usize {
        if self.bytes_per_sec == 0 {
            16 * 1024
        } else {
            (self.bytes_per_sec / 10).clamp(1, 16 * 1024) as usize
        }
    }
}

#[derive(Clone)]
pub(crate) struct ForwardBudget {
    global: Arc<Limiter>,
    session_kbps: u32,
}

impl ForwardBudget {
    pub(crate) fn new(global_kbps: u32, session_kbps: u32) -> Self {
        Self {
            global: Arc::new(Limiter::new(global_kbps)),
            session_kbps,
        }
    }

    pub(crate) async fn splice(
        &self,
        a: &mut tokio::net::TcpStream,
        a_head: &[u8],
        b: &mut tokio::net::TcpStream,
        b_head: &[u8],
    ) -> io::Result<()> {
        // One shared session limiter covers both directions, including bytes
        // read with hello before the peer arrived. No unbounded read-ahead.
        let session = Limiter::new(self.session_kbps);
        let (ar, aw) = a.split();
        let (br, bw) = b.split();
        tokio::try_join!(
            forward(ar, bw, a_head, &session, &self.global),
            forward(br, aw, b_head, &session, &self.global),
        )?;
        Ok(())
    }
}

async fn forward<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    mut reader: R,
    mut writer: W,
    head: &[u8],
    session: &Limiter,
    global: &Limiter,
) -> io::Result<()> {
    let size = session.chunk_size().min(global.chunk_size());
    for part in head.chunks(size) {
        session.acquire(part.len()).await;
        global.acquire(part.len()).await;
        writer.write_all(part).await?;
    }
    let mut buffer = vec![0; size];
    loop {
        let n = reader.read(&mut buffer).await?;
        if n == 0 {
            return writer.shutdown().await;
        }
        session.acquire(n).await;
        global.acquire(n).await;
        writer.write_all(&buffer[..n]).await?;
    }
}
