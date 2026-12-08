//! File exchange replaces signaling. STUN is a reflector only; the same UDP
//! bindings must carry punch probes, QUIC authentication and decoded video.
#![cfg(windows)]
use hrafnspan_client::{ClientConfig, ClientEvent};
use hrafnspan_linkcode::offline::Exchange;
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Agent {
    child: Child,
    root: PathBuf,
}
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if !std::thread::panicking() {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

#[test]
fn mobile_session_exposes_its_actual_route_after_offline_qr_authentication() {
    use hrafnspan_mobile::*;
    use std::ffi::{c_char, CString};
    let root = std::env::temp_dir().join(format!(
        "hrafnspan-offline-mobile-{}-{}",
        std::process::id(),
        hrafnspan_proto::linkcode::now_unix()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap()).unwrap();
    let log = std::fs::File::create(root.join("host.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hrafnspan-agent"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--transport",
            "quic",
            "--capture",
            "synthetic",
            "--width",
            "320",
            "--height",
            "240",
            "--encoder",
            "software",
            "--input",
            "off",
            "--audio",
            "off",
            "--clipboard",
            "off",
            "--discover",
            "off",
            "--mdns",
            "off",
            "--display-mode",
            "off",
            "--virtual-display",
            "off",
            "--data-dir",
            &root.join("host").to_string_lossy(),
            "--offline-offer",
            &root.join("offer.txt").to_string_lossy(),
            "--offline-return",
            &root.join("return.txt").to_string_lossy(),
            "--stun",
            &stun.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    let mut agent = Agent {
        child,
        root: root.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(25);
    let offer = loop {
        if let Ok(offer) = Exchange::read_file(
            &root.join("offer.txt"),
            hrafnspan_proto::linkcode::now_unix(),
        ) {
            break offer;
        }
        assert!(agent.child.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    };
    let stun = CString::new(stun.to_string()).unwrap();
    let code = CString::new(offer.encode()).unwrap();
    let hint = CString::new(offer.candidates()[0].to_string()).unwrap();
    let data = CString::new(root.join("mobile").to_string_lossy().as_bytes()).unwrap();
    unsafe {
        // Offline QR must use the configured STUN even with the relay disabled.
        assert_eq!(
            orm_set_relay(
                std::ptr::null(),
                std::ptr::null(),
                stun.as_ptr(),
                std::ptr::null()
            ),
            0
        );
        let session = orm_session_new();
        struct Session(*mut OrSession);
        impl Drop for Session {
            fn drop(&mut self) {
                unsafe {
                    orm_stop(self.0);
                    orm_free(self.0);
                }
            }
        }
        let _session = Session(session);
        assert_eq!(
            orm_connect_code(
                session,
                code.as_ptr(),
                hint.as_ptr(),
                data.as_ptr(),
                std::ptr::null(),
                10,
                8000,
                2
            ),
            0
        );
        let mut buffer = vec![0 as c_char; 1601];
        loop {
            let n = orm_offline_return(session, buffer.as_mut_ptr(), buffer.len() as i32);
            if n > 0 {
                let bytes = std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), n as usize);
                let mut returned = bytes.to_vec();
                returned.push(b'\n');
                std::fs::write(root.join("return.txt"), returned).unwrap();
                break;
            }
            assert!(Instant::now() < deadline, "mobile return code deadline");
            std::thread::sleep(Duration::from_millis(50));
        }
        loop {
            let n = orm_connected_target(session, buffer.as_mut_ptr(), buffer.len() as i32);
            if n > 0 {
                let bytes = std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), n as usize);
                assert_eq!(
                    std::str::from_utf8(bytes).unwrap(),
                    format!("quic://{}", offer.candidates()[0])
                );
                break;
            }
            assert!(
                Instant::now() < deadline,
                "mobile connected target deadline"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        drop(_session);
        std::thread::sleep(Duration::from_millis(200));
        let fresh = orm_session_new();
        let _fresh = Session(fresh);
        let target = CString::new(format!("quic://{}", offer.candidates()[0])).unwrap();
        assert_eq!(
            orm_connect(
                fresh,
                target.as_ptr(),
                data.as_ptr(),
                std::ptr::null(),
                10,
                8000,
                2
            ),
            0
        );
        loop {
            let mut stats = OrStats::default();
            assert_eq!(orm_stats(fresh, &mut stats), 0);
            if stats.state == STATE_STREAMING {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fresh mobile session must reconnect without its invitation or pair code; state={}",
                stats.state
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_offline_exchange_uses_retained_udp_socket_and_receives_real_quic_frames() {
    let root = std::env::temp_dir().join(format!(
        "hrafnspan-offline-{}-{}",
        std::process::id(),
        hrafnspan_proto::linkcode::now_unix()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let stun = hrafnspan_relay::spawn_stun_server("127.0.0.1:0".parse().unwrap()).unwrap();
    let log = std::fs::File::create(root.join("host.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hrafnspan-agent"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--transport",
            "quic",
            "--capture",
            "synthetic",
            "--width",
            "320",
            "--height",
            "240",
            "--encoder",
            "software",
            "--input",
            "off",
            "--audio",
            "off",
            "--clipboard",
            "off",
            "--discover",
            "off",
            "--mdns",
            "off",
            "--display-mode",
            "off",
            "--virtual-display",
            "off",
            "--data-dir",
            &root.join("host").to_string_lossy(),
            "--offline-offer",
            &root.join("offer.txt").to_string_lossy(),
            "--offline-return",
            &root.join("return.txt").to_string_lossy(),
            "--stun",
            &stun.to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(log))
        .spawn()
        .unwrap();
    let mut agent = Agent {
        child,
        root: root.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(25);
    let offer = loop {
        if let Ok(offer) = Exchange::read_file(
            &root.join("offer.txt"),
            hrafnspan_proto::linkcode::now_unix(),
        ) {
            break offer;
        }
        assert!(
            agent.child.try_wait().unwrap().is_none(),
            "host exited: {}",
            std::fs::read_to_string(root.join("host.log")).unwrap_or_default()
        );
        assert!(Instant::now() < deadline, "offer deadline");
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let cfg = ClientConfig {
        identity_path: Some(root.join("controller.bin")),
        pin_dir: Some(root.join("pins")),
        codec: hrafnspan_proto::CodecId::H264AnnexB,
        clipboard: false,
        fps: 10,
        max_kbps: 8000,
        ..Default::default()
    };
    assert!(
        offer.tls().is_some(),
        "new offline offers must bind their TLS endpoint"
    );
    let prepared = hrafnspan_client::offline::prepare(&cfg, &offer.encode(), &stun.to_string())
        .await
        .unwrap();
    prepared.write_return(&root.join("return.txt")).unwrap();
    let reply = Exchange::read_file(
        &root.join("return.txt"),
        hrafnspan_proto::linkcode::now_unix(),
    )
    .unwrap();
    offer.check_reply(&reply).unwrap();
    let used = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
    let calls = used.clone();
    let factory: hrafnspan_client::DecoderFactory = std::sync::Arc::new(move |cfg| {
        calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        hrafnspan_codec::create_decoder(hrafnspan_proto::CodecId::H264AnnexB, cfg)
    });
    let mut client = tokio::time::timeout(
        Duration::from_secs(15),
        prepared.connect_with(Duration::from_secs(10), Some(factory)),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(client.route(), "punch");
    assert_eq!(client.peer_pubkey(), offer.public_key());
    let actual: std::net::SocketAddr = client.connected_target().parse().unwrap();
    let connected_cfg = ClientConfig {
        connect: actual.to_string(),
        ..cfg.clone()
    };
    assert_eq!(
        hrafnspan_client::Client::saved_certificate(&connected_cfg),
        Some(offer.tls().unwrap().certificate)
    );
    assert_eq!(
        actual,
        offer.candidates()[0],
        "QUIC must reach the STUN-observed binding"
    );
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut frames = 0;
        while frames < 3 {
            match client.next_event().await.unwrap() {
                ClientEvent::Frame(frame) => {
                    assert_eq!((frame.width, frame.height), (320, 240));
                    frames += 1;
                }
                ClientEvent::Closed | ClientEvent::Kicked(_) => panic!("offline stream ended"),
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    let route = client.retained_quic_route().unwrap();
    client.shutdown().await;
    drop(client);
    // Reconnect through the retained binding without the now-consumed offer
    // or its pairing secret. The host's durable controller trust is enough.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut reconnected = tokio::time::timeout(Duration::from_secs(10), route.connect(&cfg, None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reconnected.peer_pubkey(), offer.public_key());
    assert_eq!(reconnected.route(), "punch");
    tokio::time::timeout(Duration::from_secs(8), async {
        loop {
            if matches!(
                reconnected.next_event().await.unwrap(),
                ClientEvent::Frame(_)
            ) {
                break;
            }
        }
    })
    .await
    .unwrap();
    reconnected.shutdown().await;
    assert!(
        used.load(std::sync::atomic::Ordering::Relaxed) > 0,
        "offline connection must use the supplied mobile decoder factory"
    );
    let log = std::fs::read_to_string(root.join("host.log")).unwrap();
    assert!(log.contains("offline_punch_ready"));
}
