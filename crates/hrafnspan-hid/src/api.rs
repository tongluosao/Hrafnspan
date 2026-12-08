//! VIIPER 控制 API 客户端（手写，不引第三方 HTTP/JSON 框架）。
//!
//! 传输层两种：Windows 命名管道（默认，不产生 TCP 端口）与上游 TCP 回环（未打补丁的 viiper.exe，也用于单测假服务器）。
//!
//! 协议（依据 VIIPER 0.9.0 源码 `internal/server/api/server.go`）：
//! - 一请求一连接：客户端写 `path [空格 payload] \0`，服务端回**一行** JSON 后断开；
//! - path 会被服务端 lower-case 并在第一个空白处切开，故不能含空格、NUL 或怪异字符；
//! - 成功响应可以是空行（bus/remove）或 JSON（bus/create、bus/add）；
//! - 失败响应是 RFC7807：`{"status":409,"title":"Conflict","detail":"..."}`；
//! - 设备流：`bus/{busId}/{deviceId}` 后**不加 NUL 直接长连**，此后双向传 HID 报文。
//!
//! 手写而非 ureq/reqwest：本机回环上的定长小协议，多一个依赖就多一份供应链与体积。

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use serde::Deserialize;

use crate::HidError;

/// 响应上限：VIIPER 的响应都是几十字节的 JSON，64 KiB 已经宽松到不合理。
/// 设上限是为了让"连到了别的服务"这种事故不要变成内存耗尽。
pub const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// `bus/{id}/add` 的响应超时（**不是**连接超时）。
///
/// 开着 auto-attach 时这条响应要等整次「驱动挂载」：VIIPER 走 native IOCTL 让 usbip-win2 的
/// UDE 驱动 IMPORT 其 USBIP 端口，Windows 再枚举设备，首次挂载约 2 秒。用 `connect_timeout`
/// （默认 3 秒）当读超时会在这之后报超时，调用方误以为失败并回退 SendInput，而系统里已经有
/// 一个幽灵 HID 设备。所以单独给一个宽到不会误判的上限，只在真正卡死时命中。
pub const ATTACH_TIMEOUT: Duration = Duration::from_secs(15);
/// 请求上限（path + payload）。
pub const MAX_REQUEST_BYTES: usize = 4 * 1024;

/// `ping` 的响应。
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
pub struct PingReply {
    pub server: String,
    pub version: String,
}

/// `bus/create` 的响应。
#[derive(Clone, Debug, Deserialize)]
struct BusCreateReply {
    #[serde(rename = "busId")]
    bus_id: u32,
}

/// `bus/{id}/add` 的响应。字段名与 Go 的 `viiperclient.Device` 一致。
#[derive(Clone, Debug, Deserialize)]
pub struct AddedDevice {
    #[serde(rename = "busId")]
    pub bus_id: u32,
    /// 注意：VIIPER 返回的 devId 是**字符串**（`Device.DevID string`）。
    #[serde(rename = "devId")]
    pub dev_id: String,
    #[serde(default)]
    pub vid: String,
    #[serde(default)]
    pub pid: String,
    #[serde(rename = "type", default)]
    pub kind: String,
}

/// RFC7807 错误体。
#[derive(Clone, Debug, Deserialize)]
struct ProblemDetails {
    status: u16,
    #[serde(default)]
    title: String,
    #[serde(default)]
    detail: String,
}

/// API 的传输通道。
#[derive(Clone, Debug)]
enum Endpoint {
    /// 上游 VIIPER 的 TCP API（未打补丁的 exe、以及单测里的假服务器）。
    Tcp(SocketAddr),
    /// Windows 命名管道：我们自己 fork 的默认通道。
    Pipe(String),
}

/// 一条已建立的 API 连接：可能是一条控制命令（一问一答），
/// 也可能是 bus/{id}/{dev} 的设备流（长连接，双向传 HID 报文）。
pub enum ApiStream {
    Tcp(TcpStream),
    Pipe(crate::pipe::PipeStream),
}

impl std::fmt::Debug for ApiStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(s) => write!(f, "ApiStream::Tcp({s:?})"),
            Self::Pipe(s) => write!(f, "ApiStream::Pipe({s:?})"),
        }
    }
}

