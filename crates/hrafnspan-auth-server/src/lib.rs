//! 被控端鉴权：设备身份、授权列表、配对与免码校验。
//!
//! 这里只做三件事：
//! 1. 保存/加载设备身份（`identity.bin`，当前明文，DPAPI 见 TODO）；
//! 2. 维护已授权控制端公钥目录（`trusted/<client_id>.bin`）；
//! 3. 在握手阶段发挑战、验证明文证明。
//!
//! 连接类型是泛型的：明文 TCP 与 TLS 走完全相同的鉴权流程。

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{info, warn};

use hrafnspan_auth::{
    derive_pair_key, random_bytes, verify_client_signature, verify_pair_proof, Argon2Params,
    DeviceIdentity, NONCE_LEN, SALT_LEN,
};
use hrafnspan_proto::{Argon2Wire, AuthChallenge, AuthResponse, AuthResult, Hello, Message};
use hrafnspan_transport::Connection;

/// 配对码有效期：过期后只能通过已授权设备免码连接，或重启被控端换码。
const PAIR_CODE_TTL: Duration = Duration::from_secs(10 * 60);
/// 单次鉴权握手的超时：防止半连接把接受循环卡住。
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
/// 同一来源 IP 连续失败多少次后开始退避。
const FAILS_BEFORE_BACKOFF: u32 = 3;
/// 退避上限。
const MAX_BACKOFF: Duration = Duration::from_secs(60);

/// 账号模式下最多同时记住多少条"信令服务器证明过的对端公钥"。
/// 一次会话一条，留一点重叠余量即可，不随运行时间增长。
const MAX_ACCOUNT_PEERS: usize = 8;

struct SessionPeer {
    request: u64,
    client_id: [u8; 16],
    public_key: [u8; 32],
    channel_binding: [u8; 32],
    expires: Instant,
}

/// 鉴权配置与状态。
pub struct AuthContext {
    enabled: bool,
    identity: DeviceIdentity,
    invitation: std::sync::Mutex<(Option<String>, Instant)>,
    tls_binding: std::sync::Mutex<Option<hrafnspan_linkcode::invitation::TlsBinding>>,
    invitation_quic: std::sync::atomic::AtomicBool,
    trust_dir: PathBuf,
    /// 每次连接都要配对码：已授权记录既不用于免码，也不会新增。
    pair_each_time: bool,
    /// 账号模式：信令服务器已经证明过归属的对端公钥。
    /// 只放内存、不落盘：它是"这一次会话"的凭证，不是永久授权。
    account_peers: std::sync::Mutex<Vec<[u8; 32]>>,
    session_peers: std::sync::Mutex<Vec<SessionPeer>>,
    /// 新控制端配对成功（trusted/ 落盘）后通知一次：presence 上报线程据此立即补报。
    /// 只传唤醒信号、不传状态——allow 列表永远现读目录，免得出现两份真相。
    pairing_notified: Arc<tokio::sync::Notify>,
}

