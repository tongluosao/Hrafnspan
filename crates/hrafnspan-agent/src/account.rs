//! 账号模式：登录信令服务器 → 注册设备 → 长连接等会话。
//! 同步阻塞实现（ureq + WebSocket）跑独立 OS 线程，只碰控制面；画面仍走 Acceptor 的 TCP/QUIC。

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tracing::{debug, info, warn};

use hrafnspan_signal::account;
use hrafnspan_signal::{encode_b64, Session, SignalClient, SignalError, WsEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::auth::AuthContext;

/// 心跳间隔。55 秒一次静态 ping（可命中服务端边缘自动应答且落在代理空闲超时与服务端 TTL 内）。
const PING_EVERY: Duration = Duration::from_secs(55);
/// 每次等事件的超时：决定命令响应延迟与心跳精度。
const EVENT_WAIT: Duration = Duration::from_millis(250);
/// 登录/长连接失败后的初始重试间隔与退避上限。
const RECONNECT_EVERY: Duration = Duration::from_secs(5);
const RECONNECT_MAX: Duration = Duration::from_secs(120);

fn next_reconnect_delay(err: Option<&SignalError>, current: Duration) -> (Duration, Duration) {
    if let Some(SignalError::Api {
        status,
        retry_after_seconds,
        ..
    }) = err
    {
        if let Some(secs) = retry_after_seconds {
            let wait = Duration::from_secs(u64::from(*secs).max(5)).min(RECONNECT_MAX);
            return (wait, (current * 2).min(RECONNECT_MAX));
        }
        if *status == 401 || *status == 403 {
            return (RECONNECT_MAX, RECONNECT_MAX);
        }
    }
    let next = (current * 2).min(RECONNECT_MAX);
    (current, next)
}

/// 账号模式启动参数。
///
/// Debug 是手写的：密码与 TOTP 绝不能因为某处随手写了 {:?} 就进日志。
pub struct AccountConfig {
    pub base: String,
    pub email: String,
    pub password: String,
    pub totp: Option<String>,
    pub device_name: String,
    pub session_file: Option<std::path::PathBuf>,
}

impl AccountConfig {
    pub fn login(&self) -> Result<SignalClient> {
        if let Some(path) = &self.session_file {
            #[derive(serde::Deserialize)]
            struct StoredSession {
                version: u32,
                base: String,
                cookie: String,
                csrf: String,
                user_id: String,
                email: String,
            }
            let stored: StoredSession = serde_json::from_slice(&std::fs::read(path)?)?;
            anyhow::ensure!(
                stored.version == 1 && stored.base == self.base && !stored.cookie.is_empty(),
                "已保存的账号会话不可用"
            );
            return Ok(SignalClient::from_session(
                &stored.base,
                &stored.cookie,
                &stored.csrf,
                hrafnspan_signal::User {
                    id: stored.user_id,
                    email: stored.email,
                },
            ));
        }
        SignalClient::login(
            &self.base,
            &self.email,
            &self.password,
            self.totp.as_deref(),
        )
        .context("账号模式登录失败")
    }

    fn logout_owned_session(&self, client: &SignalClient) {
        if self.session_file.is_none() {
            let _ = client.logout();
        }
    }
}

impl std::fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("AccountConfig")
            .field("base", &self.base)
            .field("email", &self.email)
            .field("device_name", &self.device_name)
            .field("totp", &self.totp.is_some())
            .finish_non_exhaustive()
    }
}

struct PendingSession {
    id: String,
    device: String,
    key: [u8; 32],
}

#[derive(Default)]
struct SessionSnapshot {
    pending: Vec<PendingSession>,
}

impl SessionSnapshot {
    fn take_for(&mut self, key: &[u8]) -> Option<PendingSession> {
        let position = self
            .pending
            .iter()
            .rposition(|session| session.key.as_slice() == key)?;
        Some(self.pending.remove(position))
    }
}

enum AccountCmd {
    SessionEnded(PendingSession),
    Shutdown,
}

pub struct AccountHandle {
    cmd_tx: mpsc::Sender<AccountCmd>,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

/// Own the precise signal session from admission through display restoration.
pub struct AccountSession {
    cmd_tx: mpsc::Sender<AccountCmd>,
    pending: Option<PendingSession>,
}

impl Drop for AccountSession {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.take() {
            let _ = self.cmd_tx.send(AccountCmd::SessionEnded(pending));
        }
    }
}

