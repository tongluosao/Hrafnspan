//! Explicit file/QR rendezvous: keep one UDP binding for STUN, punch and QUIC.
use anyhow::{Context, Result};
use hrafnspan_linkcode::offline::Exchange;
use std::{
    io::Read,
    net::{SocketAddr, UdpSocket},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

pub struct Prepared {
    pub socket: UdpSocket,
    pub controller: [u8; 32],
}

#[allow(clippy::too_many_arguments)]
pub fn prepare(
    auth: Arc<crate::auth::AuthContext>,
    bind: SocketAddr,
    stun: &str,
    offer_path: &Path,
    return_path: &Path,
    timeout: Duration,
    extra: &[hrafnspan_punch::ExtraEgress],
    stun_alt: Option<&str>,
) -> Result<Prepared> {
    let socket = UdpSocket::bind(bind).context("绑定离线打洞 UDP 套接字失败")?;
    socket.set_read_timeout(Some(Duration::from_millis(50)))?;
    let mapped = match hrafnspan_punch::stun_reflexive_hosts(
        &socket,
        stun,
        stun_alt,
        Duration::from_secs(5),
    ) {
        Ok(mapped) => Some(mapped),
        Err(error) => {
            tracing::warn!(event="offline_stun_unavailable",error=%error,"公网映射未确认，按手填出口与本机端口尝试");
            None
        }
    };
    let expires =
        hrafnspan_proto::linkcode::now_unix().saturating_add(timeout.as_secs().min(600) as u32);
    let bound = socket.local_addr()?;
    let local_ip = if bound.ip().is_unspecified() {
        hrafnspan_punch::physical_iface().map(|iface| std::net::IpAddr::V4(iface.ip))
    } else {
        Some(bound.ip())
    };
    let candidates = hrafnspan_punch::invitation::collect(mapped, bound, local_ip, extra, 4);
    tracing::info!(
        event = "offline_candidates",
        manual_entries = extra.len(),
        candidates = candidates.addresses.len(),
        omitted = candidates.omitted,
        unsupported_family = candidates.unsupported_family,
        "签名邀请已合并用户填写的出口"
    );
    let tls = auth
        .tls_binding()
        .context("离线配对需要启用 TLS 证书绑定")?;
    let offer = Exchange::offer_with_tls(
        auth.public_key(),
        tls,
        candidates.addresses,
        expires,
        hrafnspan_auth::random_bytes::<16>(),
        auth.active_pair_code(),
        |message| auth.sign_presence(message),
    )?;
    offer.write_file(offer_path)?;
    tracing::info!(
        event = "offline_offer_ready",
        local_port = socket.local_addr()?.port(),
        expires,
        "离线连接码已准备，等待回传码；STUN、打洞和串流复用同一套接字"
    );
    let deadline = Instant::now() + timeout;
    let reply = loop {
        anyhow::ensure!(
            Instant::now() < deadline,
            "等待回传码超时，请重新生成离线连接码"
        );
        match std::fs::metadata(return_path) {
            Ok(metadata) => {
                anyhow::ensure!(metadata.len() <= 1600, "回传码文件过大");
                // The return writer uses create_new and appends a final newline.
                // Wait for that marker instead of interpreting a partially copied file.
                let mut bytes = Vec::new();
                match std::fs::File::open(return_path) {
                    Ok(file) => {
                        file.take(1601).read_to_end(&mut bytes)?;
                    }
                    // File transfer may still hold the completed destination
                    // with an exclusive Windows share mode. Retry within the
                    // same invitation deadline rather than aborting pairing.
                    Err(error) if matches!(error.raw_os_error(), Some(32 | 33)) => {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
                anyhow::ensure!(bytes.len() <= 1600, "回传码文件过大");
                if bytes.ends_with(b"\n") {
                    break Exchange::decode(
                        std::str::from_utf8(&bytes)?,
                        hrafnspan_proto::linkcode::now_unix(),
                    )?;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    offer.check_reply(&reply)?;
    let peer = hrafnspan_punch::punch_with_prediction(
        &socket,
        reply.candidates(),
        offer.punch_nonce(),
        deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_secs(45)),
    )?;
    tracing::info!(event="offline_punch_ready", peer=%hrafnspan_punch::redact_addr(peer),
        local_port=socket.local_addr()?.port(), "离线双向打洞完成，准备 QUIC 鉴权");
    Ok(Prepared {
        socket,
        controller: *reply.public_key(),
    })
}