impl AuthContext {
    /// 打开数据目录并准备好身份。`pair_code` 为 None 时自动生成一个。
    pub fn load(data_dir: &Path, pair_code: Option<String>, enabled: bool) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("无法创建数据目录 {}", data_dir.display()))?;
        let identity_path = data_dir.join("identity.bin");
        let identity = match std::fs::read(&identity_path) {
            Ok(bytes) => DeviceIdentity::from_bytes(&bytes).with_context(|| {
                format!(
                    "设备身份文件损坏（{}），请删除后重新配对",
                    identity_path.display()
                )
            })?,
            Err(_) => {
                let id = DeviceIdentity::generate();
                std::fs::write(&identity_path, id.to_bytes())
                    .with_context(|| format!("无法写入设备身份 {}", identity_path.display()))?;
                info!(path = %identity_path.display(), "已生成新的设备身份");
                id
            }
        };

        let trust_dir = data_dir.join("trusted");
        std::fs::create_dir_all(&trust_dir)
            .with_context(|| format!("无法创建授权目录 {}", trust_dir.display()))?;

        // 没指定配对码时必须自己生成一个：否则开启鉴权的新机器既没有码、也没有已授权设备，
        // 谁也连不上——用户只能改配置或加 --no-auth。
        let pair_code = match pair_code {
            Some(code) => Some(code),
            None if enabled => Some(generate_pair_code()),
            None => None,
        };

        Ok(Self {
            enabled,
            identity,
            invitation: std::sync::Mutex::new((pair_code, Instant::now())),
            tls_binding: std::sync::Mutex::new(None),
            invitation_quic: std::sync::atomic::AtomicBool::new(false),
            trust_dir,
            pair_each_time: false,
            account_peers: std::sync::Mutex::new(Vec::new()),
            session_peers: std::sync::Mutex::new(Vec::new()),
            pairing_notified: Arc::new(tokio::sync::Notify::new()),
        })
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// 要求每次连接都带配对码（不信任已记住的设备，也不记住新设备）。
    ///
    /// 与「撤销授权」的区别：这个是临时的、可逆的；撤销是永久的。
    /// 适用场景：把机器借给别人前想确保对方必须走配对码。
    pub fn set_pair_each_time(&mut self, yes: bool) {
        self.pair_each_time = yes;
    }

    pub fn pair_each_time(&self) -> bool {
        self.pair_each_time
    }

    /// 被控端公钥。连接码指纹与 HelloAck 都从这里取，保证两处永远是同一把钥匙。
    pub fn public_key(&self) -> [u8; 32] {
        self.identity.public_key()
    }

    pub fn device_id(&self) -> [u8; 16] {
        self.identity.device_id()
    }

    pub fn set_tls_certificate(&self, certificate: [u8; 32], quic: bool) {
        self.invitation_quic
            .store(quic, std::sync::atomic::Ordering::Release);
        *self.tls_binding.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(hrafnspan_linkcode::invitation::TlsBinding {
                device_id: self.device_id(),
                certificate,
            });
    }

    pub fn tls_binding(&self) -> Option<hrafnspan_linkcode::invitation::TlsBinding> {
        *self.tls_binding.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 设备私钥签名。presence 的规范化待签串走这里，
    /// 私钥只留在 AuthContext 里，不往外拷。
    pub fn sign_presence(&self, message: &[u8]) -> [u8; 64] {
        self.identity.sign(message)
    }

    /// 订阅「有新控制端完成配对」。presence 上报线程用它在配对成功后立即补报一次。
    pub fn pairing_notified(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.pairing_notified)
    }

    /// 账号模式：把信令服务器证明过的对端公钥挂进来（只在内存，不落盘）。
    ///
    /// 为什么这样就够：会话记录由信令服务器写在账号下，只有那台设备的密钥能读到
    /// 并应答它，所以"这条连接来自该公钥"已经被服务端证明了；握手阶段只要再证明
    /// `Hello.client_pubkey` 的私钥确实在对面手里（签名对得上）即可，不必再输配对码。
    pub fn vouch_account_peer(&self, public_key: [u8; 32]) {
        let mut peers = self
            .account_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !peers.contains(&public_key) {
            peers.push(public_key);
            // 只保留最近几条：会话结束会清，这里兜住异常路径。
            let len = peers.len();
            if len > MAX_ACCOUNT_PEERS {
                peers.drain(..len - MAX_ACCOUNT_PEERS);
            }
        }
        info!(key = %hex(&public_key), "账号模式：已信任信令服务器证明的对端设备");
    }

    /// Only the verified local service channel may supply these grants. They
    /// authorize connection establishment, never become permanent trust files.
    pub fn vouch_session_peer(
        &self,
        request: u64,
        client_id: [u8; 16],
        public_key: [u8; 32],
        channel_binding: [u8; 32],
        ttl: Duration,
    ) -> Result<()> {
        anyhow::ensure!(
            self.enabled
                && request != 0
                && client_id != [0; 16]
                && public_key != [0; 32]
                && channel_binding != [0; 32]
                && !ttl.is_zero()
                && ttl <= Duration::from_secs(60),
            "临时会话授权无效"
        );
        let mut peers = self.session_peers.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        peers.retain(|peer| peer.request != request && peer.expires > now);
        if peers.len() >= MAX_ACCOUNT_PEERS {
            peers.remove(0);
        }
        peers.push(SessionPeer {
            request,
            client_id,
            public_key,
            channel_binding,
            expires: now + ttl,
        });
        Ok(())
    }

    pub fn revoke_session_grant(&self, request: u64) {
        self.session_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|peer| peer.request != request);
    }

    pub fn forget_session_peer(&self, client_id: &[u8], public_key: &[u8]) {
        self.session_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|peer| {
                peer.client_id.as_slice() != client_id || peer.public_key.as_slice() != public_key
            });
    }

    fn session_peer_for(
        &self,
        client_id: &[u8],
        public_key: &[u8],
        binding: Option<[u8; 32]>,
    ) -> Option<[u8; 32]> {
        let binding = binding?;
        let mut peers = self.session_peers.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        peers.retain(|peer| peer.expires > now);
        peers
            .iter()
            .find(|peer| {
                peer.client_id.as_slice() == client_id
                    && peer.public_key.as_slice() == public_key
                    && peer.channel_binding == binding
            })
            .map(|peer| peer.public_key)
    }

    /// 会话结束后收回账号凭证：下次连接必须重新走一次会话应答。
    pub fn forget_account_peers(&self) {
        let mut peers = self
            .account_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !peers.is_empty() {
            peers.clear();
            info!("账号模式：已收回本次会话的对端信任");
        }
    }

    /// Revoke only the departing controller's grant.
    pub fn forget_account_peer(&self, public_key: &[u8]) {
        self.account_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|key| key.as_slice() != public_key);
    }

    /// 这条公钥是否由信令服务器证明过。
    fn account_peer_for(&self, public_key: &[u8]) -> Option<[u8; 32]> {
        if public_key.len() != 32 {
            return None;
        }
        let peers = self
            .account_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        peers.iter().copied().find(|key| key[..] == *public_key)
    }

    /// 当前配对码（已过期则返回 None）。
    pub fn active_pair_code(&self) -> Option<String> {
        let invitation = self.invitation.lock().unwrap_or_else(|e| e.into_inner());
        if invitation.1.elapsed() > PAIR_CODE_TTL {
            None
        } else {
            invitation.0.clone()
        }
    }

    /// Publish a signed invitation, committing its new pairing secret only if
    /// encoding/signing succeeds. No live connection or trust record is changed.
    pub fn signed_invitation(
        &self,
        code: &hrafnspan_proto::linkcode::LinkCode,
        rotate: bool,
    ) -> Result<(String, Option<String>)> {
        self.sign_invitation(code, rotate, false)
    }

    pub fn signed_session_invitation(
        &self,
        code: &hrafnspan_proto::linkcode::LinkCode,
        rotate: bool,
    ) -> Result<(String, Option<String>)> {
        anyhow::ensure!(
            self.tls_binding().is_some(),
            "设备会话邀请必须绑定 TLS 证书"
        );
        self.sign_invitation(code, rotate, true)
    }

    fn sign_invitation(
        &self,
        code: &hrafnspan_proto::linkcode::LinkCode,
        rotate: bool,
        session_broker: bool,
    ) -> Result<(String, Option<String>)> {
        let mut invitation = self.invitation.lock().unwrap_or_else(|e| e.into_inner());
        let pair = if rotate && self.enabled {
            let mut candidate = generate_pair_code();
            while invitation.0.as_deref() == Some(candidate.as_str()) {
                candidate = generate_pair_code();
            }
            Some(candidate)
        } else if invitation.1.elapsed() <= PAIR_CODE_TTL {
            invitation.0.clone()
        } else {
            None
        };
        let text = match self.tls_binding() {
            Some(tls) if session_broker => hrafnspan_linkcode::invitation::encode_session_broker(
                &self.public_key(),
                tls,
                code,
                pair.as_deref(),
                |m| self.identity.sign(m),
            )?,
            Some(tls) => hrafnspan_linkcode::invitation::encode_bound_transport(
                &self.public_key(),
                tls,
                self.invitation_quic
                    .load(std::sync::atomic::Ordering::Acquire),
                code,
                pair.as_deref(),
                |m| self.identity.sign(m),
            )?,
            None => hrafnspan_linkcode::invitation::encode(
                &self.public_key(),
                code,
                pair.as_deref(),
                |m| self.identity.sign(m),
            )?,
        };
        if rotate && self.enabled {
            *invitation = (pair.clone(), Instant::now());
        }
        Ok((text, pair))
    }

    /// An authenticated controller may revoke only its own stored key.
    pub fn revoke_pairing(&self, client_id: &[u8], public_key: &[u8]) -> Result<()> {
        anyhow::ensure!(
            self.enabled && client_id.len() == 16 && public_key.len() == 32,
            "此连接不能撤销配对"
        );
        if let Some(stored) = self.trusted_key(client_id) {
            anyhow::ensure!(stored.as_slice() == public_key, "配对身份不匹配");
            std::fs::remove_file(self.trusted_path(client_id)).context("无法撤销配对")?;
        }
        self.account_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key| key.as_slice() != public_key);
        self.forget_session_peer(client_id, public_key);
        self.pairing_notified.notify_one();
        Ok(())
    }

    fn trusted_path(&self, client_id: &[u8]) -> PathBuf {
        self.trust_dir.join(format!("{}.bin", hex(client_id)))
    }

    pub fn is_trusted(&self, client_id: &[u8], public_key: &[u8]) -> bool {
        client_id.len() == 16
            && public_key.len() == 32
            && self
                .trusted_key(client_id)
                .is_some_and(|key| key.as_slice() == public_key)
    }

    /// 查已授权公钥。文件存在但内容非法时视为未授权（并告警）。
    fn trusted_key(&self, client_id: &[u8]) -> Option<[u8; 32]> {
        let path = self.trusted_path(client_id);
        let bytes = std::fs::read(&path).ok()?;
        if bytes.len() != 32 {
            warn!(path = %path.display(), len = bytes.len(), "授权文件长度不对，已忽略");
            return None;
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&bytes);
        Some(key)
    }

    fn remember(&self, client_id: &[u8], public_key: &[u8]) -> Result<()> {
        let path = self.trusted_path(client_id);
        std::fs::write(&path, public_key)
            .with_context(|| format!("无法写入授权文件 {}", path.display()))?;
        info!(client = %hex(client_id), path = %path.display(), "已授权新的控制端");
        // 通知 presence 上报线程：allow 列表变了，别等满 60 秒的心跳。
        self.pairing_notified.notify_one();
        Ok(())
    }

    /// 执行鉴权握手。返回 Ok(true) 表示通过，Ok(false) 表示被拒绝（已回过 AuthResult）。
    pub async fn authenticate<S>(
        &self,
        conn: &mut Connection<S>,
        hello: &Hello,
        peer: IpAddr,
    ) -> Result<bool>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        if hello.client_id.len() != 16 || hello.client_pubkey.len() != 32 {
            self.deny(conn, "客户端身份格式非法").await?;
            warn!(%peer, "客户端身份格式非法");
            return Ok(false);
        }

        // --pair-each-time：已授权记录不参与免码，凭据必须来自本次配对码。
        let stored = if self.pair_each_time {
            None
        } else {
            self.trusted_key(&hello.client_id)
        };
        // 账号模式兜底：本次会话已由信令服务器证明过这条公钥。--pair-each-time 下不参与，
        // 那个开关的语义是"本次必须用配对码"，不能被任何自动信任绕过。
        let account_vouched = if stored.is_none() && !self.pair_each_time {
            self.account_peer_for(&hello.client_pubkey)
        } else {
            None
        };
        let session_vouched =
            if stored.is_none() && account_vouched.is_none() && !self.pair_each_time {
                self.session_peer_for(
                    &hello.client_id,
                    &hello.client_pubkey,
                    conn.channel_binding(),
                )
            } else {
                None
            };
        let vouched = account_vouched.or(session_vouched);
        let account_mode = vouched.is_some();
        let trusted = stored.or(vouched);
        if trusted
            .as_ref()
            .is_some_and(|key| key.as_slice() != hello.client_pubkey.as_slice())
        {
            self.deny(conn, "声明的公钥与已授权设备不一致").await?;
            return Ok(false);
        }
        let pair_code = self.active_pair_code();

        // 既不是已授权设备，也没有有效配对码：直接拒绝，不泄露设备 id。
        if trusted.is_none() && pair_code.is_none() {
            self.deny(conn, "未授权设备，且配对码已过期").await?;
            warn!(%peer, "拒绝未授权设备（配对码已过期）");
            return Ok(false);
        }
        if account_mode {
            // 只有这个分支需要念一句：用户会问"我没配对过，凭什么是它连上来的"。
            info!(%peer, client = %hex(&hello.client_id), "已验证临时会话授权，免配对码");
        }

        let nonce: [u8; NONCE_LEN] = random_bytes();
        let device_id = self.identity.device_id();
        let (salt, argon2) = if trusted.is_some() {
            (None, None)
        } else {
            let salt: [u8; SALT_LEN] = random_bytes();
            let params = Argon2Params::default();
            (
                Some(salt.to_vec()),
                Some(Argon2Wire {
                    m_kib: params.m_kib,
                    t_cost: params.t_cost,
                    p_cost: params.p_cost,
                }),
            )
        };

        conn.send(&Message::AuthChallenge(AuthChallenge {
            nonce: nonce.to_vec(),
            device_id: device_id.to_vec(),
            salt: salt.clone(),
            argon2,
        }))
        .await
        .context("发送鉴权挑战失败")?;

        let response = match tokio::time::timeout(AUTH_TIMEOUT, conn.recv()).await {
            Ok(Ok(Message::AuthResponse(r))) => r,
            Ok(Ok(other)) => {
                self.deny(conn, "期望鉴权响应").await?;
                warn!(%peer, ?other, "鉴权阶段收到意外消息");
                return Ok(false);
            }
            Ok(Err(e)) => return Err(e).context("读取鉴权响应失败"),
            Err(_) => {
                warn!(%peer, "鉴权超时");
                return Ok(false);
            }
        };

        // 一次握手只能有一个身份：Hello 声明的是谁，AuthResponse 就必须证明是谁。
        // 少了这一条，配对分支按 response.client_id 验 HMAC，却按 hello.client_id 查/写
        // 授权记录——持有有效配对码的人可以在 Hello 里报上别人的 client_id、在自己的 id 上
        // 完成证明，被控端就会给「从未证明过的身份」记一条永久免码授权（也会把审计日志的
        // client= 写成别人的 id）。这里 fail-closed，不做任何"宽容"处理。
        if response.client_id != hello.client_id {
            self.deny(conn, "身份前后不一致").await?;
            warn!(
                %peer,
                hello_client = %hex(&hello.client_id),
                response_client = %hex(&response.client_id),
                "鉴权身份前后不一致，拒绝"
            );
            return Ok(false);
        }

        let ok = self.verify_response(
            &response,
            &nonce,
            &device_id,
            trusted.as_ref(),
            salt.as_deref(),
            pair_code.as_deref(),
        );

        if !ok {
            self.deny(conn, "配对码或设备凭据不正确").await?;
            warn!(%peer, client = %hex(&response.client_id), "鉴权失败");
            return Ok(false);
        }
        // A grant may have expired or been revoked while its challenge was in
        // flight. Recheck immediately before admitting the authenticated peer.
        if session_vouched.is_some()
            && self
                .session_peer_for(
                    &hello.client_id,
                    &hello.client_pubkey,
                    conn.channel_binding(),
                )
                .is_none()
        {
            self.deny(conn, "临时会话授权已失效，请重新选择会话")
                .await?;
            return Ok(false);
        }

        // 首次配对成功：记住这个控制端，之后可以免码连接。
        // --pair-each-time 下不记：那个开关的意思就是「下次还要码」。
        if trusted.is_none() && !self.pair_each_time {
            self.remember(&hello.client_id, &hello.client_pubkey)?;
        }
        conn.send(&Message::AuthResult(AuthResult::ok()))
            .await
            .context("发送鉴权结果失败")?;
        info!(%peer, client = %hex(&hello.client_id), "鉴权通过");
        Ok(true)
    }

    fn verify_response(
        &self,
        response: &AuthResponse,
        nonce: &[u8],
        device_id: &[u8],
        trusted: Option<&[u8; 32]>,
        salt: Option<&[u8]>,
        pair_code: Option<&str>,
    ) -> bool {
        match (trusted, salt, pair_code) {
            (Some(key), _, _) => {
                let pubkey = *key;
                verify_client_signature(&pubkey, nonce, device_id, &response.proof)
            }
            (None, Some(salt), Some(code)) => {
                let params = Argon2Params::default();
                let Ok(pair_key) = derive_pair_key(code, salt, &params) else {
                    return false;
                };
                verify_pair_proof(
                    &pair_key,
                    nonce,
                    &response.client_id,
                    device_id,
                    &response.proof,
                )
            }
            _ => false,
        }
    }

    async fn deny<S>(&self, conn: &mut Connection<S>, reason: &str) -> Result<()>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    {
        let _ = conn
            .send(&Message::AuthResult(AuthResult::denied(reason)))
            .await;
        let _ = conn.send(&Message::Bye).await;
        Ok(())
    }
}

