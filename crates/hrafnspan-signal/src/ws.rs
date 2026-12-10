//! 设备长连接：账号模式下来自服务端的即时通知（文本 JSON，有 ready / session / pong / synced / addr_ack / error 六种）。
//! 用自己的线程而不是 async：信令是低频控制面（心跳 25 秒一次），500 ms 超时的读循环足够同时收事件与发 ping，退出逻辑也简单。

use std::sync::mpsc;
use std::time::Duration;

use tungstenite::client::IntoClientRequest;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use crate::SignalError;

/// 读循环每轮的超时。决定「多久看一次待发命令」，也决定退出延迟。
const READ_TIMEOUT: Duration = Duration::from_millis(500);

/// 服务端 → 客户端的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsEvent {
    /// 握手后的第一条：pending 大于 0 时应当发 sync 拉取离线积压。
    Ready { device_id: String, pending: u32 },
    /// 会话事件；载荷本身不带内容，需另走 HTTP 取。
    Session {
        session_id: String,
        event: String,
        peer_device_id: String,
        deadline: i64,
    },
    /// 心跳回显。rtt 由调用方用本地时间与 ts 相减得到。
    Pong { ts: i64, server_ts: i64 },
    /// 一次 sync 结束。
    Synced { delivered: u32, pending: u32 },
    /// 地址上报被服务端接受；只带条数，不回显地址（地址不落日志）。
    AddrAck { count: u32 },
    /// 我们的消息格式不对（连接不会被关闭）。
    ServerError { code: String, message: String },
    /// 无法解析的帧（多半是服务端加了新类型）。原样带出来，不丢弃。
    Unknown(String),
    /// 连接已关闭（服务端 1001、网络中断或本地 close）。
    Closed,
}

enum Command {
    Send(String),
    Close,
}

/// 一台设备的长连接句柄。Drop 会通知读线程退出。
pub struct DeviceSocket {
    cmd_tx: mpsc::Sender<Command>,
    evt_rx: mpsc::Receiver<WsEvent>,
    handle: Option<std::thread::JoinHandle<()>>,
    device_id: String,
}

impl std::fmt::Debug for DeviceSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("DeviceSocket")
            .field("device_id", &self.device_id)
            .finish()
    }
}

impl DeviceSocket {
    /// 连上 /api/devices/{id}/ws。base 与客户端一致（http 或 https）。
    pub(crate) fn connect(base: &str, cookie: &str, device_id: &str) -> Result<Self, SignalError> {
        let url = ws_url(base, device_id)?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|e| SignalError::Transport(format!("构造 WebSocket 请求失败: {e}")))?;
        let cookie_value = format!("orm_session={cookie}");
        let cookie_header = cookie_value
            .parse()
            .map_err(|e| SignalError::Transport(format!("Cookie 头不合法: {e}")))?;
        request.headers_mut().insert("cookie", cookie_header);

