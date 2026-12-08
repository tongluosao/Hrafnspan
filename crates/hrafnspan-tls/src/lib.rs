//! TLS 通道：给 TCP 连接套一层加密，并对被控端自签证书做首次信任（TOFU）指纹固定——指纹变了即拒绝，而不是静默接受一张新证书。
//! 点对点软件没有域名也没有 CA；TLS 只负责管道未被旁听/篡改，「对面是不是那台机器」由 `hrafnspan-auth` 的 Ed25519 挑战应答回答：首连靠配对码，之后靠指纹固定 + 设备公钥免码登录。
//! 本模块只产出 `TlsStream<TcpStream>`，交给 `hrafnspan-transport` 的 `Connection::from_stream`，帧格式与分片逻辑不变。

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::ring as provider_ring;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream as ClientTlsStream;
use tokio_rustls::server::TlsStream as ServerTlsStream;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// 证书（DER）与私钥（PKCS#8 DER）在数据目录里的固定文件名。
const CERT_FILE: &str = "tls-cert.der";
const KEY_FILE: &str = "tls-key.der";

/// TLS 握手的服务器名占位符（自签证书里写的是同一串）；服务端不校验、客户端只当 SNI，真正的身份校验在应用层。
pub const SERVER_NAME: &str = "hrafnspan.local";

const SESSION_EXPORTER_LABEL: &[u8] = b"EXPORTER-Hrafnspan-session-broker-v1";
const SESSION_EXPORTER_CONTEXT: &[u8] = b"per-connection helper authorization";

/// Derive a secret unique to this TLS connection, shared only by its endpoints.
/// This binds a local service grant to its backend connection, not a listener.
pub fn client_channel_binding(stream: &ClientTlsStream<TcpStream>) -> Result<[u8; 32], TlsError> {
    Ok(stream.get_ref().1.export_keying_material(
        [0; 32],
        SESSION_EXPORTER_LABEL,
        Some(SESSION_EXPORTER_CONTEXT),
    )?)
}

pub fn server_channel_binding(stream: &ServerTlsStream<TcpStream>) -> Result<[u8; 32], TlsError> {
    Ok(stream.get_ref().1.export_keying_material(
        [0; 32],
        SESSION_EXPORTER_LABEL,
        Some(SESSION_EXPORTER_CONTEXT),
    )?)
}

/// 证书指纹：SHA-256(证书 DER)。
pub fn fingerprint(cert_der: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(cert_der);
    hasher.finalize().into()
}

/// 指纹的十六进制展示形式（日志里给人看，取前 8 字节足够区分）。
pub fn fingerprint_short(fp: &[u8; 32]) -> String {
    let mut s = String::with_capacity(23);
    for b in &fp[..8] {
        s.push_str(&format!("{b:02x}"));
        s.push(':');
    }
    s.pop();
    s
}

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("证书生成失败: {0}")]
    Generate(#[from] rcgen::Error),
    #[error("TLS 配置失败: {0}")]
    Config(#[from] rustls::Error),
    #[error("证书指纹与固定值不一致：对端证书变了，或有人在中间转发")]
    PinMismatch,
    #[error("TLS 握手失败: {0}")]
    Handshake(String),
}

/// 被控端的证书身份（自签证书 + 私钥），首次使用时生成并落盘复用。
#[derive(Debug, Clone)]
pub struct TlsIdentity {
    pub cert_der: Vec<u8>,
    pub key_der: Vec<u8>,
    pub fingerprint: [u8; 32],
    pub dir: PathBuf,
}

impl TlsIdentity {
    /// 从目录加载；不存在就生成一对新的自签证书并写入。私钥由当前用户目录 ACL 保护。
    /// 换机器或删目录会生成新证书，控制端下次连接因指纹变化报错——预期行为，重新配对即可。
    pub fn load_or_create(dir: &Path) -> Result<Self, TlsError> {
        std::fs::create_dir_all(dir)?;
        let cert_path = dir.join(CERT_FILE);
        let key_path = dir.join(KEY_FILE);
        if cert_path.exists() && key_path.exists() {
            let cert_der = std::fs::read(&cert_path)?;
            let key_der = std::fs::read(&key_path)?;
            if !cert_der.is_empty() && !key_der.is_empty() {
                return Ok(Self {
                    fingerprint: fingerprint(&cert_der),
                    cert_der,
                    key_der,
                    dir: dir.to_path_buf(),
                });
            }
            tracing::warn!(dir = %dir.display(), "TLS 证书文件为空，重新生成");
        }

        let ck = rcgen::generate_simple_self_signed(vec![SERVER_NAME.to_string()])?;
        let cert_der = ck.cert.der().to_vec();
        let key_der = ck.key_pair.serialize_der();
        std::fs::write(&cert_path, &cert_der)?;
        std::fs::write(&key_path, &key_der)?;
        let fingerprint = fingerprint(&cert_der);
        tracing::info!(
            fingerprint = %fingerprint_short(&fingerprint),
            "已生成新的 TLS 自签证书"
        );
        Ok(Self {
            cert_der,
            key_der,
            fingerprint,
            dir: dir.to_path_buf(),
        })
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(provider_ring::default_provider())
}

/// 服务端配置：只出自己那张自签证书，不要求客户端证书（身份由应用层鉴权）。
pub fn server_config(identity: &TlsIdentity) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    Ok(Arc::new(server_config_alpn(identity, &[])?))
}

/// 同上，但声明 ALPN：QUIC 强制要求协商 ALPN（RFC 9001 §8.1），TCP 上的 TLS 传空数组即可；返回裸配置是因为 quinn 要求按值接收。
pub fn server_config_alpn(
    identity: &TlsIdentity,
    alpn: &[&[u8]],
) -> Result<rustls::ServerConfig, TlsError> {
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)?;
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(cfg)
}