/// 生成一个 8 位数字配对码。
///
/// 只用 1 亿种可能，靠 `PairingGuard` 的失败退避与 10 分钟有效期兜住爆破：
/// 换成更长的码用户就得抄，收益不抵可用性损失。
fn generate_pair_code() -> String {
    let bytes: [u8; 4] = random_bytes();
    let value = u32::from_le_bytes(bytes) % 100_000_000;
    format!("{value:08}")
}

/// 失败退避，防止在线爆破配对码。
///
/// 键是"谁"而不是"从哪个 IP 来"：直连用来源 IP，中继连接用客户端身份。走中继时
/// 所有控制端在服务端看到的来源 IP 都是中继自己那一个，按 IP 记会让一个人的失败
/// 把所有人一起锁住（真机踩过：平板重试几次之后再也连不上，要等一分钟退避）。
/// 中继另有一只全局桶，避免有人不断换客户端身份绕开单桶退避。
#[derive(Default)]
pub struct PairingGuard {
    fails: HashMap<String, (u32, Instant)>,
}

/// 中继连接的全局失败桶：所有经过中继的尝试共用一份额度。
pub const RELAY_LIMIT_KEY: &str = "relay:*";

impl PairingGuard {
    /// 需要等待多久才能再试；None 表示可以立刻尝试。
    pub fn wait_for(&self, key: &str) -> Option<Duration> {
        self.wait_one(key)
    }

