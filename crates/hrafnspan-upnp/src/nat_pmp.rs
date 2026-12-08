//! NAT-PMP 后端：报文与重传交给 natpmp crate，这里只做端口策略与租约换算。
//!
//! 移植自上游项目，LGPL-3.0；见同目录 NOTICE。

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};

use anyhow::{anyhow, Context};
use natpmp::{new_tokio_natpmp, new_tokio_natpmp_with, Response, NATPMP_PORT};

use crate::{Proto, NAT_PMP_RESPONSE_TIMEOUT};

#[derive(Clone, Copy)]
pub(crate) struct NatPmpBackend {
    gateway: Ipv4Addr,
    local_addr: SocketAddr,
}

impl NatPmpBackend {
    pub(crate) fn new(gateway: Ipv4Addr, local_addr: SocketAddr) -> Self {
        Self {
            gateway,
            local_addr,
        }
    }

    pub(crate) async fn renew(&self, proto: Proto, external_port: u16, lease_secs: u32) -> bool {
        add_mapping(
            self.gateway,
            self.local_addr.port(),
            external_port,
            proto,
            lease_secs,
        )
        .await
        .is_ok()
    }

    pub(crate) async fn remove(&self, proto: Proto, external_port: u16) -> bool {
        add_mapping(
            self.gateway,
            self.local_addr.port(),
            external_port,
            proto,
            0,
        )
        .await
        .is_ok()
    }
}

/// 发现 NAT-PMP 网关并建立映射；失败返回 None，由调用方降级到 IGD。
pub(crate) async fn establish(
    internal_port: u16,
    proto: Proto,
    lease_secs: u32,
) -> Option<(NatPmpBackend, u16, Option<IpAddr>)> {
    let client = new_tokio_natpmp().await.ok()?;
    let gateway = *client.gateway();
    drop(client);

    let local_ip = local_ip_towards(SocketAddr::V4(SocketAddrV4::new(gateway, NATPMP_PORT)))?;
    let local_addr = SocketAddr::new(local_ip, internal_port);

    let external_port =
        match add_mapping(gateway, internal_port, internal_port, proto, lease_secs).await {
            Ok(port) => port,
            Err(_) => add_mapping(gateway, internal_port, 0, proto, lease_secs)
                .await
                .ok()?,
        };
    let external_ip = public_address(gateway).await.ok();
    Some((
        NatPmpBackend::new(gateway, local_addr),
        external_port,
        external_ip,
    ))
}

pub(crate) async fn external_ip() -> Option<IpAddr> {
    let gateway = {
        let client = new_tokio_natpmp().await.ok()?;
        *client.gateway()
    };
    public_address(gateway).await.ok()
}

async fn add_mapping(
    gateway: Ipv4Addr,
    private_port: u16,
    public_port: u16,
    proto: Proto,
    lifetime: u32,
) -> anyhow::Result<u16> {
    let client = new_tokio_natpmp_with(gateway)
        .await
        .context("创建 NAT-PMP 客户端")?;
    client
        .send_port_mapping_request(proto.nat_pmp(), private_port, public_port, lifetime)
        .await
        .context("发送 NAT-PMP 映射请求")?;
    let response = tokio::time::timeout(NAT_PMP_RESPONSE_TIMEOUT, client.read_response_or_retry())
        .await
        .map_err(|_| anyhow!("等待 NAT-PMP 映射响应超时"))?
        .map_err(|err| anyhow!("读取 NAT-PMP 映射响应失败: {err}"))?;
    match response {
        Response::UDP(mapping) | Response::TCP(mapping) => Ok(mapping.public_port()),
        Response::Gateway(_) => Err(anyhow!("NAT-PMP 返回了网关地址响应")),
    }
}

async fn public_address(gateway: Ipv4Addr) -> anyhow::Result<IpAddr> {
    let mut client = new_tokio_natpmp_with(gateway)
        .await
        .context("创建 NAT-PMP 客户端")?;
    client
        .send_public_address_request()
        .await
        .context("发送 NAT-PMP 公网地址请求")?;
    let response = tokio::time::timeout(NAT_PMP_RESPONSE_TIMEOUT, client.read_response_or_retry())
        .await
        .map_err(|_| anyhow!("等待 NAT-PMP 公网地址响应超时"))?
        .map_err(|err| anyhow!("读取 NAT-PMP 公网地址响应失败: {err}"))?;
    match response {
        Response::Gateway(info) => Ok(IpAddr::V4(*info.public_address())),
        _ => Err(anyhow!("NAT-PMP 返回了端口映射响应")),
    }
}