impl Read for ApiStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Pipe(s) => s.read(buf),
        }
    }
}

impl Write for ApiStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Pipe(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            Self::Pipe(s) => s.flush(),
        }
    }
}

impl ApiStream {
    /// "pipe" / "tcp"，只用于日志。
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Tcp(_) => "tcp",
            Self::Pipe(_) => "pipe",
        }
    }

    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(timeout),
            Self::Pipe(s) => {
                s.set_read_timeout(timeout);
                Ok(())
            }
        }
    }

    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(timeout),
            Self::Pipe(s) => {
                s.set_write_timeout(timeout);
                Ok(())
            }
        }
    }

    /// 管道没有 TCP_NODELAY；对管道是空操作，让上层代码对两种传输保持一致。
    pub fn set_nodelay(&mut self, on: bool) -> std::io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_nodelay(on),
            Self::Pipe(_) => Ok(()),
        }
    }
}

/// 一个 VIIPER API 客户端（通道 + 超时）。
#[derive(Clone, Debug)]
pub struct ViiperApi {
    endpoint: Endpoint,
    timeout: Duration,
}

impl ViiperApi {
    /// 连到 TCP 回环 API（上游行为）。
    pub fn new(addr: SocketAddr, timeout: Duration) -> Self {
        Self {
            endpoint: Endpoint::Tcp(addr),
            timeout,
        }
    }

    /// 连到命名管道 API。name 可以带 \.pipe 前缀，也可以是裸名字。
    pub fn new_pipe(name: impl AsRef<str>, timeout: Duration) -> Self {
        Self {
            endpoint: Endpoint::Pipe(crate::pipe::normalize_name(name.as_ref())),
            timeout,
        }
    }

    pub fn is_pipe(&self) -> bool {
        matches!(self.endpoint, Endpoint::Pipe(_))
    }

    /// 人类可读的通道标识（日志/状态栏用）。
    pub fn label(&self) -> String {
        match &self.endpoint {
            Endpoint::Tcp(addr) => format!("tcp:{addr}"),
            Endpoint::Pipe(name) => format!("pipe:{name}"),
        }
    }

    /// TCP 通道的地址；管道通道返回 None。
    pub fn addr(&self) -> Option<SocketAddr> {
        match self.endpoint {
            Endpoint::Tcp(addr) => Some(addr),
            Endpoint::Pipe(_) => None,
        }
    }

    /// 建立一个短连接（每次请求一条连接，符合 VIIPER 的模型）。
    fn connect(&self) -> Result<ApiStream, HidError> {
        match &self.endpoint {
            Endpoint::Tcp(addr) => {
                let stream = TcpStream::connect_timeout(addr, self.timeout)
                    .map_err(|e| HidError::Connect(format!("{addr}（{e}）")))?;
                stream
                    .set_read_timeout(Some(self.timeout))
                    .map_err(|e| HidError::Connect(format!("设置读超时失败：{e}")))?;
                stream
                    .set_write_timeout(Some(self.timeout))
                    .map_err(|e| HidError::Connect(format!("设置写超时失败：{e}")))?;
                Ok(ApiStream::Tcp(stream))
            }
            Endpoint::Pipe(name) => {
                // PipeStream::connect 自己会按 timeout 轮询：刚 spawn 的服务端可能
                // 还没把管道建出来，这一步要能等。
                let pipe = crate::pipe::PipeStream::connect(name, self.timeout)
                    .map_err(|e| HidError::Pipe(format!("{name}（{e}）")))?;
                Ok(ApiStream::Pipe(pipe))
            }
        }
    }

    /// 发一条请求并读回一行 JSON（可能是空串）。
    pub fn request(&self, path: &str, payload: Option<&str>) -> Result<String, HidError> {
        self.request_with_timeout(path, payload, self.timeout)
    }

