//! IGD 后端：SSDP 发现与 SOAP 动作由 igd-next 完成，这里只做映射策略。
//!
//! 移植自上游项目，LGPL-3.0；见同目录 NOTICE。

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use igd_next::{AddPortError, SearchOptions};

use crate::{mapping_description, Backend, PortMapLease, Proto, UPNP_SEARCH_RESPONSE_TIMEOUT};

pub(crate) type IgdGateway = Gateway<Tokio>;

#[derive(Clone)]
pub(crate) struct IgdBackend {
    gateway: IgdGateway,
    local_addr: SocketAddr,
}

impl IgdBackend {
    pub(crate) async fn renew(
        &self,
        proto: Proto,
        external_port: u16,
        lease_secs: u32,
        description: String,
    ) -> bool {
        self.gateway
            .add_port(
                proto.upnp(),
                external_port,
                self.local_addr,
                lease_secs,
                &description,
            )
            .await
            .is_ok()
    }

    pub(crate) async fn remove(&self, proto: Proto, external_port: u16) -> bool {
        self.gateway
            .remove_port(proto.upnp(), external_port)
            .await
            .is_ok()
    }
}

pub(crate) async fn establish(
    target: Option<SocketAddr>,
    timeout: Duration,
    internal_port: u16,
    proto: Proto,
    lease_secs: u32,
) -> Option<PortMapLease> {
    let gateway = search(target, timeout).await?;
    establish_with_gateway(gateway, internal_port, proto, lease_secs).await
}

pub(crate) async fn establish_with_gateway(
    gateway: IgdGateway,
    internal_port: u16,
    proto: Proto,
    lease_secs: u32,
) -> Option<PortMapLease> {
    let local_addr = local_addr_for(gateway.addr, internal_port)?;
    let description = mapping_description(internal_port);
    let external_port = add_mapping(&gateway, local_addr, proto, lease_secs, &description).await?;
    let external_ip = gateway.get_external_ip().await.ok();
    Some(PortMapLease::new(
        Backend::Igd(IgdBackend {
            gateway,
            local_addr,
        }),
        proto,
        external_ip,
        external_port,
        internal_port,
        lease_secs,
        description,
    ))
}

pub(crate) async fn external_ip(target: Option<SocketAddr>, timeout: Duration) -> Option<IpAddr> {
    search(target, timeout).await?.get_external_ip().await.ok()
}

async fn search(target: Option<SocketAddr>, timeout: Duration) -> Option<IgdGateway> {
    let mut options = SearchOptions::default();
    options.timeout = Some(timeout);
    options.single_search_timeout = Some(UPNP_SEARCH_RESPONSE_TIMEOUT.min(timeout));
    if let Some(target) = target {
        options.broadcast_address = target;
    }
    search_gateway(options).await.ok()
}

/// 先请求同端口；只有端口冲突才退化为任意公网端口。
async fn add_mapping(
    gateway: &IgdGateway,
    local_addr: SocketAddr,
    proto: Proto,
    lease_secs: u32,
    description: &str,
) -> Option<u16> {
    match gateway
        .add_port(
            proto.upnp(),
            local_addr.port(),
            local_addr,
            lease_secs,
            description,
        )
        .await
    {
        Ok(()) => return Some(local_addr.port()),
        Err(AddPortError::PortInUse) | Err(AddPortError::SamePortValuesRequired) => {}
        Err(_) => return None,
    }
    gateway
        .add_any_port(proto.upnp(), local_addr, lease_secs, description)
        .await
        .ok()
}

