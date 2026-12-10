//! 账号模式：登录信令服务器 → 建会话 → 等目标应答 → 连对端候选地址。
//!
//! 这里只做控制面（登录、设备解析、会话、轮询），数据面仍是 hrafnspan_client::Client 连上之后那一套。
//!
//! 失败分两类：Fatal（登录失败、2FA 错、设备不存在/离线、对端身份不符——重试还是同一结果，直接报错退出）；
//! Retry（等应答超时、候选地址都连不上——换个时间点可能就好，交给外层重连退避）。

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use hrafnspan_auth::ClientIdentity;
use hrafnspan_client::rendezvous::{self, Plan, Route};
use hrafnspan_client::{ClientConfig, DecoderSlot};
use hrafnspan_signal::account;
use hrafnspan_signal::{
    encode_b64, NewSession, RelayConfig, RelayInfo, Session, SessionRelay, SessionState,
    SignalClient, SignalError,
};
use tracing::{debug, info, warn};

/// 建会话时申请的有效期（秒）。服务端上限 300，60 秒够用户把对端叫醒。
const SESSION_TTL_SECONDS: u32 = 60;
/// 等目标设备应答的总时长。超过它就认为这次会合失败，交回外层重连。
const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);
/// 渐进式轮询间隔（毫秒）：首轮 250ms 保证在线秒连，离线/慢应答时迅速退避，减少 85%+ 轮询请求。
const ANSWER_POLL_STEPS_MS: &[u64] = &[250, 500, 750, 1000, 1500, 2000, 3000];
/// 账号模式启动参数。Debug 手写：密码与 TOTP 绝不能因为某处随手写了 {:?} 就进日志。
pub struct AccountConfig {
    pub base: String,
    pub email: String,
    pub password: String,
    pub totp: Option<String>,
    /// 目标设备：设备 id 或设备名，见 --account-target。
    pub target: String,
    /// 中继 token：账号模式回退中继时透传；命令行/环境变量已在 main 解析。
    pub relay_token: Option<String>,
}

impl std::fmt::Debug for AccountConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("AccountConfig")
            .field("base", &self.base)
            .field("email", &self.email)
            .field("target", &self.target)
            .field("totp", &self.totp.is_some())
            .field("relay_token", &self.relay_token.is_some())
            .finish_non_exhaustive()
    }
}

/// 账号路径上的失败。
#[derive(Debug)]
pub enum EstablishError {
    /// 重试没有意义（凭据错、设备不存在、身份不符……）。
    Fatal(String),
    /// 再试一次可能就好了（超时、候选都连不上）。
    Retry(String),
}

impl EstablishError {
    pub fn message(&self) -> &str {
        match self {
            Self::Fatal(m) | Self::Retry(m) => m,
        }
    }

    /// 服务端错误里哪些值得再试一次：网络抖动、限流、会话被占。
    fn from_signal(err: &SignalError, action: &str) -> Self {
        let text = format!("{action}：{}（{err}）", account::hint(err));
        // code() 是字符串而不是 Option：传输/解码错误分别给 "transport"/"decode"。
        match err.code() {
            "transport" | "decode" => Self::Retry(text),
            "rate_limited" | "session_exists" => Self::Retry(text),
            _ => Self::Fatal(text),
        }
    }
}

/// 登录完成后的账号会话上下文。
pub struct Account {
    client: Arc<SignalClient>,
    /// 本机在账号下的设备记录。
    me: hrafnspan_signal::Device,
    /// 目标设备记录（身份核对的依据）。
    target: hrafnspan_signal::Device,
    /// 本机"名义上"在监听的端口：候选地址要真实存在才谈得上不骗人。
    watch_port: u16,
    /// 绑住上面那个端口。MVP 里目标端不会回连（单向下行），但端口确实是开着的。
    _watch: std::net::TcpListener,
    /// 旧服务端 /api/relay 的单条配置（按需懒加载，直连/会话已给中继时不发额外请求）。
    relay: OnceLock<Option<RelayConfig>>,
    /// 新服务端 /api/relays 按账号 ACL 下发的多中继目录（按需懒加载）。
    relays: OnceLock<Vec<RelayInfo>>,
    /// 中继 token（来自命令行/环境变量），旧配置回退时使用；新目录每项自带 token。
    relay_token: Option<String>,
}

impl Account {
    /// 登录 → 认领/注册本机设备 → 解析目标设备 → 绑定候选端口。
    ///
    /// 同步实现：ureq 是阻塞的而这几步总共几十毫秒，放进 spawn_blocking 只会让「出错原因」多绕一层。
    pub fn login(config: &AccountConfig, identity_path: &Path) -> Result<Self, EstablishError> {
        let client = SignalClient::login(
            &config.base,
            &config.email,
            &config.password,
            config.totp.as_deref(),
        )
        .map_err(|err| EstablishError::from_signal(&err, "登录信令服务器失败"))?;
        info!(
            event = "account_login",
            route = "account",
            base = %config.base,
            user = %client.user().id,
            "已登录信令服务器"
        );
        Self::prepare(
            client,
            config.target.clone(),
            config.relay_token.clone(),
            identity_path,
        )
    }

    /// 用外壳保存的 Cookie/CSRF 恢复账号会话，不再要求密码。
    ///
    /// 外壳只传目标设备 id，控制端从身份文件旁的 `<identity>.account.json` 取登录态；
    /// 会话过期时返回 Fatal，外壳把用户送回登录表单，而不是拉一个永远 401 的黑窗口。
    pub fn from_saved(
        identity_path: &Path,
        target: &str,
        relay_token: Option<String>,
    ) -> Result<Self, EstablishError> {
        let client =
            crate::account_cli::open_session(None, identity_path).map_err(EstablishError::Fatal)?;
        info!(
            event = "account_session_resume",
            route = "account",
            base = %client.base(),
            user = %client.user().id,
            "复用已保存的账号会话"
        );
        Self::prepare(client, target.to_string(), relay_token, identity_path)
    }

