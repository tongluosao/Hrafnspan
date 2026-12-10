//! QUIC 传输：控制面走可靠双向流，视频走 RFC 9221 datagram。
//! 控制消息必须可靠有序；视频帧相反（迟到不如丢掉，重传只会把发送队列越积越深），datagram 复用同一套 FrameHeader，丢片即丢帧。
//! QUIC 自带 TLS 1.3，证书仍是被控端自签身份，控制端沿用 TOFU 指纹固定；握手在 QUIC 内部完成，不需要先 upgrade 再分包。
//! 发送侧有可选的应用层整形（`pacer`），拥塞控制交给 quinn（Cubic / BBR 可选）。

#![forbid(unsafe_code)]

pub mod pacer;
pub use pacer::Pacer;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use socket2::{Domain, Protocol, Socket, Type};

use bytes::Bytes;
use hrafnspan_proto::{fragment_frame, FrameMeta, FRAME_HEADER_LEN};
use hrafnspan_tls::{client_config_alpn, server_config_alpn, PinRecorder, TlsIdentity};
use hrafnspan_transport::{BoxedStream, Connection};
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// 重导出 quinn，让上层只依赖本 crate 就能命名 Connection / Endpoint 类型。
pub use quinn;

/// 协商用的 ALPN。两头必须一致，否则握手直接被拒。
pub const ALPN: &[u8] = b"hrafnspan/1";

/// 单个 datagram 的净载荷上限（不含 32 字节帧头）：QUIC 保证的最小 MTU 为 1200 字节，取 1024 净载荷 + 32 字节帧头 = 1056，跨公网也不会被分片。
pub const FRAGMENT_PAYLOAD: usize = 1024;

/// 一个 datagram 的字节数上限（帧头 + 净载荷）。
pub const DATAGRAM_SIZE: usize = FRAME_HEADER_LEN + FRAGMENT_PAYLOAD;

/// QUIC 侧的错误。
#[derive(Debug, thiserror::Error)]
pub enum QuicError {
    #[error("QUIC 底层 IO 失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("QUIC 配置无效: {0}")]
    Config(String),
    #[error("QUIC 连接失败: {0}")]
    Connect(String),
    #[error("QUIC 流操作失败: {0}")]
    Stream(String),
    #[error("datagram 发送失败: {0}")]
    Datagram(String),
}

/// 拥塞控制算法：Cubic 以丢包为拥塞信号，而本端自己做码率控制并用 FEC 兜丢包，链路丢 1% 不代表可用带宽掉了多少；BBR 按「带宽 × 最小 RTT」估计、把丢包当噪声，在跨地域/移动网络更稳。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Congestion {
    /// 传统 Cubic：丢包即拥塞，长肥链路上激进、随机丢包时过于保守。
    #[default]
    Cubic,
    /// BBR：按瓶颈带宽与最小 RTT 估计，抗随机丢包。
    Bbr,
    /// NewReno：最保守的对照实现，只在排查异常时用。
    Reno,
}

impl Congestion {
    /// 解析命令行取值；未知值返回 None（由调用方报错，避免库层 panic）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "cubic" | "c" => Some(Self::Cubic),
            "bbr" | "b" => Some(Self::Bbr),
            "reno" | "newreno" | "r" => Some(Self::Reno),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cubic => "cubic",
            Self::Bbr => "bbr",
            Self::Reno => "reno",
        }
    }
}