impl AccountHandle {
    pub fn on_connected(&self, peer: &std::net::SocketAddr, key: &[u8]) -> Option<AccountSession> {
        let pending = lock(&self.snapshot).take_for(key)?;
        info!(
            event = "account_session_connected",
            route = "account",
            session_id = %pending.id,
            peer_device_id = %pending.device,
            peer = %peer,
            "账号会话已接通"
        );
        Some(AccountSession {
            cmd_tx: self.cmd_tx.clone(),
            pending: Some(pending),
        })
    }
}

impl Drop for AccountHandle {
    fn drop(&mut self) {
        let _ = self.cmd_tx.send(AccountCmd::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// 登录 → 注册本机设备 → 起后台线程。
///
/// 首次登录与设备注册留在调用线程里同步做：账号密码写错、2FA 码过期这类事
/// 必须**在启动时就报错**，而不是让用户对着一台"看起来在跑但谁也连不上"的被控端。
/// 把中继连接桥到本机直连监听：中继只搬字节，TLS/身份校验仍由本地
/// Acceptor 完成。这样每会话的短期 token 只影响桥接任务，不必重建 Acceptor。
#[derive(Clone)]
pub struct RelayBridge {
    pub runtime: tokio::runtime::Handle,
    pub local_port: u16,
    pub udp: Option<UdpAcceptor>,
}

#[derive(Clone)]
pub struct UdpAcceptor {
    pub sender: tokio::sync::mpsc::Sender<crate::AcceptedConnection>,
    pub identity: Arc<hrafnspan_tls::TlsIdentity>,
    pub congestion: hrafnspan_quic::Congestion,
    pub network: crate::network_settings::RuntimeNetwork,
}

impl UdpAcceptor {
    async fn accept(
        self,
        socket: std::net::UdpSocket,
        peers: Vec<std::net::SocketAddr>,
        id: String,
    ) -> Result<crate::AcceptedConnection> {
        let peer = tokio::task::spawn_blocking(move || {
            let peer = hrafnspan_punch::punch_with_prediction(
                &socket,
                &peers,
                hrafnspan_punch::nonce_for(&id),
                hrafnspan_punch::invitation::ACCOUNT_BUDGET,
            )?;
            Ok::<_, hrafnspan_punch::PunchError>((hrafnspan_punch::handoff_socket(socket)?, peer))
        })
        .await??;
        let (socket, punched_peer) = peer;
        let endpoint =
            hrafnspan_quic::server_endpoint_on_with(socket, &self.identity, self.congestion)?;
        let incoming = loop {
            let incoming = endpoint.accept().await.context("账号 QUIC 端点关闭")?;
            if incoming.remote_address() == punched_peer {
                break incoming;
            }
            incoming.ignore();
        };
        let addr = incoming.remote_address();
        let connection = incoming.await?;
        let control = hrafnspan_quic::accept_control(&connection).await?;
        Ok((control, addr, Some(connection), true, false))
    }
}

pub fn start(
    config: AccountConfig,
    auth: Arc<AuthContext>,
    public_key: [u8; 32],
    candidates: Vec<String>,
    report_addrs: Vec<String>,
    client: Option<SignalClient>,
    relay_bridge: Option<RelayBridge>,
) -> Result<AccountHandle> {
    // Explicit password CLI mode still reports bad credentials at startup.
    // A saved session registers in the background and retries transient failures.
    let initial = if config.session_file.is_some() {
        client.map(|client| (client, None))
    } else {
        let client = client.map_or_else(|| config.login(), Ok)?;
        let id = register_device(&config, &client, &public_key)?;
        Some((client, Some(id)))
    };

    let snapshot = Arc::new(Mutex::new(SessionSnapshot::default()));
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let worker_snapshot = Arc::clone(&snapshot);
    let worker = std::thread::Builder::new()
        .name("hrafnspan-account".to_string())
        .spawn(move || {
            worker_loop(
                config,
                initial,
                public_key,
                candidates,
                report_addrs,
                auth,
                worker_snapshot,
                cmd_rx,
                relay_bridge,
            )
        })
        .context("启动账号模式线程失败")?;

    Ok(AccountHandle {
        cmd_tx,
        snapshot,
        worker: Some(worker),
    })
}

fn register_device(
    config: &AccountConfig,
    client: &SignalClient,
    public_key: &[u8; 32],
) -> Result<String> {
    let device = match client.add_device(&config.device_name, public_key) {
        Ok(device) => device,
        // 同一把公钥重复注册是正常重启（进程重起、换网），不是错误：
        // 直接复用服务端已有的那条设备记录。
        Err(err) if err.code() == "device_exists" => {
            let devices = client
                .devices()
                .map_err(|e| anyhow::anyhow!("读取设备列表失败：{}（{}）", account::hint(&e), e))?;
            account::device_by_pubkey(&devices, public_key)
                .cloned()
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "公钥已注册但设备列表里找不到它（{}）：确认 --account-base 指向的是同一个账号",
                        account::describe_devices(&devices)
                    )
                })?
        }
        Err(err) => {
            return Err(anyhow::anyhow!(
                "注册本机设备失败：{}（{}）",
                account::hint(&err),
                err
            ))
        }
    };
    info!(
        event = "account_device",
        route = "account",
        device_id = %device.id,
        name = %device.name,
        online = device.online,
        "本机设备已在账号下"
    );