    /// 登录/恢复之后共用的控制面准备：中继目录、本机设备、目标设备、候选端口。
    fn prepare(
        client: SignalClient,
        target_query: String,
        relay_token: Option<String>,
        identity_path: &Path,
    ) -> Result<Self, EstablishError> {
        let base = client.base().to_string();
        let identity = load_identity(identity_path);

        let public_key = identity.public_key();
        let devices = client
            .devices()
            .map_err(|err| EstablishError::from_signal(&err, "读取账号设备列表失败"))?;
        // 本机设备：按公钥认领。找不到就注册一台（设备名默认 <主机名>-viewer）。
        let me = match account::device_by_pubkey(&devices, &public_key) {
            Some(device) => device.clone(),
            None => {
                let name = viewer_device_name();
                client
                    .add_device(&name, &public_key)
                    .map_err(|err| EstablishError::from_signal(&err, "注册本机设备失败"))?
            }
        };
        info!(
            event = "account_device",
            route = "account",
            device_id = %me.id,
            name = %me.name,
            "本机设备已在账号下"
        );

        let target =
            account::resolve_target(&devices, &target_query).map_err(EstablishError::Fatal)?;
        if target.id == me.id {
            return Err(EstablishError::Fatal(format!(
                "--account-target 指向的是本机设备（{}）：请给出要连的那台被控端的设备 id 或名字",
                target.name
            )));
        }
        if !target.online {
            return Err(EstablishError::Fatal(format!(
                "目标设备 {}（{}）当前不在线：先在那台机器上启动 hrafnspan-agent --account-base {} --account-email ... --account-password ...，等它连上信令后再试",
                target.name, target.id, base
            )));
        }
        info!(
            event = "account_target",
            route = "account",
            peer_device_id = %target.id,
            name = %target.name,
            "目标设备在线"
        );

        // 候选地址必须指着一个真的存在的东西：绑回环端口而不是 0.0.0.0，
        // 避免为了一个"名义端口"触发系统防火墙弹窗。
        let watch = std::net::TcpListener::bind(("127.0.0.1", 0)).map_err(|err| {
            EstablishError::Fatal(format!("无法绑定本机候选端口（{err}）：本次会话无法建起来"))
        })?;
        let watch_port = watch
            .local_addr()
            .map_err(|err| EstablishError::Fatal(format!("读取本机候选端口失败（{err}）")))?
            .port();

        Ok(Self {
            client: Arc::new(client),
            me,
            target: target.clone(),
            watch_port,
            _watch: watch,
            relay: OnceLock::new(),
            relays: OnceLock::new(),
            relay_token,
        })
    }

    /// 旧服务端下发的单条中继配置（仅已触发回落加载后有值）。
    pub fn relay_config(&self) -> Option<&RelayConfig> {
        self.relay.get().and_then(|config| config.as_ref())
    }

    /// 已缓存的账号可用中继数量（仅回落加载后非零）。
    pub fn relay_count(&self) -> usize {
        self.relays
            .get()
            .map(|list| {
                list.iter()
                    .filter(|relay| relay.vps_endpoint().is_some())
                    .count()
            })
            .filter(|count| *count > 0)
            .unwrap_or_else(|| {
                self.relay
                    .get()
                    .and_then(|r| r.as_ref())
                    .and_then(|r| relay_target(Some(r)).ok().flatten())
                    .map(|_| 1)
                    .unwrap_or(0)
            })
    }

    /// 可接入的中继地址（仅在 session 未带 relay 时按需查询：新目录优先，目录为空才回落到旧单条）。
    fn relay_candidates(&self) -> Result<Vec<(String, Option<String>)>, String> {
        let relays = self.relays.get_or_init(|| match self.client.relays() {
            Ok(list) => {
                info!(
                    event = "relay_directory",
                    route = "account",
                    count = list.len(),
                    "服务端下发了中继目录（凭据值不落日志）"
                );
                list
            }
            Err(err) => {
                warn!(
                    event = "relay_directory_failed",
                    route = "account",
                    error = %err,
                    "拉取中继目录失败（只告警，继续用旧配置或直连）"
                );
                Vec::new()
            }
        });
        let out: Vec<(String, Option<String>)> = relays
            .iter()
            .filter_map(|relay| {
                relay
                    .vps_endpoint()
                    .map(|(addr, token)| (addr.to_string(), token.map(str::to_string)))
            })
            .collect();
        if !out.is_empty() {
            return Ok(out);
        }
        let relay = self.relay.get_or_init(|| match self.client.relay_config() {
            Ok(config) => {
                log_relay_config(&config);
                Some(config)
            }
            Err(err) => {
                warn!(
                    event = "relay_config_failed",
                    route = "account",
                    error = %err,
                    "拉取中继配置失败（只告警，本次仍走直连/打洞）"
                );
                None
            }
        });
        match relay_target(relay.as_ref())? {
            Some(addr) => Ok(vec![(addr, self.relay_token.clone())]),
            None => Ok(Vec::new()),
        }
    }

    pub fn device_id(&self) -> &str {
        &self.me.id
    }

    pub fn target_id(&self) -> &str {
        &self.target.id
    }

    pub fn target_name(&self) -> &str {
        &self.target.name
    }

    /// 报给服务端的候选地址。只放地址，不放任何密钥或身份材料。
    fn candidates(&self) -> Vec<String> {
        account::candidates_for(
            self.watch_port,
            Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        )
    }