    /// 同 [`Self::request`]，但响应用 `response_timeout` 等：只给含外部驱动动作的命令用（目前只有 `bus/{id}/add`），
    /// 既快速发现"VIIPER 没起来"，又不把"驱动挂载慢"误判成失败。
    fn request_with_timeout(
        &self,
        path: &str,
        payload: Option<&str>,
        response_timeout: Duration,
    ) -> Result<String, HidError> {
        validate_path(path)?;
        if let Some(p) = payload {
            if p.len() > MAX_REQUEST_BYTES {
                return Err(HidError::Config(format!(
                    "请求载荷过长：{} 字节（上限 {MAX_REQUEST_BYTES}）",
                    p.len()
                )));
            }
            if p.as_bytes().contains(&0) {
                // 载荷里出现 NUL 会提前终止请求，服务端只会看到一个残缺命令；
                // 更糟的是"看起来成功了"。宁可在这里报错。
                return Err(HidError::Config("请求载荷不能包含 NUL 字节".into()));
            }
        }

        let mut request = String::with_capacity(path.len() + payload.map_or(0, |p| p.len()) + 2);
        request.push_str(path);
        if let Some(p) = payload {
            request.push(' ');
            request.push_str(p);
        }
        if request.len() > MAX_REQUEST_BYTES {
            return Err(HidError::Config(format!(
                "请求过长：{} 字节（上限 {MAX_REQUEST_BYTES}）",
                request.len()
            )));
        }

        let mut stream = self.connect()?;
        // 连上之后改等响应的时间：connect 的上限是"把管道打开"，这一步的上限是
        // "服务端把命令干完"，两者不该共用一个值。
        stream
            .set_read_timeout(Some(response_timeout))
            .map_err(|e| HidError::Io(format!("设置响应超时失败：{e}")))?;
        let mut bytes = request.into_bytes();
        bytes.push(0);
        stream
            .write_all(&bytes)
            .map_err(|e| HidError::Io(format!("写请求失败：{e}")))?;
        stream
            .flush()
            .map_err(|e| HidError::Io(format!("刷新请求失败：{e}")))?;

        read_line(&mut stream, response_timeout)
    }

    /// `ping`：用于等待服务就绪（也验证协议栈真的通了）。
    pub fn ping(&self) -> Result<PingReply, HidError> {
        let line = self.request("ping", None)?;
        if line.is_empty() {
            return Err(HidError::Protocol("ping 返回了空响应".into()));
        }
        serde_json::from_str(&line)
            .map_err(|e| HidError::Protocol(format!("ping 响应不是有效 JSON（{e}）：{line}")))
    }

    /// `bus/create`（不带 busId，让服务端分配）。
    pub fn bus_create(&self) -> Result<u32, HidError> {
        let line = self.request("bus/create", None)?;
        let reply: BusCreateReply = serde_json::from_str(&line)
            .map_err(|e| HidError::Protocol(format!("bus/create 响应缺 busId（{e}）：{line}")))?;
        Ok(reply.bus_id)
    }

    /// `bus/remove <id>`。
    pub fn bus_remove(&self, bus_id: u32) -> Result<(), HidError> {
        let payload = bus_id.to_string();
        self.request("bus/remove", Some(&payload))?;
        Ok(())
    }