    Ok(device.id)
}

/// 后台线程：维持长连接，断线就重新登录再连。
#[allow(clippy::too_many_arguments)]
fn worker_loop(
    config: AccountConfig,
    initial: Option<(SignalClient, Option<String>)>,
    public_key: [u8; 32],
    candidates: Vec<String>,
    report_addrs: Vec<String>,
    auth: Arc<AuthContext>,
    snapshot: Arc<Mutex<SessionSnapshot>>,
    cmd_rx: mpsc::Receiver<AccountCmd>,
    relay_bridge: Option<RelayBridge>,
) {
    let (mut initial_client, mut device_id) =
        initial.map_or((None, None), |(client, id)| (Some(client), id));
    let mut backoff = RECONNECT_EVERY;
    let mut peer_pubkeys: HashMap<String, [u8; 32]> = HashMap::new();
    loop {
        let client = match initial_client
            .take()
            .map(Ok)
            .unwrap_or_else(|| config.login())
        {
            Ok(client) => client,
            Err(err) => {
                warn!(
                    event = "account_login_failed",
                    route = "account",
                    base = %config.base,
                    error = %err,
                    "账号模式：登录失败，稍后重试"
                );
                let (wait, next) = next_reconnect_delay(err.downcast_ref::<SignalError>(), backoff);
                backoff = next;
                if !wait_cmd(&cmd_rx, wait) {
                    return;
                }
                continue;
            }
        };

        let id = match device_id.as_deref() {
            Some(id) => id,
            None => match register_device(&config, &client, &public_key) {
                Ok(id) => device_id.insert(id),
                Err(error) => {
                    config.logout_owned_session(&client);
                    warn!(event = "account_registration_retry", error = %error, "账号设备登记失败，稍后重试");
                    let (wait, next) =
                        next_reconnect_delay(error.downcast_ref::<SignalError>(), backoff);
                    backoff = next;
                    if !wait_cmd(&cmd_rx, wait) {
                        return;
                    }
                    continue;
                }
            },
        };
        if let Err(err) = client.bind_device_session(id) {
            if err.code() != "not_found" {
                config.logout_owned_session(&client);
                warn!(code = err.code(), error = %err, "账号设备登录授权不可用");
                let (wait, next) = next_reconnect_delay(Some(&err), backoff);
                backoff = next;
                if matches!(err.code(), "device_revoked" | "device_not_found")
                    || !wait_cmd(&cmd_rx, wait)
                {
                    return;
                }
                continue;
            }
        }
        let mut last_err: Option<SignalError> = None;
        match client.open_socket(id) {
            Ok(socket) => {
                info!(
                    event = "account_ws_open",
                    route = "account",
                    device_id = %id,
                    "账号长连接已建立，等会话事件"
                );
                let (keep, saw_ready) = run_events(
                    &client,
                    &socket,
                    &config,
                    id,
                    &candidates,
                    &report_addrs,
                    &auth,
                    &snapshot,
                    &cmd_rx,
                    relay_bridge.as_ref(),
                    &mut peer_pubkeys,
                );
                if saw_ready {
                    backoff = RECONNECT_EVERY;
                }
                let _ = socket.close();
                // 显式 drop：DeviceSocket 的析构会 join 读线程，先关再等不会阻塞。
                drop(socket);
                if !keep {
                    config.logout_owned_session(&client);
                    return;
                }
                warn!(
                    event = "account_ws_closed",
                    route = "account",
                    device_id = %id,
                    "账号长连接已断开，稍后重连"
                );
            }
            Err(err) => {
                warn!(
                    event = "account_ws_failed",
                    route = "account",
                    code = err.code(),
                    error = %err,
                    hint = %account::hint(&err),
                    "账号长连接建立失败，稍后重试"
                );
                last_err = Some(err);
            }
        }

        config.logout_owned_session(&client);
        let (wait, next) = next_reconnect_delay(last_err.as_ref(), backoff);
        backoff = next;
        if !wait_cmd(&cmd_rx, wait) {
            return;
        }
    }
}