/// 客户端验证器：只认指纹，不认 CA；`expected = None` 表示首次连接（TOFU），接受并把观察到的指纹记进 `seen`。
#[derive(Debug)]
struct PinningVerifier {
    expected: Option<[u8; 32]>,
    seen: Arc<Mutex<Option<[u8; 32]>>>,
}

/// 取回"本次握手观察到的证书指纹"，供首连时落盘。
#[derive(Debug, Clone)]
pub struct PinRecorder {
    seen: Arc<Mutex<Option<[u8; 32]>>>,
}

impl PinRecorder {
    /// 本次握手里对端证书的指纹。握手未走到验证阶段时为 None。
    pub fn observed(&self) -> Option<[u8; 32]> {
        self.seen.lock().ok().and_then(|g| *g)
    }
}

impl ServerCertVerifier for PinningVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let fp = fingerprint(end_entity.as_ref());
        if let Ok(mut seen) = self.seen.lock() {
            *seen = Some(fp);
        }
        match self.expected {
            None => Ok(ServerCertVerified::assertion()),
            Some(expected) if expected == fp => Ok(ServerCertVerified::assertion()),
            Some(_) => Err(rustls::Error::General(
                "证书指纹不匹配：对端证书已变化".to_string(),
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        // 仍然做签名验证：否则攻击者可以复制一张公开证书、再配自己的临时密钥完成握手
        // （TLS 1.3 只靠 CertificateVerify 把证书与密钥绑定）。
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// 客户端配置 + 指纹记录器。
pub fn client_config(
    expected: Option<[u8; 32]>,
) -> Result<(Arc<rustls::ClientConfig>, PinRecorder), TlsError> {
    let (cfg, rec) = client_config_alpn(expected, &[])?;
    Ok((Arc::new(cfg), rec))
}

/// 同上，但声明 ALPN（QUIC 必需）。返回裸配置，理由见 server_config_alpn。
pub fn client_config_alpn(
    expected: Option<[u8; 32]>,
    alpn: &[&[u8]],
) -> Result<(rustls::ClientConfig, PinRecorder), TlsError> {
    let seen = Arc::new(Mutex::new(None));
    let verifier = PinningVerifier {
        expected,
        seen: Arc::clone(&seen),
    };
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok((cfg, PinRecorder { seen }))
}

/// 首字节 0x16 是 TLS Handshake 记录，据此区分加密连接与明文连接。
pub fn looks_like_tls(first_byte: u8) -> bool {
    first_byte == 0x16
}

/// 服务端握手：把裸 TCP 流升级成 TLS 流。
pub async fn accept(
    stream: TcpStream,
    cfg: Arc<rustls::ServerConfig>,
) -> Result<ServerTlsStream<TcpStream>, TlsError> {
    TlsAcceptor::from(cfg)
        .accept(stream)
        .await
        .map_err(|e| TlsError::Handshake(e.to_string()))
}

/// 客户端握手：传入 `client_config` 返回的同一个 `PinRecorder`，握手后可读指纹。
pub async fn connect(
    stream: TcpStream,
    cfg: Arc<rustls::ClientConfig>,
) -> Result<ClientTlsStream<TcpStream>, TlsError> {
    let name = ServerName::try_from(SERVER_NAME.to_string())
        .map_err(|e| TlsError::Handshake(format!("服务器名非法: {e}")))?;
    TlsConnector::from(cfg)
        .connect(name, stream)
        .await
        .map_err(|e| TlsError::Handshake(e.to_string()))
}

/// 服务端自动识别结果：同一监听端口上可能既有加密连接，也有旧的明文客户端。
#[allow(clippy::large_enum_variant)]
pub enum Accepted {
    /// 已升级为 TLS。
    Tls(ServerTlsStream<TcpStream>),
    /// 对端说的是明文协议（首字节不是 TLS 记录）。
    Plain(TcpStream),
}

/// 窥探首字节判断对端是否在说 TLS：用 `peek` 而不是先读后塞回；TLS 记录首字节必须是 0x16，明文协议首字节是长度前缀高位（正常远小于 0x16），两者不会撞。
pub async fn detect(stream: &TcpStream) -> Result<bool, TlsError> {
    detect_with_timeout(stream, std::time::Duration::from_secs(5)).await
}

/// 带自定义等待上限的首字节探测：中继模式下这条 TCP 已连上但控制端可能还没开始配对，5 秒判死会把「被控端先启动、控制端稍后连」变成反复重连。
pub async fn detect_with_timeout(
    stream: &TcpStream,
    wait: std::time::Duration,
) -> Result<bool, TlsError> {
    let mut first = [0u8; 1];
    let n = tokio::time::timeout(wait, stream.peek(&mut first))
        .await
        .map_err(|_| TlsError::Handshake("等待对端首字节超时".to_string()))??;
    if n == 0 {
        return Err(TlsError::Handshake("对端在握手前关闭了连接".to_string()));
    }
    Ok(looks_like_tls(first[0]))
}

/// 按首字节决定走 TLS 还是明文；`require_tls = true` 时明文客户端被拒绝，用于「必须加密」的部署。
pub async fn accept_auto(
    stream: TcpStream,
    cfg: Arc<rustls::ServerConfig>,
    require_tls: bool,
) -> Result<Accepted, TlsError> {
    accept_auto_with_timeout(stream, cfg, require_tls, std::time::Duration::from_secs(5)).await
}

/// 同 `accept_auto`，但首字节探测使用调用方给的等待上限（中继模式要更长）。
pub async fn accept_auto_with_timeout(
    stream: TcpStream,
    cfg: Arc<rustls::ServerConfig>,
    require_tls: bool,
    detect_wait: std::time::Duration,
) -> Result<Accepted, TlsError> {
    if detect_with_timeout(&stream, detect_wait).await? {
        Ok(Accepted::Tls(accept(stream, cfg).await?))
    } else if require_tls {
        Err(TlsError::Handshake(
            "对端使用明文连接，但本端要求 TLS".to_string(),
        ))
    } else {
        Ok(Accepted::Plain(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_exporter_matches_both_endpoints_and_changes_for_every_connection() {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-exporter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let identity = TlsIdentity::load_or_create(&dir).unwrap();
        let server_cfg = server_config(&identity).unwrap();
        let mut listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut previous = None;
        for _ in 0..2 {
            let server_cfg = server_cfg.clone();
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let tls = accept(stream, server_cfg).await.unwrap();
                let binding = server_channel_binding(&tls).unwrap();
                (listener, binding)
            });
            let (cfg, _) = client_config(Some(identity.fingerprint)).unwrap();
            let stream = connect(TcpStream::connect(addr).await.unwrap(), cfg)
                .await
                .unwrap();
            let binding = client_channel_binding(&stream).unwrap();
            let (returned, peer) = server.await.unwrap();
            assert_eq!(binding, peer);
            assert_ne!(binding, [0; 32]);
            assert_ne!(
                Some(binding),
                previous,
                "a grant must not survive a fresh TLS handshake"
            );
            previous = Some(binding);
            // Move the listener back out of the server task for the next handshake.
            listener = returned;
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn detect_with_custom_timeout_reports_wait_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap().0 });
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let server = accept.await.unwrap();
        let err = detect_with_timeout(&server, std::time::Duration::from_millis(50))
            .await
            .unwrap_err();
        assert!(
            format!("{err}").contains("等待对端首字节超时"),
            "自定义等待上限必须真的生效: {err}"
        );
    }
}
