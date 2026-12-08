//! TLS 通道的真机回环测试：加密传输、首连指纹记录、指纹不匹配被拒。

use std::sync::Arc;

use hrafnspan_tls::{
    accept, client_config, connect, fingerprint, looks_like_tls, server_config, TlsIdentity,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// 每个测试用独立目录，避免互相踩到证书文件。
fn ident_dir(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("hrafnspan-tls-test-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

#[tokio::test]
async fn encrypted_roundtrip_and_tofu_fingerprint() {
    let dir = ident_dir("roundtrip");
    let identity = TlsIdentity::load_or_create(&dir).expect("生成身份");
    let server_cfg = server_config(&identity).expect("服务端配置");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");
    let expect_fp = identity.fingerprint;

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("接受");
        let mut tls = accept(stream, server_cfg).await.expect("服务端握手");
        let mut buf = [0u8; 5];
        tls.read_exact(&mut buf).await.expect("读明文");
        assert_eq!(&buf, b"hello", "对端读到的必须是解密后的字节");
        tls.write_all(b"world").await.expect("写回应");
        tls.flush().await.expect("冲刷");
    });

    let (cfg, recorder) = client_config(None).expect("客户端配置");
    let raw = tokio::net::TcpStream::connect(addr).await.expect("连 TCP");
    let mut tls = connect(raw, Arc::clone(&cfg)).await.expect("客户端握手");
    tls.write_all(b"hello").await.expect("写");
    tls.flush().await.expect("冲刷");
    let mut buf = [0u8; 5];
    tls.read_exact(&mut buf).await.expect("读回应");
    assert_eq!(&buf, b"world");

    server.await.expect("服务端任务");
    assert_eq!(
        recorder.observed(),
        Some(expect_fp),
        "首连必须记录对端证书指纹，供下次固定"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn connection_rejected_when_fingerprint_changed() {
    let dir = ident_dir("pinmismatch");
    let identity = TlsIdentity::load_or_create(&dir).expect("生成身份");
    let server_cfg = server_config(&identity).expect("服务端配置");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听");
    let addr = listener.local_addr().expect("地址");

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("接受");
        // 服务端握手会失败（客户端主动中止），这里只要求不 panic。
        let _ = accept(stream, server_cfg).await;
    });

    // 故意用一个错误的指纹（真实指纹取反一位）。
    let mut wrong = fingerprint(&identity.cert_der);
    wrong[0] ^= 0xFF;
    let (cfg, _recorder) = client_config(Some(wrong)).expect("客户端配置");
    let raw = tokio::net::TcpStream::connect(addr).await.expect("连 TCP");
    let err = match connect(raw, cfg).await {
        Ok(_) => panic!("指纹不匹配时必须拒绝"),
        Err(e) => e,
    };
    let msg = err.to_string();
    assert!(
        msg.contains("指纹") || msg.contains("证书"),
        "错误信息应说明是指纹问题: {msg}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn identity_is_stable_across_reloads() {
    let dir = ident_dir("stable");
    let a = TlsIdentity::load_or_create(&dir).expect("首次生成");
    let b = TlsIdentity::load_or_create(&dir).expect("再次加载");
    assert_eq!(a.fingerprint, b.fingerprint, "同一目录必须复用同一张证书");
    assert_eq!(a.cert_der, b.cert_der);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tls_record_detection() {
    assert!(looks_like_tls(0x16), "0x16 是 TLS 握手记录");
    assert!(!looks_like_tls(0x00));
    assert!(!looks_like_tls(0x4F), "0x4F 是视频帧魔数首字节，不能被误判");
}