/// 读事件循环。返回 `(继续重连, 是否收到过 ready)`。
#[allow(clippy::too_many_arguments)]
fn run_events(
    client: &SignalClient,
    socket: &hrafnspan_signal::DeviceSocket,
    config: &AccountConfig,
    device_id: &str,
    candidates: &[String],
    report_addrs: &[String],
    auth: &AuthContext,
    snapshot: &Arc<Mutex<SessionSnapshot>>,
    cmd_rx: &mpsc::Receiver<AccountCmd>,
    relay_bridge: Option<&RelayBridge>,
    peer_pubkeys: &mut HashMap<String, [u8; 32]>,
) -> (bool, bool) {
    let mut last_ping = Instant::now();
    // 每条连接只上报一次；重连会重新进入本函数，因此换网卡/端口后自然会重报。
    let mut reported = false;
    let mut saw_ready = false;
    loop {
        if config
            .session_file
            .as_ref()
            .is_some_and(|path| !path.is_file())
        {
            close_pending(client, snapshot);
            return (false, saw_ready);
        }
        // 命令优先：会话刚结束时主循环会让我们尽快关掉服务端那条记录。
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                AccountCmd::Shutdown => return (false, saw_ready),
                AccountCmd::SessionEnded(pending) => close_session(client, pending),
            }
        }

        let event = socket.next_event(EVENT_WAIT);
        if !matches!(event, None | Some(WsEvent::Closed)) {
            last_ping = Instant::now();
        }
        match event {
            Some(WsEvent::Ready { device_id, pending }) => {
                saw_ready = true;
                info!(
                    event = "account_ws_ready",
                    route = "account",
                    device_id = %device_id,
                    pending,
                    "账号长连接就绪"
                );
                // pending > 0：断线期间有会话事件没收到，拉一次积压。
                if pending > 0 {
                    if let Err(err) = socket.sync() {
                        warn!(error = %err, "拉取离线积压失败");
                    }
                }
                if !reported {
                    reported = true;
                    if report_addrs.is_empty() {
                        info!(
                            event = "addr_report",
                            route = "account",
                            count = 0,
                            "没有可上报的直连地址（仅回环或未绑定）"
                        );
                    } else {
                        match socket.report_addr(&report_addrs[0], report_addrs) {
                            Ok(()) => info!(
                                event = "addr_report",
                                route = "account",
                                count = report_addrs.len(),
                                "已上报可直连地址"
                            ),
                            Err(err) => warn!(
                                event = "addr_report_failed",
                                route = "account",
                                count = report_addrs.len(),
                                error = %err,
                                "上报可直连地址失败"
                            ),
                        }
                    }
                }
            }
            Some(WsEvent::Session {
                session_id,
                event,
                peer_device_id,
                deadline,
            }) => {
                info!(
                    event = "account_session_event",
                    route = "account",
                    session_id = %session_id,
                    peer_device_id = %peer_device_id,
                    kind = %event,
                    deadline,
                    "收到账号会话事件"
                );
                match event.as_str() {
                    "created" => on_created(
                        client,
                        device_id,
                        &session_id,
                        &peer_device_id,
                        candidates,
                        auth,
                        snapshot,
                        relay_bridge,
                        peer_pubkeys,
                    ),
                    "answered" => {
                        // 本机是发起方才有这一条；被控端 MVP 只当目标，记一条就够了。
                        info!(
                            event = "account_session_answered",
                            route = "account",
                            session_id = %session_id,
                            peer_device_id = %peer_device_id,
                            "对端已应答"
                        );
                    }
                    "closed" => {
                        lock(snapshot)
                            .pending
                            .retain(|entry| entry.id != session_id);
                        info!(
                            event = "account_session_closed_remote",
                            route = "account",
                            session_id = %session_id,
                            "对端关闭了会话"
                        );
                    }
                    other => debug!(kind = %other, session_id = %session_id, "未使用的会话事件"),
                }
            }
            Some(WsEvent::AddrAck { count }) => info!(
                event = "addr_report_ack",
                route = "account",
                count,
                "服务端已接受地址上报"
            ),
            Some(WsEvent::Synced { delivered, pending }) => info!(
                event = "account_ws_synced",
                route = "account",
                delivered,
                pending,
                "离线积压已拉取"
            ),
            Some(WsEvent::Pong { ts, server_ts }) => {
                debug!(ts, server_ts, "账号长连接心跳回显");
            }
            Some(WsEvent::ServerError { code, message }) => warn!(
                event = "account_ws_server_error",
                route = "account",
                code = %code,
                message = %message,
                "服务端拒绝了长连接上的一条消息"
            ),
            Some(WsEvent::Closed) => {
                return (true, saw_ready);
            }
            Some(WsEvent::Unknown(frame)) => debug!(frame = %frame, "无法解析的长连接帧"),
            None => {}
        }

        if last_ping.elapsed() >= PING_EVERY {
            if let Err(err) = socket.ping_keepalive() {
                warn!(error = %err, "账号长连接心跳发送失败，准备重连");
                return (true, saw_ready);
            }
            last_ping = Instant::now();
        }
        // 心跳/重连间隔也读一次命令：空闲时 Drop 不该等满一个 5 秒周期。
        let _ = config;
        let _ = device_id;
    }
}

