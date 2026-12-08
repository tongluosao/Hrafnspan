//! Bounded, signed-invitation candidates from one retained UDP socket.
use crate::{expand_extra_ips, merge_extra_candidates, ExtraEgress};
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::time::Duration;

pub const ACCOUNT_STUN: &str = "stun.miwifi.com:3478";
pub const ACCOUNT_BUDGET: Duration = Duration::from_secs(4);

/// Keep the socket that obtained the advertised NAT mapping.
pub fn account_socket(
    stun: &str,
    stun_alt: Option<&str>,
    physical_only: bool,
    local_addresses: impl IntoIterator<Item = IpAddr>,
    extra: &[ExtraEgress],
) -> std::io::Result<(UdpSocket, Vec<SocketAddr>)> {
    let bind_ip = if physical_only {
        crate::physical_iface()
            .map(|iface| iface.ip)
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "找不到可用物理网卡")
            })?
    } else {
        std::net::Ipv4Addr::UNSPECIFIED
    };
    let socket = UdpSocket::bind((bind_ip, 0))?;
    let local = socket.local_addr()?;
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    let stun = if stun.trim().is_empty() {
        ACCOUNT_STUN
    } else {
        stun.trim()
    };
    let observed =
        crate::stun_reflexive_hosts(&socket, stun, stun_alt, Duration::from_millis(900)).ok();
    let mut addresses = collect(observed, local, None, extra, 12).addresses;
    for ip in local_addresses
        .into_iter()
        .filter(|ip| ip.is_ipv4() && (bind_ip.is_unspecified() || *ip == IpAddr::V4(bind_ip)))
    {
        merge_extra_candidates(&mut addresses, &[SocketAddr::new(ip, local.port())], 12);
    }
    Ok((socket, addresses))
}

pub struct Candidates {
    pub addresses: Vec<SocketAddr>,
    pub omitted: usize,
    pub unsupported_family: usize,
}

/// Retain the observed route, then user-supplied egress routes, then LAN.
/// Manual entries use this socket's local/observed ports, never a user port.
pub fn collect(
    observed: Option<SocketAddr>,
    socket_local: SocketAddr,
    local_ip: Option<IpAddr>,
    extra: &[ExtraEgress],
    limit: usize,
) -> Candidates {
    let observations: Vec<_> = observed.into_iter().collect();
    let (manual, predicted, unsupported_family) =
        expand_extra_ips(extra, &observations, socket_local);
    let mut addresses = Vec::new();
    let mut omitted = merge_extra_candidates(&mut addresses, &observations, limit);
    omitted += merge_extra_candidates(&mut addresses, &manual, limit);
    omitted += merge_extra_candidates(&mut addresses, &predicted, limit);
    if let Some(ip) = local_ip {
        omitted += merge_extra_candidates(
            &mut addresses,
            &[SocketAddr::new(ip, socket_local.port())],
            limit,
        );
    }
    Candidates {
        addresses,
        omitted,
        unsupported_family,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NatKind;

    #[test]
    fn alternate_nat3_egress_uses_both_real_socket_ports_and_retains_observed_route() {
        let observed: SocketAddr = "198.51.100.10:53001".parse().unwrap();
        let local: SocketAddr = "10.1.2.3:19675".parse().unwrap();
        let extra = ExtraEgress::with_nat("203.0.113.12".parse().unwrap(), NatKind::PortRestricted);
        let result = collect(Some(observed), local, Some(local.ip()), &[extra], 4);
        assert_eq!(
            result.addresses,
            vec![
                observed,
                "203.0.113.12:19675".parse().unwrap(),
                "203.0.113.12:53001".parse().unwrap(),
                local
            ]
        );
        assert_eq!(result.omitted, 0);
    }

    #[test]
    fn candidate_budget_deduplicates_and_never_invents_a_cross_family_mapping() {
        let observed: SocketAddr = "198.51.100.10:19675".parse().unwrap();
        let local: SocketAddr = "10.1.2.3:19675".parse().unwrap();
        let extra = [
            ExtraEgress::new(observed.ip()),
            ExtraEgress::new("203.0.113.12".parse().unwrap()),
            ExtraEgress::new("2001:db8::12".parse().unwrap()),
            ExtraEgress::new("203.0.113.13".parse().unwrap()),
        ];
        let result = collect(Some(observed), local, Some(local.ip()), &extra, 3);
        assert_eq!(
            result.addresses,
            vec![
                observed,
                "203.0.113.12:19675".parse().unwrap(),
                "203.0.113.13:19675".parse().unwrap()
            ]
        );
        assert_eq!(result.unsupported_family, 1);
        assert_eq!(result.omitted, 1);
    }

    #[test]
    fn manual_nat3_can_try_its_bound_port_when_stun_is_unavailable() {
        let local: SocketAddr = "10.1.2.3:19675".parse().unwrap();
        let extra = ExtraEgress::with_nat("203.0.113.12".parse().unwrap(), NatKind::PortRestricted);
        let result = collect(None, local, None, &[extra], 4);
        assert_eq!(
            result.addresses,
            vec!["203.0.113.12:19675".parse().unwrap()]
        );
    }

    #[test]
    fn alternate_stun_keeps_the_original_socket_after_a_silent_primary() {
        let primary = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let alternate = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let original = socket.local_addr().unwrap();
        // Other tests probe neighbouring UDP ports. Accept only this client's request.
        alternate.connect(original).unwrap();
        alternate
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let alternate_address = alternate.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let mut packet = [0; 2048];
            let (length, source) = alternate.recv_from(&mut packet).unwrap();
            let response = crate::respond_binding_request(&packet[..length], source).unwrap();
            alternate.send_to(&response, source).unwrap();
            source
        });
        let mapped = crate::stun_reflexive_hosts(
            &socket,
            &primary.local_addr().unwrap().to_string(),
            Some(&alternate_address.to_string()),
            std::time::Duration::from_millis(1600),
        )
        .unwrap();
        assert_eq!(mapped, original);
        assert_eq!(server.join().unwrap(), original);
        assert_eq!(socket.local_addr().unwrap(), original);
        assert_eq!(socket.read_timeout().unwrap(), None);
    }
}