    fn wait_one(&self, key: &str) -> Option<Duration> {
        let (count, last) = self.fails.get(key)?;
        if *count < FAILS_BEFORE_BACKOFF {
            return None;
        }
        let backoff = backoff_for(*count);
        let elapsed = last.elapsed();
        (elapsed < backoff).then(|| backoff - elapsed)
    }

    pub fn on_failure(&mut self, key: &str) {
        let entry = self
            .fails
            .entry(key.to_string())
            .or_insert((0, Instant::now()));
        entry.0 += 1;
        entry.1 = Instant::now();
    }

    pub fn on_success(&mut self, key: &str) {
        self.fails.remove(key);
    }
}

fn backoff_for(fails: u32) -> Duration {
    // 3 次失败后 2s 起，每次翻倍，封顶 MAX_BACKOFF。
    let exp = fails.saturating_sub(FAILS_BEFORE_BACKOFF).min(5);
    (Duration::from_secs(2) * 2u32.pow(exp)).min(MAX_BACKOFF)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 一条已授权控制端记录。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustedClient {
    /// 控制端身份（32 位十六进制，就是文件名）。
    pub client_id: String,
    /// 公钥（32 字节；只打印前 16 位十六进制，够区分不同设备）。
    pub public_key: [u8; 32],
    /// 授权时间（文件修改时间，取不到就是 None）。
    pub granted_at: Option<std::time::SystemTime>,
}

impl TrustedClient {
    /// 公钥指纹前缀：日志与终端里只需要能区分设备，不必抄一整串。
    pub fn key_prefix(&self) -> String {
        hex(&self.public_key[..8])
    }
}

/// 列出数据目录里已授权的控制端。
///
/// 只认「32 位十六进制文件名 + 32 字节内容」这一种；别的文件（临时文件、手改坏的）跳过，
/// 因为把它们当成授权记录会让撤销授权变成一次盲删。
pub fn list_trusted(data_dir: &Path) -> Result<Vec<TrustedClient>> {
    let dir = data_dir.join("trusted");
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        // 还没人配对过：空列表不是错误。
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
        Err(e) => return Err(e).with_context(|| format!("读取授权目录 {} 失败", dir.display())),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("bin") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.len() != 32 || !stem.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(public_key) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            continue;
        };
        out.push(TrustedClient {
            client_id: stem.to_ascii_lowercase(),
            public_key,
            granted_at: entry.metadata().ok().and_then(|m| m.modified().ok()),
        });
    }
    // 固定顺序：终端输出与脚本断言都不该依赖目录遍历顺序。
    out.sort_by(|a, b| a.client_id.cmp(&b.client_id));
    Ok(out)
}