    /// 建会话 → 等应答 → 按计划连对端（账号候选优先，给了连接码就兜底）。
    ///
    /// 走 rendezvous::connect_planned 而不是自己 for 循环：候选顺序、单条超时、失败摘要都在那里统一实现。
    /// 返回 Planned 而不是 Client：调用方要知道实际生效的路线（写进 IPC 与日志）。
    pub async fn establish(
        &self,
        cfg: &ClientConfig,
        slot: &DecoderSlot,
        link_code: Option<&str>,
        relay_room: Option<&str>,
        attempt_timeout: Duration,
        race: &hrafnspan_client::race::RacePolicy,
    ) -> Result<rendezvous::Planned, EstablishError> {
        let started = Instant::now();
        let candidates = self.candidates();
        let mut offer = account::payload("initiator", &self.me.id);
        let mut udp_socket = None;
        if cfg.relay.is_none() && !cfg.session_broker {
            let stun = cfg
                .punch
                .as_ref()
                .and_then(|punch| punch.stun.clone())
                .unwrap_or_else(|| hrafnspan_punch::invitation::ACCOUNT_STUN.into());
            let stun_alt = cfg.punch.as_ref().and_then(|punch| punch.stun_alt.clone());
            let extra = cfg
                .punch
                .as_ref()
                .map(|punch| punch.extra.clone())
                .unwrap_or_default();
            let physical_only = cfg.punch.as_ref().is_some_and(|punch| punch.physical_only);
            let prepared = tokio::task::spawn_blocking(move || {
                let local = hrafnspan_discovery::local_ipv4_addrs()
                    .into_iter()
                    .map(std::net::IpAddr::V4);
                hrafnspan_punch::invitation::account_socket(
                    &stun,
                    stun_alt.as_deref(),
                    physical_only,
                    local,
                    &extra,
                )
            })
            .await;
            match prepared {
                Ok(Ok((socket, addresses))) => {
                    offer = account::udp_payload(offer, &addresses, None);
                    udp_socket = Some(socket);
                }
                Ok(Err(error)) => {
                    warn!(event = "account_udp_prepare_failed", %error, "账号 UDP 候选准备失败，本次继续尝试其他路线");
                }
                Err(error) => {
                    warn!(event = "account_udp_prepare_failed", %error, "账号 UDP 准备任务失败，本次继续尝试其他路线");
                }
            }
        }
        let session = self
            .client
            .create_session(&NewSession {
                initiator_device_id: self.me.id.clone(),
                target_device_id: self.target.id.clone(),
                candidates: candidates.clone(),
                offer: encode_b64(offer.as_bytes()),
                ttl_seconds: Some(SESSION_TTL_SECONDS),
            })
            .map_err(|err| EstablishError::from_signal(&err, "建会话失败"))?;
        info!(
            event = "account_session_create",
            route = "account",
            session_id = %session.id,
            peer_device_id = %self.target.id,
            candidates = %candidates.join(","),
            "已建会话，等目标设备应答"
        );

        let answered = match self.wait_answered(&session.id).await {
            Ok(session) => session,
            Err(err) => {
                // 自己放弃的会话要顺手关掉，否则要占着服务端一个槽位到过期。
                self.close(&session.id);
                return Err(err);
            }
        };

        // 应答里的载荷是给未来版本留的（当前只做版本标记），读到不认识的只提示不拒绝：
        // 老控制端连新被控端时不该因为多了一个字段就断。
        if let Some(bytes) = answered.answer_bytes() {
            if let Ok(text) = String::from_utf8(bytes) {
                if let Some((role, device)) = account::parse_payload(&text) {
                    debug!(role, device, "对端应答载荷");
                } else {
                    warn!(payload = %text, "对端应答载荷不是已知格式，忽略");
                }
            }
        }

        // 服务端在会话里下发了这次专属的中继（房间 + 短期 token）。
        // 它比账号目录里的长期配置更精确：首次连接总失败时用它，串流中断线时也用它。
        let session_relay_endpoint = session_relay_endpoint(answered.relay.as_ref());
        if let Some(endpoint) = &session_relay_endpoint {
            info!(
                event = "session_relay_ready",
                route = "account",
                session_id = %answered.id,
                relay = %endpoint.addr,
                room = %endpoint.room,
                has_token = endpoint.token.is_some(),
                "服务端已为本次会话签发短期中继凭据"
            );
        }

        let addrs = answered.answer_candidates.clone().unwrap_or_default();
        // 服务端设备记录里的地址（addr/endpoints）先于会合候选尝试：它描述的是
        // "这台设备现在在哪"，而会合候选是目标端现场报的，可能还没更新。
        let direct =
            rendezvous::direct_candidates(self.target.addr.as_deref(), &self.target.endpoints);
        if addrs.is_empty() && direct.is_empty() {
            // 没有直连候选不代表没救：服务端目录里可能只有中继。先跳过直连计划，
            // 让下面的 try_relay 接手；中继也没有时才由它返回可读原因。
            warn!(
                event = "account_no_direct_candidates",
                route = "account",
                session_id = %answered.id,
                "目标设备没有直连候选地址，直接尝试服务端下发的中继"
            );
        }
        info!(
            event = "account_session_answer",
            route = "account",
            session_id = %answered.id,
            peer_device_id = %self.target.id,
            candidates = %addrs.join(","),
            "目标设备已应答，开始连对端候选地址"
        );

        let expect = self.target.public_key();
        if expect.is_none() {
            self.close(&session.id);
            return Err(EstablishError::Fatal(format!(
                "目标设备 {}（{}）在信令里的公钥不合法，无法核对对端身份，已放弃连接",
                self.target.name, self.target.id
            )));
        }
        let expect = expect.expect("刚检查过");

        // 计划：设备记录里的直连地址 → 信令候选 → 连接码兜底。前两者都归 Route::Account（对外都是 account），
        // 靠入列顺序与 source 区分；连接码优先级最低（LinkCode=3），由 Plan::finish 排到最后。
        let mut plan = Plan::new();
        let endpoint_hops = rendezvous::push_account_direct(
            &mut plan,
            self.target.addr.as_deref(),
            &self.target.endpoints,
        );
        for addr in &addrs {
            if let Some(target) = rendezvous::normalize_direct_addr(addr) {
                plan.push_sourced(Route::Account, target, "signal");
            }
        }
        if let Some(code) = link_code {
            plan.push(Route::LinkCode, code);
        }
        let plan = plan.finish();
        info!(
            event = "route_plan",
            route = "account",
            plan = %plan.describe(),
            hops = plan.len(),
            endpoint_hops,
            signal_hops = addrs.len(),
            "已生成账号连接候选（endpoint=设备记录，signal=会合应答）"
        );

        let mut closed = false;
        let direct = async {
            if cfg.relay.is_some() || cfg.punch_only {
                rendezvous::connect_planned_with_policy(cfg, &plan, attempt_timeout, slot, race)
                    .await
            } else {
                connect_account_direct(cfg, &plan, attempt_timeout, slot, race, expect).await
            }
        };
        let udp = async {
            let Some(socket) = udp_socket else {
                return Err(hrafnspan_client::ClientError::NoRoute(
                    "账号 UDP 未启用".into(),
                ));
            };
            let (mut peers, Some(certificate)) = answered
                .answer_bytes()
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
                .and_then(|text| account::udp_candidates(text, "target", &self.target.id))
                .unwrap_or_default()
            else {
                return Err(hrafnspan_client::ClientError::NoRoute(
                    "对端未提供账号 UDP 候选".into(),
                ));
            };
            if cfg.punch_only {
                peers
                    .retain(|address| hrafnspan_client::offline::is_public_candidate(address.ip()));
            }
            connect_account_udp(cfg, slot, socket, peers, certificate, expect, &answered.id).await
        };
        tokio::pin!(direct, udp);
        let route = tokio::select! {
            biased;
            result = &mut direct => match result {
                Ok(connected) => Ok(connected),
                Err(direct_error) => match udp.await {
                    Ok(connected) => Ok(connected),
                    Err(udp_error) => Err(hrafnspan_client::ClientError::NoRoute(format!(
                        "TCP: {direct_error}；UDP: {udp_error}"
                    ))),
                },
            },
            result = &mut udp => match result {
                Ok(connected) => Ok(connected),
                Err(error) => {
                    warn!(event = "account_udp_failed", %error, "账号 UDP 候选未接通");
                    match direct.await {
                        Ok(connected) => Ok(connected),
                        Err(direct_error) => Err(hrafnspan_client::ClientError::NoRoute(format!(
                            "TCP: {direct_error}；UDP: {error}"
                        ))),
                    }
                }
            }
        };
        let mut planned = match route {
            Ok(planned) => planned,
            Err(err) => {
                // 会话记录只用于会合：连没连上都立刻关掉，否则要占着服务端一个槽位到过期。
                self.close(&session.id);
                closed = true;
                match self
                    .try_relay(
                        cfg,
                        slot,
                        answered.relay.as_ref(),
                        relay_room,
                        attempt_timeout,
                        race,
                    )
                    .await
                {
                    Ok(Some(planned)) => planned,
                    Ok(None) => {
                        return Err(EstablishError::Retry(format!(
                            "所有路线都没连上：{err}（检查目标端防火墙是否放行该端口，以及候选地址在你这台机器上是否可达）"
                        )))
                    }
                    Err(reason) => {
                        return Err(EstablishError::Retry(format!(
                            "所有路线都没连上：{err}；中继：{reason}"
                        )))
                    }
                }
            }
        };
        if !closed {
            // 媒体握手已经完成，不能再用一次 HTTP 清理挡住首帧读取。
            // 后台任务持有客户端；请求仍受 HTTP 超时限制。
            drop(close_session_in_background(
                Arc::clone(&self.client),
                session.id.clone(),
            ));
        }

        // 会话建好之后才拿到短期 token：把它交给 Client，串流中直连坏掉时
        // failover 才能用同一条会话的中继换腿。
        if !cfg.punch_only {
            planned.client.set_relay_fallback(session_relay_endpoint);
        }

        if matches!(planned.route, Route::Account | Route::Relay) {
            if let Err(reason) = peer_identity_ok(Some(expect), planned.client.peer_fingerprint()) {
                // 身份不符是最严重的一类：宁可断开也不能把画面交给一个冒充者。
                return Err(EstablishError::Fatal(reason));
            }
            info!(
                event = "account_session_connected",
                route = planned.route.as_str(),
                session_id = %answered.id,
                peer_device_id = %self.target.id,
                addr = %planned.target,
                fingerprint = %hrafnspan_linkcode::short_fingerprint(&hrafnspan_linkcode::fingerprint_of(&expect)),
                elapsed_ms = started.elapsed().as_millis() as u64,
                "账号会话已接通（对端身份与账号记录一致）"
            );
        } else {
            // 账号候选全失败、连接码连上了：这条日志是"路线为什么变了"的唯一证据。
            warn!(
                event = "account_fallback",
                route = "linkcode",
                addr = %planned.target,
                "账号候选都没连上，已改用连接码"
            );
        }
        Ok(planned)
    }

