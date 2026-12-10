// SPDX-License-Identifier: AGPL-3.0-or-later
// Extracted from Hrafnspan hrafnspan-relay; original licensing retained.
//! Optional STUN Binding responder. No client probing or NAT prediction.
//! Response encoding extracted from hrafnspan-punch/src/lib.rs (AGPL), not sym.rs.
use std::net::{IpAddr, SocketAddr};
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_SUCCESS: u16 = 0x0101;
const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;
/// 这是不是一个 STUN Binding 请求（给中继/本地 STUN 服务用）。
pub fn is_binding_request(pkt: &[u8]) -> bool {
    pkt.len() >= 20
        && u16::from_be_bytes([pkt[0], pkt[1]]) == STUN_BINDING_REQUEST
        && pkt[4..8] == STUN_MAGIC_COOKIE.to_be_bytes()
}

/// 给一个 Binding 请求造成功响应，XOR-MAPPED-ADDRESS 填 observed（局域网可自建 STUN）。
pub fn respond_binding_request(request: &[u8], observed: SocketAddr) -> Option<Vec<u8>> {
    if !is_binding_request(request) {
        return None;
    }
    let tx = &request[8..20];
    let mut attr = Vec::with_capacity(20);
    attr.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
    let (family, raw): (u8, Vec<u8>) = match observed.ip() {
        IpAddr::V4(v4) => (
            0x01,
            (u32::from(v4) ^ STUN_MAGIC_COOKIE).to_be_bytes().to_vec(),
        ),
        IpAddr::V6(v6) => {
            // 掩码 = 魔术字(4) + 事务 ID(12)，与客户端解析时一致。
            let mut mask = Vec::with_capacity(16);
            mask.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
            mask.extend_from_slice(tx);
            let masked: Vec<u8> = v6
                .octets()
                .iter()
                .zip(mask.iter())
                .map(|(b, m)| b ^ m)
                .collect();
            (0x02, masked)
        }
    };
    attr.extend_from_slice(&((raw.len() + 4) as u16).to_be_bytes());
    attr.push(0);
    attr.push(family);
    attr.extend_from_slice(&(observed.port() ^ (STUN_MAGIC_COOKIE >> 16) as u16).to_be_bytes());
    attr.extend_from_slice(&raw);
    let mut pkt = Vec::with_capacity(20 + attr.len());
    pkt.extend_from_slice(&STUN_BINDING_SUCCESS.to_be_bytes());
    pkt.extend_from_slice(&(attr.len() as u16).to_be_bytes());
    pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    pkt.extend_from_slice(tx);
    pkt.extend_from_slice(&attr);
    Some(pkt)
}
/// 起一个只做 STUN Binding 的 UDP 服务（打洞用），返回实际绑定地址：部署中继的机器本就是双方可达的公网节点。
/// 只回一条 XOR-MAPPED-ADDRESS，不记录、不转发任何数据。
pub fn spawn_stun_server(bind: std::net::SocketAddr) -> std::io::Result<std::net::SocketAddr> {
    let socket = std::net::UdpSocket::bind(bind)?;
    let local = socket.local_addr()?;
    std::thread::Builder::new()
        .name("stun".into())
        .spawn(move || {
            let mut buf = [0u8; 512];
            loop {
                match socket.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        if let Some(reply) = respond_binding_request(&buf[..n], from) {
                            let _ = socket.send_to(&reply, from);
                        }
                    }
                    Err(e) => {
                        // 单个包的错误（例如 ICMP 端口不可达）不该杀掉服务线程。
                        tracing::debug!(error = %e, "STUN 收包失败");
                    }
                }
            }
        })?;
    tracing::info!(event = "stun_listen", addr = %local, "STUN 服务已启动");
    Ok(local)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binding_response_preserves_transaction_and_encodes_v4_and_v6() {
        let mut request = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
        request.extend(0u8..12);
        for address in ["203.0.113.7:3478", "[2001:db8::1234]:50000"] {
            let address: SocketAddr = address.parse().unwrap();
            let response = respond_binding_request(&request, address).unwrap();
            assert_eq!(&response[..2], &[1, 1]);
            assert_eq!(&response[8..20], &request[8..20]);
            assert_eq!(
                u16::from_be_bytes(response[2..4].try_into().unwrap()) as usize,
                response.len() - 20
            );
            let port = u16::from_be_bytes(response[26..28].try_into().unwrap())
                ^ (STUN_MAGIC_COOKIE >> 16) as u16;
            assert_eq!(port, address.port());
            let mask = &request[4..20];
            let decoded: Vec<u8> = response[28..]
                .iter()
                .zip(mask)
                .map(|(b, m)| b ^ m)
                .collect();
            match address.ip() {
                IpAddr::V4(ip) => assert_eq!(decoded, ip.octets()),
                IpAddr::V6(ip) => assert_eq!(decoded, ip.octets()),
            }
        }
    }
    #[test]
    fn non_stun_and_truncated_packets_are_ignored() {
        assert!(respond_binding_request(&[], "127.0.0.1:1234".parse().unwrap()).is_none());
        assert!(respond_binding_request(&[0; 20], "127.0.0.1:1234".parse().unwrap()).is_none());
    }
}
