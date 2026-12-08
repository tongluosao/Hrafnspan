//! Unified signed invitation, live rotation and persistent trust against the real agent.
//! Synthetic capture and dry-run input keep this independent of the user's desktop.
#![cfg(windows)]

use hrafnspan_client::{Client, ClientConfig, ClientEvent};
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Agent {
    child: Child,
    root: PathBuf,
}
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!(
                "invitation test evidence retained at {}",
                self.root.display()
            );
        } else {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }
}

async fn frame(client: &mut Client) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match client
                .next_event()
                .await
                .expect("receive authenticated stream")
            {
                ClientEvent::Frame(frame) => {
                    assert_eq!((frame.width, frame.height), (320, 240));
                    return;
                }
                ClientEvent::Closed | ClientEvent::Kicked(_) => panic!("stream ended unexpectedly"),
                _ => {}
            }
        }
    })
    .await
    .expect("first frame deadline");
}

async fn connect_ready(cfg: &ClientConfig) -> Client {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect(cfg).await {
            Ok(client) => return client,
            Err(error) => {
                assert!(!error.is_auth_error(), "paired identity rejected: {error}");
                assert!(
                    Instant::now() < deadline,
                    "agent teardown deadline: {error}"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn connect_code_ready(
    cfg: &ClientConfig,
    text: &str,
) -> Result<(Client, hrafnspan_proto::linkcode::LinkCode, String), hrafnspan_client::ClientError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect_code(cfg, text, Duration::from_secs(3)).await {
            Ok(client) => return Ok(client),
            Err(error) if error.is_auth_error() || Instant::now() >= deadline => return Err(error),
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

async fn command(pipe: &str, text: &str) -> String {
    use tokio::net::windows::named_pipe::ClientOptions;
    let mut connection = None;
    for _ in 0..30 {
        if let Ok(opened) = ClientOptions::new().open(pipe) {
            connection = Some(opened);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut connection = connection.expect("control pipe ready");
    connection
        .write_all(format!("{text}\n").as_bytes())
        .await
        .unwrap();
    let mut reply = String::new();
    tokio::time::timeout(
        Duration::from_secs(3),
        connection.read_to_string(&mut reply),
    )
    .await
    .unwrap()
    .unwrap();
    reply
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_qr_pairs_rotates_without_disconnect_and_retains_trust() {
    invitation_transport(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_quic_qr_selects_transport_and_retains_trust() {
    invitation_transport(true).await;
}

async fn invitation_transport(quic: bool) {
    // Windows can reserve different dynamic ranges for UDP and TCP. Reserve
    // with the transport being tested, rather than assuming a free TCP port
    // is also usable by a QUIC listener.
    let port = if quic {
        std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    } else {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let root = std::env::temp_dir().join(format!(
        "hrafnspan-invitation-{}-{port}",
        std::process::id()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let pipe_name = format!("hrafnspan.invitation.test.{}.{port}", std::process::id());
    let pipe = format!(r"\\.\pipe\{pipe_name}");
    let stdout = std::fs::File::create(root.join("stdout.log")).unwrap();
    let stderr = std::fs::File::create(root.join("stderr.log")).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_hrafnspan-agent"))
        .args([
            "--listen",
            &format!("127.0.0.1:{port}"),
            "--transport",
            if quic { "quic" } else { "tcp" },
            "--capture",
            "synthetic",
            "--width",
            "320",
            "--height",
            "240",
            "--input",
            "dry-run",
            "--audio",
            "off",
            "--voice-play",
            "off",
            "--clipboard",
            "off",
            "--encoder",
            "software",
            "--cursor",
            "off",
            "--keep-awake",
            "off",
            "--discover",
            "off",
            "--mdns",
            "off",
            "--display-mode",
            "off",
            "--virtual-display",
            "off",
            "--link-code",
            "on",
            "--control-pipe",
            &pipe_name,
            "--data-dir",
            &root.join("host").to_string_lossy(),
        ])
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr))
        .spawn()
        .unwrap();
    let mut agent = Agent {
        child,
        root: root.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    let original = loop {
        let text = std::fs::read_to_string(root.join("stdout.log")).unwrap_or_default();
        if let Some(code) = text.lines().find_map(|l| l.strip_prefix("LINK_CODE=")) {
            break code.to_string();
        }
        assert!(
            Instant::now() < deadline,
            "agent startup deadline: {}",
            std::fs::read_to_string(root.join("stderr.log")).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(original.starts_with("OR3-"));
    let before = hrafnspan_linkcode::parse_invitation(&original).unwrap();
    assert!(before.pair_code.is_some());
    assert!(before.tls.is_some());
    assert_eq!(before.quic, Some(quic));
    let cfg = ClientConfig {
        identity_path: Some(root.join("controller.bin")),
        pin_dir: Some(root.join("pins")),
        clipboard: false,
        fps: 10,
        max_kbps: 20000,
        ..Default::default()
    };
    // A correctly signed invitation with the wrong endpoint certificate must
    // fail before it can disclose its pairing proof or add a trusted identity.
    let host_identity = hrafnspan_auth::DeviceIdentity::from_bytes(
        &std::fs::read(root.join("host/identity.bin")).unwrap(),
    )
    .unwrap();
    let mut wrong_tls = before.tls.unwrap();
    wrong_tls.certificate[0] ^= 1;
    let wrong_endpoint = hrafnspan_linkcode::invitation::encode_bound_transport(
        &host_identity.public_key(),
        wrong_tls,
        quic,
        &before.code,
        before.pair_code.as_deref(),
        |m| host_identity.sign(m),
    )
    .unwrap();
    assert!(
        Client::connect_code(&cfg, &wrong_endpoint, Duration::from_secs(2))
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read_dir(root.join("host/trusted"))
            .unwrap()
            .count(),
        0
    );
    assert!(!root.join("pins").exists());
    let (mut client, _, address) = Client::connect_code(&cfg, &original, Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(
        client.transport() == hrafnspan_client::Transport::Quic,
        quic
    );
    assert_eq!(
        client.peer_ip(),
        Some(address.parse::<std::net::SocketAddr>().unwrap().ip())
    );
    frame(&mut client).await;
    let same_pid = agent.child.id();
    let reply = command(&pipe, "newcode").await;
    let renewed = reply
        .lines()
        .find_map(|l| l.strip_prefix("CODE="))
        .expect("renewed invitation");
    let after = hrafnspan_linkcode::parse_invitation(renewed).unwrap();
    assert_eq!(before.public_key, after.public_key);
    assert_ne!(before.pair_code, after.pair_code);
    for _ in 0..3 {
        frame(&mut client).await;
    }
    assert_eq!(agent.child.id(), same_pid);
    assert!(agent.child.try_wait().unwrap().is_none());
    client.shutdown().await;

    // Previously authenticated identity still works without an invitation or code.
    let paired_cfg = ClientConfig {
        connect: address,
        transport: if quic {
            hrafnspan_client::Transport::Quic
        } else {
            hrafnspan_client::Transport::Tcp
        },
        ..cfg.clone()
    };
    let mut paired = connect_ready(&paired_cfg).await;
    frame(&mut paired).await;
    paired.shutdown().await;

    // A new identity cannot use the replaced first-use secret.
    let fresh = ClientConfig {
        identity_path: Some(root.join("fresh.bin")),
        ..cfg
    };
    let rejected = connect_code_ready(&fresh, &original)
        .await
        .err()
        .expect("old invitation must be rejected");
    assert!(
        rejected.is_auth_error(),
        "expected replaced pairing secret rejection, got {rejected}"
    );
    let (mut newly_paired, _, _) = connect_code_ready(&fresh, renewed).await.unwrap();
    frame(&mut newly_paired).await;
    newly_paired.shutdown().await;
}