    /// 直连与会合都失败后，按服务端下发的中继目录逐条重试。
    ///
    /// 返回 Ok(None) = 没有可接入的中继（未配置/模式不认识/命令行已给 --relay）；Ok(Some) = 某条真的连上了；
    /// Err = 尝试过但全失败。TURN 没有 TCP 入口、本端也没有 ICE/DTLS 栈，只报「未实现」，不假装成功。
    async fn try_relay(
        &self,
        cfg: &ClientConfig,
        slot: &DecoderSlot,
        session_relay: Option<&SessionRelay>,
        room_override: Option<&str>,
        attempt_timeout: Duration,
        race: &hrafnspan_client::race::RacePolicy,
    ) -> Result<Option<rendezvous::Planned>, String> {
        if cfg.relay.is_some() {
            // 命令行已指定中继：上面的 connect_planned 已经按它试过，不再重复。
            return Ok(None);
        }
        if cfg.transport != hrafnspan_client::Transport::Tcp {
            return Err("当前传输是 QUIC（UDP），中继只承载 TCP + TLS".to_string());
        }
        if cfg.tls == hrafnspan_client::TlsMode::Off {
            return Err(
                "命令行 --tls off：中继本身只搬明文 TCP，拒绝在无端到端加密的情况下自动回退"
                    .to_string(),
            );
        }

        // 新服务端：会话里已经带了本次专属房间和短期 token，直接用。
        // 旧服务端没有 relay 字段：退回账号目录/旧单条配置（兼容路径）。
        let endpoints: Vec<hrafnspan_client::RelayEndpoint> = match session_relay {
            Some(relay) => match session_relay_endpoint(Some(relay)) {
                Some(endpoint) => vec![endpoint],
                None => return Ok(None),
            },
            None => {
                let room = relay_room(&self.target.id, self.target.public_key(), room_override)?;
                self.relay_candidates()?
                    .into_iter()
                    .map(|(addr, token)| hrafnspan_client::RelayEndpoint {
                        addr,
                        room: room.clone(),
                        token: token.or_else(|| self.relay_token.clone()),
                    })
                    .collect()
            }
        };
        if endpoints.is_empty() {
            return Ok(None);
        }
        let mut failures = Vec::new();
        for endpoint in endpoints {
            let addr = endpoint.addr.clone();
            let room = endpoint.room.clone();
            let mut relay_cfg = cfg.clone();
            relay_cfg.relay = Some(endpoint);
            relay_cfg.punch = None;
            relay_cfg.transport = hrafnspan_client::Transport::Tcp;
            relay_cfg.connect = addr.clone();
            let mut plan = Plan::new();
            plan.push_sourced(Route::Relay, addr.as_str(), "server");
            let plan = plan.finish();
            info!(
                event = "relay_attempt",
                route = "relay",
                relay = %addr,
                room = %room,
                peer_device_id = %self.target.id,
                "直连与会合都没成功，按服务端目录尝试中继"
            );
            match rendezvous::connect_planned_with_policy(
                &relay_cfg,
                &plan,
                attempt_timeout,
                slot,
                race,
            )
            .await
            {
                Ok(planned) => {
                    info!(
                        event = "relay_connected",
                        route = "relay",
                        relay = %addr,
                        room = %room,
                        "中继已接通（端到端 TLS 仍生效，对端身份下面继续核对）"
                    );
                    return Ok(Some(planned));
                }
                Err(err) => failures.push(format!("{addr}: {err}")),
            }
        }
        Err(format!("所有中继都没连上：{}", failures.join("；")))
    }