/// 会话 created：把自己当目标应答，并把对端公钥挂到鉴权上下文里。
#[allow(clippy::too_many_arguments)]
fn on_created(
    client: &SignalClient,
    device_id: &str,
    session_id: &str,
    peer_device_id: &str,
    candidates: &[String],
    auth: &AuthContext,
    snapshot: &Arc<Mutex<SessionSnapshot>>,
    relay_bridge: Option<&RelayBridge>,
    peer_pubkeys: &mut HashMap<String, [u8; 32]>,
) {
    let session = match client.session(session_id) {
        Ok(session) => session,
        Err(err) => {
            warn!(
                event = "account_session_read_failed",
                route = "account",
                session_id = %session_id,
                code = err.code(),
                error = %err,
                hint = %account::hint(&err),
                "读取会话失败，忽略这次事件"
            );
            return;
        }
    };

    if session.target_device_id != device_id {
        // MVP：被控端只会是目标端（它没有 --account-target 可选）。真出现
        // "本机是发起方"的会话，说明两端参数配错了；明确关掉，不让对方干等到 deadline。
        warn!(
            event = "account_session_role_unsupported",
            route = "account",
            session_id = %session_id,
            peer_device_id = %peer_device_id,
            "本机不是这次会话的目标设备；被控端只作为目标应答，已关闭该会话"
        );
        if let Err(err) = client.close_session(session_id) {
            debug!(error = %err, session_id = %session_id, "关闭会话失败（可能已过期）");
        }
        return;
    }

    if session.initiator_device_id != peer_device_id {
        warn!(%session_id, %peer_device_id, "会话发起设备与信令通知不一致");
        return;
    }

    // 会话是信令服务器证明过的：对端设备 id → 公钥。先查本机缓存，未命中再拉设备列表，减少每次建连的 HTTP 请求。
    let mut verified_key = peer_pubkeys.get(peer_device_id).copied();
    if let Some(public_key) = verified_key {
        auth.vouch_account_peer(public_key);
        info!(
            event = "account_peer_vouched",
            route = "account",
            session_id = %session_id,
            peer_device_id = %peer_device_id,
            cached = true,
            "对端身份已由信令服务器证明（命中缓存），本次连接免配对码"
        );
    } else {
        match client.devices() {
            Ok(devices) => {
                for device in &devices {
                    if let Some(pk) = device.public_key() {
                        peer_pubkeys.insert(device.id.clone(), pk);
                    }
                }
                match peer_pubkeys.get(peer_device_id).copied() {
                    Some(public_key) => {
                        auth.vouch_account_peer(public_key);
                        verified_key = Some(public_key);
                        info!(
                            event = "account_peer_vouched",
                            route = "account",
                            session_id = %session_id,
                            peer_device_id = %peer_device_id,
                            cached = false,
                            "对端身份已由信令服务器证明，本次连接免配对码"
                        );
                    }
                    None => warn!(
                        event = "account_peer_unknown",
                        route = "account",
                        peer_device_id = %peer_device_id,
                        "设备列表里找不到对端公钥，本次连接仍要求配对码"
                    ),
                }
            }
            Err(err) => warn!(
                event = "account_devices_failed",
                route = "account",
                code = err.code(),
                error = %err,
                hint = %account::hint(&err),
                "读取设备列表失败，本次连接仍要求配对码"
            ),
        }
    }

    // 载荷只是版本标记 + 角色：不认识也不必拒绝（里面没有秘密）。
    let role = session
        .offer_bytes()
        .as_deref()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .and_then(account::parse_payload)
        .map(|(role, _)| role.to_string());
    match role.as_deref() {
        Some(role) => debug!(role = %role, "对端载荷"),
        None => warn!(
            event = "account_payload_unknown",
            route = "account",
            session_id = %session_id,
            "对端载荷不是账号模式格式（可能是新版本），继续按候选地址应答"
        ),
    }

    let mut answer = account::payload("target", device_id);
    let mut udp_work = None;
    if let Some(bridge) = relay_bridge.filter(|_| verified_key.is_some()) {
        if let (Some(udp), Some((peers, _))) = (
            bridge.udp.as_ref(),
            session
                .offer_bytes()
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| {
                    account::udp_candidates(text, "initiator", &session.initiator_device_id)
                }),
        ) {
            if let Ok(permit) = udp.sender.clone().try_reserve_owned() {
                let local = hrafnspan_discovery::local_ipv4_addrs()
                    .into_iter()
                    .map(std::net::IpAddr::V4);
                let network = udp.network.snapshot();
                match hrafnspan_punch::invitation::account_socket(
                    &network.stun,
                    network.stun_alt.as_deref(),
                    network.physical_only,
                    local,
                    &network.extra,
                ) {
                    Ok((socket, addresses)) if !addresses.is_empty() => {
                        answer = account::udp_payload(
                            answer,
                            &addresses,
                            Some(udp.identity.fingerprint),
                        );
                        udp_work = Some((udp.clone(), permit, socket, peers));
                    }
                    Ok(_) => {}
                    Err(error) => debug!(%error, "账号 UDP 套接字准备失败"),
                }
            }
        }
    }
    let answer = encode_b64(answer.as_bytes());
    match client.answer_session(session_id, device_id, &answer, candidates) {
        Ok(answered) => {
            if let Some(key) = verified_key {
                let mut guard = lock(snapshot);
                guard.pending.retain(|entry| entry.id != answered.id);
                if guard.pending.len() >= 16 {
                    guard.pending.remove(0);
                }
                guard.pending.push(PendingSession {
                    id: answered.id.clone(),
                    device: peer_device_id.to_string(),
                    key,
                });
            }
            info!(
                event = "account_session_answer",
                route = "account",
                session_id = %answered.id,
                peer_device_id = %peer_device_id,
                state = %answered.state.as_str(),
                candidates = candidates.len(),
                candidate_list = %candidates.join(","),
                "已应答账号会话，等对端按候选地址拨入"
            );
            if let Some(bridge) = relay_bridge {
                if let Some((udp, permit, socket, peers)) = udp_work {
                    let id = answered.id.clone();
                    bridge.runtime.spawn(async move {
                        match tokio::time::timeout(
                            Duration::from_secs(7),
                            udp.accept(socket, peers, id),
                        )
                        .await
                        {
                            Ok(Ok(accepted)) => {
                                permit.send(accepted);
                            }
                            Ok(Err(error)) => debug!(%error, "账号 UDP 连接失败"),
                            Err(_) => debug!("账号 UDP 连接超时"),
                        }
                    });
                }
                spawn_relay_bridge(bridge, &answered);
            }
        }
        Err(err) => warn!(
            event = "account_answer_failed",
            route = "account",
            session_id = %session_id,
            code = err.code(),
            error = %err,
            hint = %account::hint(&err),
            "应答会话失败"
        ),
    }
}