/// 两端共用的传输参数；keep_alive_interval 不只是保活：NAT 映射默认几十秒过期，5 秒一次的空闲包让长连接在无媒体流量时也不被中间设备回收。
fn transport_config(cc: Congestion) -> Arc<quinn::TransportConfig> {
    let mut tc = quinn::TransportConfig::default();
    tc.keep_alive_interval(Some(Duration::from_secs(5)));
    tc.max_idle_timeout(Some(
        Duration::from_secs(30)
            .try_into()
            .expect("30 秒一定在 QUIC 空闲超时允许范围内"),
    ));
    // 视频是突发流量：给 datagram 留适度缓冲（512 KiB），避免弱网下队列积压出数百毫秒旧包。
    tc.datagram_send_buffer_size(512 * 1024);
    // 接收侧按「最坏的一段空窗」算而不是平均码率：启动时解码器初始化（4K 硬解几百毫秒）与单帧解码期间都没人 read_datagram，20 Mbps 下 8 MB ≈ 3.2 秒，足够覆盖启动空窗与一次卡顿。
    tc.datagram_receive_buffer_size(Some(8 * 1024 * 1024));
    // 拥塞控制算法要在这里定，不能等到连接建立：quinn 在建连接时就把工厂取走了。
    let factory: Arc<dyn quinn::congestion::ControllerFactory + Send + Sync> = match cc {
        Congestion::Cubic => Arc::new(quinn::congestion::CubicConfig::default()),
        Congestion::Bbr => Arc::new(quinn::congestion::BbrConfig::default()),
        Congestion::Reno => Arc::new(quinn::congestion::NewRenoConfig::default()),
    };
    tc.congestion_controller_factory(factory);
    Arc::new(tc)
}

/// 建被控端监听端点：绑定 UDP 端口，用给定的自签身份做 TLS 1.3 握手。
pub fn server_endpoint(
    addr: SocketAddr,
    identity: &TlsIdentity,
) -> Result<quinn::Endpoint, QuicError> {
    server_endpoint_with(addr, identity, Congestion::default())
}

/// 与 server_endpoint 相同，但指定拥塞控制算法。
pub fn server_endpoint_with(
    addr: SocketAddr,
    identity: &TlsIdentity,
    cc: Congestion,
) -> Result<quinn::Endpoint, QuicError> {
    let rustls_cfg =
        server_config_alpn(identity, &[ALPN]).map_err(|e| QuicError::Config(e.to_string()))?;
    let crypto =
        QuicServerConfig::try_from(rustls_cfg).map_err(|e| QuicError::Config(e.to_string()))?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(transport_config(cc));
    Ok(quinn::Endpoint::server(cfg, addr)?)
}

/// 控制端 UDP 套接字的目标接收缓冲：Windows 默认 SO_RCVBUF 只有 64 KB，4K 首帧分片在解码器初始化空窗内到达时内核就已经丢包（丢一片 = 丢一帧），故显式要 4 MB（实际值由系统收敛，日志里打出来核对）。
pub const CLIENT_SOCKET_RCVBUF: usize = 4 * 1024 * 1024;

/// 建控制端 UDP 套接字：绑随机端口、非阻塞、显式放大接收缓冲；单独抽出来让「新建端点」与「换网 rebind」共用同一套缓冲参数，否则迁移后又会退回系统默认的 64 KB。
fn client_udp_socket(rcvbuf: usize) -> std::io::Result<std::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // 请求值可能被系统截断（Windows 会按自己的上限收敛），不要在这里断言。
    socket.set_recv_buffer_size(rcvbuf)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from(([0, 0, 0, 0], 0)).into())?;
    Ok(socket.into())
}

/// 建控制端端点：随机本地 UDP 端口，接收缓冲按 CLIENT_SOCKET_RCVBUF 放大。
pub fn client_endpoint() -> Result<quinn::Endpoint, QuicError> {
    let socket = client_udp_socket(CLIENT_SOCKET_RCVBUF)?;
    // 读回真实值：不同 Windows 版本对 SO_RCVBUF 的上限不一样，
    // 出现「改了没用」的怀疑时这条日志就是第一手证据。
    let actual = socket2::SockRef::from(&socket)
        .recv_buffer_size()
        .unwrap_or(0);
    tracing::info!(
        event = "client_rcvbuf",
        wanted = CLIENT_SOCKET_RCVBUF,
        actual,
        "控制端 UDP 接收缓冲已放大"
    );
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(QuicError::Io)
}