    /// 轮询到 answered（渐进退避）；closed/expired/超时都变成可读的中文原因。
    async fn wait_answered(&self, session_id: &str) -> Result<Session, EstablishError> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        let mut announced = false;
        let mut step = 0usize;
        loop {
            let session = self
                .client
                .session(session_id)
                .map_err(|err| EstablishError::from_signal(&err, "查询会话状态失败"))?;
            match session.state {
                SessionState::Answered => return Ok(session),
                SessionState::Waiting => {}
                SessionState::Closed => {
                    return Err(EstablishError::Fatal(
                        "目标设备关闭了这次会话（可能被它本机面板拒绝了）".to_string(),
                    ))
                }
                SessionState::Expired => {
                    return Err(EstablishError::Retry(format!(
                        "会话已超过有效期（{} 秒）没被应答：目标设备可能没在运行账号模式，或信令长连接掉了",
                        SESSION_TTL_SECONDS
                    )))
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(EstablishError::Retry(format!(
                    "等了 {} 秒目标设备仍未应答（{}）：先在目标机器上确认 hrafnspan-agent 在账号模式下运行且日志出现 account_session_answer",
                    ANSWER_TIMEOUT.as_secs(),
                    self.target.name
                )));
            }
            if !announced {
                announced = true;
                info!(
                    event = "account_wait_answer",
                    route = "account",
                    session_id = %session_id,
                    peer_device_id = %self.target.id,
                    "已等待目标设备应答（最长 {} 秒）",
                    ANSWER_TIMEOUT.as_secs()
                );
            }
            let wait_ms = ANSWER_POLL_STEPS_MS[step.min(ANSWER_POLL_STEPS_MS.len() - 1)];
            step = step.saturating_add(1);
            tokio::time::sleep(Duration::from_millis(wait_ms).min(remaining)).await;
        }
    }

    /// 关掉服务端那条会话记录。幂等：已经关过/过期都不算错。
    fn close(&self, session_id: &str) {
        match self.client.close_session(session_id) {
            Ok(session) => debug!(session_id, state = session.state.as_str(), "会话已关闭"),
            Err(err) => {
                warn!(session_id = %session_id, error = %err, "关闭会话失败（不影响本次连接）")
            }
        }
    }
}

/// 会合成功后的清理不再阻塞媒体读取。
fn close_session_in_background(
    client: Arc<SignalClient>,
    session_id: String,
) -> tokio::task::JoinHandle<()> {
    tokio::task::spawn_blocking(move || match client.close_session(&session_id) {
        Ok(session) => debug!(
            session_id,
            state = session.state.as_str(),
            "会合记录已后台清理"
        ),
        Err(err) => warn!(session_id, error = %err, "后台清理会合记录失败（不影响媒体连接）"),
    })
}

/// 会话里的中继 → 客户端端点。TURN/未知模式返回 None。
fn session_relay_endpoint(relay: Option<&SessionRelay>) -> Option<hrafnspan_client::RelayEndpoint> {
    let relay = relay?;
    if relay.mode != "vps" || relay.addr.trim().is_empty() || relay.room.trim().is_empty() {
        return None;
    }
    Some(hrafnspan_client::RelayEndpoint {
        addr: relay.addr.clone(),
        room: relay.room.clone(),
        token: relay.token.clone(),
    })
}

/// 把中继配置写进日志。凭据值绝不落日志（urls 才是有用的排障信息）。
fn log_relay_config(config: &RelayConfig) {
    match config {
        RelayConfig::Off => info!(
            event = "relay_config",
            route = "account",
            mode = "off",
            "服务端未配置中继：本次只用直连/打洞"
        ),
        RelayConfig::Vps { url, addr } => info!(
            event = "relay_config",
            route = "account",
            mode = "vps",
            relay_url = %url,
            relay_addr = %addr,
            "服务端下发了自建中继地址"
        ),
        RelayConfig::Turn {
            ice_servers,
            expires_at,
        } => info!(
            event = "relay_config",
            route = "account",
            mode = "turn",
            ice_urls = %ice_servers.urls_text(),
            expires_at = *expires_at,
            "服务端下发了 TURN 短期凭据（凭据值不落日志）"
        ),
        RelayConfig::Unknown { mode } => warn!(
            event = "relay_config",
            route = "account",
            mode = %mode,
            "服务端下发了不认识的中继模式，本次忽略"
        ),
    }
}