/// 把服务端中继桥到本机 Acceptor：中继只搬字节，TLS 与身份校验仍由本地入口完成，
/// 所以每会话的短期 token 不必重建 Acceptor 或证书。
fn spawn_relay_bridge(bridge: &RelayBridge, session: &Session) {
    let Some(relay) = session.relay.as_ref() else {
        return;
    };
    if relay.mode != "vps" || relay.addr.is_empty() || relay.room.is_empty() {
        warn!(
            event = "account_relay_skipped",
            route = "account",
            session_id = %session.id,
            mode = %relay.mode,
            "服务端下发的会话中继不可用，保留直连"
        );
        return;
    }
    let relay_addr = relay.addr.clone();
    let room = relay.room.clone();
    let token = relay.token.clone().map(String::into_bytes);
    let local_port = bridge.local_port;
    let runtime = bridge.runtime.clone();
    info!(
        event = "account_relay_bridge_start",
        route = "account",
        session_id = %session.id,
        relay = %relay_addr,
        room = %room,
        "会话中继已下发，开始桥接到本机直连监听"
    );
    runtime.spawn(async move {
        let mut upstream = match hrafnspan_relay::connect_with_token(
            &relay_addr,
            hrafnspan_relay::Role::Host,
            &room,
            token.as_deref(),
        )
        .await
        {
            Ok(stream) => stream,
            Err(err) => {
                warn!(
                    event = "account_relay_connect_failed",
                    route = "account",
                    relay = %relay_addr,
                    error = %err,
                    "连接会话中继失败，直连仍可用"
                );
                return;
            }
        };
        // 中继握手成功不代表对端在线：先读到一个字节（TLS ClientHello 首字节）再连本地入口，
        // 否则 TLS 会在空连接上等 5 秒超时，等控制端真正连上时本地入口已经关了。
        let mut first = [0u8; 1];
        // 与中继的 PAIR_TIMEOUT 对齐：直连可能先跑几分钟，控制端换腿时才连进来。
        match tokio::time::timeout(Duration::from_secs(600), upstream.read(&mut first)).await {
            Ok(Ok(1)) => {}
            Ok(Ok(_)) => {
                warn!(
                    event = "account_relay_peer_closed",
                    route = "account",
                    relay = %relay_addr,
                    room = %room,
                    "会话中继在控制端发来首字节前就关闭了"
                );
                return;
            }
            Ok(Err(err)) => {
                warn!(
                    event = "account_relay_read_failed",
                    route = "account",
                    relay = %relay_addr,
                    error = %err,
                    "读取会话中继首字节失败"
                );
                return;
            }
            Err(_) => {
                warn!(
                    event = "account_relay_peer_timeout",
                    route = "account",
                    relay = %relay_addr,
                    room = %room,
                    "等待控制端经中继连入超时，关闭本次桥接"
                );
                return;
            }
        }
        let mut local = match TcpStream::connect(("127.0.0.1", local_port)).await {
            Ok(stream) => stream,
            Err(err) => {
                warn!(
                    event = "account_relay_local_failed",
                    route = "account",
                    port = local_port,
                    error = %err,
                    "会话中继已连上，但本机直连监听不可用"
                );
                return;
            }
        };
        if let Err(err) = local.write_all(&first).await {
            warn!(
                event = "account_relay_local_write_failed",
                route = "account",
                port = local_port,
                error = %err,
                "把控制端首字节写入本机监听失败"
            );
            return;
        }
        match tokio::io::copy_bidirectional(&mut upstream, &mut local).await {
            Ok((up, down)) => info!(
                event = "account_relay_bridge_done",
                route = "account",
                relay = %relay_addr,
                room = %room,
                up,
                down,
                "会话中继桥接结束"
            ),
            Err(err) => warn!(
                event = "account_relay_bridge_failed",
                route = "account",
                relay = %relay_addr,
                room = %room,
                error = %err,
                "会话中继桥接中断"
            ),
        }
    });
}