    /// `bus/{id}/add {"type":"keyboard"}`；含一次**外部驱动动作**（auto-attach → usbip-win2 IMPORT + Windows 枚举），
    /// 约 2 秒级，所以用 [`ATTACH_TIMEOUT`] 而不是 `connect_timeout` 等响应。
    pub fn bus_add(&self, bus_id: u32, kind: &str) -> Result<AddedDevice, HidError> {
        let path = format!("bus/{bus_id}/add");
        let payload = format!(r#"{{"type":"{kind}"}}"#);
        let line =
            self.request_with_timeout(&path, Some(&payload), self.timeout.max(ATTACH_TIMEOUT))?;
        let dev: AddedDevice = serde_json::from_str(&line).map_err(|e| {
            HidError::Protocol(format!("bus/{bus_id}/add 响应无法解析（{e}）：{line}"))
        })?;
        Ok(dev)
    }

    /// `bus/{id}/remove <devId>`。
    pub fn bus_remove_device(&self, bus_id: u32, dev_id: &str) -> Result<(), HidError> {
        let dev = numeric_component("devId", dev_id)?;
        let path = format!("bus/{bus_id}/remove");
        self.request(&path, Some(&dev.to_string()))?;
        Ok(())
    }

    /// 打开设备流（**长连接**）：正常时几十秒没有输入是常态，继承 3 秒读超时会把静默当成设备挂了，
    /// 所以只保留写超时（写阻塞说明对端不读了，那是真故障）。
    pub fn open_device_stream(&self, bus_id: u32, dev_id: &str) -> Result<ApiStream, HidError> {
        let dev = numeric_component("devId", dev_id)?;
        let path = format!("bus/{bus_id}/{dev}");
        validate_path(&path)?;
        let mut stream = self.connect()?;
        let mut bytes = path.into_bytes();
        bytes.push(0);
        stream
            .write_all(&bytes)
            .map_err(|e| HidError::Io(format!("打开设备流失败：{e}")))?;
        stream
            .flush()
            .map_err(|e| HidError::Io(format!("刷新设备流失败：{e}")))?;
        // 长连接：清掉读超时，写保留 2 秒上限（写不出去就是真故障）。
        stream
            .set_read_timeout(None)
            .map_err(|e| HidError::Io(format!("清除读超时失败：{e}")))?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| HidError::Io(format!("设置写超时失败：{e}")))?;
        stream
            .set_nodelay(true)
            .map_err(|e| HidError::Io(format!("设置 TCP_NODELAY 失败：{e}")))?;
        Ok(stream)
    }
}

/// 读一行（到 `\n` 或 EOF），并把它当成一次响应解析。
fn read_line(stream: &mut impl Read, timeout: Duration) -> Result<String, HidError> {
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    let mut chunk = [0u8; 512];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > MAX_RESPONSE_BYTES {
                    return Err(HidError::Protocol(format!(
                        "响应超过 {MAX_RESPONSE_BYTES} 字节，可能连到了别的服务"
                    )));
                }
                if chunk[..n].contains(&b'\n') {
                    break;
                }
            }
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(HidError::Timeout(timeout.as_millis() as u64));
            }
            Err(e) => return Err(HidError::Io(format!("读响应失败：{e}"))),
        }
    }
    let text = String::from_utf8_lossy(&buf).to_string();
    parse_response(text.trim_end_matches(['\n', '\r']))
}

/// 把响应文本分成「成功」与「RFC7807 错误」。
fn parse_response(line: &str) -> Result<String, HidError> {
    if line.is_empty() {
        return Ok(String::new());
    }
    // 先尝试当 JSON 解：VIIPER 的错误也一定是 JSON，成功响应大多也是。
    match serde_json::from_str::<serde_json::Value>(line) {
        Ok(serde_json::Value::Object(map)) => {
            if map.contains_key("status") {
                // VIIPER 的失败响应一定是 RFC7807（见 internal/server/api/server.go）。
                // 解析不出来的情况仍然报 Protocol，而不是编一个假的状态码。
                return match serde_json::from_str::<ProblemDetails>(line) {
                    Ok(p) => Err(HidError::Api {
                        status: p.status,
                        title: p.title,
                        detail: p.detail,
                    }),
                    Err(e) => Err(HidError::Protocol(format!(
                        "错误响应不符合 RFC7807（{e}）：{line}"
                    ))),
                };
            }
            Ok(line.to_string())
        }
        Ok(_) => Err(HidError::Protocol(format!("响应不是 JSON 对象：{line}"))),
        Err(e) => Err(HidError::Protocol(format!(
            "响应不是有效 JSON（{e}）：{line}"
        ))),
    }
}