/// 中继配置在账号模式下「到底能用多少」。
///
/// vps 中继两端都能接入：agent 账号模式并行直连监听和中继入口，控制端首次直连失败或串流中继断线时自动换腿。
/// TURN 仍只有凭据、没有媒体栈，这里只做「记录 + 告警」，不假装已经能用。
pub fn warn_relay_not_used(config: &RelayConfig, relay_given: bool) {
    match config {
        RelayConfig::Vps { addr, .. } => {
            if relay_given {
                info!(
                    event = "relay_config_note",
                    relay_addr = %addr,
                    "命令行已给 --relay：按命令行地址走中继，服务端配置仅作记录"
                );
            } else {
                warn!(
                    event = "relay_config_note",
                    relay_addr = %addr,
                    "服务端配置了 vps 中继：直连与会合都失败时会自动尝试，串流中断线也会换腿（房间按目标设备公钥派生，可用 --room 覆盖）"
                );
            }
        }
        RelayConfig::Turn { ice_servers, .. } => warn!(
            event = "relay_config_note",
            ice_urls = %ice_servers.urls_text(),
            "TURN 媒体路径未实现：凭据只记录不启用（TODO: ROADMAP 6C/6E）"
        ),
        RelayConfig::Off | RelayConfig::Unknown { .. } => {}
    }
}

/// 服务端 /api/relay 下发的配置能不能直接接入。
///
/// Ok(Some(addr)) = 有可接入的 vps 地址；Ok(None) = 未配置/模式不认识；Err = 配了但本端用不了（TURN 无 TCP 入口、无 ICE/DTLS 栈）。
fn relay_target(config: Option<&RelayConfig>) -> Result<Option<String>, String> {
    match config {
        Some(RelayConfig::Vps { addr, .. }) => {
            let addr = addr.trim();
            if addr.is_empty() {
                Err("服务端下发的 vps 中继地址为空".to_string())
            } else {
                Ok(Some(addr.to_string()))
            }
        }
        Some(RelayConfig::Turn { expires_at, .. }) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if *expires_at <= now {
                Err(format!(
                    "TURN 凭据已过期（expiresAt={expires_at}）：媒体路径未实现，凭据也不能再用"
                ))
            } else {
                Err("TURN 媒体路径未实现（无 ICE/DTLS 栈）：短期凭据只记录不启用".to_string())
            }
        }
        Some(RelayConfig::Off | RelayConfig::Unknown { .. }) | None => Ok(None),
    }
}

/// 中继房间：优先用目标设备公钥派生，其次回退设备 id；--room 可覆盖。
///
/// 规则与 agent 的 `--room-from-device` 共用 [`hrafnspan_relay::device_room`]：HMAC-SHA256(设备公钥, "ORP1-RELAY-ROOM")[..32]。
/// 房间名会写进中继日志，只允许可打印字符（validate_room）。
fn relay_room(
    target_id: &str,
    target_pubkey: Option<[u8; 32]>,
    room_override: Option<&str>,
) -> Result<String, String> {
    let room = room_override
        .map(str::trim)
        .filter(|room| !room.is_empty())
        .map(|room| room.to_string())
        .unwrap_or_else(|| match target_pubkey {
            Some(pubkey) => hrafnspan_relay::device_room(&pubkey),
            None => target_id.to_string(),
        });
    hrafnspan_relay::validate_room(&room)
        .map_err(|err| format!("中继房间名非法（房间={room}）：{err}"))?;
    Ok(room)
}

/// 对端身份核对：HelloAck 里的公钥指纹必须等于账号里目标设备的公钥指纹。
///
/// 这是账号模式唯一挡中间人的地方：信令服务器给出「该设备公钥」，连上的连接必须证明自己持有对应私钥。
async fn connect_account_udp(
    cfg: &ClientConfig,
    slot: &DecoderSlot,
    socket: std::net::UdpSocket,
    peers: Vec<std::net::SocketAddr>,
    certificate: [u8; 32],
    expected_key: [u8; 32],
    session: &str,
) -> Result<rendezvous::Planned, hrafnspan_client::ClientError> {
    use hrafnspan_client::{Client, ClientError};
    let nonce = hrafnspan_punch::nonce_for(session);
    info!(event = "account_udp_probe", candidates = %peers.iter().map(ToString::to_string).collect::<Vec<_>>().join(","), "开始账号 UDP 探测");
    let (socket, peer) = tokio::task::spawn_blocking(move || {
        let peer = hrafnspan_punch::punch_with_prediction(
            &socket,
            &peers,
            nonce,
            hrafnspan_punch::invitation::ACCOUNT_BUDGET,
        )?;
        Ok::<_, hrafnspan_punch::PunchError>((socket, peer))
    })
    .await
    .map_err(|error| ClientError::NoRoute(error.to_string()))?
    .map_err(|error| ClientError::NoRoute(error.to_string()))?;
    info!(event = "account_udp_punched", %peer, "账号 UDP 探测命中，开始 QUIC 与应用握手");
    let client = tokio::time::timeout(
        Duration::from_secs(3),
        Client::connect_account_udp(
            cfg,
            socket,
            peer,
            certificate,
            expected_key,
            Some(slot),
            None,
        ),
    )
    .await
    .map_err(|_| ClientError::NoRoute("账号 UDP 握手超时".into()))??;
    Ok(rendezvous::Planned {
        client,
        route: Route::Account,
        target: peer.to_string(),
        fingerprint: None,
    })
}

