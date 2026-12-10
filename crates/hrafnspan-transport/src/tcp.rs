//! 基于 TCP 的消息通道：只负责把 Message 写成字节流并读回来，分片与重组复用 proto 的定义。
//! 读写可拆成两个半连接，让收帧与发帧在不同任务里并行；连接对底层流是泛型的，TLS 只是把 `TcpStream` 换成 `TlsStream`，帧格式与背压逻辑不用改。

use std::net::SocketAddr;
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use tokio::io::{split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use hrafnspan_proto::message::{LEN_PREFIX, MAX_PAYLOAD_LEN};
use hrafnspan_proto::{FrameHeader, Message, MessageKind, ProtoError};

use crate::TransportError;

/// 连接建立超时：局域网内 3 秒足够，跨网由 QUIC 阶段接管。
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// 已建立的连接，可整体使用，也可拆成读端与写端；默认参数让 `Connection` 指 TCP，TLS 场景写 `Connection<TlsStream<..>>`。
pub struct Connection<S = TcpStream>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    pub(crate) reader: Reader<ReadHalf<S>>,
    pub(crate) writer: Writer<WriteHalf<S>>,
    channel_binding: Option<[u8; 32]>,
}

/// 对端在一条消息中间关掉了连接：这是"连接已关闭"，不是协议错误，
/// 上层据此走重连而不是报协议异常。
fn unexpected_eof() -> TransportError {
    TransportError::Io(std::io::Error::from(std::io::ErrorKind::UnexpectedEof))
}

/// 消息读取端。
/// 关键约束是取消安全：recv() 常被放进 tokio::select! 与定时器赛跑，future 被 drop 时不能丢字节，故所有「读到哪了」的状态都挂在 self 上（head_filled / payload_filled）。
pub struct Reader<R> {
    half: R,
    buf: BytesMut,
    /// 当前消息的长度前缀 + 类型字节已经读到第几字节（0..=LEN_PREFIX+1）。
    head: [u8; LEN_PREFIX + 1],
    head_filled: usize,
    /// 当前消息的类型与总长：前缀读满后确定，载荷读完前一直保留。
    kind: Option<MessageKind>,
    /// 载荷已经读到第几字节。
    payload_filled: usize,
}

pub struct Writer<W> {
    half: W,
    pending: BytesMut,
    written: usize,
}

/// 把字面量地址解析成 `SocketAddr`：先走 `parse`，避开 `TcpStream::connect(&str)` 在 Windows 上每次失败重连多等约 2 秒的 getaddrinfo。
async fn resolve(addr: &str) -> Result<SocketAddr, TransportError> {
    match addr.parse() {
        Ok(a) => Ok(a),
        Err(_) => {
            let mut it = timeout(CONNECT_TIMEOUT, tokio::net::lookup_host(addr))
                .await
                .map_err(|_| TransportError::Timeout)?
                .map_err(|e| TransportError::InvalidAddress(format!("{addr}: {e}")))?;
            it.next()
                .ok_or_else(|| TransportError::InvalidAddress(addr.to_string()))
        }
    }
}

/// 只建立 TCP 连接，不包装成 [Connection]：TLS 需要先拿到裸流做握手。
pub async fn connect_tcp(addr: &str) -> Result<TcpStream, TransportError> {
    let target = resolve(addr).await?;
    let stream = timeout(CONNECT_TIMEOUT, TcpStream::connect(target))
        .await
        .map_err(|_| TransportError::Timeout)??;
    // 低延迟：关闭 Nagle，小包立即发送。
    stream.set_nodelay(true)?;
    Ok(stream)
}