/// 选一条能到网关的内网地址：用 UDP connect 让系统选路，不真正发包。
fn local_addr_for(gateway_addr: SocketAddr, internal_port: u16) -> Option<SocketAddr> {
    let probe = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    probe.connect(gateway_addr).ok()?;
    let ip = probe.local_addr().ok()?.ip();
    if ip.is_unspecified() {
        None
    } else {
        Some(SocketAddr::new(ip, internal_port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    use crate::run_blocking;

    /// 假网关测试会频繁建短连接，并行跑在 Windows 上偶发 10053，这里串行化。
    static IGD_TEST_LOCK: Mutex<()> = Mutex::new(());

    const SERVICE: &str = "urn:schemas-upnp-org:service:WANIPConnection:1";
    const EXTERNAL_IP: &str = "203.0.113.7";
    const INTERNAL_PORT: u16 = 45678;

    #[derive(Clone, Debug)]
    struct Recorded {
        action: String,
        body: String,
    }

    struct State {
        requests: Vec<Recorded>,
        reject_same_port: bool,
        external_ip: String,
    }

    struct FakeGateway {
        addr: SocketAddr,
        state: Arc<Mutex<State>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl FakeGateway {
        fn start(reject_same_port: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("绑定假网关");
            let addr = listener.local_addr().expect("假网关地址");
            let state = Arc::new(Mutex::new(State {
                requests: Vec::new(),
                reject_same_port,
                external_ip: EXTERNAL_IP.to_string(),
            }));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_state = Arc::clone(&state);
            let thread_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || serve(listener, thread_state, thread_stop));
            Self {
                addr,
                state,
                stop,
                thread: Some(thread),
            }
        }

        fn gateway(&self) -> IgdGateway {
            let mut control_schema = HashMap::new();
            control_schema.insert(
                "AddPortMapping".to_string(),
                [
                    "NewRemoteHost",
                    "NewExternalPort",
                    "NewProtocol",
                    "NewInternalPort",
                    "NewInternalClient",
                    "NewEnabled",
                    "NewPortMappingDescription",
                    "NewLeaseDuration",
                ]
                .iter()
                .map(|name| name.to_string())
                .collect(),
            );
            control_schema.insert(
                "DeletePortMapping".to_string(),
                ["NewRemoteHost", "NewExternalPort", "NewProtocol"]
                    .iter()
                    .map(|name| name.to_string())
                    .collect(),
            );
            IgdGateway {
                addr: self.addr,
                root_url: "/rootDesc.xml".to_string(),
                control_url: "/ctl/IPConn".to_string(),
                control_schema_url: "/WANIPConn.xml".to_string(),
                control_schema,
                service_type: SERVICE.to_string(),
                provider: Tokio,
            }
        }

        fn requests(&self) -> Vec<Recorded> {
            self.state.lock().expect("假网关状态").requests.clone()
        }

        fn reset_requests(&self) {
            self.state.lock().expect("假网关状态").requests.clear();
        }
    }

    impl Drop for FakeGateway {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect(self.addr);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve(listener: TcpListener, state: Arc<Mutex<State>>, stop: Arc<AtomicBool>) {
        listener.set_nonblocking(true).expect("假网关设为非阻塞");
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let state = Arc::clone(&state);
                    thread::spawn(move || handle(stream, &state));
                }
                Err(err) if err.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(2));
                }
                Err(_) => break,
            }
        }
    }

    fn handle(mut stream: TcpStream, state: &Arc<Mutex<State>>) {
        // 同一条连接上可以处理多个请求；客户端发来 Connection: close 后
        // 下一次 read_request 会读到 EOF 返回 None，线程自然退出。
        loop {
            let Some((head, body)) = read_request(&mut stream) else {
                return;
            };
            let action = header(&head, "soapaction")
                .unwrap_or_default()
                .trim_matches('"')
                .to_string();
            let (external_ip, reject_same_port) = {
                let mut state = state.lock().expect("假网关状态");
                state.requests.push(Recorded {
                    action: action.clone(),
                    body: body.clone(),
                });
                (state.external_ip.clone(), state.reject_same_port)
            };

            let response = if action.ends_with("#GetExternalIPAddress") {
                soap_ok(
                    "GetExternalIPAddress",
                    &format!("<NewExternalIPAddress>{external_ip}</NewExternalIPAddress>"),
                )
            } else if action.ends_with("#AddPortMapping") {
                let external_port =
                    tag_text(&body, "NewExternalPort").and_then(|text| text.parse::<u16>().ok());
                if reject_same_port && external_port == Some(INTERNAL_PORT) {
                    soap_fault(718, "ConflictInMappingEntry")
                } else {
                    soap_ok("AddPortMapping", "")
                }
            } else if action.ends_with("#DeletePortMapping") {
                soap_ok("DeletePortMapping", "")
            } else {
                soap_fault(401, "Invalid Action")
            };

            if stream.write_all(response.as_bytes()).is_err() {
                return;
            }
            let _ = stream.flush();
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        let mut raw = Vec::new();
        let mut buf = [0u8; 2048];
        loop {
            let read = stream.read(&mut buf).ok()?;
            if read == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..read]);
            if let Some(head_end) = find(&raw, b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
                let content_length = header(&head, "content-length")
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0);
                if raw.len() >= head_end + 4 + content_length {
                    break;
                }
            }
        }
        let head_end = find(&raw, b"\r\n\r\n")?;
        let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
        let body = String::from_utf8_lossy(&raw[head_end + 4..]).to_string();
        Some((head, body))
    }

    fn header(head: &str, name: &str) -> Option<String> {
        head.split("\r\n").skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }

    fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }

    fn tag_text(body: &str, tag: &str) -> Option<String> {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        let start = body.find(&open)? + open.len();
        let end = start + body[start..].find(&close)?;
        Some(body[start..end].to_string())
    }

    fn http_response(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn soap_ok(action: &str, inner: &str) -> String {
        let body = format!(
            "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action}Response xmlns:u=\"{SERVICE}\">{inner}</u:{action}Response></s:Body></s:Envelope>"
        );
        http_response("200 OK", &body)
    }

    fn soap_fault(code: u16, description: &str) -> String {
        let body = format!(
            "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><s:Fault><faultcode>s:Client</faultcode><faultstring>UPnPError</faultstring><detail><UPnPError xmlns=\"urn:schemas-upnp-org:control-1-0\"><errorCode>{code}</errorCode><errorDescription>{description}</errorDescription></UPnPError></detail></s:Fault></s:Body></s:Envelope>"
        );
        http_response("500 Internal Server Error", &body)
    }

    fn establish(gateway: IgdGateway) -> Option<PortMapLease> {
        run_blocking(establish_with_gateway(
            gateway,
            INTERNAL_PORT,
            Proto::Udp,
            300,
        ))
        .flatten()
    }

    /// 重负载机器上回环短连接偶发 WSAECONNABORTED(10053)，传输层没起来时重试。
    /// 逻辑错误（被网关拒绝、schema 缺失等）每次都会失败，不会被这里掩盖。
    fn establish_retrying(fake: &FakeGateway, want_external_ip: bool) -> PortMapLease {
        for attempt in 0..6u32 {
            if let Some(lease) = establish(fake.gateway()) {
                if !want_external_ip || lease.external_ip().is_some() {
                    return lease;
                }
            }
            thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
        }
        panic!("应建立映射");
    }

    #[test]
    fn maps_same_port_and_reports_external_ip() {
        let _guard = IGD_TEST_LOCK.lock().expect("串行化 IGD 测试");
        let fake = FakeGateway::start(false);
        let lease = establish_retrying(&fake, true);
        assert_eq!(lease.external_port(), INTERNAL_PORT);
        assert_eq!(lease.internal_port(), INTERNAL_PORT);
        assert_eq!(
            lease.external_ip(),
            Some(EXTERNAL_IP.parse::<IpAddr>().expect("测试 IP"))
        );

        let requests = fake.requests();
        let add = requests
            .iter()
            .find(|request| request.action.ends_with("#AddPortMapping"))
            .expect("应发出 AddPortMapping");
        assert_eq!(add.action, format!("{SERVICE}#AddPortMapping"));
        assert!(add.body.contains(&format!(
            "<NewExternalPort>{INTERNAL_PORT}</NewExternalPort>"
        )));
        assert!(add.body.contains(&format!(
            "<NewInternalPort>{INTERNAL_PORT}</NewInternalPort>"
        )));
        assert!(add.body.contains("<NewProtocol>UDP</NewProtocol>"));
        assert!(add
            .body
            .contains("<NewInternalClient>127.0.0.1</NewInternalClient>"));
        assert!(add.body.contains("<NewEnabled>1</NewEnabled>"));
        assert!(add
            .body
            .contains("<NewLeaseDuration>300</NewLeaseDuration>"));
        assert!(add.body.contains(&format!(
            "<NewPortMappingDescription>hrafnspan-{}-{INTERNAL_PORT}</NewPortMappingDescription>",
            std::process::id()
        )));
    }

    #[test]
    fn falls_back_to_any_port_when_same_port_conflicts() {
        let _guard = IGD_TEST_LOCK.lock().expect("串行化 IGD 测试");
        let fake = FakeGateway::start(true);
        let lease = establish_retrying(&fake, false);
        assert_ne!(lease.external_port(), INTERNAL_PORT);
        assert_eq!(lease.internal_port(), INTERNAL_PORT);

        let requests = fake.requests();
        let adds: Vec<_> = requests
            .iter()
            .filter(|request| request.action.ends_with("#AddPortMapping"))
            .collect();
        assert!(adds.len() >= 2, "应先同端口再换端口");
        assert!(adds.iter().any(|request| request.body.contains(&format!(
            "<NewExternalPort>{INTERNAL_PORT}</NewExternalPort>"
        ))));
    }

    #[test]
    fn renew_refreshes_same_mapping() {
        let _guard = IGD_TEST_LOCK.lock().expect("串行化 IGD 测试");
        let fake = FakeGateway::start(false);
        let mut lease = establish_retrying(&fake, false);
        for attempt in 0..6u32 {
            fake.reset_requests();
            if lease.renew() && lease.renew() {
                let adds = fake
                    .requests()
                    .into_iter()
                    .filter(|request| request.action.ends_with("#AddPortMapping"))
                    .count();
                assert_eq!(adds, 2, "两次续租各发一次 AddPortMapping");
                return;
            }
            thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
        }
        panic!("续租应成功");
    }

    #[test]
    fn drop_removes_mapping() {
        let _guard = IGD_TEST_LOCK.lock().expect("串行化 IGD 测试");
        let fake = FakeGateway::start(false);
        for attempt in 0..6u32 {
            fake.reset_requests();
            let lease = establish_retrying(&fake, false);
            assert_eq!(lease.external_port(), INTERNAL_PORT);
            drop(lease);

            let deletes: Vec<_> = fake
                .requests()
                .into_iter()
                .filter(|request| request.action.ends_with("#DeletePortMapping"))
                .collect();
            if deletes.len() == 1 {
                assert_eq!(deletes[0].action, format!("{SERVICE}#DeletePortMapping"));
                assert!(deletes[0].body.contains(&format!(
                    "<NewExternalPort>{INTERNAL_PORT}</NewExternalPort>"
                )));
                assert!(deletes[0].body.contains("<NewProtocol>UDP</NewProtocol>"));
                return;
            }
            thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
        }
        panic!("Drop 应发出 DeletePortMapping");
    }

    #[test]
    fn drop_is_silent_when_gateway_is_gone() {
        let _guard = IGD_TEST_LOCK.lock().expect("串行化 IGD 测试");
        let fake = FakeGateway::start(false);
        let lease = establish_retrying(&fake, false);
        drop(fake);
        drop(lease);
    }
}