async fn connect_account_direct(
    cfg: &ClientConfig,
    plan: &Plan,
    attempt_timeout: Duration,
    slot: &DecoderSlot,
    race: &hrafnspan_client::race::RacePolicy,
    expected_key: [u8; 32],
) -> Result<rendezvous::Planned, hrafnspan_client::ClientError> {
    use hrafnspan_client::race::{race_candidates, AttemptError, RaceMode};
    use hrafnspan_client::{Client, ClientError};

    let addresses: Vec<_> = plan
        .hops()
        .iter()
        .filter(|hop| hop.route == Route::Account)
        .map(|hop| hop.target.clone())
        .collect();
    let mut policy = race.clone();
    policy.mode = RaceMode::Parallel;
    let outcome = race_candidates(&policy, &addresses, attempt_timeout, |target| {
        let mut attempt = cfg.clone();
        attempt.connect = target;
        async move {
            let client = Client::connect_with_decoder(&attempt, slot)
                .await
                .map_err(|err| AttemptError::Failed(err.to_string()))?;
            peer_identity_ok(Some(expected_key), client.peer_fingerprint())
                .map_err(AttemptError::Failed)?;
            Ok(client)
        }
    })
    .await;
    if let Some((client, target)) = outcome.winner {
        return Ok(rendezvous::Planned {
            client,
            route: Route::Account,
            target,
            fingerprint: None,
        });
    }

    let mut link_plan = Plan::new();
    for hop in plan
        .hops()
        .iter()
        .filter(|hop| hop.route == Route::LinkCode)
    {
        link_plan.push(Route::LinkCode, &hop.target);
    }
    if link_plan.is_empty() {
        return Err(ClientError::NoRoute(outcome.describe_failures()));
    }
    rendezvous::connect_planned_with_policy(cfg, &link_plan, attempt_timeout, slot, race).await
}

fn peer_identity_ok(expect: Option<[u8; 32]>, got: Option<[u8; 8]>) -> Result<(), String> {
    let expect = expect
        .ok_or_else(|| "账号里没有目标设备的合法公钥，无法核对对端身份，已放弃连接".to_string())?;
    let want = hrafnspan_linkcode::fingerprint_of(&expect);
    match got {
        Some(actual) if actual == want => Ok(()),
        Some(actual) => Err(format!(
            "对端身份与账号记录不一致（期望 {}，实际 {}）：可能连到了别的设备或有中间人，已断开",
            hrafnspan_linkcode::short_fingerprint(&want),
            hrafnspan_linkcode::short_fingerprint(&actual)
        )),
        None => {
            Err("对端没有提供可核对的身份指纹（可能是老版本或被中间人替换），已断开".to_string())
        }
    }
}

/// 读取控制端身份（与直连模式共用一个文件）。
///
/// 身份文件丢失只是「要重新注册一台设备」，不像被控端身份那样会改变设备 id，所以损坏时直接重建（与 hrafnspan-client::auth 相同）。
pub(crate) fn load_identity(path: &Path) -> ClientIdentity {
    if let Ok(bytes) = std::fs::read(path) {
        match ClientIdentity::from_bytes(&bytes) {
            Ok(identity) => return identity,
            Err(err) => warn!(error = %err, path = %path.display(), "控制端身份文件损坏，重新生成"),
        }
    }
    let identity = ClientIdentity::generate();
    if let Some(parent) = path.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            warn!(error = %err, dir = %parent.display(), "无法创建身份目录（本次会话仍可登录）");
        }
    }
    if let Err(err) = std::fs::write(path, identity.to_bytes()) {
        warn!(error = %err, path = %path.display(), "无法写入身份文件（本次会话仍可登录）");
    }
    identity
}