/// 在已经绑好的 UDP 套接字上建服务端端点：打洞场景必须用这个——端口一变 NAT 映射就对不上，洞立刻失效。
pub fn server_endpoint_on(
    socket: std::net::UdpSocket,
    identity: &TlsIdentity,
) -> Result<quinn::Endpoint, QuicError> {
    server_endpoint_on_with(socket, identity, Congestion::default())
}

/// 打洞场景 + 指定拥塞控制算法。
pub fn server_endpoint_on_with(
    socket: std::net::UdpSocket,
    identity: &TlsIdentity,
    cc: Congestion,
) -> Result<quinn::Endpoint, QuicError> {
    let rustls_cfg =
        server_config_alpn(identity, &[ALPN]).map_err(|e| QuicError::Config(e.to_string()))?;
    let crypto =
        QuicServerConfig::try_from(rustls_cfg).map_err(|e| QuicError::Config(e.to_string()))?;
    let mut cfg = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    cfg.transport_config(transport_config(cc));
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        Some(cfg),
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(QuicError::Io)
}

/// 在**已经绑好的** UDP 套接字上建客户端端点（打洞用）。
pub fn client_endpoint_on(socket: std::net::UdpSocket) -> Result<quinn::Endpoint, QuicError> {
    quinn::Endpoint::new(
        quinn::EndpointConfig::default(),
        None,
        socket,
        Arc::new(quinn::TokioRuntime),
    )
    .map_err(QuicError::Io)
}

/// 控制端配置 + 指纹记录器（与 TCP 上的 TOFU 语义一致）。
pub fn client_config(
    expected: Option<[u8; 32]>,
) -> Result<(quinn::ClientConfig, PinRecorder), QuicError> {
    client_config_with(expected, Congestion::default())
}

/// 控制端配置 + 指定拥塞控制算法。
pub fn client_config_with(
    expected: Option<[u8; 32]>,
    cc: Congestion,
) -> Result<(quinn::ClientConfig, PinRecorder), QuicError> {
    let (rustls_cfg, recorder) =
        client_config_alpn(expected, &[ALPN]).map_err(|e| QuicError::Config(e.to_string()))?;
    let crypto =
        QuicClientConfig::try_from(rustls_cfg).map_err(|e| QuicError::Config(e.to_string()))?;
    let mut cfg = quinn::ClientConfig::new(Arc::new(crypto));
    cfg.transport_config(transport_config(cc));
    Ok((cfg, recorder))
}

/// 连接被控端。server_name 只用于 SNI，真正的身份校验靠指纹。
pub async fn connect(
    endpoint: &quinn::Endpoint,
    cfg: &quinn::ClientConfig,
    addr: SocketAddr,
    server_name: &str,
) -> Result<quinn::Connection, QuicError> {
    endpoint
        .connect_with(cfg.clone(), addr, server_name)
        .map_err(|e| QuicError::Connect(e.to_string()))?
        .await
        .map_err(|e| QuicError::Connect(e.to_string()))
}

/// QUIC 双向流到 tokio 异步流的适配器：`Connection::from_stream` 可把 QUIC 流当成任何可靠字节流使用，消息编解码与分片逻辑不用改。
pub struct QuicStream {
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl AsyncRead for QuicStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // 全限定调用：quinn 同时有同名固有方法（返回它自己的错误类型），
        // 直接写 self.recv.poll_read 会解析到固有方法而类型不匹配。
        AsyncRead::poll_read(Pin::new(&mut self.recv), cx, buf)
    }
}

impl AsyncWrite for QuicStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        AsyncWrite::poll_write(Pin::new(&mut self.send), cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.send), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        // shutdown 只是告诉对端「我这边不再写了」，读方向仍然可用。
        AsyncWrite::poll_shutdown(Pin::new(&mut self.send), cx)
    }
}