/// 关掉当前会话（幂等）。服务端记录留着只占 quota，对端也可能还在等。
fn close_pending(client: &SignalClient, snapshot: &Arc<Mutex<SessionSnapshot>>) {
    let pending = std::mem::take(&mut lock(snapshot).pending);
    for session in pending {
        close_session(client, session);
    }
}

fn close_session(client: &SignalClient, pending: PendingSession) {
    let PendingSession {
        id: session_id,
        device: peer_device_id,
        ..
    } = pending;
    match client.close_session(&session_id) {
        Ok(session) => info!(
            event = "account_session_closed",
            route = "account",
            session_id = %session_id,
            peer_device_id = %peer_device_id,
            state = %session.state.as_str(),
            "会话已关闭，回到等事件状态"
        ),
        // 已经关闭/过期都是正常结局：结束路径上不该再制造噪音。
        Err(err) => debug!(
            event = "account_session_close_skipped",
            session_id = %session_id,
            code = err.code(),
            error = %err,
            "关闭会话未生效（可能已过期）"
        ),
    }
}

fn lock(snapshot: &Arc<Mutex<SessionSnapshot>>) -> std::sync::MutexGuard<'_, SessionSnapshot> {
    // 会话快照里没有跨字段的不变量，锁中毒也不影响继续读：把内部值拿回来。
    snapshot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 等一段时间，期间收到 Shutdown 就返回 false。