impl<S> Connection<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    /// 把任意双向字节流包装成消息通道；调用方负责在此之前完成自己的握手（例如 TLS），本函数不假设流已加密。
    pub fn from_stream(stream: S) -> Self {
        let (r, w) = split(stream);
        Self {
            reader: Reader {
                half: r,
                buf: BytesMut::with_capacity(64 * 1024),
                head: [0u8; LEN_PREFIX + 1],
                head_filled: 0,
                kind: None,
                payload_filled: 0,
            },
            writer: Writer {
                half: w,
                pending: BytesMut::new(),
                written: 0,
            },
            channel_binding: None,
        }
    }

    /// Local transport metadata, derived after the cryptographic handshake.
    /// Never populate this from a message supplied by the peer.
    pub fn with_channel_binding(mut self, binding: [u8; 32]) -> Self {
        self.channel_binding = Some(binding);
        self
    }

    pub fn channel_binding(&self) -> Option<[u8; 32]> {
        self.channel_binding
    }

    /// Recover the byte stream only at a completed message boundary. No bytes
    /// have been prefetched past the payload, so a protocol handoff is lossless.
    pub fn into_stream(self) -> Result<S, TransportError> {
        if self.reader.head_filled != 0
            || self.reader.kind.is_some()
            || !self.writer.pending.is_empty()
        {
            return Err(TransportError::Proto(ProtoError::InvalidFragment(
                "连接交接不在完整消息边界".into(),
            )));
        }
        Ok(self.reader.half.unsplit(self.writer.half))
    }

    pub fn split(self) -> (Reader<ReadHalf<S>>, Writer<WriteHalf<S>>) {
        (self.reader, self.writer)
    }

    pub async fn send(&mut self, msg: &Message) -> Result<(), TransportError> {
        self.writer.send(msg).await
    }

    pub async fn recv(&mut self) -> Result<Message, TransportError> {
        self.reader.recv().await
    }

    pub async fn send_frame(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        frag_size: usize,
    ) -> Result<usize, TransportError> {
        self.writer.send_frame(header, payload, frag_size).await
    }
}

impl Connection<TcpStream> {
    pub async fn connect(addr: &str) -> Result<Self, TransportError> {
        let stream = connect_tcp(addr).await?;
        Ok(Self::from_tcp(stream))
    }

    /// 从已经建立的 TCP 流构造连接（会关闭 Nagle）。
    pub fn from_tcp(stream: TcpStream) -> Self {
        // set_nodelay 失败（流已关闭等）不该让连接彻底不可用，忽略即可。
        let _ = stream.set_nodelay(true);
        Self::from_stream(stream)
    }
}

/// 消息读取端：把字节流切成 Message。
/// 取消安全：半截数据不能留在临时栈变量里，否则字节永久丢失、长度前缀错位；进度挂在 head_filled / payload_filled / kind 上。
impl<R> Reader<R>
where
    R: AsyncRead + Unpin,
{
    pub async fn recv(&mut self) -> Result<Message, TransportError> {
        // 长度前缀 + 类型字节：可能一次读不满（TCP 分段），读满再解析。
        // 没有外层 loop：被取消后由调用方再调一次，靠 self 上的进度续读。
        while self.head_filled < self.head.len() {
            let n = self.half.read(&mut self.head[self.head_filled..]).await?;
            if n == 0 {
                return Err(unexpected_eof());
            }
            self.head_filled += n;
        }

        if self.kind.is_none() {
            let len = u32::from_be_bytes([self.head[0], self.head[1], self.head[2], self.head[3]]);
            if len > MAX_PAYLOAD_LEN {
                self.reset_frame();
                return Err(TransportError::Proto(ProtoError::InvalidLength(len)));
            }
            match MessageKind::from_u8(self.head[4]) {
                Ok(kind) => {
                    self.kind = Some(kind);
                    self.buf.resize(len as usize, 0);
                    self.payload_filled = 0;
                }
                Err(e) => {
                    // 类型号不认识：这条消息已经无法继续，清状态再报错。
                    self.reset_frame();
                    return Err(TransportError::Proto(e));
                }
            }
        }

        let kind = self.kind.expect("上面刚设置过");
        while self.payload_filled < self.buf.len() {
            let n = self.half.read(&mut self.buf[self.payload_filled..]).await?;
            if n == 0 {
                return Err(unexpected_eof());
            }
            self.payload_filled += n;
        }

        let msg = Message::from_payload(kind, &self.buf[..]);
        self.reset_frame();
        msg.map_err(TransportError::Proto)
    }

    /// Non-blocking poll for an already-buffered / kernel-ready message.
    /// Returns `Ok(None)` immediately on `Poll::Pending` while preserving partial frame progress.
    pub fn try_recv(&mut self) -> Result<Option<Message>, TransportError> {
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);

        while self.head_filled < self.head.len() {
            let mut rb = tokio::io::ReadBuf::new(&mut self.head[self.head_filled..]);
            match std::pin::Pin::new(&mut self.half).poll_read(&mut cx, &mut rb) {
                Poll::Pending => return Ok(None),
                Poll::Ready(Err(e)) => return Err(e.into()),
                Poll::Ready(Ok(())) => {
                    let n = rb.filled().len();
                    if n == 0 {
                        return Err(unexpected_eof());
                    }
                    self.head_filled += n;
                }
            }
        }

        if self.kind.is_none() {
            let len = u32::from_be_bytes([self.head[0], self.head[1], self.head[2], self.head[3]]);
            if len > MAX_PAYLOAD_LEN {
                self.reset_frame();
                return Err(TransportError::Proto(ProtoError::InvalidLength(len)));
            }
            match MessageKind::from_u8(self.head[4]) {
                Ok(kind) => {
                    self.kind = Some(kind);
                    self.buf.resize(len as usize, 0);
                    self.payload_filled = 0;
                }
                Err(e) => {
                    self.reset_frame();
                    return Err(TransportError::Proto(e));
                }
            }
        }

        let kind = self.kind.expect("kind initialized above");
        while self.payload_filled < self.buf.len() {
            let mut rb = tokio::io::ReadBuf::new(&mut self.buf[self.payload_filled..]);
            match std::pin::Pin::new(&mut self.half).poll_read(&mut cx, &mut rb) {
                Poll::Pending => return Ok(None),
                Poll::Ready(Err(e)) => return Err(e.into()),
                Poll::Ready(Ok(())) => {
                    let n = rb.filled().len();
                    if n == 0 {
                        return Err(unexpected_eof());
                    }
                    self.payload_filled += n;
                }
            }
        }

        let msg = Message::from_payload(kind, &self.buf[..]);
        self.reset_frame();
        msg.map(Some).map_err(TransportError::Proto)
    }

    /// 一条消息读完（或判定损坏）后清状态，准备读下一条。
    fn reset_frame(&mut self) {
        self.head = [0u8; LEN_PREFIX + 1];
        self.head_filled = 0;
        self.kind = None;
        self.payload_filled = 0;
        self.buf.clear();
    }
}