        let (ws, _resp) = tungstenite::client::connect(request)
            .map_err(|e| SignalError::Transport(format!("无法连接设备长连接: {e}")))?;
        tracing::info!(event = "signal_ws_open", device = %device_id, "设备长连接已建立");
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (evt_tx, evt_rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("hrafnspan-signal-ws".to_string())
            .spawn(move || run_socket(ws, cmd_rx, evt_tx))
            .map_err(|e| SignalError::Transport(format!("启动长连接线程失败: {e}")))?;
        Ok(Self {
            cmd_tx,
            evt_rx,
            handle: Some(handle),
            device_id: device_id.to_string(),
        })
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// 等下一个事件。超过 timeout 返回 None；连接已关闭返回 Some(Closed) 一次，之后都是 None。
    pub fn next_event(&self, timeout: Duration) -> Option<WsEvent> {
        match self.evt_rx.recv_timeout(timeout) {
            Ok(event) => Some(event),
            Err(mpsc::RecvTimeoutError::Timeout) => None,
            Err(mpsc::RecvTimeoutError::Disconnected) => Some(WsEvent::Closed),
        }
    }

    /// 拉取离线积压。
    pub fn sync(&self) -> Result<(), SignalError> {
        self.send_json("{\"type\":\"sync\"}")
    }

    /// 静态心跳帧：不带动态时间戳，可命中服务端 WebSocket 自动应答以减少计费唤醒。
    pub fn ping_keepalive(&self) -> Result<(), SignalError> {
        self.send_json("{\"type\":\"ping\"}")
    }

    /// 心跳。建议每 25 秒一次（服务端 90 秒收不到任何消息会标记离线）。
    pub fn ping(&self, ts_ms: i64) -> Result<(), SignalError> {
        self.send_json(&format!("{{\"type\":\"ping\",\"ts\":{ts_ms}}}"))
    }

    /// 上报本机可直连地址。服务端只收非回环/非未指定的 ip:port，最多 8 条，
    /// 并被规范化为 endpoints；addr 取首条。重复上报覆盖旧值（换网卡/端口后重连即重报）。
    pub fn report_addr(&self, addr: &str, endpoints: &[String]) -> Result<(), SignalError> {
        self.send_json(&addr_frame(addr, endpoints))
    }

    fn send_json(&self, text: &str) -> Result<(), SignalError> {
        self.cmd_tx
            .send(Command::Send(text.to_string()))
            .map_err(|_| SignalError::Transport("长连接线程已结束".to_string()))
    }

    /// 主动关闭（发送 WebSocket close 帧）。
    pub fn close(&self) -> Result<(), SignalError> {
        self.cmd_tx
            .send(Command::Close)
            .map_err(|_| SignalError::Transport("长连接线程已结束".to_string()))
    }
}

impl Drop for DeviceSocket {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(Command::Close);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// 地址上报帧。地址字段只出现在协议负载里，不进日志。
fn addr_frame(addr: &str, endpoints: &[String]) -> String {
    serde_json::json!({
        "type": "addr",
        "addr": addr,
        "endpoints": endpoints,
    })
    .to_string()
}

/// 把 http(s) 基准地址换成 ws(s)，并拼上设备路径。
fn ws_url(base: &str, device_id: &str) -> Result<String, SignalError> {
    let base = base.trim_end_matches("/");
    let (scheme, rest) = if let Some(rest) = base.strip_prefix("https://") {
        ("wss", rest)
    } else if let Some(rest) = base.strip_prefix("http://") {
        ("ws", rest)
    } else if let Some(rest) = base.strip_prefix("wss://") {
        ("wss", rest)
    } else if let Some(rest) = base.strip_prefix("ws://") {
        ("ws", rest)
    } else {
        return Err(SignalError::Transport(format!(
            "信令地址必须带 http/https 前缀: {base}"
        )));
    };
    Ok(format!("{scheme}://{rest}/api/devices/{device_id}/ws"))
}
fn tcp_of(stream: &MaybeTlsStream<std::net::TcpStream>) -> Option<&std::net::TcpStream> {
    match stream {
        MaybeTlsStream::Plain(s) => Some(s),
        MaybeTlsStream::Rustls(s) => Some(&s.sock),
        _ => None,
    }
}

/// 读线程：一边收事件，一边把调用方排队的命令发出去。
fn run_socket(
    mut ws: WebSocket<MaybeTlsStream<std::net::TcpStream>>,
    cmd_rx: mpsc::Receiver<Command>,
    evt_tx: mpsc::Sender<WsEvent>,
) {
    if let Some(tcp) = tcp_of(ws.get_ref()) {
        // 有了读超时，这个循环才能定期回头看有没有要发的命令。
        let _ = tcp.set_read_timeout(Some(READ_TIMEOUT));
    }
    loop {
        match ws.read() {
            Ok(Message::Text(text)) => {
                let _ = evt_tx.send(parse_event(text.as_str()));
                let _ = ws.flush();
            }
            Ok(Message::Binary(_)) => {}
            Ok(Message::Ping(payload)) => {
                let _ = ws.send(Message::Pong(payload));
            }
            Ok(Message::Pong(_)) | Ok(Message::Frame(_)) => {}
            Ok(Message::Close(_)) => {
                let _ = evt_tx.send(WsEvent::Closed);
                break;
            }
            Err(tungstenite::Error::Io(err))
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(tungstenite::Error::ConnectionClosed) | Err(tungstenite::Error::AlreadyClosed) => {
                let _ = evt_tx.send(WsEvent::Closed);
                break;
            }
            Err(err) => {
                let _ = evt_tx.send(WsEvent::Unknown(format!("长连接错误: {err}")));
                let _ = evt_tx.send(WsEvent::Closed);
                break;
            }
        }
        let mut closing = false;
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                Command::Send(text) => {
                    if let Err(err) = ws.send(Message::Text(text)) {
                        let _ = evt_tx.send(WsEvent::Unknown(format!("发送失败: {err}")));
                        closing = true;
                        break;
                    }
                }
                Command::Close => {
                    let _ = ws.close(None);
                    let _ = ws.flush();
                    closing = true;
                    break;
                }
            }
        }
        if closing {
            let _ = evt_tx.send(WsEvent::Closed);
            break;
        }
    }
}