fn wrap(send: quinn::SendStream, recv: quinn::RecvStream) -> Connection<BoxedStream> {
    Connection::from_stream(Box::new(QuicStream { send, recv }) as BoxedStream)
}

/// 控制端开一条控制流（握手、鉴权、输入、统计、剪贴板都走它）。
pub async fn open_control(conn: &quinn::Connection) -> Result<Connection<BoxedStream>, QuicError> {
    let (send, recv) = conn
        .open_bi()
        .await
        .map_err(|e| QuicError::Stream(e.to_string()))?;
    Ok(wrap(send, recv))
}

/// 被控端接受控制端开来的控制流。
pub async fn accept_control(
    conn: &quinn::Connection,
) -> Result<Connection<BoxedStream>, QuicError> {
    let (send, recv) = conn
        .accept_bi()
        .await
        .map_err(|e| QuicError::Stream(e.to_string()))?;
    Ok(wrap(send, recv))
}

/// 把一帧切成 datagram 发出去，返回实际发出的分片数（含校验片）；任一分片发送失败即返回错误，调用方应丢掉整帧（残帧到对端只是白占内存，等下一次关键帧更划算）。
/// fec_group 是「每多少片补一个校验片」：0 关闭，否则 >= 2，开销 1/fec_group；强度由控制端按自己数到的丢包率下发，只有接收侧知道链路真实丢包。
pub fn send_video_frame(
    conn: &quinn::Connection,
    frame_id: u32,
    capture_ts_us: u64,
    meta: FrameMeta,
    payload: &[u8],
    fec_group: u8,
) -> Result<usize, QuicError> {
    let packets = build_datagrams(frame_id, capture_ts_us, meta, payload, fec_group)?;
    for packet in &packets {
        conn.send_datagram(Bytes::from(packet.clone()))
            .map_err(|e| QuicError::Datagram(e.to_string()))?;
    }
    Ok(packets.len())
}

/// 边发边整形：每个 datagram 发之前按 `pacer` 的额度等一会儿；一帧切成几十片连着发就是一次微突发，把等待摊在包之间才不会在几毫秒里灌满网卡队列。
pub async fn send_video_frame_paced(
    conn: &quinn::Connection,
    frame_id: u32,
    capture_ts_us: u64,
    meta: FrameMeta,
    payload: &[u8],
    fec_group: u8,
    pacer: &mut Pacer,
) -> Result<usize, QuicError> {
    let packets = build_datagrams(frame_id, capture_ts_us, meta, payload, fec_group)?;
    for packet in &packets {
        let wait = pacer.reserve(packet.len(), std::time::Instant::now());
        if wait >= Duration::from_millis(1) {
            tokio::time::sleep(wait).await;
        }
        conn.send_datagram(Bytes::from(packet.clone()))
            .map_err(|e| QuicError::Datagram(e.to_string()))?;
    }
    Ok(packets.len())
}

/// 把一帧切成要发出去的 datagram 列表（分片 + 加权 FEC 校验片）；直发与整形发共用这套组包逻辑，两条路径只在「什么时候发」上不同，包字节必须完全一致，否则 FEC 对不上。
fn build_datagrams(
    frame_id: u32,
    capture_ts_us: u64,
    meta: FrameMeta,
    payload: &[u8],
    fec_group: u8,
) -> Result<Vec<Vec<u8>>, QuicError> {
    let frags = fragment_frame(frame_id, capture_ts_us, meta, payload, FRAGMENT_PAYLOAD)
        .map_err(|e| QuicError::Datagram(e.to_string()))?;
    let mut packets: Vec<Vec<u8>> = frags;
    // 分组按这一帧的"脆弱程度"加权：关键帧更密（丢了要等一整个 GOP），
    // 小帧按分片数收敛（分组比片数大时剩下的碎片白占带宽）。
    let group = hrafnspan_proto::weighted_fec_group(fec_group, packets.len(), meta.keyframe);
    if group >= 2 {
        let parity = hrafnspan_proto::fec_parity(&packets, group as usize)
            .map_err(|e| QuicError::Datagram(e.to_string()))?;
        packets.extend(parity);
    }
    Ok(packets)
}