fn wait_cmd(cmd_rx: &mpsc::Receiver<AccountCmd>, timeout: Duration) -> bool {
    match cmd_rx.recv_timeout(timeout) {
        Ok(AccountCmd::Shutdown) => false,
        // 没有会话时收到"会话结束"是竞态（比如刚关完又来一条），忽略即可。
        Ok(AccountCmd::SessionEnded(_)) => true,
        Err(mpsc::RecvTimeoutError::Timeout) => true,
        Err(mpsc::RecvTimeoutError::Disconnected) => false,
    }
}

#[cfg(test)]
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn account_candidates_establish_a_pinned_quic_control_stream_without_relay() {
        use hrafnspan_proto::Message;
        use std::net::UdpSocket;

        let directory = std::env::temp_dir().join(format!(
            "hrafnspan-account-quic-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let identity = Arc::new(hrafnspan_tls::TlsIdentity::load_or_create(&directory).unwrap());
        let (sender, _rx) = tokio::sync::mpsc::channel(1);
        let host = UdpAcceptor {
            sender,
            identity: identity.clone(),
            congestion: hrafnspan_quic::Congestion::default(),
            network: crate::network_settings::RuntimeNetwork::new(
                crate::network_settings::NetworkSettings {
                    stun: "127.0.0.1:9".into(),
                    stun_alt: None,
                    physical_only: false,
                    extra: vec![],
                },
            ),
        };
        let host_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        for socket in [&host_socket, &client_socket] {
            socket
                .set_read_timeout(Some(Duration::from_millis(50)))
                .unwrap();
        }
        let client_address = client_socket.local_addr().unwrap();
        let host_address = host_socket.local_addr().unwrap();
        let host_task = tokio::spawn(host.accept(
            host_socket,
            vec![client_address],
            "account-quic-test".into(),
        ));
        let (socket, peer) = tokio::task::spawn_blocking(move || {
            let peer = hrafnspan_punch::punch_with_prediction(
                &client_socket,
                &[host_address],
                hrafnspan_punch::nonce_for("account-quic-test"),
                Duration::from_secs(2),
            )
            .unwrap();
            (
                hrafnspan_punch::handoff_socket(client_socket).unwrap(),
                peer,
            )
        })
        .await
        .unwrap();
        let endpoint = hrafnspan_quic::client_endpoint_on(socket).unwrap();
        let (config, _) = hrafnspan_quic::client_config(Some(identity.fingerprint)).unwrap();
        let connection = tokio::time::timeout(
            Duration::from_secs(2),
            hrafnspan_quic::connect(&endpoint, &config, peer, hrafnspan_tls::SERVER_NAME),
        )
        .await
        .unwrap()
        .unwrap();
        let mut control = hrafnspan_quic::open_control(&connection).await.unwrap();
        control.send(&Message::Ping(42)).await.unwrap();
        let (mut control, peer, _connection, encrypted, relay) =
            tokio::time::timeout(Duration::from_secs(2), host_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
        assert_eq!(peer, client_address);
        assert!(encrypted);
        assert!(!relay);
        assert!(matches!(control.recv().await.unwrap(), Message::Ping(42)));
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn debug_never_leaks_password_or_totp() {
        let cfg = AccountConfig {
            base: "https://signal.example.com".to_string(),
            email: "a@example.com".to_string(),
            password: "hunter2-secret".to_string(),
            totp: Some("123456".to_string()),
            device_name: "主机".to_string(),
            session_file: None,
        };
        let text = format!("{cfg:?}");
        assert!(!text.contains("hunter2"), "密码绝不能进 Debug: {text}");
        assert!(!text.contains("123456"), "TOTP 绝不能进 Debug: {text}");
        assert!(text.contains("a@example.com"), "邮箱要能看见，方便排错");
    }

    #[test]
    fn taking_old_controller_does_not_remove_replacement() {
        let mut snapshot = SessionSnapshot {
            pending: vec![
                PendingSession {
                    id: "old".into(),
                    device: "first".into(),
                    key: [1; 32],
                },
                PendingSession {
                    id: "new".into(),
                    device: "second".into(),
                    key: [2; 32],
                },
            ],
        };
        assert_eq!(snapshot.take_for(&[1; 32]).unwrap().id, "old");
        assert!(snapshot.take_for(&[1; 32]).is_none());
        assert_eq!(snapshot.take_for(&[2; 32]).unwrap().id, "new");
    }
}