/// 把一帧文本解成事件。不认识的类型原样带出，方便服务端加字段时不至于被吞。
pub fn parse_event(text: &str) -> WsEvent {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return WsEvent::Unknown(text.to_string());
    };
    let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let text_of = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let num_of = |key: &str| value.get(key).and_then(|v| v.as_i64()).unwrap_or(0);
    let count_of = |key: &str| {
        value
            .get(key)
            .and_then(|v| v.as_u64())
            .unwrap_or(0)
            .min(u32::MAX as u64) as u32
    };
    match kind {
        "ready" => WsEvent::Ready {
            device_id: text_of("deviceId"),
            pending: count_of("pending"),
        },
        "session" => WsEvent::Session {
            session_id: text_of("sessionId"),
            event: text_of("event"),
            peer_device_id: text_of("peerDeviceId"),
            deadline: num_of("deadline"),
        },
        "pong" => WsEvent::Pong {
            ts: num_of("ts"),
            server_ts: num_of("serverTs"),
        },
        "synced" => WsEvent::Synced {
            delivered: count_of("delivered"),
            pending: count_of("pending"),
        },
        "addr_ack" => WsEvent::AddrAck {
            count: value
                .get("endpoints")
                .and_then(|v| v.as_array())
                .map(|items| items.len())
                .unwrap_or(0)
                .min(u32::MAX as usize) as u32,
        },
        "error" => WsEvent::ServerError {
            code: text_of("code"),
            message: text_of("message"),
        },
        _ => WsEvent::Unknown(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_documented_frame() {
        assert_eq!(
            parse_event("{\"type\":\"ready\",\"deviceId\":\"d1\",\"ts\":1,\"pending\":2}"),
            WsEvent::Ready {
                device_id: "d1".to_string(),
                pending: 2
            }
        );
        assert_eq!(
            parse_event(
                "{\"type\":\"session\",\"sessionId\":\"s1\",\"event\":\"created\",\"peerDeviceId\":\"d2\",\"deadline\":99,\"ts\":1}"
            ),
            WsEvent::Session {
                session_id: "s1".to_string(),
                event: "created".to_string(),
                peer_device_id: "d2".to_string(),
                deadline: 99,
            }
        );
        assert_eq!(
            parse_event("{\"type\":\"pong\",\"ts\":10,\"serverTs\":12}"),
            WsEvent::Pong {
                ts: 10,
                server_ts: 12
            }
        );
        assert_eq!(
            parse_event("{\"type\":\"pong\"}"),
            WsEvent::Pong {
                ts: 0,
                server_ts: 0
            }
        );
        assert_eq!(
            parse_event("{\"type\":\"synced\",\"delivered\":1,\"pending\":0}"),
            WsEvent::Synced {
                delivered: 1,
                pending: 0
            }
        );
        assert_eq!(
            parse_event("{\"type\":\"error\",\"code\":\"invalid_message\",\"message\":\"bad\"}"),
            WsEvent::ServerError {
                code: "invalid_message".to_string(),
                message: "bad".to_string()
            }
        );
        assert_eq!(
            parse_event(
                "{\"type\":\"addr_ack\",\"addr\":\"192.168.1.20:9500\",\"endpoints\":[\"192.168.1.20:9500\"],\"ts\":1}"
            ),
            WsEvent::AddrAck { count: 1 }
        );
    }

    #[test]
    fn addr_frame_has_protocol_shape_and_no_secret() {
        let frame = addr_frame(
            "192.168.1.20:9500",
            &["192.168.1.20:9500".to_string(), "10.0.0.5:9500".to_string()],
        );
        let value: serde_json::Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(value["type"], "addr");
        assert_eq!(value["addr"], "192.168.1.20:9500");
        assert_eq!(value["endpoints"].as_array().unwrap().len(), 2);
        assert!(!frame.contains("cookie") && !frame.contains("orm_session"));
    }

    #[test]
    fn unknown_and_garbage_frames_are_kept() {
        assert_eq!(
            parse_event("{\"type\":\"future\",\"x\":1}"),
            WsEvent::Unknown("{\"type\":\"future\",\"x\":1}".to_string())
        );
        assert_eq!(
            parse_event("not json"),
            WsEvent::Unknown("not json".to_string())
        );
    }

    #[test]
    fn ws_url_follows_scheme() {
        assert_eq!(
            ws_url("http://127.0.0.1:8799", "d1").unwrap(),
            "ws://127.0.0.1:8799/api/devices/d1/ws"
        );
        assert_eq!(
            ws_url("https://example.com/", "d2").unwrap(),
            "wss://example.com/api/devices/d2/ws"
        );
        assert!(ws_url("example.com", "d1").is_err());
    }
}