/// 收一个 datagram。载荷原样返回，重组由调用方用 proto 的 Reassembler 完成。
pub async fn recv_datagram(conn: &quinn::Connection) -> Result<Vec<u8>, QuicError> {
    conn.read_datagram()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| QuicError::Datagram(e.to_string()))
}

/// 对端声明的 datagram 上限；None 表示对端不支持 datagram。
pub fn max_datagram_size(conn: &quinn::Connection) -> Option<usize> {
    conn.max_datagram_size()
}

/// 把控制端的 QUIC 端点迁移到一个新的本地 UDP 套接字上（RFC 9000 §9）：旧套接字的路由已失效但连接还没死，换源地址可省掉一次完整重握手 + 重建编码器。
/// 必须新绑一个端口而不是复用旧套接字：旧端口绑在已不存在的路由上，内核会继续按旧路由发包；新套接字由内核按当前路由表重新选出口。
/// 迁移是否真的成功不在这里判断：调用方要确认迁移后还能收到包，收不到就必须回退到完整重连（打洞过的 P2P 路径尤其可能失败——对端 NAT 里放行的是旧端口）。
pub fn rebind_client_endpoint(endpoint: &quinn::Endpoint) -> Result<(), QuicError> {
    // 与建端点走同一套缓冲参数：换网后的新套接字同样要扛得住启动/卡顿空窗。
    let socket = client_udp_socket(CLIENT_SOCKET_RCVBUF)?;
    endpoint.rebind(socket)?;
    Ok(())
}

/// 当前端点绑定的本地地址（迁移前后各取一次，日志里能看出换了哪个端口）。
pub fn endpoint_local_addr(endpoint: &quinn::Endpoint) -> Option<SocketAddr> {
    endpoint.local_addr().ok()
}
/// 组包逻辑的单测：分片数、加权 FEC、以及"整形与直发用的包完全一致"。
#[cfg(test)]
mod datagram_tests {
    use super::*;

    fn meta(keyframe: bool) -> FrameMeta {
        FrameMeta::new(320, 240, hrafnspan_proto::CodecId::H264AnnexB, keyframe)
    }

    /// 不跑任何流量，只验证建出来的套接字确实要到了更大的接收缓冲；允许系统按自己的上限收敛，但必须明显大于默认的 64 KB。
    #[test]
    fn client_socket_requests_large_receive_buffer() {
        let socket = client_udp_socket(CLIENT_SOCKET_RCVBUF).expect("绑本地 UDP 套接字");
        let actual = socket2::SockRef::from(&socket)
            .recv_buffer_size()
            .expect("读回接收缓冲");
        // --nocapture 时把真实值打出来，写文档时直接引用。
        println!("请求 {CLIENT_SOCKET_RCVBUF} 字节，系统实际给出 {actual} 字节");
        assert!(
            actual > 64 * 1024,
            "接收缓冲只有 {actual} 字节，没超过系统默认的 64 KB"
        );
        assert_ne!(socket.local_addr().expect("本地地址").port(), 0);
    }

    #[test]
    fn build_datagrams_matches_direct_send_shape() {
        // 3 片 × 1024 字节 → 4 片；关键帧 + fec_group=4 → 再加 1 个校验片。
        let payload = vec![7u8; FRAGMENT_PAYLOAD * 3];
        let packets = build_datagrams(1, 1000, meta(true), &payload, 4).expect("组包");
        assert_eq!(packets.len(), 4, "3 个分片 + 1 个加权校验片");
        let plain = build_datagrams(1, 1000, meta(false), &payload, 0).expect("组包");
        assert_eq!(plain.len(), 3, "关闭 FEC 时只有分片");
    }
}