impl<W> Writer<W>
where
    W: AsyncWrite + Unpin,
{
    pub async fn send(&mut self, msg: &Message) -> Result<(), TransportError> {
        self.finish_pending().await?;
        let bytes = msg.to_bytes()?;
        self.pending.extend_from_slice(&bytes);
        self.finish_pending().await
    }

    /// Serialize and flush a batch of messages in a single contiguous stream write.
    pub async fn send_batch(&mut self, msgs: &[Message]) -> Result<(), TransportError> {
        if msgs.is_empty() {
            return Ok(());
        }
        self.finish_pending().await?;
        for msg in msgs {
            let bytes = msg.to_bytes()?;
            self.pending.extend_from_slice(&bytes);
        }
        self.finish_pending().await
    }

    /// A caller may cancel send() in select!/timeout after only part of a
    /// reliable control message was written. Preserve its bytes and cursor;
    /// the next send/flush must finish it before starting another prefix.
    async fn finish_pending(&mut self) -> Result<(), TransportError> {
        while self.written < self.pending.len() {
            let count = self.half.write(&self.pending[self.written..]).await?;
            if count == 0 {
                return Err(TransportError::Io(std::io::ErrorKind::WriteZero.into()));
            }
            self.written += count;
        }
        self.pending.clear();
        self.written = 0;
        Ok(())
    }

    /// 发送一整帧（自动分片）。返回分片数。
    pub async fn send_frame(
        &mut self,
        header: &FrameHeader,
        payload: &[u8],
        frag_size: usize,
    ) -> Result<usize, TransportError> {
        self.finish_pending().await?;
        let meta = hrafnspan_proto::FrameMeta::new(
            header.width,
            header.height,
            header.codec,
            header.is_keyframe(),
        );
        let frags = hrafnspan_proto::fragment_frame(
            header.frame_id,
            header.capture_ts_us,
            meta,
            payload,
            frag_size,
        )?;
        let count = frags.len();
        // 先把所有分片拼成一个大缓冲再一次性写，减少 syscall。
        let total: usize = frags.iter().map(|f| f.len() + LEN_PREFIX + 1).sum();
        let mut buf = BytesMut::with_capacity(total);
        for f in &frags {
            buf.put_u32(f.len() as u32);
            buf.put_u8(MessageKind::Video.to_u8());
            buf.extend_from_slice(f);
        }
        self.pending = buf;
        self.finish_pending().await?;
        Ok(count)
    }

    pub async fn flush(&mut self) -> Result<(), TransportError> {
        self.finish_pending().await?;
        self.half.flush().await?;
        Ok(())
    }
}