/// 用 UDP connect 选一条到网关的内网地址，不真正发包。
fn local_ip_towards(peer: SocketAddr) -> Option<IpAddr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect(peer).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use crate::run_blocking;

    struct FakeNatPmp {
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
        stop: Arc<AtomicBool>,
        thread: Option<JoinHandle<()>>,
    }

    impl FakeNatPmp {
        fn start() -> Option<Self> {
            let socket = std::net::UdpSocket::bind(("127.0.0.1", NATPMP_PORT)).ok()?;
            socket
                .set_read_timeout(Some(Duration::from_millis(50)))
                .ok()?;
            let requests = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_requests = Arc::clone(&requests);
            let thread_stop = Arc::clone(&stop);
            let thread = thread::spawn(move || serve(socket, thread_requests, thread_stop));
            Some(Self {
                requests,
                stop,
                thread: Some(thread),
            })
        }

        fn requests(&self) -> Vec<Vec<u8>> {
            self.requests.lock().expect("假 NAT-PMP 状态").clone()
        }
    }

    impl Drop for FakeNatPmp {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn serve(
        socket: std::net::UdpSocket,
        requests: Arc<Mutex<Vec<Vec<u8>>>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut buf = [0u8; 64];
        let mut next_port: u16 = 40000;
        while !stop.load(Ordering::SeqCst) {
            let Ok((read, from)) = socket.recv_from(&mut buf) else {
                continue;
            };
            let request = buf[..read].to_vec();
            requests
                .lock()
                .expect("假 NAT-PMP 状态")
                .push(request.clone());

            let response = if read == 2 {
                // 公网地址请求：opcode 0。
                let mut out = vec![0u8; 12];
                out[1] = 128;
                out[8..12].copy_from_slice(&[203, 0, 113, 9]);
                out
            } else if read >= 12 {
                let opcode = request[1] & 0x7f;
                let private_port = u16::from_be_bytes([request[4], request[5]]);
                let mut public_port = u16::from_be_bytes([request[6], request[7]]);
                if public_port == 0 {
                    public_port = next_port;
                    next_port += 1;
                }
                let mut out = vec![0u8; 16];
                out[1] = 128 + opcode;
                out[8..10].copy_from_slice(&private_port.to_be_bytes());
                out[10..12].copy_from_slice(&public_port.to_be_bytes());
                out[12..16].copy_from_slice(&request[8..12]);
                out
            } else {
                continue;
            };
            let _ = socket.send_to(&response, from);
        }
    }

    #[test]
    fn maps_queries_and_removes_via_nat_pmp() {
        let Some(fake) = FakeNatPmp::start() else {
            eprintln!("跳过 NAT-PMP 用例：本机 127.0.0.1:5351 已被占用");
            return;
        };

        let mapped = run_blocking(add_mapping(
            Ipv4Addr::LOCALHOST,
            50000,
            50000,
            Proto::Udp,
            300,
        ))
        .and_then(|result| result.ok())
        .expect("映射请求应成功");
        assert_eq!(mapped, 50000);

        let any = run_blocking(add_mapping(Ipv4Addr::LOCALHOST, 50001, 0, Proto::Tcp, 300))
            .and_then(|result| result.ok())
            .expect("任意端口映射应成功");
        assert_eq!(any, 40000);

        let public = run_blocking(public_address(Ipv4Addr::LOCALHOST))
            .and_then(|result| result.ok())
            .expect("公网地址请求应成功");
        assert_eq!(public, IpAddr::V4(Ipv4Addr::new(203, 0, 113, 9)));

        run_blocking(add_mapping(
            Ipv4Addr::LOCALHOST,
            50000,
            50000,
            Proto::Udp,
            0,
        ))
        .and_then(|result| result.ok())
        .expect("撤销请求应成功");

        let requests = fake.requests();
        assert!(requests.iter().any(|request| request.len() == 2));
        let mapping = requests
            .iter()
            .find(|request| request.len() == 12 && request[1] == 1)
            .expect("应有 UDP 映射请求");
        assert_eq!(u16::from_be_bytes([mapping[4], mapping[5]]), 50000);
        assert_eq!(u16::from_be_bytes([mapping[6], mapping[7]]), 50000);
        assert_eq!(
            u32::from_be_bytes([mapping[8], mapping[9], mapping[10], mapping[11]]),
            300
        );
    }
}