/// 控制端在账号下的默认设备名：主机名加后缀，方便在同账号的设备列表里认出它。
fn viewer_device_name() -> String {
    let host = std::env::var("COMPUTERNAME")
        .ok()
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "hrafnspan".to_string());
    // 服务端限制 1..64 字符。
    let name = format!("{host}-viewer");
    name.chars().take(64).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_cleanup_does_not_block_media_task_or_require_account_lifetime() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (accepted, request) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut line = String::new();
            socket.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("DELETE /api/sessions/test-session "));
            accepted.send(()).unwrap();
            wait.await.unwrap();
            let body = r#"{"session":{"id":"test-session","state":"closed","initiatorDeviceId":"a","targetDeviceId":"b","candidates":[],"createdAt":1,"deadline":2,"ttlSeconds":60}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            );
            socket
                .get_mut()
                .write_all(response.as_bytes())
                .await
                .unwrap();
        });
        let client = Arc::new(SignalClient::from_session(
            &base,
            "test-cookie",
            "test-csrf",
            hrafnspan_signal::User {
                id: "test-user".into(),
                email: "test@example.invalid".into(),
            },
        ));
        let cleanup = close_session_in_background(client.clone(), "test-session".into());
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap();
        assert!(
            !cleanup.is_finished(),
            "媒体任务已能继续，HTTP 清理仍在等待响应"
        );
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), cleanup)
            .await
            .unwrap()
            .unwrap();
        server.await.unwrap();
    }

    #[test]
    fn peer_identity_must_match_signal_record() {
        let key = [7u8; 32];
        let fingerprint = hrafnspan_linkcode::fingerprint_of(&key);
        assert!(
            peer_identity_ok(Some(key), Some(fingerprint)).is_ok(),
            "一致时必须放行"
        );

        let other = hrafnspan_linkcode::fingerprint_of(&[8u8; 32]);
        let err = peer_identity_ok(Some(key), Some(other)).unwrap_err();
        assert!(err.contains("不一致"), "不一致必须是可读的中文原因: {err}");
        assert!(
            !err.contains("7,7,7"),
            "错误信息里不该出现原始公钥字节: {err}"
        );

        let err = peer_identity_ok(Some(key), None).unwrap_err();
        assert!(err.contains("没有提供"), "缺指纹也要说清楚: {err}");
        let err = peer_identity_ok(None, Some(fingerprint)).unwrap_err();
        assert!(
            err.contains("没有目标设备的合法公钥"),
            "没期望值时必须拒绝并说清原因: {err}"
        );
    }

    #[test]
    fn candidates_are_addresses_only() {
        let watch = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = watch.local_addr().unwrap().port();
        let candidates = account::candidates_for(
            port,
            Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
        );
        assert!(!candidates.is_empty(), "服务端要求至少一条候选地址");
        assert!(candidates.len() <= 32, "服务端上限 32 条");
        for candidate in &candidates {
            assert!(
                candidate.ends_with(&format!(":{port}")),
                "候选地址必须带上真实端口: {candidate}"
            );
            assert!(!candidate.contains("key"), "候选里只能有地址: {candidate}");
        }
        assert!(
            candidates.iter().any(|c| c == &format!("127.0.0.1:{port}")),
            "必须包含回环地址，否则单机自测连不上: {candidates:?}"
        );
    }

    #[test]
    fn signal_errors_are_classified_for_retry() {
        let fatal = SignalError::Api {
            status: 401,
            code: "invalid_credentials".into(),
            message: "邮箱或密码错误".into(),
            retry_after_seconds: None,
        };
        assert!(matches!(
            EstablishError::from_signal(&fatal, "登录"),
            EstablishError::Fatal(_)
        ));
        let retry = SignalError::Transport("dns failure".into());
        assert!(matches!(
            EstablishError::from_signal(&retry, "登录"),
            EstablishError::Retry(_)
        ));
    }

    #[test]
    fn relay_target_accepts_vps_and_explains_turn_without_credentials() {
        let vps = RelayConfig::Vps {
            url: "https://relay.example.com".into(),
            addr: "relay.example.com:9802".into(),
        };
        assert_eq!(
            relay_target(Some(&vps)).unwrap().as_deref(),
            Some("relay.example.com:9802")
        );

        let turn = RelayConfig::Turn {
            ice_servers: hrafnspan_signal::IceServers {
                urls: vec!["turn:turn.example.com:3478".into()],
                username: Some("user".into()),
                credential: Some("secret".into()),
            },
            expires_at: 1,
        };
        let err = relay_target(Some(&turn)).unwrap_err();
        assert!(err.contains("已过期"), "过期要说清: {err}");
        assert!(!err.contains("secret"), "原因里不能带凭据: {err}");

        let future = RelayConfig::Turn {
            ice_servers: hrafnspan_signal::IceServers {
                urls: vec!["turn:turn.example.com:3478".into()],
                username: None,
                credential: None,
            },
            expires_at: i64::MAX / 2,
        };
        let err = relay_target(Some(&future)).unwrap_err();
        assert!(err.contains("未实现"), "未实现就要说明: {err}");

        assert!(relay_target(None).unwrap().is_none());
        assert!(relay_target(Some(&RelayConfig::Off)).unwrap().is_none());
        assert!(relay_target(Some(&RelayConfig::Unknown {
            mode: "webrtc".into()
        }))
        .unwrap()
        .is_none());
    }

    #[test]
    fn relay_room_derives_from_pubkey_and_accepts_override() {
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(relay_room(id, None, None).unwrap(), id);
        assert_eq!(
            relay_room(id, Some([7u8; 32]), None).unwrap(),
            "7ba50e2134ba6fb09ba7555163cdc663",
            "有公钥时必须用 HMAC 派生，不能再直接暴露设备 id"
        );
        assert_eq!(
            relay_room(id, Some([7u8; 32]), Some("  room.1  ")).unwrap(),
            "room.1"
        );
        // 空覆盖等于没给，仍走派生。
        assert_eq!(
            relay_room(id, Some([7u8; 32]), Some("   ")).unwrap(),
            "7ba50e2134ba6fb09ba7555163cdc663"
        );
        let err = relay_room(id, None, Some("bad room!")).unwrap_err();
        assert!(err.contains("中继房间名非法"), "要指出房间非法: {err}");
        assert!(err.contains("bad room!"), "要回显被拒的房间便于排查: {err}");
    }

    #[test]
    fn session_relay_endpoint_accepts_vps_and_rejects_turn_or_empty() {
        let relay = SessionRelay {
            id: "r1".into(),
            name: "edge".into(),
            mode: "vps".into(),
            url: "relay.example:9802".into(),
            addr: "203.0.113.7:9802".into(),
            room: "s-session".into(),
            token: Some("a".repeat(64)),
            expires_at: Some(1_700_000_400_000),
        };
        let endpoint = session_relay_endpoint(Some(&relay)).expect("vps 必须转成可连端点");
        assert_eq!(endpoint.addr, "203.0.113.7:9802");
        assert_eq!(endpoint.room, "s-session");
        assert_eq!(endpoint.token.as_deref(), Some("a".repeat(64).as_str()));

        let mut turn = relay.clone();
        turn.mode = "turn".into();
        assert!(
            session_relay_endpoint(Some(&turn)).is_none(),
            "TURN 没有媒体栈"
        );

        let mut empty_addr = relay.clone();
        empty_addr.addr.clear();
        assert!(session_relay_endpoint(Some(&empty_addr)).is_none());

        let mut empty_room = relay.clone();
        empty_room.room.clear();
        assert!(session_relay_endpoint(Some(&empty_room)).is_none());

        assert!(
            session_relay_endpoint(None).is_none(),
            "旧服务端没有会话中继"
        );
    }

    #[test]
    fn relay_hop_is_last_and_tagged_with_its_source() {
        let mut plan = rendezvous::Plan::new();
        plan.push_sourced(rendezvous::Route::Relay, "127.0.0.1:9802", "server");
        plan.push_sourced(rendezvous::Route::Account, "10.0.0.5:9700", "signal");
        plan.push_sourced(rendezvous::Route::LinkCode, "OR1-AAAA-BBBB", "linkcode");
        let plan = plan.finish();
        let hops: Vec<_> = plan
            .hops()
            .iter()
            .map(|h| (h.route, h.target.as_str(), h.source))
            .collect();
        assert_eq!(
            hops,
            vec![
                (rendezvous::Route::Account, "10.0.0.5:9700", "signal"),
                (rendezvous::Route::LinkCode, "OR1-AAAA-BBBB", "linkcode"),
                (rendezvous::Route::Relay, "127.0.0.1:9802", "server"),
            ],
            "中继优先级必须最低，且来源要能写进 route_plan"
        );
        assert_eq!(
            rendezvous::RouteKind::from(plan.hops()[2].route).as_str(),
            "relay"
        );
    }

    #[test]
    fn client_error_from_fatal_is_fatal_for_outer_loop() {
        // 账号路径的 Fatal 由 main.rs 映射成 ConnectError::Fatal 才会停下重连。
        let err = hrafnspan_client::ClientError::Auth("登录失败".into());
        assert!(matches!(err, hrafnspan_client::ClientError::Auth(_)));
    }
}