/// 监听端。
pub struct Listener {
    inner: TcpListener,
}

impl Listener {
    pub async fn bind(addr: &str) -> Result<Self, TransportError> {
        let inner = TcpListener::bind(addr).await?;
        Ok(Self { inner })
    }

    pub fn local_addr(&self) -> std::io::Result<std::net::SocketAddr> {
        self.inner.local_addr()
    }

    /// 只接受 TCP 连接，返回裸流（TLS 需要先握手）。
    pub async fn accept_tcp(&self) -> Result<(TcpStream, SocketAddr), TransportError> {
        let (stream, addr) = self.inner.accept().await?;
        let _ = stream.set_nodelay(true);
        Ok((stream, addr))
    }

    pub async fn accept(&self) -> Result<(Connection<TcpStream>, SocketAddr), TransportError> {
        let (stream, addr) = self.accept_tcp().await?;
        Ok((Connection::from_tcp(stream), addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hrafnspan_proto::video::Reassembler;
    use hrafnspan_proto::{CodecId, Hello, InputEvent, StatsReport};

    async fn pair() -> (Connection, Connection) {
        let listener = Listener::bind("127.0.0.1:0").await.expect("绑定失败");
        let addr = listener.local_addr().expect("取地址失败");
        let client = tokio::spawn(async move { Connection::connect(&addr.to_string()).await });
        let (server, _) = listener.accept().await.expect("接受失败");
        let client = client.await.expect("任务失败").expect("连接失败");
        (client, server)
    }

    /// 取消 recv() 不能丢字节：半截数据若只在临时变量里会永久丢失，长度前缀错位后连接以 InvalidLength 断掉。
    #[tokio::test]
    async fn recv_survives_cancellation() {
        // 16 字节的管道：迫使大数据分很多次读，中途取消才真的会切在载荷中间。
        let (a, b) = tokio::io::duplex(16);
        let mut writer_conn = Connection::from_stream(a);
        let mut reader_conn = Connection::from_stream(b);

        let payload = vec![0x5Au8; 40_000];
        let expected = Message::Video(payload.clone());
        let send = tokio::spawn(async move { writer_conn.send(&expected).await });

        // 先跑一小会儿再取消：此时前缀与部分载荷已经读进 self 的状态里。
        let first = tokio::time::timeout(Duration::from_millis(3), reader_conn.recv()).await;
        assert!(first.is_err(), "40 KB 的载荷不该在 3 ms 内读完");

        match reader_conn.recv().await.expect("续读失败") {
            Message::Video(got) => assert_eq!(got, payload, "续读必须拿到完整载荷"),
            other => panic!("类型错误: {other:?}"),
        }
        send.await.expect("发送任务失败").expect("发送失败");
    }

    #[tokio::test]
    async fn message_roundtrip() {
        let (mut c, mut s) = pair().await;
        c.send(&Message::Hello(Hello {
            protocol_version: 1,
            client_name: "viewer".into(),
            caps: 0,
            client_id: vec![1u8; 16],
            client_pubkey: vec![2u8; 32],
        }))
        .await
        .expect("发送失败");
        match s.recv().await.expect("接收失败") {
            Message::Hello(h) => assert_eq!(h.client_name, "viewer"),
            other => panic!("类型错误: {other:?}"),
        }
    }

    #[tokio::test]
    async fn split_halves_work_concurrently() {
        let (c, mut s) = pair().await;
        let (mut r, mut w) = c.split();
        w.send(&Message::Ping(7)).await.expect("发送失败");
        assert_eq!(s.recv().await.expect("接收失败"), Message::Ping(7));
        s.send(&Message::Pong(7)).await.expect("发送失败");
        assert_eq!(r.recv().await.expect("接收失败"), Message::Pong(7));
    }

    #[tokio::test]
    async fn cancelled_partial_write_finishes_before_the_next_message() {
        let (left, right) = tokio::io::duplex(3);
        let (_, mut writer) = Connection::from_stream(left).split();
        let mut receiver = Connection::from_stream(right);
        assert!(
            timeout(Duration::from_millis(20), writer.send(&Message::Ping(73)))
                .await
                .is_err()
        );
        let read = tokio::spawn(async move {
            assert_eq!(receiver.recv().await.unwrap(), Message::Ping(73));
            assert_eq!(receiver.recv().await.unwrap(), Message::Pong(74));
        });
        timeout(Duration::from_secs(2), writer.send(&Message::Pong(74)))
            .await
            .unwrap()
            .unwrap();
        timeout(Duration::from_secs(2), read)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn large_frame_fragmented_and_reassembled() {
        let (mut c, mut s) = pair().await;
        // 3 MB 载荷，按 256 KiB 分片 → 12 片
        let payload: Vec<u8> = (0..3 * 1024 * 1024).map(|i| (i % 253) as u8).collect();
        let header = FrameHeader {
            frame_id: 1,
            capture_ts_us: 1_000,
            width: 1280,
            height: 720,
            codec: CodecId::RawBgra,
            flag_bits: 1,
            frag_index: 0,
            frag_count: 0,
            total_len: payload.len() as u32,
            fec_group: 0,
        };
        let frags = c
            .send_frame(&header, &payload, 256 * 1024)
            .await
            .expect("发送失败");
        assert_eq!(frags, 12);

        let mut re = Reassembler::new();
        let mut got = None;
        while got.is_none() {
            match s.recv().await.expect("接收失败") {
                Message::Video(v) => {
                    if let Some(f) = re.push(&v).expect("重组失败") {
                        got = Some(f);
                    }
                }
                other => panic!("期望视频帧，收到 {other:?}"),
            }
        }
        assert_eq!(got.unwrap().payload, payload);
    }

    #[tokio::test]
    async fn oversized_length_rejected() {
        let (c, mut s) = pair().await;
        let (_r, mut w) = c.split();
        // 直接写一个超限长度前缀
        let bad: [u8; 5] = [0xFF, 0xFF, 0xFF, 0xFF, 3];
        w.half.write_all(&bad).await.expect("写失败");
        let err = s.recv().await.expect_err("必须拒绝超限长度");
        assert!(matches!(
            err,
            TransportError::Proto(ProtoError::InvalidLength(_))
        ));
    }

    #[tokio::test]
    async fn mixed_messages_preserve_order() {
        let (mut c, mut s) = pair().await;
        c.send(&Message::Ping(1)).await.unwrap();
        c.send(&Message::Input(InputEvent::Wheel {
            delta: -120,
            x: 1,
            y: 2,
        }))
        .await
        .unwrap();
        c.send(&Message::Stats(StatsReport {
            frames_sent: 10,
            frames_dropped: 1,
            bytes_sent: 1024,
            capture_us_avg: 3000,
            encode_us_avg: 5000,
        }))
        .await
        .unwrap();
        c.send(&Message::Bye).await.unwrap();

        assert_eq!(s.recv().await.unwrap(), Message::Ping(1));
        assert!(matches!(s.recv().await.unwrap(), Message::Input(_)));
        assert!(matches!(s.recv().await.unwrap(), Message::Stats(_)));
        assert_eq!(s.recv().await.unwrap(), Message::Bye);
    }

    #[tokio::test]
    async fn send_batch_and_try_recv_roundtrip_and_partial() {
        let (c, s) = pair().await;
        let (_cr, mut cw) = c.split();
        let (mut sr, _sw) = s.split();
        assert_eq!(sr.try_recv().unwrap(), None);

        let msgs = vec![
            Message::Input(InputEvent::MouseMove { x: 12, y: 34 }),
            Message::Input(InputEvent::MouseButtonDown {
                button: 0,
                x: 12,
                y: 34,
            }),
            Message::Ping(77),
        ];
        cw.send_batch(&msgs).await.unwrap();
        // Give loopback kernel socket a brief moment so all bytes are readable for non-blocking poll.
        tokio::task::yield_now().await;

        let mut got = Vec::new();
        while got.len() < msgs.len() {
            match sr.try_recv().unwrap() {
                Some(m) => got.push(m),
                None => got.push(sr.recv().await.unwrap()),
            }
        }
        assert_eq!(got, msgs);
        assert_eq!(sr.try_recv().unwrap(), None);

        // Partial frame in try_recv must be preserved for subsequent recv().await.
        let full = Message::Ping(99).to_bytes().unwrap();
        cw.half.write_all(&full[..3]).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(sr.try_recv().unwrap(), None);
        cw.half.write_all(&full[3..]).await.unwrap();
        assert_eq!(sr.recv().await.unwrap(), Message::Ping(99));
    }
}