/// 撤销授权：`which` 是 32 位十六进制 client id，或者 `all`。返回删掉的条数。
///
/// 只删 `trusted` 目录里符合命名规则的文件：这个函数会被用户直接调用，
/// 参数又是路径的一部分，所以宁可严格一点——非法名字直接报错，不做模糊匹配。
pub fn forget_trusted(data_dir: &Path, which: &str) -> Result<usize> {
    let dir = data_dir.join("trusted");
    if which.eq_ignore_ascii_case("all") {
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => {
                return Err(e).with_context(|| format!("读取授权目录 {} 失败", dir.display()))
            }
        };
        let mut removed = 0usize;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().and_then(|e| e.to_str()) != Some("bin")
                || stem.len() != 32
                || !stem.chars().all(|c| c.is_ascii_hexdigit())
            {
                continue;
            }
            if std::fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        return Ok(removed);
    }
    let id = which.trim().to_ascii_lowercase();
    if id.len() != 32 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        anyhow::bail!("client id 必须是 32 位十六进制（或 all）：{which}");
    }
    let path = dir.join(format!("{id}.bin"));
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(1),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e).with_context(|| format!("删除 {} 失败", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn session_handshake(
        ctx: &AuthContext,
        identity: &hrafnspan_auth::ClientIdentity,
        hello_id: [u8; 16],
        hello_key: [u8; 32],
        revoke: Option<u64>,
    ) -> bool {
        session_handshake_bound(ctx, identity, hello_id, hello_key, revoke, Some([8; 32])).await
    }

    async fn session_handshake_bound(
        ctx: &AuthContext,
        identity: &hrafnspan_auth::ClientIdentity,
        hello_id: [u8; 16],
        hello_key: [u8; 32],
        revoke: Option<u64>,
        binding: Option<[u8; 32]>,
    ) -> bool {
        let hello = Hello {
            protocol_version: hrafnspan_proto::PROTOCOL_VERSION,
            client_name: "session-test".into(),
            caps: 0,
            client_id: hello_id.to_vec(),
            client_pubkey: hello_key.to_vec(),
        };
        let (server_io, client_io) = tokio::io::duplex(4096);
        let server = async {
            let mut conn = Connection::from_stream(server_io);
            if let Some(binding) = binding {
                conn = conn.with_channel_binding(binding);
            }
            ctx.authenticate(&mut conn, &hello, std::net::Ipv4Addr::LOCALHOST.into())
                .await
                .unwrap()
        };
        let client = async {
            let mut conn = Connection::from_stream(client_io);
            match conn.recv().await.unwrap() {
                Message::AuthResult(result) => result.ok,
                Message::AuthChallenge(challenge) => {
                    assert!(
                        challenge.salt.is_none(),
                        "test must use a signed device proof, never a pairing secret"
                    );
                    if let Some(request) = revoke {
                        ctx.revoke_session_grant(request);
                    }
                    conn.send(&Message::AuthResponse(AuthResponse {
                        client_id: hello_id.to_vec(),
                        proof: identity
                            .sign_challenge(&challenge.nonce, &challenge.device_id)
                            .to_vec(),
                    }))
                    .await
                    .unwrap();
                    let Message::AuthResult(result) = conn.recv().await.unwrap() else {
                        panic!("expected auth result")
                    };
                    result.ok
                }
                _ => panic!("unexpected authentication message"),
            }
        };
        let (server, client) = tokio::join!(server, client);
        assert_eq!(server, client);
        server
    }

    #[tokio::test]
    async fn service_grants_bind_both_identity_parts_expire_and_never_become_permanent_pairing() {
        let dir = scratch("session-grant");
        let ctx = AuthContext::load(&dir, Some("12345678".into()), true).unwrap();
        ctx.invitation.lock().unwrap().1 = Instant::now() - PAIR_CODE_TTL - Duration::from_secs(1);
        let identity = hrafnspan_auth::ClientIdentity::generate();
        let id = identity.client_id();
        let key = identity.public_key();
        ctx.vouch_session_peer(1, id, key, [8; 32], Duration::from_secs(30))
            .unwrap();
        assert!(session_handshake(&ctx, &identity, id, key, None).await);
        assert!(ctx.trusted_key(&id).is_none());
        assert!(
            !session_handshake_bound(&ctx, &identity, id, key, None, None).await,
            "a plain connection cannot use a service grant"
        );
        assert!(
            !session_handshake_bound(&ctx, &identity, id, key, None, Some([7; 32])).await,
            "a second TLS connection cannot reuse a service grant"
        );
        assert!(!session_handshake(&ctx, &identity, [9; 16], key, None).await);
        assert!(!session_handshake(&ctx, &identity, id, [9; 32], None).await);
        assert!(
            !session_handshake(&ctx, &identity, id, key, Some(1)).await,
            "revocation during challenge must still reject"
        );
        ctx.vouch_session_peer(2, id, key, [8; 32], Duration::from_secs(30))
            .unwrap();
        ctx.session_peers.lock().unwrap()[0].expires = Instant::now() - Duration::from_secs(1);
        assert!(!session_handshake(&ctx, &identity, id, key, None).await);
        assert!(ctx.session_peers.lock().unwrap().is_empty());
        assert!(std::fs::read_dir(dir.join("trusted"))
            .unwrap()
            .next()
            .is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stored_private_key_cannot_authenticate_a_different_announced_public_key() {
        let dir = scratch("stored-key-header");
        let ctx = AuthContext::load(&dir, Some("12345678".into()), true).unwrap();
        let identity = hrafnspan_auth::ClientIdentity::generate();
        ctx.remember(&identity.client_id(), &identity.public_key())
            .unwrap();
        assert!(
            session_handshake(
                &ctx,
                &identity,
                identity.client_id(),
                identity.public_key(),
                None
            )
            .await
        );
        assert!(!session_handshake(&ctx, &identity, identity.client_id(), [9; 32], None).await);
        assert_eq!(
            ctx.trusted_key(&identity.client_id()),
            Some(identity.public_key())
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn guard_starts_permissive_then_backs_off() {
        let mut g = PairingGuard::default();
        let key = "ip:192.0.2.1";
        assert!(g.wait_for(key).is_none(), "首次不该退避");
        g.on_failure(key);
        g.on_failure(key);
        assert!(g.wait_for(key).is_none(), "前两次失败仍允许立刻重试");
        g.on_failure(key);
        assert!(g.wait_for(key).is_some(), "第三次失败后必须退避");
        g.on_success(key);
        assert!(g.wait_for(key).is_none(), "成功后退避清零");
    }

    #[test]
    fn one_client_failing_does_not_lock_the_others() {
        // 走中继时所有人共享来源 IP：退避必须按客户端身份记，否则一个人失败会把
        // 其他控制端一起关在门外（真机踩过：平板重试后一分钟内谁都连不上）。
        let mut g = PairingGuard::default();
        for _ in 0..5 {
            g.on_failure("client:aaaa");
        }
        assert!(g.wait_for("client:aaaa").is_some(), "这只客户端该退避");
        assert!(g.wait_for("client:bbbb").is_none(), "别的客户端不该被牵连");
        // 全局桶只由中继统计：单桶放行不代表全网没在被爆破，两只桶要各记各的。
        assert!(g.wait_for(RELAY_LIMIT_KEY).is_none());
        g.on_failure(RELAY_LIMIT_KEY);
        g.on_failure(RELAY_LIMIT_KEY);
        g.on_failure(RELAY_LIMIT_KEY);
        assert!(g.wait_for(RELAY_LIMIT_KEY).is_some());
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        assert_eq!(backoff_for(3), Duration::from_secs(2));
        assert_eq!(backoff_for(4), Duration::from_secs(4));
        assert_eq!(backoff_for(20), MAX_BACKOFF);
    }

    #[test]
    fn pair_code_is_generated_when_not_specified() {
        let dir =
            std::env::temp_dir().join(format!("hrafnspan-auth-generated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ctx = AuthContext::load(&dir, None, true).unwrap();
        let code = ctx
            .active_pair_code()
            .expect("开启鉴权时必须自动生成配对码");
        assert_eq!(code.len(), 8, "配对码必须是 8 位（用户要手抄）");
        assert!(code.chars().all(|c| c.is_ascii_digit()), "配对码只能是数字");
        // 关闭鉴权时不生成：没有码也就没有需要展示的东西。
        let off = AuthContext::load(&dir, None, false).unwrap();
        assert!(off.active_pair_code().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn generated_pair_codes_differ() {
        let a = generate_pair_code();
        let b = generate_pair_code();
        assert_ne!(a, b, "两次生成的配对码相同（随机源坏了）");
    }

    #[test]
    fn pair_code_expires() {
        let dir = std::env::temp_dir().join(format!("hrafnspan-auth-test-{}", std::process::id()));
        let ctx = AuthContext::load(&dir, Some("12345678".into()), true).unwrap();
        assert_eq!(ctx.active_pair_code().as_deref(), Some("12345678"));
        // 直接把签发时间推到 TTL 之外，不必真的等 10 分钟
        let expired = ctx;
        expired.invitation.lock().unwrap().1 =
            Instant::now() - PAIR_CODE_TTL - Duration::from_secs(1);
        assert!(expired.active_pair_code().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invitation_rotation_retains_identity_and_permanent_trust() {
        let dir = scratch("rotate-invitation");
        let context = AuthContext::load(&dir, Some("12345678".into()), true).unwrap();
        let id = [6u8; 16];
        let key = [9u8; 32];
        context.remember(&id, &key).unwrap();
        let public = context.public_key();
        let generated = hrafnspan_linkcode::generate_with_endpoints(
            &public,
            vec![hrafnspan_proto::linkcode::LinkEndpoint::V4(
                [127, 0, 0, 1],
                9500,
            )],
            600,
        )
        .unwrap();
        let (signed, next) = context.signed_invitation(&generated.code, true).unwrap();
        let next = next.unwrap();
        assert_eq!(
            hrafnspan_linkcode::parse_invitation(&signed)
                .unwrap()
                .pair_code
                .as_ref(),
            Some(&next)
        );
        assert_eq!(next.len(), 8);
        assert_ne!(next, "12345678");
        assert_eq!(context.active_pair_code(), Some(next));
        assert_eq!(context.public_key(), public);
        assert_eq!(context.trusted_key(&id), Some(key));
    }

    #[test]
    fn authenticated_self_revocation_is_persistent_and_checks_ownership() {
        let dir = scratch("self-revoke");
        let context = AuthContext::load(&dir, Some("testcode".into()), true).unwrap();
        let id = [4u8; 16];
        let key = [7u8; 32];
        context.remember(&id, &key).unwrap();
        assert!(context.revoke_pairing(&id, &[8u8; 32]).is_err());
        assert_eq!(context.trusted_key(&id), Some(key));
        context.revoke_pairing(&id, &key).unwrap();
        assert!(context.trusted_key(&id).is_none());
        let reloaded = AuthContext::load(&dir, None, true).unwrap();
        assert!(reloaded.trusted_key(&id).is_none());
        context.revoke_pairing(&id, &key).unwrap();
    }

    #[test]
    fn trusted_key_roundtrip() {
        let dir = std::env::temp_dir().join(format!("hrafnspan-trust-test-{}", std::process::id()));
        let ctx = AuthContext::load(&dir, None, true).unwrap();
        let client_id = [7u8; 16];
        assert!(ctx.trusted_key(&client_id).is_none());
        ctx.remember(&client_id, &[9u8; 32]).unwrap();
        assert_eq!(ctx.trusted_key(&client_id), Some([9u8; 32]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hrafnspan-trust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("trusted")).unwrap();
        dir
    }

    #[test]
    fn list_trusted_reads_ids_and_skips_junk() {
        let dir = scratch("list");
        let id = "00112233445566778899aabbccddeeff";
        std::fs::write(dir.join("trusted").join(format!("{id}.bin")), [7u8; 32]).unwrap();
        // 内容长度不对、名字不像 client id 的文件都不该被当成授权记录。
        std::fs::write(dir.join("trusted").join("short.bin"), [7u8; 4]).unwrap();
        std::fs::write(dir.join("trusted").join("not-a-client-id.bin"), [7u8; 32]).unwrap();
        let list = list_trusted(&dir).unwrap();
        assert_eq!(list.len(), 1, "只认 32 位十六进制文件名 + 32 字节内容");
        assert_eq!(list[0].client_id, id);
        assert_eq!(list[0].key_prefix().len(), 16);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_trusted_on_missing_dir_is_empty_not_error() {
        let dir = std::env::temp_dir().join("hrafnspan-trust-missing-xyz");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(list_trusted(&dir).unwrap().is_empty(), "还没配对过不该报错");
    }

    #[test]
    fn forget_trusted_removes_one_device() {
        let dir = scratch("forget-one");
        let a = "00112233445566778899aabbccddeeff";
        let b = "ffeeddccbbaa99887766554433221100";
        for id in [a, b] {
            std::fs::write(dir.join("trusted").join(format!("{id}.bin")), [1u8; 32]).unwrap();
        }
        assert_eq!(forget_trusted(&dir, a).unwrap(), 1);
        let list = list_trusted(&dir).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].client_id, b, "只该撤销指定的那一台");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_trusted_all_clears_and_leaves_junk_alone() {
        let dir = scratch("forget-all");
        std::fs::write(
            dir.join("trusted")
                .join("00112233445566778899aabbccddeeff.bin"),
            [2u8; 32],
        )
        .unwrap();
        std::fs::write(dir.join("trusted").join("notes.txt"), b"keep").unwrap();
        assert_eq!(forget_trusted(&dir, "all").unwrap(), 1);
        assert!(list_trusted(&dir).unwrap().is_empty());
        assert!(
            dir.join("trusted").join("notes.txt").exists(),
            "不该把目录里其它文件一起删掉"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_trusted_rejects_bad_id() {
        let dir = scratch("forget-bad");
        assert!(
            forget_trusted(&dir, "../../etc/passwd").is_err(),
            "非法 client id 必须报错，不能拼进路径"
        );
        assert!(forget_trusted(&dir, "abc").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_peer_is_trusted_until_forgotten() {
        let dir = scratch("account-peer");
        let ctx = AuthContext::load(&dir, None, true).unwrap();
        let key = [9u8; 32];
        assert!(
            ctx.account_peer_for(&key).is_none(),
            "没被证明过的公钥不能凭空信任"
        );
        ctx.vouch_account_peer(key);
        assert_eq!(ctx.account_peer_for(&key), Some(key), "应答过的对端应免码");
        // 长度不对的公钥永远不匹配，避免被截断输入碰运气。
        assert!(ctx.account_peer_for(&key[..31]).is_none());
        ctx.forget_account_peers();
        assert!(
            ctx.account_peer_for(&key).is_none(),
            "会话结束后必须收回信任"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn account_peers_are_bounded() {
        let dir = scratch("account-peer-bound");
        let ctx = AuthContext::load(&dir, None, true).unwrap();
        for i in 0..(MAX_ACCOUNT_PEERS as u8 + 4) {
            ctx.vouch_account_peer([i + 1; 32]);
        }
        let peers = ctx
            .account_peers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(peers.len(), MAX_ACCOUNT_PEERS, "长期运行不能无限增长");
        assert!(
            !peers.contains(&[1u8; 32]),
            "最早的对端应被挤出去，避免误信过期凭证"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pair_each_time_ignores_stored_trust() {
        let dir = scratch("pair-each");
        let id = "00112233445566778899aabbccddeeff";
        std::fs::write(dir.join("trusted").join(format!("{id}.bin")), [3u8; 32]).unwrap();
        let mut ctx = AuthContext::load(&dir, None, true).unwrap();
        // 默认会信任已授权设备；打开开关之后就不该再免码。
        assert!(!ctx.pair_each_time());
        ctx.set_pair_each_time(true);
        assert!(ctx.pair_each_time());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn paired_identity_can_reconnect_after_restart_and_pair_code_expiry() {
        async fn handshake(
            ctx: &AuthContext,
            identity: &hrafnspan_auth::ClientIdentity,
            pair_code: Option<&str>,
        ) {
            let client_id = identity.client_id().to_vec();
            let mut hello = Hello::anonymous("单测控制端");
            hello.client_id = client_id.clone();
            hello.client_pubkey = identity.public_key().to_vec();
            let (server_io, client_io) = tokio::io::duplex(4096);
            let server = async {
                let mut conn = Connection::from_stream(server_io);
                ctx.authenticate(&mut conn, &hello, std::net::Ipv4Addr::LOCALHOST.into())
                    .await
            };
            let client = async {
                let mut conn = Connection::from_stream(client_io);
                let Message::AuthChallenge(challenge) = conn.recv().await.unwrap() else {
                    panic!("期望鉴权挑战");
                };
                assert_eq!(challenge.salt.is_some(), pair_code.is_some());
                let proof = if let Some(code) = pair_code {
                    let salt = challenge.salt.as_deref().unwrap();
                    let key = derive_pair_key(code, salt, &Argon2Params::default()).unwrap();
                    hrafnspan_auth::pair_proof(
                        &key,
                        &challenge.nonce,
                        &client_id,
                        &challenge.device_id,
                    )
                    .to_vec()
                } else {
                    assert!(challenge.argon2.is_none());
                    identity
                        .sign_challenge(&challenge.nonce, &challenge.device_id)
                        .to_vec()
                };
                conn.send(&Message::AuthResponse(AuthResponse { client_id, proof }))
                    .await
                    .unwrap();
                assert!(matches!(
                    conn.recv().await.unwrap(),
                    Message::AuthResult(result) if result.ok
                ));
            };
            let (authorized, ()) = tokio::join!(server, client);
            assert!(authorized.unwrap());
        }

        let dir = scratch("reconnect-after-pair-expiry");
        let ctx = AuthContext::load(&dir, Some("12345678".into()), true).unwrap();
        let identity = hrafnspan_auth::ClientIdentity::generate();
        handshake(&ctx, &identity, Some("12345678")).await;
        let host_key = ctx.public_key();
        drop(ctx);

        let restarted = AuthContext::load(&dir, Some("87654321".into()), true).unwrap();
        assert_eq!(restarted.public_key(), host_key);
        restarted.invitation.lock().unwrap().1 =
            Instant::now() - PAIR_CODE_TTL - Duration::from_secs(1);
        assert!(restarted.active_pair_code().is_none());
        handshake(&restarted, &identity, None).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 回归：Hello 声明的身份必须与 AuthResponse 里完成证明的身份一致。
    ///
    /// 现状缺陷：配对分支按 `response.client_id` 验 HMAC，却按 `hello.client_id` 写
    /// 授权文件。持有有效配对码的人可以在 Hello 里报上别人的 client_id、在 AuthResponse
    /// 里用自己的 client_id 完成证明，被控端就会给「从未证明过的身份」记一条永久免码
    /// 授权（同时也把审计日志里的 client= 写成别人的 id）。
    #[tokio::test]
    async fn pairing_rejects_hello_response_identity_mismatch() {
        let dir = scratch("identity-mismatch");
        let ctx = AuthContext::load(&dir, Some("12345678".into()), true).unwrap();
        let attacker: [u8; 16] = [0x77; 16];
        let victim: [u8; 16] = [0xAA; 16];

        let mut hello = Hello::anonymous("单测控制端");
        hello.client_id = victim.to_vec();
        hello.client_pubkey = [0x11u8; 32].to_vec();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let mut server = Connection::from_stream(server_io);
        let client = tokio::spawn(async move {
            let mut conn = Connection::from_stream(client_io);
            let Message::AuthChallenge(challenge) = conn.recv().await.unwrap() else {
                panic!("第一帧应当是鉴权挑战");
            };
            // 用自己的身份（attacker）完成配对证明——这一步是"真的会算 HMAC"。
            let params = Argon2Params::default();
            let key = derive_pair_key("12345678", challenge.salt.as_deref().unwrap(), &params)
                .expect("派生配对密钥");
            let proof =
                hrafnspan_auth::pair_proof(&key, &challenge.nonce, &attacker, &challenge.device_id);
            conn.send(&Message::AuthResponse(AuthResponse {
                client_id: attacker.to_vec(),
                proof: proof.to_vec(),
            }))
            .await
            .unwrap();
            // 服务端的裁定只看 authenticate 的返回值；这里只读一帧（AuthResult，
            // 被拒时后面还有一条 Bye 留在缓冲里），读不到也不算错误。
            let _ = conn.recv().await;
        });

        let passed = ctx
            .authenticate(&mut server, &hello, "192.0.2.7".parse().unwrap())
            .await
            .expect("握手本身不该报错");
        client.await.unwrap();

        // 两个事实一起断言：既要拒掉这次握手，也不能留下授权记录。
        let trust_written = ctx.trusted_key(&victim).is_some();
        assert!(
            !trust_written,
            "不能给一个没完成证明的身份写免码授权（passed={passed}）"
        );
        assert!(!passed, "Hello 与 AuthResponse 身份不一致时必须拒绝");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