/// path 白名单校验：拒绝空格（服务端当 payload 分隔符）、NUL（会截断请求）与非 ASCII 可见字符，
/// 保证我们拼出来的 path 不可能是别的东西（devId 来自外部）。
fn validate_path(path: &str) -> Result<(), HidError> {
    if path.is_empty() {
        return Err(HidError::Config("API 路径不能为空".into()));
    }
    if path.len() > 256 {
        return Err(HidError::Config(format!(
            "API 路径过长：{} 字节",
            path.len()
        )));
    }
    if path.starts_with('/') || path.ends_with('/') || path.contains("//") {
        return Err(HidError::Config(format!("API 路径格式非法：{path}")));
    }
    // "." / ".." 段：字符集检查放得过它们，但它们在 URL 语义里会改变目标路由，
    // 等于让"拼接出来的路径"变成另一个资源——直接拒绝。
    if path.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(HidError::Config(format!("API 路径含相对段：{path}")));
    }
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        return Err(HidError::Config(format!(
            "API 路径含非法字符（只允许字母数字与 / - _ .）：{path}"
        )));
    }
    Ok(())
}

/// 把服务端给的字符串 ID 归一成数字，杜绝把任意字符串拼进路径。
fn numeric_component(name: &str, value: &str) -> Result<u32, HidError> {
    value
        .parse::<u32>()
        .map_err(|_| HidError::Protocol(format!("{name} 不是数字（{value}）：拒绝拼进请求路径")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::thread;

    /// 起一个假服务器：对每条连接读一条请求（到 NUL），回一个固定响应，然后关闭。
    /// 返回 (地址, join handle -> 收到的原始请求字节)。
    fn fake_server(responses: Vec<&'static str>) -> (SocketAddr, thread::JoinHandle<Vec<Vec<u8>>>) {
        fake_server_delayed(responses, Duration::ZERO)
    }

    /// 同上，但每条连接在回响应前先等 `delay`：复现"响应慢"（真机 bus/add 的 auto-attach 要等驱动挂载），
    /// 让超时语义能被测到。
    fn fake_server_delayed(
        responses: Vec<&'static str>,
        delay: Duration,
    ) -> (SocketAddr, thread::JoinHandle<Vec<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let mut captured = Vec::new();
            for response in responses {
                let (mut conn, _) = match listener.accept() {
                    Ok(v) => v,
                    Err(_) => break,
                };
                let mut raw = Vec::new();
                let mut byte = [0u8; 1];
                loop {
                    match conn.read(&mut byte) {
                        Ok(0) => break,
                        Ok(_) => {
                            raw.push(byte[0]);
                            if byte[0] == 0 {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                captured.push(raw);
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                let _ = conn.write_all(response.as_bytes());
                let _ = conn.write_all(b"\n");
            }
            captured
        });
        (addr, handle)
    }

    #[test]
    fn ping_parses_server_and_version() {
        let (addr, handle) = fake_server(vec![r#"{"server":"VIIPER","version":"v0.9.0"}"#]);
        let api = ViiperApi::new(addr, Duration::from_secs(1));
        let p = api.ping().unwrap();
        assert_eq!(p.server, "VIIPER");
        assert_eq!(p.version, "v0.9.0");
        let reqs = handle.join().unwrap();
        // 请求必须以 NUL 结尾，且内容就是 "ping"
        assert_eq!(reqs[0].last(), Some(&0u8));
        assert_eq!(&reqs[0][..reqs[0].len() - 1], b"ping");
    }

    #[test]
    fn api_error_is_surfaced_with_status_title_and_detail() {
        let (addr, _h) = fake_server(vec![
            r#"{"status":409,"title":"Conflict","detail":"failed to auto-attach device: usbip.exe not found"}"#,
        ]);
        let api = ViiperApi::new(addr, Duration::from_secs(1));
        let err = api.bus_add(1, "keyboard").unwrap_err();
        match err {
            HidError::Api {
                status,
                title,
                detail,
            } => {
                assert_eq!(status, 409);
                assert_eq!(title, "Conflict");
                assert!(detail.contains("usbip.exe not found"));
            }
            other => panic!("期望 Api 错误，实际 {other:?}"),
        }
    }

    #[test]
    fn malformed_json_is_protocol_error() {
        let (addr, _h) = fake_server(vec!["<html>not json</html>"]);
        let api = ViiperApi::new(addr, Duration::from_secs(1));
        let err = api.ping().unwrap_err();
        assert!(matches!(err, HidError::Protocol(_)), "{err:?}");
    }

    #[test]
    fn silent_server_times_out() {
        // 服务器接受连接但永不响应：读超时必须生效，且不能挂死。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (_conn, _) = listener.accept().unwrap();
            thread::sleep(Duration::from_millis(600));
        });
        let api = ViiperApi::new(addr, Duration::from_millis(150));
        let started = std::time::Instant::now();
        let err = api.ping().unwrap_err();
        assert!(matches!(err, HidError::Timeout(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_millis(550));
        handle.join().unwrap();
    }

    #[test]
    fn connection_refused_is_connect_error() {
        // 绑定后立刻释放，端口大概率没人在听。
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let api = ViiperApi::new(addr, Duration::from_millis(200));
        let err = api.ping().unwrap_err();
        assert!(
            matches!(err, HidError::Connect(_) | HidError::Io(_)),
            "{err:?}"
        );
    }

    #[test]
    fn request_has_no_interior_nul_and_single_terminator() {
        let (addr, handle) = fake_server(vec![r#"{"busId":7}"#]);
        let api = ViiperApi::new(addr, Duration::from_secs(1));
        assert_eq!(api.bus_create().unwrap(), 7);
        let reqs = handle.join().unwrap();
        let raw = &reqs[0];
        assert_eq!(*raw.last().unwrap(), 0u8, "请求必须以 NUL 结尾");
        assert_eq!(
            raw[..raw.len() - 1].iter().filter(|b| **b == 0).count(),
            0,
            "请求内部不能有 NUL"
        );
        assert_eq!(&raw[..raw.len() - 1], b"bus/create");
    }

    #[test]
    fn bus_add_sends_type_payload() {
        let (addr, handle) = fake_server(vec![
            r#"{"busId":1,"devId":"2","vid":"0x0627","pid":"0x0001","type":"keyboard"}"#,
        ]);
        let api = ViiperApi::new(addr, Duration::from_secs(1));
        let dev = api.bus_add(1, "keyboard").unwrap();
        assert_eq!(dev.bus_id, 1);
        assert_eq!(dev.dev_id, "2");
        assert_eq!(dev.kind, "keyboard");
        let reqs = handle.join().unwrap();
        let text = String::from_utf8(reqs[0][..reqs[0].len() - 1].to_vec()).unwrap();
        assert_eq!(text, r#"bus/1/add {"type":"keyboard"}"#);
    }

    /// 首次 auto-attach 约 2 秒，可能长于 connect_timeout（1.5 秒）：那样会在设备已挂上之后报 Timeout，
    /// 调用方回退 SendInput，系统里却留下一个幽灵 HID。
    #[test]
    fn bus_add_waits_for_attach_longer_than_connect_timeout() {
        let (addr, handle) = fake_server_delayed(
            vec![r#"{"busId":1,"devId":"2","vid":"0x2e8a","pid":"0x0010","type":"keyboard"}"#],
            Duration::from_millis(400),
        );
        // 连接/普通命令 150ms 就超时；bus/add 必须能等到 400ms 的响应。
        let api = ViiperApi::new(addr, Duration::from_millis(150));
        let started = std::time::Instant::now();
        let dev = api
            .bus_add(1, "keyboard")
            .expect("bus/add 的响应超时必须独立于 connect_timeout");
        assert_eq!(dev.vid, "0x2e8a");
        assert!(
            started.elapsed() >= Duration::from_millis(350),
            "必须真的等到慢响应，而不是恰好抢先返回：{:?}",
            started.elapsed()
        );
        handle.join().unwrap();
    }

    /// 上一条的对照：别的命令**不能**跟着变慢。
    /// 驱动挂载慢是 bus/add 的特例，把全局超时调大只会让"VIIPER 没起来"更难发现。
    #[test]
    fn other_commands_still_use_the_short_timeout() {
        let (addr, handle) =
            fake_server_delayed(vec![r#"{"busId":1}"#], Duration::from_millis(400));
        let api = ViiperApi::new(addr, Duration::from_millis(150));
        let err = api.bus_create().unwrap_err();
        assert!(matches!(err, HidError::Timeout(_)), "{err:?}");
        assert_eq!(ATTACH_TIMEOUT, Duration::from_secs(15));
        handle.join().unwrap();
    }

    #[test]
    fn remove_device_rejects_non_numeric_id() {
        let api = ViiperApi::new("127.0.0.1:1".parse().unwrap(), Duration::from_millis(50));
        let err = api.bus_remove_device(1, "2; rm -rf /").unwrap_err();
        assert!(matches!(err, HidError::Protocol(_)), "{err:?}");
        // 根本不会去连服务器：错误发生在拼路径之前。
    }

    #[test]
    fn path_with_space_or_nul_is_rejected_before_connect() {
        let api = ViiperApi::new("127.0.0.1:1".parse().unwrap(), Duration::from_millis(50));
        for bad in ["bus/1 list", "bus\0evil", "bus/1/../2", "bus/1?x=1", ""] {
            let err = api.request(bad, None).unwrap_err();
            assert!(
                matches!(err, HidError::Config(_)),
                "路径 {bad:?} 应被拒绝，实际 {err:?}"
            );
        }
    }

    #[test]
    fn payload_with_nul_is_rejected() {
        let api = ViiperApi::new("127.0.0.1:1".parse().unwrap(), Duration::from_millis(50));
        let err = api.request("bus/remove", Some("1\0x")).unwrap_err();
        assert!(matches!(err, HidError::Config(_)), "{err:?}");
    }

    #[test]
    fn oversized_payload_is_rejected() {
        let api = ViiperApi::new("127.0.0.1:1".parse().unwrap(), Duration::from_millis(50));
        let big = "A".repeat(MAX_REQUEST_BYTES + 1);
        let err = api.request("bus/add", Some(&big)).unwrap_err();
        assert!(matches!(err, HidError::Config(_)), "{err:?}");
    }

    #[test]
    fn empty_response_is_ok() {
        // bus/remove 的成功响应就是空行。
        let (addr, _h) = fake_server(vec![""]);
        let api = ViiperApi::new(addr, Duration::from_secs(1));
        api.bus_remove(3).unwrap();
    }

    #[test]
    fn device_stream_keeps_long_connection_open() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut raw = Vec::new();
            let mut b = [0u8; 1];
            while let Ok(1) = conn.read(&mut b) {
                raw.push(b[0]);
                if b[0] == 0 {
                    break;
                }
            }
            // 长连接期间静默 250ms 再写一个 LED 字节：读超时必须已被清掉。
            thread::sleep(Duration::from_millis(250));
            let _ = conn.write_all(&[0x01]);
            thread::sleep(Duration::from_millis(50));
            raw
        });
        let api = ViiperApi::new(addr, Duration::from_millis(100));
        let stream = api.open_device_stream(2, "5").unwrap();
        let mut buf = [0u8; 1];
        let mut s = stream;
        // 若读超时还在（100ms），这里会返回 WouldBlock/TimedOut。
        let n = s.read(&mut buf).expect("长连接不应继承短超时");
        assert_eq!(n, 1);
        assert_eq!(buf[0], 0x01);
        let raw = handle.join().unwrap();
        assert_eq!(&raw[..raw.len() - 1], b"bus/2/5");
    }

    /// 同一套请求/响应语义换成命名管道再跑一遍：管道分支若多读一个字节、忘了 NUL 或超时没接上，这条会挂。
    #[cfg(windows)]
    #[test]
    fn ping_over_named_pipe_roundtrips() {
        let name = crate::pipe::normalize_name(&format!(
            "Hrafnspan.UnitTest.api.{}.{:08x}",
            std::process::id(),
            0x1234_ABCDu32
        ));
        let server = crate::pipe::testpipe::spawn_reply_server(
            &name,
            r#"{"server":"VIIPER","version":"0.0.1-dev-pipe"}"#,
            1,
        );
        let api = ViiperApi::new_pipe(&name, Duration::from_millis(2000));
        assert!(api.is_pipe(), "new_pipe 必须产生管道端点");
        assert_eq!(api.addr(), None, "管道端点没有 TCP 地址");
        let ping = api.ping().expect("管道 ping 应成功");
        assert_eq!(ping.server, "VIIPER");
        assert_eq!(ping.version, "0.0.1-dev-pipe");
        server.join().expect("管道服务器线程不应 panic");
    }
}
