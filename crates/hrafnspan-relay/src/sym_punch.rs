//! 二期打洞：多 socket + 控制帧 + 撒包会话，对称 NAT 下也能打通。
//! 失败一律返回 RelayError::Punch，由调用方回退 TLS 中继（与一期同一契约）。

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use hrafnspan_punch::classify::{self, PathClass};
use hrafnspan_punch::control::{self, Frame, Hello, NatClass};
use hrafnspan_punch::sym::{
    self, BackOff, PortSweep, PortTable, SendLimiter, SocketSet, SymConfig,
};
use hrafnspan_punch::{AddrFamily, ExtraEgress, NatKind};

use crate::{connect_with_token, resolve_all, PunchConfig, Punched, RelayError, Role};

/// Public-only diagnostics must exclude shared, documentation and TUN ranges too.
pub fn public_candidate_ip(ip: IpAddr) -> bool {
    match hrafnspan_punch::unmap_addr(SocketAddr::new(ip, 1)).ip() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && (c == 0 || c == 2))
                && !(a == 192 && b == 88 && c == 99)
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 198 && b == 51 && c == 100)
                && !(a == 203 && b == 0 && c == 113)
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            (segments[0] & 0xe000) == 0x2000
                && !(segments[0] == 0x2001 && segments[1] < 0x0200)
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                && segments[0] != 0x2002
                && !(segments[0] == 0x3fff && segments[1] < 0x1000)
        }
    }
}

fn retain_public_hello(hello: &mut Hello) {
    let before = hello.cand.len() + hello.obs.len() + hello.ips.len();
    hello.cand.retain(|addr| public_candidate_ip(addr.ip()));
    hello.obs.retain(|addr| public_candidate_ip(addr.ip()));
    hello.ips.retain(|ip| public_candidate_ip(*ip));
    tracing::info!(
        event = "punch_public_filter",
        removed = before - hello.cand.len() - hello.obs.len() - hello.ips.len(),
        "公网打洞候选已过滤"
    );
}

/// 打洞会话的可调参数。全部带默认值，调用方只想换节奏时用 ..Default::default()。
#[derive(Debug, Clone)]
pub struct SymPunchOptions {
    /// 调试时仅公布和探测公网候选地址。
    pub public_only: bool,
    /// 撒包节奏与套接字数量（见 SymConfig）。
    pub sym: SymConfig,
    /// 连上中继后先安静读这么久以区分一期/二期对端（默认 250 ms）；不能为 0，否则两侧同时写 Hello 会让老对端解析失败。
    pub startup_probe: Duration,
    /// 等对端 Hello 的总上限（默认 10 s），含「短等待 + 重连」整段预算，不是单次读超时。
    pub hello_wait: Duration,
    /// 单次等对端 Hello 的短等待（默认 2 s）。超时立刻关掉这条中继连接重连一次，
    /// 换一个配对对象——陈旧配对的对端永远不会说话，干等只会把总预算烧光。
    pub hello_step: Duration,
    /// 等 Hello 的尝试次数，含首次（默认 5）；总时长仍受 hello_wait 约束。
    pub hello_attempts: usize,
    /// 退回一期路径时的打洞窗口（默认沿用 crate::PUNCH_TIMEOUT＝5 s）。
    pub legacy_timeout: Duration,
    /// 单次 STUN 查询的超时（默认 1 s）。
    pub stun_timeout: Duration,
    /// 本机安装级稳定标识（16 位十六进制），由调用方持久化后传入：必须跨会话、跨重启稳定，否则自配对检查失效。
    /// 被控端读 %APPDATA%\\Hrafnspan\\install-id；None 时退化为进程级稳定值。
    pub dev: Option<String>,
}

impl Default for SymPunchOptions {
    fn default() -> Self {
        Self {
            public_only: false,
            sym: SymConfig::default(),
            startup_probe: Duration::from_millis(250),
            hello_wait: Duration::from_secs(10),
            hello_step: Duration::from_secs(2),
            hello_attempts: 5,
            legacy_timeout: crate::PUNCH_TIMEOUT,
            stun_timeout: Duration::from_secs(1),
            dev: None,
        }
    }
}

/// 一次会话要用到的全部输入。异步外壳算好、阻塞核心只读。
#[derive(Debug, Clone)]
struct SessionPlan {
    family: AddrFamily,
    /// 中继那条 TCP 选中的本机地址：本端候选 IP 取自它；「仅使用物理网络设备」时换成物理网卡地址，避免公布 TUN 内网地址。
    local_ip: IpAddr,
    /// 已解析、已按套接字族筛过的 STUN 服务器（ip:port 文本形式，classify_path 直接吃）。
    stun_servers: Vec<String>,
    stun_timeout: Duration,
    extra: Vec<ExtraEgress>,
    dev: String,
    nonce: [u8; 8],
    role: Role,
    opts: SymPunchOptions,
    /// 「仅使用物理网络设备」选中的网卡：套接字绑它的地址、候选 IP 也用它。
    /// None = 默认绑定（0.0.0.0，出口跟随系统路由，可能走 TUN）。
    bind: Option<hrafnspan_punch::PhysicalIface>,
    /// 中继地址（原样，可能带主机名）。等 Hello 超时后要重连的就是它。
    relay_addr: String,
    /// 房间名：重连中继的 hello 要重发同一个房间，否则新连接会挂到别人房间里。
    room: String,
    /// 中继 token：重连时 hello 必须带同一份证明，否则会被要求鉴权的中继拒掉。
    relay_token: Option<String>,
}

/// 经中继做一次二期打洞，命中后交出那一路套接字；失败返回 Punch，调用方回退 TLS 中继。
pub async fn punch_via_relay_sym(
    relay_addr: &str,
    role: Role,
    room: &str,
    punch: &PunchConfig,
    opts: &SymPunchOptions,
) -> Result<Punched, RelayError> {
    // 进程内串行：同一 (中继, 角色) 同时只允许一条打洞会话，槽键不含房间。
    // 否则同一设备的多条待配连接会被中继配到一起、在局域网内假打通；不用全局锁：不同角色可并行。
    let _slot = acquire_punch_slot(relay_addr, role).await;

    let punch_conn = connect_with_token(
        relay_addr,
        Role::Punch,
        room,
        punch.relay_token.as_deref().map(str::as_bytes),
    )
    .await?;
    let relay_local_ip = punch_conn
        .local_addr()
        .map(|addr| addr.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));

    // STUN 主机名可能只有 AAAA，所以先全部解析回来，再按族挑。
    let stun_addrs = match punch.stun.as_deref() {
        Some(server) => Some(resolve_all(server).await?),
        None => None,
    };
    let stun_alt_addrs = match punch.stun_alt.as_deref() {
        Some(server) => Some(resolve_all(server).await?),
        None => None,
    };
    let (family, local_ip) = plan_family(relay_local_ip, &stun_addrs);
    let bind = pick_bind(punch);
    let local_ip = bind_local_ip(family, local_ip, bind.as_ref());
    let stun_servers = plan_stun_servers(family, &[&stun_addrs, &stun_alt_addrs]);

    let conn = punch_conn.into_std().map_err(RelayError::Io)?;
    conn.set_nonblocking(false).map_err(RelayError::Io)?;

    let plan = SessionPlan {
        family,
        local_ip,
        bind,
        stun_servers,
        stun_timeout: opts.stun_timeout,
        extra: punch.extra.clone(),
        // 安装级稳定标识 + 角色：同一安装同一角色的两条会话必须同 dev（自配对检查才拦得住），
        // 同一台机器上的被控端与控制端必须不同 dev（它们是正常配对，不能误判）。
        dev: session_dev(dev_base(opts), role),
        nonce: hrafnspan_punch::nonce_for(room),
        role,
        opts: opts.clone(),
        relay_addr: relay_addr.to_string(),
        room: room.to_string(),
        relay_token: punch.relay_token.clone(),
    };
    tracing::info!(
        event = "punch_sym_plan",
        role = ?role,
        family = family.name(),
        local = %hrafnspan_punch::redact_addr(SocketAddr::new(local_ip, 0)),
        bind = plan.bind.as_ref().map(|b| b.name.as_str()).unwrap_or("-"),
        bind_ip = %plan.bind.as_ref().map(|b| b.ip.to_string()).unwrap_or_else(|| "-".into()),
        sockets = plan.opts.sym.sockets,
        sweep = plan.opts.sym.sweep,
        per_round_wait_ms = plan.opts.sym.per_round_wait.as_millis() as u64,
        total_budget_ms = plan.opts.sym.total_budget.as_millis() as u64,
        max_packets = plan.opts.sym.max_packets,
        max_pps = plan.opts.sym.max_pps,
        stun = plan.stun_servers.len(),
        extra = plan.extra.len(),
        dev = %plan.dev,
        "二期打洞会话开始"
    );

    // 入向 UDP 是打洞的硬前提：Windows 默认丢弃未放行入向包，表现与 NAT 不通无法区分。
    // 这里只做只读检查 + 非提权尝试，提权留给设置页，避免打洞时弹 UAC。
    let firewall = hrafnspan_punch::firewall::ensure(false);
    if !matches!(
        firewall,
        hrafnspan_punch::firewall::FirewallStatus::AlreadyAllowed
    ) {
        tracing::warn!(
            event = "punch_firewall",
            family = family.name(),
            status = %firewall.describe(),
            hint = hrafnspan_punch::firewall::blocked_hint(),
            "入向 UDP 可能没放行"
        );
    }

    let session = plan.clone();
    tokio::task::spawn_blocking(move || run_session_blocking(conn, &session))
        .await
        .map_err(|e| RelayError::Punch(format!("打洞会话任务异常退出: {e}")))?
}

/// 带外交换候选的直接打洞：不连中继，对端 Hello 由调用方传入。
/// `room` 只用于派生 nonce，两侧必须一致，否则收到的包会被当成别人的。
pub async fn punch_direct<F>(
    room: &str,
    punch: &PunchConfig,
    opts: &SymPunchOptions,
    role: Role,
    exchange: F,
) -> Result<Punched, RelayError>
where
    F: FnOnce(&Hello) -> Result<Hello, RelayError> + Send + 'static,
{
    let stun_addrs = match punch.stun.as_deref() {
        Some(server) => Some(resolve_all(server).await?),
        None => None,
    };
    let stun_alt_addrs = match punch.stun_alt.as_deref() {
        Some(server) => Some(resolve_all(server).await?),
        None => None,
    };
    // 没有中继连接可以借用本机地址，按 STUN 的族挑（v4 优先，见 plan_family 的例外分支）。
    let (family, local_ip) = plan_family(IpAddr::V4(Ipv4Addr::UNSPECIFIED), &stun_addrs);
    let bind = pick_bind(punch);
    let local_ip = bind_local_ip(family, local_ip, bind.as_ref());
    let stun_servers = plan_stun_servers(family, &[&stun_addrs, &stun_alt_addrs]);
    let plan = SessionPlan {
        family,
        local_ip,
        bind,
        stun_servers,
        stun_timeout: opts.stun_timeout,
        extra: punch.extra.clone(),
        dev: session_dev(dev_base(opts), role),
        nonce: hrafnspan_punch::nonce_for(room),
        role,
        opts: opts.clone(),
        relay_addr: String::new(),
        room: room.to_string(),
        relay_token: None,
    };
    let started = Instant::now();
    tokio::task::spawn_blocking(move || {
        let bind = plan.bind.as_ref().map(|b| b.ip);
        let sockets = SocketSet::new_on(plan.opts.sym.sockets, plan.family, bind).map_err(|e| {
            RelayError::Punch(format!(
                "打洞套接字阵列创建失败（{} × {}，bind={}）：{e}",
                plan.opts.sym.sockets,
                plan.family.name(),
                bind.map(|ip| ip.to_string())
                    .unwrap_or_else(|| "0.0.0.0".into())
            ))
        })?;
        let path = classify_first(&sockets, &plan.stun_servers, plan.stun_timeout);
        let kinds: Vec<NatKind> = plan.extra.iter().map(|entry| entry.nat).collect();
        let role_sym = classify::role_is_symmetric(&path, &kinds);
        let observed = observed_samples(&sockets, &path, &plan.stun_servers, plan.stun_timeout);
        let first_port = sockets
            .local_addrs()
            .first()
            .map(|addr| addr.port())
            .unwrap_or(0);
        let (candidates, ips) = build_candidates(&sockets, &plan, &observed, first_port);
        let mut hello = Hello {
            dev: plan.dev.clone(),
            nat: if role_sym {
                NatClass::Sym
            } else {
                NatClass::Cone
            },
            socks: sockets.len().min(u8::MAX as usize) as u8,
            cand: candidates,
            ips,
            obs: observed,
        };
        if plan.opts.public_only {
            retain_public_hello(&mut hello);
        }
        tracing::info!(
            event = "punch_direct_hello",
            dev = %plan.dev,
            socks = hello.socks,
            role_sym,
            path = %path.describe(),
            cand = ?redact_all(&hello.cand),
            ips = ?hello.ips,
            obs = ?redact_all(&hello.obs),
            "离线打洞：本端候选已就绪，等待带外交换对端候选"
        );
        let peer = exchange(&hello)?;
        tracing::info!(
            event = "punch_direct_peer",
            peer_dev = %peer.dev,
            peer_nat = peer.nat.as_str(),
            peer_cand = ?redact_all(&peer.cand),
            peer_ips = ?peer.ips,
            "离线打洞：已拿到对端候选"
        );
        punch_against(&plan, sockets, &hello, &peer, role_sym, None, started)
    })
    .await
    .map_err(|e| RelayError::Punch(format!("离线打洞任务异常退出: {e}")))?
}

/// 阻塞核心：建套接字阵列 → 分类 → 交换 Hello（或识别老对端）→ 撒包 → 交出套接字。
/// 整段跑在 spawn_blocking 里，因为 poll_hit 与 sweep 都是阻塞的。
fn run_session_blocking(conn: TcpStream, plan: &SessionPlan) -> Result<Punched, RelayError> {
    let started = Instant::now();
    let control = Control::new(conn);

    let bind = plan.bind.as_ref().map(|b| b.ip);
    let sockets = SocketSet::new_on(plan.opts.sym.sockets, plan.family, bind).map_err(|e| {
        RelayError::Punch(format!(
            "打洞套接字阵列创建失败（{} × {}，bind={}）：{e}",
            plan.opts.sym.sockets,
            plan.family.name(),
            bind.map(|ip| ip.to_string())
                .unwrap_or_else(|| "0.0.0.0".into())
        ))
    })?;
    let sock_count = sockets.len();
    let first_port = sockets
        .local_addrs()
        .first()
        .map(|addr| addr.port())
        .unwrap_or(0);

    // 分类：只问第一路套接字（各 socket 的映射端口不同，分类要的是「这条路径」的代表值）。
    let path = classify_first(&sockets, &plan.stun_servers, plan.stun_timeout);
    // 角色判定把用户声明的出口 NAT 类型一起算进去：自己有一条锥形出口时，
    // 即使 STUN 判成对称型也该由对端撒包（见 hrafnspan_punch::classify::role_is_symmetric）。
    let nat_kinds: Vec<NatKind> = plan.extra.iter().map(|entry| entry.nat).collect();
    let role_sym = classify::role_is_symmetric(&path, &nat_kinds);

    // 观测样本：锥形路径直接有地址；对称路径 PathClass 只带端口区间，
    // 不再问一次就拿不到公网 IP，而 ips 列表缺了它，锥形侧就没有目标可撒。
    let observed = observed_samples(&sockets, &path, &plan.stun_servers, plan.stun_timeout);

    let (candidates, ips) = build_candidates(&sockets, plan, &observed, first_port);
    let mut hello = Hello {
        dev: plan.dev.clone(),
        nat: if role_sym {
            NatClass::Sym
        } else {
            NatClass::Cone
        },
        socks: sock_count.min(u8::MAX as usize) as u8,
        cand: candidates.clone(),
        ips: ips.clone(),
        obs: observed.clone(),
    };
    if plan.opts.public_only {
        retain_public_hello(&mut hello);
    }
    tracing::info!(
        event = "punch_exchange",
        proto = "punch2",
        family = plan.family.name(),
        sockets = sock_count,
        path = %path.describe(),
        role_sym,
        cand = ?redact_all(&candidates),
        ips = ?ips,
        obs = ?redact_all(&observed),
        "本端候选已就绪，开始交换 Hello"
    );

    // 先探一小段再决定写什么；等不到 Hello（多半配到陈旧连接）就关掉重连，最多 hello_attempts 次。
    let hello_deadline = Instant::now() + plan.opts.hello_wait;
    let (mut control, opening) = open_with_reopen(control, &hello, plan, hello_deadline)?;
    let peer = match opening {
        Opening::Legacy(peers) => {
            return legacy_fallback(
                &mut control,
                sockets,
                plan,
                &peers,
                &observed,
                first_port,
                path.is_symmetric(),
                started,
            );
        }
        Opening::Sym(peer) => peer,
    };
    tracing::info!(
        event = "punch_exchange",
        proto = "punch2",
        dev = %plan.dev,
        nat = hello.nat.as_str(),
        socks = hello.socks,
        peer_dev = %peer.dev,
        peer_nat = peer.nat.as_str(),
        peer_socks = peer.socks,
        peer_cand = ?redact_all(&peer.cand),
        peer_ips = ?peer.ips,
        peer_obs = ?redact_all(&peer.obs),
        "对端 Hello 已收到"
    );

    punch_against(
        plan,
        sockets,
        &hello,
        &peer,
        role_sym,
        Some(&mut control),
        started,
    )
}

/// 拿到对端 Hello 后的打洞主体；`control` 为 None 即离线模式（无 Hard 指令与回执）。
fn punch_against(
    plan: &SessionPlan,
    sockets: SocketSet,
    hello: &Hello,
    peer: &Hello,
    role_sym: bool,
    mut control: Option<&mut Control>,
    started: Instant,
) -> Result<Punched, RelayError> {
    let mut filtered_peer = peer.clone();
    if plan.opts.public_only {
        retain_public_hello(&mut filtered_peer);
    }
    let peer = &filtered_peer;
    let sock_count = sockets.len();
    // 对端公布的自有地址：直接打（锥形侧的映射与目的无关，公布的端口就是能用的口）。
    let mut peer_direct: Vec<SocketAddr> = peer
        .cand
        .iter()
        .chain(peer.obs.iter())
        .copied()
        .map(hrafnspan_punch::unmap_addr)
        .filter_map(|addr| hrafnspan_punch::peer_for_socket(addr, plan.family))
        .collect();
    // 本端所有套接字地址：既剔「打到自己」的目标，也拒「自己绕回来的包」——
    // 同一设备两条会话共用同一 nonce（由房间名派生），只看 nonce 分不出这两种包。
    let locals: Vec<SocketAddr> = sockets
        .local_addrs()
        .iter()
        .map(|addr| hrafnspan_punch::unmap_addr(*addr))
        .collect();
    let self_targets = hrafnspan_punch::strip_self_addrs(&mut peer_direct, &locals);
    if self_targets > 0 {
        tracing::warn!(
            event = "punch_sym_self_skip",
            dropped = self_targets,
            "对端公布的候选里有本端自己的地址（端口预测命中本端），已剔除"
        );
    }
    let peer_ips: Vec<IpAddr> = peer
        .ips
        .iter()
        .copied()
        .filter(|ip| AddrFamily::of(*ip) == plan.family)
        .collect();
    let my_ips: Vec<IpAddr> = hello
        .ips
        .iter()
        .copied()
        .filter(|ip| AddrFamily::of(*ip) == plan.family)
        .collect();
    if peer_direct.is_empty() && peer_ips.is_empty() {
        return Err(RelayError::Punch(
            "对端 Hello 里既没有可用候选也没有同族出口 IP".into(),
        ));
    }

    // 两侧是否都不对称：决定撒包节奏用 cone 还是 sym 退避表（只有含对称侧才需要 64 s 那档）。
    let any_sym = role_sym || peer.nat == NatClass::Sym;
    // 谁下指令：对称侧一定驱动；两侧都是锥形时按 dev 字典序挑，双方算出同一全序，无需协商。
    let driver = role_sym || (!role_sym && peer.nat == NatClass::Cone && plan.dev < peer.dev);
    tracing::info!(
        event = "punch_sym_roles",
        driver,
        role_sym,
        peer_nat = peer.nat.as_str(),
        any_sym,
        peer_direct = peer_direct.len(),
        peer_ips = peer_ips.len(),
        "打洞角色已确定"
    );

    let round_seed = u64::from_le_bytes(plan.nonce);
    // 撒包目标：跨网不可达的地址（私网/环回/链路本地）不占撒包预算，但仍留在
    // peer_direct 里（同局域网时它们就是唯一可达的目标）。见 sweep_targets 的文档。
    let (sweep_ips, sweep_dropped) = sweep_targets(&peer_ips);
    // 端口邻域基准 = 对端公布过的公网端口；没有就退回全量洗牌。
    let bases = sweep_bases(&peer_direct);
    let table = if bases.is_empty() {
        PortTable::new(dev_seed(&plan.dev) ^ round_seed)
    } else {
        PortTable::seeded_near(dev_seed(&plan.dev) ^ round_seed, &bases, SWEEP_RADIUS)
    };
    // 撒包只从 0 号 socket 发：对端的地址+端口受限过滤只放行它打过的那个映射，
    // 其余路的包在对端被丢弃（同样的命中概率要多花 42 倍包数）。
    let sweep_socket = 0usize;
    let sweep_socket_auto = hello.obs.is_empty();
    tracing::info!(
        event = "punch_sym_table",
        bases = bases.len(),
        radius = SWEEP_RADIUS,
        sweep_socket,
        sweep_socket_auto,
        sweep_targets = sweep_ips.len(),
        sweep_dropped,
        "端口表与撒包路数已就绪"
    );
    let tid = {
        let mut rng = sym::SplitMix64::new(dev_seed(&plan.dev) | 1);
        rng.next_u32()
    };
    let deadline = Instant::now() + plan.opts.sym.total_budget;
    // 命中判定的来源白名单：对端出口 IP ∪ 它公布地址的 IP。有了它，「同一房间
    // 另一条会话/本机自己」的包不会被当成命中（真机假命中的根因）。
    let mut peer_packet_ips: Vec<IpAddr> = peer_ips.clone();
    for addr in &peer_direct {
        let ip = addr.ip();
        if !peer_packet_ips.contains(&ip) {
            peer_packet_ips.push(ip);
        }
    }
    let offline = control.is_none();
    let holding = Punching {
        public_only: plan.opts.public_only,
        sockets: &sockets,
        control: control.as_deref_mut(),
        table,
        idx: 0,
        rounds: 0,
        nonce: plan.nonce,
        tid,
        my_ips,
        peer_ips,
        peer_direct: peer_direct.clone(),
        peer_packet_ips: peer_packet_ips.clone(),
        locals: locals.clone(),
        cone_cone: !any_sym,
        poll_window: plan.opts.sym.per_round_wait,
        deadline,
        sym: plan.opts.sym,
        backoff: if any_sym {
            BackOff::sym()
        } else {
            BackOff::cone()
        },
        sweep_ips,
        sweep_dropped,
        sweep_socket,
        sweep_socket_auto,
        sweep_sent: 0,
        // 撒包阶段只能用「总配额 - 保活预留」：命中之后的保活不走限速器（它要的是
        // 稳定的 20 包/秒，不是 2000），所以先把这段额度扣下来。
        limiter: SendLimiter::new(
            plan.opts.sym.max_packets.saturating_sub(KEEPALIVE_RESERVE),
            plan.opts.sym.max_pps,
        ),
    };
    let stats = if offline {
        holding.run_free()?
    } else if driver {
        holding.drive()?
    } else {
        holding.follow()?
    };

    finish(
        control,
        sockets,
        stats,
        &PunchEnv {
            nonce: plan.nonce,
            keepalive: plan.opts.sym.keepalive,
            peer_direct,
            peer_packet_ips,
            locals,
            sock_count,
            role: plan.role,
            started,
            sweep: plan.opts.sym.sweep,
            sweep_socket: if any_sym { Some(sweep_socket) } else { None },
        },
    )
}
/// 锥形对锥形时朝对端公布地址的发包间隔（200–400 ms 取中值）。
const DIRECT_INTERVAL: Duration = Duration::from_millis(300);

/// 锥形对锥形时一轮里最多发几「批」：一批 = 每一路 socket × 每个对端地址各一份。
/// 必须按批计而非按包计，否则第一批发完就满足阈值、整轮从未 poll 过回包。
const DIRECT_MAX_BURSTS: u32 = 3;

/// 最后一批发完之后继续收包的窗口：发完立刻返回等于从未听过回包。
const DIRECT_LISTEN_TAIL: Duration = Duration::from_millis(700);

/// 锥形对锥形最多撒几轮：锥形映射与目的无关，一轮能通就是能通，两轮不通基本就不通。
const DIRECT_MAX_ROUNDS: u32 = 2;

/// 会话收尾要用到的常量集合。单独成结构只为把 finish 的参数控制在可读范围内。
struct PunchEnv {
    nonce: [u8; 8],
    keepalive: Duration,
    peer_direct: Vec<SocketAddr>,
    peer_packet_ips: Vec<IpAddr>,
    /// 本端套接字地址（用于拒「自己绕回来」的命中）。
    locals: Vec<SocketAddr>,
    sock_count: usize,
    role: Role,
    started: Instant,
    sweep: usize,
    /// 撒包用的那一路套接字（`None` = 锥形对锥形，多路都可发）。收尾保活只走这一路。
    sweep_socket: Option<usize>,
}

/// 一轮结束时的结局。
enum Outcome {
    /// 本端收到了对端的打洞包（第几个套接字、对端地址）。
    Hit(usize, SocketAddr),
    /// 对端报告它已命中；本端还没收到包，等它的保活包。
    PeerHit,
    /// 总预算用完。
    Deadline,
    /// 会话发包配额（运营商风控）用完：剩余时间里再发也没有意义，直接回退中继。
    PacketBudget,
}

/// 驱动/跟随两个角色的共同产出。
struct RoundStats {
    outcome: Outcome,
    rounds: u32,
    idx: usize,
}

/// 撒包会话的公共状态机。两个角色共用 Punching::burst，只是外部节奏不同。
struct Punching<'a> {
    public_only: bool,
    sockets: &'a SocketSet,
    /// 控制通道：中继配对时为那条 TCP 上的帧流；离线打洞为 None（两侧各自撒包、自己听）。
    control: Option<&'a mut Control>,
    table: PortTable,
    idx: usize,
    rounds: u32,
    nonce: [u8; 8],
    tid: u32,
    my_ips: Vec<IpAddr>,
    peer_ips: Vec<IpAddr>,
    peer_direct: Vec<SocketAddr>,
    /// 命中判定允许的来源 IP：对端 Hello 里的出口 IP ∪ 它公布地址的 IP。
    peer_packet_ips: Vec<IpAddr>,
    /// 本端套接字地址：命中来自这些地址即「打到自己」，一律不算（同一设备两条会话共用同一 nonce）。
    locals: Vec<SocketAddr>,
    /// 双方都是锥形：不撒端口表，只朝对端公布的地址直发（见 DIRECT_* 常量）。
    cone_cone: bool,
    poll_window: Duration,
    deadline: Instant,
    sym: SymConfig,
    backoff: BackOff,
    /// 实际撒包的目标 IP（已剔除跨网不可达地址，见 {@link sweep_targets}）。
    sweep_ips: Vec<IpAddr>,
    /// 被 {@link sweep_targets} 剔除的目标条数（日志用）。
    sweep_dropped: usize,
    /// 撒包只从这一路套接字发：对端的地址+端口受限过滤只放行「它打过的那个映射」，
    /// 而公布出去的那个映射来自 first_socket()（`observed_samples` 只问它）。
    sweep_socket: usize,
    /// 上面那一路是「猜」的（STUN 没拿到观测，只能退回 0 号）。
    sweep_socket_auto: bool,
    /// 本会话撒包实际发出的总包数（限速器之外另记一份，日志直接打）。
    sweep_sent: u64,
    /// 会话级发送闸门：总包数 + 平均速率（运营商风控，见 {@link SendLimiter}）。
    limiter: SendLimiter,
}

impl Punching<'_> {
    fn budget_left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// 零超时地看一眼命中（撒包中途用），判据与 `spray_until_hit` 相同，同样排除自己绕回来的包。
    fn poll_hit_now(&self) -> Option<(usize, SocketAddr, IpAddr)> {
        let (index, from, source) =
            self.sockets
                .poll_peer_hit(&self.peer_packet_ips, &self.nonce, Duration::ZERO)?;
        if is_self_hit(&from, &self.locals) {
            return None;
        }
        Some((index, from, source))
    }

    /// 本轮最多发多少个 `(端口 × 目标)` 组合：按「剩余时间 × 观测包速的 80%」估，
    /// 先扣出不超剩余一半的听包窗口，再夹到 MAX_ROUND_COMBOS 与会话配额；sweep > 0 为测试覆盖。
    fn round_combos(&self, targets: &[IpAddr]) -> usize {
        if targets.is_empty() {
            return 0;
        }
        if self.sym.sweep > 0 {
            return self.sym.sweep.min(sym::MAX_ROUND_COMBOS);
        }
        let remaining = self.budget_left();
        if remaining.is_zero() {
            return 0;
        }
        let reserve = self.poll_window.min(remaining / 2);
        let send_time = remaining.saturating_sub(reserve);
        let pps = if self.limiter.sent() == 0 {
            self.sym.max_pps as f64
        } else {
            self.limiter.observed_pps().min(self.sym.max_pps as f64)
        };
        let by_time = (send_time.as_secs_f64() * pps * 0.8) as usize;
        by_time
            .max(targets.len())
            .min(sym::MAX_ROUND_COMBOS)
            .min(self.limiter.left() as usize)
    }

    /// 锥形对锥形最多撒 DIRECT_MAX_ROUNDS 轮：一轮十几包都打不通，就是这条路不通，
    /// 继续烧预算只会推迟「回退中继」这件事（用户侧表现为「等了十几秒才出画面」）。
    fn cone_rounds_exhausted(&self) -> bool {
        self.cone_cone && self.rounds >= DIRECT_MAX_ROUNDS
    }

    /// 一轮的出包：按轮次撒端口（朝对端出口 IP）+ 直连对端公布端口，然后等命中。
    fn burst(&mut self, round: u32, targets: &[IpAddr]) -> Option<(usize, SocketAddr)> {
        let began = Instant::now();
        let window = self.poll_window.min(self.budget_left());
        if self.cone_cone {
            let hit = self.direct_round(round, window);
            tracing::debug!(
                event = "punch_sym_round",
                round,
                mode = "cone_direct",
                direct = self.peer_direct.len(),
                hit = hit.is_some(),
                elapsed_ms = began.elapsed().as_millis() as u64,
                "锥形对锥形：只朝对端公布地址撒包"
            );
            return hit;
        }
        // 本轮组合数按剩余时间与观测包速估。
        let combos = self.round_combos(targets);
        let mut sweep_sent = 0usize;
        let mut hit: Option<(usize, SocketAddr)> = None;
        if !targets.is_empty() && combos > 0 {
            let sweep = PortSweep::new(
                self.sockets,
                &self.table,
                targets,
                &self.nonce,
                self.sweep_socket,
            );
            // 分块撒、块间零超时看命中：命中之后剩下的组合一个都不该再发。
            let mut left = combos;
            while left > 0 && hit.is_none() {
                let (next, sent) = sweep.run(self.idx, left.min(SWEEP_CHUNK), &mut self.limiter);
                self.idx = next;
                sweep_sent += sent;
                self.sweep_sent += sent as u64;
                if sent == 0 {
                    // 配额见底，这一轮到此为止（下面判停）。
                    break;
                }
                left = left.saturating_sub(sent);
                if let Some((index, from, source)) = self.poll_hit_now() {
                    let packet = sym::punch_packet(&self.nonce);
                    hit = Some(self.record_hit(round, index, from, source, &packet));
                }
            }
        }
        if hit.is_none() {
            hit = spray_until_hit(
                self.sockets,
                &self.nonce,
                &self.peer_direct,
                &self.peer_packet_ips,
                &self.locals,
                window,
                self.deadline,
                Some(self.sweep_socket),
            );
        }
        // 这一轮的收发账：sent 是端口表撒出去的，rx 是按 magic/nonce/来源三段过滤后的结果。
        let stats = self.sockets.take_stats();
        let budget_left_ms = self.budget_left().as_millis() as u64;
        let pps = self.limiter.observed_pps().round() as u64;
        tracing::debug!(
            event = "punch_sym_round",
            round,
            // packets 口径 = 本轮计划的 (端口 × 目标) 组合数（每组合 1 包）。
            packets = combos,
            sweep_sent,
            sweep_total = self.sweep_sent,
            sweep_socket = self.sweep_socket,
            sweep_socket_auto = self.sweep_socket_auto,
            pps,
            packet_left = self.limiter.left(),
            budget_left_ms,
            idx = self.idx,
            targets = targets.len(),
            sweep_targets = targets.len() + self.sweep_dropped,
            sweep_dropped = self.sweep_dropped,
            direct = self.peer_direct.len(),
            sent = stats.sent,
            send_fail = stats.send_fail,
            rx = stats.received,
            magic_miss = stats.magic_miss,
            nonce_miss = stats.nonce_miss,
            source_miss = stats.source_miss,
            rx_sock = %fmt_socket_counts(&stats.per_socket),
            hit = hit.is_some(),
            elapsed_ms = began.elapsed().as_millis() as u64,
            "多 socket 撒包一轮"
        );
        hit
    }

    /// 锥形对锥形的一轮：只朝对端 Hello 公布的地址发，300 ms 一批，最多 DIRECT_MAX_BURSTS 批。
    /// 循环必须由时间驱动并持续 poll；结束取先到者：窗口用完，或发满批次后再听满 DIRECT_LISTEN_TAIL。
    fn direct_round(&mut self, round: u32, window: Duration) -> Option<(usize, SocketAddr)> {
        let packet = sym::punch_packet(&self.nonce);
        let began = Instant::now();
        let end = (began + window).min(self.deadline);
        let mut bursts = 0u32;
        let mut sent = 0usize;
        let mut last_send: Option<Instant> = None;
        loop {
            let now = Instant::now();
            // 只在有空目标时才发：peer_direct 为空时既不发也不计批，纯听窗口照样有效。
            let send_due = last_send.is_none_or(|at| at.elapsed() >= DIRECT_INTERVAL);
            if send_due && bursts < DIRECT_MAX_BURSTS && now < end && !self.peer_direct.is_empty() {
                sent += self.sockets.send_all(&packet, &self.peer_direct);
                bursts += 1;
                last_send = Some(now);
            }
            let tail_done = bursts >= DIRECT_MAX_BURSTS
                && last_send.is_none_or(|at| at.elapsed() >= DIRECT_LISTEN_TAIL);
            if now >= end || tail_done {
                let stats = self.sockets.take_stats();
                tracing::debug!(
                    event = "punch_sym_round",
                    round,
                    bursts,
                    sent,
                    send_fail = stats.send_fail,
                    targets = self.peer_direct.len(),
                    rx = stats.received,
                    magic_miss = stats.magic_miss,
                    nonce_miss = stats.nonce_miss,
                    source_miss = stats.source_miss,
                    rx_sock = %fmt_socket_counts(&stats.per_socket),
                    elapsed_ms = began.elapsed().as_millis() as u64,
                    "锥形直发结束，本轮没收到对端的包"
                );
                return None;
            }
            // 最多听 50 ms 就必须回头看一眼「该发下一批了吗」。
            let slice = Duration::from_millis(50).min(end.saturating_duration_since(now));
            if let Some((index, from, source)) =
                self.sockets
                    .poll_peer_hit(&self.peer_packet_ips, &self.nonce, slice)
            {
                if is_self_hit(&from, &self.locals) {
                    continue;
                }
                let hit = self.record_hit(round, index, from, source, &packet);
                // 命中路径也打同一组收发计数，成功与失败才有可比基线。
                let stats = self.sockets.take_stats();
                tracing::debug!(
                    event = "punch_sym_direct",
                    round,
                    bursts,
                    sent = stats.sent,
                    send_fail = stats.send_fail,
                    rx = stats.received,
                    magic_miss = stats.magic_miss,
                    nonce_miss = stats.nonce_miss,
                    source_miss = stats.source_miss,
                    rx_sock = %fmt_socket_counts(&stats.per_socket),
                    elapsed_ms = began.elapsed().as_millis() as u64,
                    "锥形直发命中"
                );
                return Some(hit);
            }
        }
    }

    /// 命中：立刻从收到包的那一路回一包，让对端也能判定成功；然后报出源地址。
    fn record_hit(
        &self,
        round: u32,
        index: usize,
        from: SocketAddr,
        source: IpAddr,
        packet: &[u8],
    ) -> (usize, SocketAddr) {
        let replied = self.sockets.send_from(index, packet, from);
        tracing::info!(
            event = "punch_sym_packet",
            round,
            sock = index,
            peer = %hrafnspan_punch::redact_addr(from),
            source = %source,
            replied,
            "收到对端的打洞包（按来源 IP 判定命中）"
        );
        (index, hrafnspan_punch::unmap_addr(from))
    }

    /// 驱动侧：下指令 → 自己撒包 → 等命中 → 收对端回执，直到命中或预算用完。
    fn drive(mut self) -> Result<RoundStats, RelayError> {
        loop {
            if self.budget_left().is_zero() || self.cone_rounds_exhausted() {
                return Ok(RoundStats {
                    outcome: Outcome::Deadline,
                    rounds: self.rounds,
                    idx: self.idx,
                });
            }
            let round = self.rounds + 1;
            // 指令先发：对端按同一个 round 算端口数，所以帧里不需要再带数量。
            // 离线模式没有控制通道，也就不需要下指令（只有驱动侧会走到这里）。
            if let Some(control) = self.control.as_deref_mut() {
                control.write(&Frame::Hard {
                    round,
                    idx: self.idx as u32,
                    tid: self.tid,
                    targets: self.my_ips.clone(),
                })?;
            }
            let targets = self.sweep_ips.clone();
            self.rounds = round;
            let hit = self.burst(round, &targets);
            // 只在「没命中」时判停：命中恰好发生在配额用尽的那一刻，命中优先。
            if hit.is_none() && self.limiter.exhausted() {
                // 配额比时间先用完：再等下去也不会再发包，早点把失败交回去（好回退中继）。
                return Ok(RoundStats {
                    outcome: Outcome::PacketBudget,
                    rounds: round,
                    idx: self.idx,
                });
            }
            if let Some((index, peer)) = hit {
                return Ok(RoundStats {
                    outcome: Outcome::Hit(index, peer),
                    rounds: round,
                    idx: self.idx,
                });
            }
            // 回执窗口不能吃掉整轮预算：对端撒包要几百毫秒，收不到就进入下一轮。
            let ack_wait = self
                .poll_window
                .min(Duration::from_secs(2))
                .max(Duration::from_millis(100));
            let reply = match self.control.as_deref_mut() {
                Some(control) => control.read(ack_wait)?,
                None => None,
            };
            match reply {
                Some(Frame::Hit { .. }) => {
                    return Ok(RoundStats {
                        outcome: Outcome::PeerHit,
                        rounds: round,
                        idx: self.idx,
                    })
                }
                Some(Frame::Bye { reason }) => {
                    return Err(RelayError::Punch(format!("对端退出打洞会话: {reason}")))
                }
                _ => {}
            }
        }
    }

    /// 跟随侧（锥形）：按对端的 Hard 在本地端口表上撒包，回一帧表示自己的 idx 推进到哪。
    fn follow(mut self) -> Result<RoundStats, RelayError> {
        loop {
            if self.budget_left().is_zero() || self.cone_rounds_exhausted() {
                return Ok(RoundStats {
                    outcome: Outcome::Deadline,
                    rounds: self.rounds,
                    idx: self.idx,
                });
            }
            let wait = self.next_idle_window();
            let frame = match self.control.as_deref_mut() {
                Some(control) => control.read(wait)?,
                None => None,
            };
            match frame {
                Some(Frame::Hard { round, targets, .. }) => {
                    let raw = if targets.is_empty() {
                        self.peer_ips.clone()
                    } else {
                        targets
                    };
                    // 驱动侧公布的出口 IP 里同样可能带私网地址（它是从自己的 Hello 里挑的），
                    // 跨网不可达的那几条不占这一侧的撒包预算。
                    let mut targets = sweep_targets(&raw).0;
                    if self.public_only {
                        targets.retain(|ip| public_candidate_ip(*ip));
                    }
                    let hit = self.burst(round, &targets);
                    self.rounds = self.rounds.max(round);
                    // 命中优先于配额：命中与配额见底同时发生时算成功。
                    if hit.is_none() && self.limiter.exhausted() {
                        return Ok(RoundStats {
                            outcome: Outcome::PacketBudget,
                            rounds: self.rounds,
                            idx: self.idx,
                        });
                    }
                    // 回执：把本端的下一轮 idx 报回去，对端据此对齐（复用 Hard 的理由见模块文档）。
                    if let Some(control) = self.control.as_deref_mut() {
                        control.write(&Frame::Hard {
                            round,
                            idx: self.idx as u32,
                            tid: self.tid,
                            targets: self.my_ips.clone(),
                        })?;
                    }
                    if let Some((index, peer)) = hit {
                        return Ok(RoundStats {
                            outcome: Outcome::Hit(index, peer),
                            rounds: self.rounds,
                            idx: self.idx,
                        });
                    }
                }
                Some(Frame::Hit { .. }) => {
                    return Ok(RoundStats {
                        outcome: Outcome::PeerHit,
                        rounds: self.rounds,
                        idx: self.idx,
                    })
                }
                Some(Frame::Bye { reason }) => {
                    return Err(RelayError::Punch(format!("对端退出打洞会话: {reason}")))
                }
                Some(_) => {}
                None => {
                    // 对端迟迟不下指令：自己朝它公布的端口直连一小段，别让本侧 NAT 映射先过期。
                    let began = Instant::now();
                    let window = Duration::from_millis(200).min(self.budget_left());
                    if let Some((index, peer)) = spray_until_hit(
                        self.sockets,
                        &self.nonce,
                        &self.peer_direct,
                        &self.peer_packet_ips,
                        &self.locals,
                        window,
                        self.deadline,
                        Some(self.sweep_socket),
                    ) {
                        return Ok(RoundStats {
                            outcome: Outcome::Hit(index, peer),
                            rounds: self.rounds,
                            idx: self.idx,
                        });
                    }
                    tracing::debug!(
                        event = "punch_sym_idle",
                        rounds = self.rounds,
                        direct = self.peer_direct.len(),
                        elapsed_ms = began.elapsed().as_millis() as u64,
                        "等指令超时，本侧补一轮直连"
                    );
                }
            }
        }
    }

    /// 离线模式：两侧各自撒包、各自听，直到命中或预算用完（不发 Hard、不等回执）。
    fn run_free(mut self) -> Result<RoundStats, RelayError> {
        loop {
            if self.budget_left().is_zero() || self.cone_rounds_exhausted() {
                return Ok(RoundStats {
                    outcome: Outcome::Deadline,
                    rounds: self.rounds,
                    idx: self.idx,
                });
            }
            let round = self.rounds + 1;
            let targets = self.sweep_ips.clone();
            self.rounds = round;
            if let Some((index, peer)) = self.burst(round, &targets) {
                return Ok(RoundStats {
                    outcome: Outcome::Hit(index, peer),
                    rounds: round,
                    idx: self.idx,
                });
            }
            if self.limiter.exhausted() {
                return Ok(RoundStats {
                    outcome: Outcome::PacketBudget,
                    rounds: round,
                    idx: self.idx,
                });
            }
        }
    }

    /// 跟随侧空转窗口：一次 read 最多等这么久，超时就补一轮直连，避免忙等；上限 2 s。
    fn next_idle_window(&mut self) -> Duration {
        let left = self.budget_left();
        let delay = self.backoff.next_delay();
        if left.is_zero() {
            return Duration::from_millis(50);
        }
        delay
            .min(left)
            .max(Duration::from_millis(50))
            .min(Duration::from_secs(2))
    }
}

/// 命中之后的收尾：通报、保活、把命中的套接字交出去。
fn finish(
    mut control: Option<&mut Control>,
    sockets: SocketSet,
    stats: RoundStats,
    env: &PunchEnv,
) -> Result<Punched, RelayError> {
    let mut announce = false;
    let (index, peer) = match stats.outcome {
        Outcome::Hit(index, peer) => {
            announce = true;
            (index, peer)
        }
        Outcome::PeerHit => {
            // 对端已通，会持续发 keepalive；这段等待不计入 total_budget（宽限 = keepalive + 500 ms）。
            let grace = env.keepalive + Duration::from_millis(500);
            let deadline = Instant::now() + grace;
            match spray_until_hit(
                &sockets,
                &env.nonce,
                &env.peer_direct,
                &env.peer_packet_ips,
                &env.locals,
                grace,
                deadline,
                env.sweep_socket,
            ) {
                Some(hit) => hit,
                None => {
                    tracing::warn!(
                        event = "punch_failed",
                        reason = "peer_hit_without_packet",
                        wait_ms = grace.as_millis() as u64,
                        "对端报告已命中，但本端没收到它的保活包"
                    );
                    return Err(RelayError::Punch(format!(
                        "对端报告已命中，但本端在 {} ms 内没收到它的保活包",
                        grace.as_millis()
                    )));
                }
            }
        }
        Outcome::PacketBudget => {
            // 配额见底：告诉对端别再等撒包了，让两侧同时回退中继（单侧死等只会多耗 1 个超时）。
            if let Some(control) = control.as_deref_mut() {
                let _ = control.write(&Frame::Bye {
                    reason: "packet_budget".into(),
                });
            }
            tracing::warn!(
                event = "punch_sym_stop",
                reason = "packet_budget",
                round = stats.rounds,
                idx = stats.idx,
                sockets = env.sock_count,
                elapsed_ms = env.started.elapsed().as_millis() as u64,
                "会话发包配额（运营商风控上限）已用完，回退中继"
            );
            return Err(RelayError::Punch(
                "会话发包配额已用完（运营商风控上限），回退中继".into(),
            ));
        }
        Outcome::Deadline => {
            if let Some(control) = control.as_deref_mut() {
                let _ = control.write(&Frame::Bye {
                    reason: "no_hit".into(),
                });
            }
            tracing::warn!(
                event = "punch_failed",
                reason = "no_hit",
                round = stats.rounds,
                idx = stats.idx,
                sockets = env.sock_count,
                sweep = env.sweep,
                elapsed_ms = env.started.elapsed().as_millis() as u64,
                "总预算用完仍无命中，回退中继"
            );
            return Err(RelayError::Punch(format!(
                "{} ms 内没有命中（{} 个套接字 × {} 轮撒包）；{}",
                env.started.elapsed().as_millis(),
                env.sock_count,
                stats.rounds,
                hrafnspan_punch::firewall::blocked_hint()
            )));
        }
    };

    // 只由「自己收到包」的一侧通报：对端命中时它已经宣布过，重复通报没有意义。
    if announce {
        if let Some(control) = control {
            control.write(&Frame::Hit {
                peer: hrafnspan_punch::unmap_addr(peer),
                sock: index.min(u8::MAX as usize) as u8,
            })?;
        }
    }
    tracing::info!(
        event = "punch_sym_hit",
        round = stats.rounds,
        sock = index,
        peer = %hrafnspan_punch::redact_addr(peer),
        elapsed_ms = env.started.elapsed().as_millis() as u64,
        "打洞命中"
    );

    // 保活：命中之后到 QUIC 握手完成之间，NAT 映射必须一直有出包，否则会被回收。
    let packet = sym::punch_packet(&env.nonce);
    let keep_end = Instant::now() + env.keepalive;
    while Instant::now() < keep_end {
        // 只从命中的那一路发：42 路齐发对端也只放行它打过的那一路，白烧 40 倍包数。
        let _ = sockets.send_from(index, &packet, peer);
        let slice =
            Duration::from_millis(50).min(keep_end.saturating_duration_since(Instant::now()));
        let _ = sockets.poll_hit(&env.nonce, slice);
    }

    let socket = sockets
        .into_socket(index)
        .ok_or_else(|| RelayError::Punch(format!("命中的套接字序号 {index} 越界")))?;
    let socket =
        hrafnspan_punch::handoff_socket(socket).map_err(|e| RelayError::Punch(e.to_string()))?;
    tracing::info!(
        event = "punch_ok",
        proto = "punch2",
        role = ?env.role,
        peer = %hrafnspan_punch::redact_addr(peer),
        sock = index,
        sockets = env.sock_count,
        rounds = stats.rounds,
        elapsed_ms = env.started.elapsed().as_millis() as u64,
        "二期打洞成功，媒体改走直连"
    );
    Ok(Punched { socket, peer })
}

/// 一期对端：不写 Hello，走原来的「一行候选 + 单 socket 同时连出」，只用第 0 路套接字。
#[allow(clippy::too_many_arguments)]
fn legacy_fallback(
    control: &mut Control,
    sockets: SocketSet,
    plan: &SessionPlan,
    peers: &[SocketAddr],
    observed: &[SocketAddr],
    first_port: u16,
    path_sym: bool,
    started: Instant,
) -> Result<Punched, RelayError> {
    let mut mine: Vec<SocketAddr> = Vec::new();
    for addr in observed
        .iter()
        .copied()
        .chain(std::iter::once(SocketAddr::new(plan.local_ip, first_port)))
    {
        if !mine.contains(&addr) {
            mine.push(addr);
        }
    }
    if plan.opts.public_only {
        mine.retain(|addr| public_candidate_ip(addr.ip()));
    }
    control.write_raw(format!("{}\n", hrafnspan_punch::candidates_line(&mine)).as_bytes())?;

    // 预测行是可选的：老对端可能带，也可能不带。格式不对就当没有。
    let mut peer_predictions: Vec<SocketAddr> = Vec::new();
    if let Some(text) = control.next_line(Duration::from_millis(300))? {
        if text.trim().starts_with("PREDICT ") {
            peer_predictions = hrafnspan_punch::parse_predictions_line(&text).unwrap_or_default();
        }
    }
    tracing::info!(
        event = "punch_legacy",
        peers = ?redact_all(peers),
        peer_predictions = peer_predictions.len(),
        sockets = 1,
        "对端是一期实现，回退单 socket 打洞"
    );

    let mut targets = hrafnspan_punch::merge_targets(
        peers,
        &peer_predictions,
        path_sym,
        crate::PREDICT_PORTS_EACH_SIDE,
    );
    if plan.opts.public_only {
        targets.retain(|addr| public_candidate_ip(addr.ip()));
    }
    let socket = sockets
        .into_socket(0)
        .ok_or_else(|| RelayError::Punch("没有可用的打洞套接字".into()))?;
    let peer =
        hrafnspan_punch::punch_multi(&socket, &targets, plan.nonce, plan.opts.legacy_timeout)
            .map_err(|e| RelayError::Punch(e.to_string()))?;
    if plan.opts.public_only && !public_candidate_ip(peer.ip()) {
        return Err(RelayError::Punch("公网打洞拒绝内网来源".into()));
    }
    let socket =
        hrafnspan_punch::handoff_socket(socket).map_err(|e| RelayError::Punch(e.to_string()))?;
    tracing::info!(
        event = "punch_ok",
        proto = "legacy",
        role = ?plan.role,
        peer = %hrafnspan_punch::redact_addr(peer),
        targets = targets.len(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        "一期打洞成功，媒体改走直连"
    );
    Ok(Punched { socket, peer })
}

/// 通道首帧的两种可能。
enum Opening {
    /// 二期对端，已交换 Hello。
    Sym(Hello),
    /// 一期对端，给来的是候选行。
    Legacy(Vec<SocketAddr>),
}

/// 一次 Hello 交换的失败原因。
enum OpenFailure {
    /// 等对端 Hello 超时：这条配对多半是陈旧的（对端上一轮残留的连接、或自己另一条
    /// 已退出的连接），值得换一条中继连接重新要一次配对。
    Timeout,
    /// 其它错误（帧非法、IO 错、通道被关）：换连接也救不了，直接失败回退中继。
    Fatal(RelayError),
}

impl From<RelayError> for OpenFailure {
    fn from(err: RelayError) -> Self {
        Self::Fatal(err)
    }
}

/// 决定「先写 Hello 还是先当读者」：先探 probe，把两代协议放在同一条通道上区分开。
fn open(
    control: &mut Control,
    hello: &Hello,
    probe: Duration,
    wait: Duration,
) -> Result<Opening, OpenFailure> {
    let frame = Frame::Hello(hello.clone());
    match control.read(probe)? {
        Some(Frame::Hello(peer)) => {
            control.write(&frame)?;
            return Ok(Opening::Sym(peer));
        }
        Some(Frame::Legacy(peers)) => return Ok(Opening::Legacy(peers)),
        Some(other) => {
            return Err(RelayError::Punch(format!(
                "打洞通道的首帧既不是 hello 也不是候选行: {other:?}"
            ))
            .into())
        }
        None => {}
    }
    control.write(&frame)?;
    match control.read(wait)? {
        Some(Frame::Hello(peer)) => Ok(Opening::Sym(peer)),
        // 晚到的老对端：本端已经写了 Hello，它多半解析失败，但仍按老路径尽力打一次。
        Some(Frame::Legacy(peers)) => Ok(Opening::Legacy(peers)),
        Some(other) => {
            Err(RelayError::Punch(format!("等对端 Hello 时收到非 hello 帧: {other:?}")).into())
        }
        None => Err(OpenFailure::Timeout),
    }
}

/// 等 Hello，失败就重连中继再要一次配对，最多 `hello_attempts` 次：必须换新 TCP 连接，
/// 同一连接上等到的还是那个不说话的旧对端；自配对同样按重连处理，返回的通道一定仍可用。
fn open_with_reopen(
    mut control: Control,
    hello: &Hello,
    plan: &SessionPlan,
    deadline: Instant,
) -> Result<(Control, Opening), RelayError> {
    let attempts = plan.opts.hello_attempts.max(1);
    let mut attempt = 1usize;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(RelayError::Punch(format!(
                "等对端 Hello 的总预算（{} ms）已用完",
                plan.opts.hello_wait.as_millis()
            )));
        }
        // 单次不会超过总预算：总时长始终等于调用方给的 hello_wait。
        let step = plan.opts.hello_step.min(left);
        let probe = plan.opts.startup_probe.min(step);
        match open(&mut control, hello, probe, step) {
            Ok(Opening::Sym(peer)) if peer.dev == plan.dev => {
                // 中继把本端的两条连接配到了一起：继续打只会自己打自己。
                let _ = control.write(&Frame::Bye {
                    reason: "self".into(),
                });
                if attempt < attempts {
                    tracing::warn!(
                        event = "punch_sym_reopen",
                        attempt,
                        next = attempt + 1,
                        reason = "self_pair",
                        dev = %plan.dev,
                        peer_dev = %peer.dev,
                        "配对的是本端自己的另一条连接，换一条中继连接重配"
                    );
                    // 重连失败时不再吞掉原因：这里最该告诉人的是「配到了自己」，
                    // 重连失败只说明连换一次配对的机会都没有。
                    match reopen_after_closing(&mut control, plan, left) {
                        Ok(fresh) => control = fresh,
                        Err(err) => {
                            tracing::warn!(
                                event = "punch_sym_reopen",
                                attempt,
                                reason = "self_pair",
                                error = %err,
                                "想换一条中继连接重配，但重连失败了"
                            );
                            return Err(RelayError::Punch(format!(
                                "中继把本端和自己配到一起（dev={}）",
                                plan.dev
                            )));
                        }
                    }
                    attempt += 1;
                    continue;
                }
                tracing::error!(
                    event = "punch_failed",
                    reason = "self_pairing",
                    dev = %plan.dev,
                    attempts = attempt,
                    "中继把本端和自己配到一起"
                );
                return Err(RelayError::Punch(format!(
                    "中继把本端和自己配到一起（dev={}）",
                    plan.dev
                )));
            }
            Ok(opening) => return Ok((control, opening)),
            Err(OpenFailure::Timeout) if attempt < attempts => {
                tracing::warn!(
                    event = "punch_sym_reopen",
                    attempt,
                    next = attempt + 1,
                    reason = "hello_timeout",
                    waited_ms = step.as_millis() as u64,
                    left_ms = left.as_millis() as u64,
                    "等不到对端 Hello（多半配到了陈旧连接），关掉这条重连中继换配对"
                );
                control = reopen_after_closing(&mut control, plan, left)?;
                attempt += 1;
                continue;
            }
            Err(OpenFailure::Timeout) => {
                return Err(RelayError::Punch(format!(
                    "等对端 Hello 超时（{} 次尝试，每次 {} ms）",
                    attempt,
                    plan.opts.hello_step.as_millis()
                )))
            }
            Err(OpenFailure::Fatal(err)) => return Err(err),
        }
    }
}

/// 关掉旧控制通道、等中继清掉等待位，再重连排队；顺序不能反，否则中继会把新连接与未关闭的旧连接配成一对。
fn reopen_after_closing(
    control: &mut Control,
    plan: &SessionPlan,
    left: Duration,
) -> Result<Control, RelayError> {
    control.shutdown();
    // FIN 到中继是异步的：中继的等待任务要读到 EOF 才会把自己从房间里摘掉。
    // 现场 RTT 几十毫秒，留 150 ms 足够；总预算不够就不等（宁可配错也别超时）。
    let grace = Duration::from_millis(150).min(left / 4);
    if !grace.is_zero() {
        std::thread::sleep(grace);
    }
    reopen_punch_conn(plan, left).map(Control::new)
}

/// 阻塞地重连中继并补发打洞 hello：整段已在 spawn_blocking 里，切回异步只会多一层运行时依赖。
fn reopen_punch_conn(plan: &SessionPlan, left: Duration) -> Result<TcpStream, RelayError> {
    let timeout = left
        .min(Duration::from_secs(3))
        .max(Duration::from_millis(200));
    let addrs =
        plan.relay_addr.as_str().to_socket_addrs().map_err(|e| {
            RelayError::Punch(format!("重连中继：解析 {} 失败: {e}", plan.relay_addr))
        })?;
    let mut last: Option<std::io::Error> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(mut stream) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_write_timeout(Some(timeout));
                let hello = match plan.relay_token.as_deref() {
                    Some(token) => {
                        crate::hello_bytes_with_token(Role::Punch, &plan.room, token.as_bytes())?
                    }
                    None => crate::hello_bytes(Role::Punch, &plan.room)?,
                };
                stream.write_all(&hello).map_err(RelayError::Io)?;
                stream.flush().map_err(RelayError::Io)?;
                tracing::info!(
                    event = "punch_sym_reopen",
                    relay = %plan.relay_addr,
                    room = %plan.room,
                    "已重连中继，重新排队等待配对"
                );
                return Ok(stream);
            }
            Err(e) => last = Some(e),
        }
    }
    Err(RelayError::Punch(format!(
        "重连中继失败（{}）：{}",
        plan.relay_addr,
        last.map(|e| e.to_string())
            .unwrap_or_else(|| "地址解析结果为空".to_string())
    )))
}

/// 打洞通道的帧读写。心跳级的小流量，逐字节读已经足够，重点是**限时**：
/// 会话里的每次读都必须能超时返回，否则一侧卡住会把整条打洞路径拖死。
struct Control {
    conn: TcpStream,
    pending: Vec<u8>,
}

impl Control {
    fn new(conn: TcpStream) -> Self {
        Self {
            conn,
            pending: Vec::with_capacity(control::MAX_FRAME),
        }
    }

    /// 主动关掉这条控制通道（发 FIN）：重连时旧 socket 还开着，中继就会把新连接与它配成一对。
    fn shutdown(&mut self) {
        let _ = self.conn.shutdown(std::net::Shutdown::Both);
    }

    fn write(&mut self, frame: &Frame) -> Result<(), RelayError> {
        control::write_frame(&mut &self.conn, frame)
            .map_err(|e| RelayError::Punch(format!("写控制帧失败: {e}")))
    }

    fn write_raw(&mut self, bytes: &[u8]) -> Result<(), RelayError> {
        self.conn.write_all(bytes).map_err(RelayError::Io)?;
        self.conn.flush().map_err(RelayError::Io)
    }

    /// 读一帧。超时返回 Ok(None)；已读到的半行留在 pending 里，下次继续。
    fn read(&mut self, timeout: Duration) -> Result<Option<Frame>, RelayError> {
        loop {
            let Some(text) = self.next_line(timeout)? else {
                return Ok(None);
            };
            let text = text.trim().to_string();
            if text.is_empty() {
                continue;
            }
            return control::parse(&text)
                .map(Some)
                .map_err(|e| RelayError::Punch(format!("控制帧非法: {e}")));
        }
    }

    /// 读一行原始文本（不含换行）。退出路径里要复用一期格式，所以需要绕过帧解析。
    fn next_line(&mut self, timeout: Duration) -> Result<Option<String>, RelayError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(end) = self.pending.iter().position(|b| *b == b'\n') {
                let mut line: Vec<u8> = self.pending.drain(..=end).collect();
                line.pop();
                return Ok(Some(String::from_utf8_lossy(&line).to_string()));
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            self.conn
                .set_read_timeout(Some(left))
                .map_err(RelayError::Io)?;
            let mut byte = [0u8; 1];
            match self.conn.read(&mut byte) {
                Ok(0) => return Err(RelayError::Punch("对端在打洞会话中关闭了通道".into())),
                Ok(_) => {
                    self.pending.push(byte[0]);
                    if self.pending.len() > control::MAX_FRAME {
                        return Err(RelayError::Punch(format!(
                            "控制帧超过 {} 字节",
                            control::MAX_FRAME
                        )));
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    return Ok(None)
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(RelayError::Io(e)),
            }
        }
    }
}

/// 跨网永远不可达的地址：私网、环回、链路本地、未指定、广播（只判地址本身，不判本端是否同网）。
fn is_cross_net_unreachable(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            // 手写位判断：is_unique_local / is_unicast_link_local 在部分工作区版本里
            // 还没稳定，直接按前缀位算（fc00::/7、fe80::/10）。
            let seg0 = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (seg0 & 0xfe00) == 0xfc00
                || (seg0 & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_cross_net_unreachable(IpAddr::V4(v4)))
        }
    }
}

/// 撒包目标筛选：有公网地址时只留公网，全是私网时全部保留。
/// 私网目标跨网不可达却会平分撒包预算；不能从 peer_direct 里删——同局域网时它们是唯一可用目标。
/// 返回（保留的目标, 剔除的条数）。
fn sweep_targets(targets: &[IpAddr]) -> (Vec<IpAddr>, usize) {
    let (public, private): (Vec<IpAddr>, Vec<IpAddr>) = targets
        .iter()
        .copied()
        .partition(|ip| !is_cross_net_unreachable(*ip));
    if public.is_empty() {
        return (targets.to_vec(), 0);
    }
    (public, private.len())
}

/// 对端公布过的公网端口，用作撒包端口表的邻域基准；私网端口只在同局域网可用，不能当基准。
fn sweep_bases(peer_direct: &[SocketAddr]) -> Vec<u16> {
    let mut bases: Vec<u16> = Vec::new();
    for addr in peer_direct {
        if addr.port() == 0 || is_cross_net_unreachable(addr.ip()) {
            continue;
        }
        if !bases.contains(&addr.port()) {
            bases.push(addr.port());
        }
    }
    bases
}

/// 分块撒包的块大小（256 包 ≈ 128 ms）：每块后零超时看命中，命中后不再烧剩余预算。
const SWEEP_CHUNK: usize = 256;

/// 命中后保活预留的包数（会话总预算里先扣掉）：保活 50 ms 一包、最长 keepalive，64 已翻倍有余。
const KEEPALIVE_RESERVE: u64 = 64;

/// 端口邻域半径：1 + 2×1024 = 2049 个邻域端口略多于一轮组合上限 2000，第 1 轮正好走完邻域。
const SWEEP_RADIUS: u16 = 1024;

/// 在 window（不越过 deadline）内持续朝对端公布端口发包并轮询命中。
/// 不能「发一次再等」：NAT 只为出过包的映射放行入包，持续出包才能对齐窗口。
/// 命中判定只认 magic + 来源 IP：要求 nonce 相等会漏掉合法包、又把同房间另一会话的包当成命中。
#[allow(clippy::too_many_arguments)]
fn spray_until_hit(
    sockets: &SocketSet,
    nonce: &[u8; 8],
    targets: &[SocketAddr],
    peers: &[IpAddr],
    locals: &[SocketAddr],
    window: Duration,
    deadline: Instant,
    from: Option<usize>,
) -> Option<(usize, SocketAddr)> {
    let packet = sym::punch_packet(nonce);
    let end = (Instant::now() + window).min(deadline);
    loop {
        if !targets.is_empty() {
            match from {
                // 只走这一路：对端的地址+端口受限过滤只放行它打过的那个映射，
                // 其余 41 路的包在对端被直接丢掉——42 路齐发等于白烧 42 倍包数。
                Some(index) => {
                    for target in targets {
                        let _ = sockets.send_from(index, &packet, *target);
                    }
                }
                None => {
                    sockets.send_all(&packet, targets);
                }
            }
        }
        let now = Instant::now();
        if now >= end {
            return None;
        }
        let slice = Duration::from_millis(50).min(end.saturating_duration_since(now));
        if let Some((index, from, source)) = sockets.poll_peer_hit(peers, nonce, slice) {
            // 来源是本端自己的套接字：自己发、自己收，继续等真正的对端。
            if is_self_hit(&from, locals) {
                tracing::debug!(
                    event = "punch_sym_self_packet",
                    sock = index,
                    from = %hrafnspan_punch::redact_addr(from),
                    "收到本端自己发出的打洞包，忽略"
                );
                continue;
            }
            // 立刻从收到包的那一路回一包：对端的映射只为「它发过包的目的」放行，
            // 回包走同一路才能穿过我们这侧的映射让它也判定成功。
            sockets.send_from(index, &packet, from);
            tracing::info!(
                event = "punch_sym_packet",
                sock = index,
                peer = %hrafnspan_punch::redact_addr(from),
                source = %source,
                "收到对端的打洞包（按来源 IP 判定命中）"
            );
            return Some((index, hrafnspan_punch::unmap_addr(from)));
        }
    }
}

/// 命中的来源是否为本端自己的套接字：只按「IP + 端口完全相等」判，同 IP 不同端口是合法对端。
fn is_self_hit(from: &SocketAddr, locals: &[SocketAddr]) -> bool {
    let from = hrafnspan_punch::unmap_addr(*from);
    locals
        .iter()
        .any(|local| hrafnspan_punch::unmap_addr(*local) == from)
}

/// 把「每个 socket 收到多少包」压成 `序号:包数` 短串，只列非零项，避免 42 路日志长到读不动。
fn fmt_socket_counts(counts: &[u64]) -> String {
    let seen: Vec<String> = counts
        .iter()
        .enumerate()
        .filter(|(_, n)| **n > 0)
        .map(|(index, n)| format!("{index}:{n}"))
        .collect();
    if seen.is_empty() {
        "-".to_string()
    } else {
        seen.join(",")
    }
}

/// 分类期间临时把套接字切回阻塞模式的守卫：Drop 里恢复非阻塞，否则 poll_hit 会永远挂在 recv_from 上。
struct BlockingGuard<'a> {
    socket: &'a UdpSocket,
}

impl<'a> BlockingGuard<'a> {
    fn new(socket: &'a UdpSocket) -> Self {
        let _ = socket.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = socket.set_nonblocking(false);
        Self { socket }
    }
}

impl Drop for BlockingGuard<'_> {
    fn drop(&mut self) {
        let _ = self.socket.set_nonblocking(true);
    }
}

/// 对第一路套接字问 STUN，得到这条路径的粗分类。
fn classify_first(sockets: &SocketSet, servers: &[String], timeout: Duration) -> PathClass {
    if servers.is_empty() {
        return PathClass::Unknown {
            reason: "未配置 STUN 服务器".to_string(),
        };
    }
    let Some(first) = sockets.first_socket() else {
        return PathClass::Unknown {
            reason: "没有可用的打洞套接字".to_string(),
        };
    };
    let _guard = BlockingGuard::new(first);
    let path = classify::classify_path(first, servers, timeout);
    // 一次没应答不代表路径不可用（首包可能 1 s 以上）：重试一次并把窗口放宽一倍，有应答时仍是 bytes 级延迟。
    let path = match path {
        PathClass::Unknown { reason } if timeout < Duration::from_secs(2) => {
            let retry = timeout * 2;
            tracing::info!(
                event = "punch_sym_classify_retry",
                timeout_ms = retry.as_millis() as u64,
                first_reason = %reason,
                "路径分类首次无应答，放宽超时重试一次"
            );
            classify::classify_path(first, servers, retry)
        }
        other => other,
    };
    tracing::info!(
        event = "punch_sym_classify",
        path = %path.describe(),
        servers = servers.len(),
        "路径分类完成"
    );
    path
}

/// 取出可用于公布的观测映射：对称路径只带端口区间，需补问一次拿公网 IP，否则锥形侧没有目标可撒。
fn observed_samples(
    sockets: &SocketSet,
    path: &PathClass,
    servers: &[String],
    timeout: Duration,
) -> Vec<SocketAddr> {
    match path {
        PathClass::Cone {
            observed: Some(addr),
        } => vec![*addr],
        PathClass::Symmetric { min_port, max_port } => {
            tracing::info!(
                event = "punch_sym_symmetric",
                min_port = *min_port,
                max_port = *max_port,
                "对称型路径：公布端口只对 STUN 有效，靠对端撒包撞"
            );
            let Some(first) = sockets.first_socket() else {
                return Vec::new();
            };
            let Some(server) = servers.first() else {
                return Vec::new();
            };
            let _guard = BlockingGuard::new(first);
            match hrafnspan_punch::stun_reflexive_host(first, server, timeout) {
                Ok(addr) => vec![addr],
                Err(e) => {
                    tracing::debug!(error = %e, "补问公网 IP 失败，ips 里将没有本端出口");
                    Vec::new()
                }
            }
        }
        _ => Vec::new(),
    }
}

/// 候选排队预算：STUN 观测最多 2 条、手填出口最多 6 条，其余名额给本地套接字。
/// 手填出口必须占固定名额：双出口网络下用户给的地址才是对端要打的出口，截断会把它们挤掉。
const CAND_OBSERVED_KEPT: usize = 2;
const CAND_EXTRA_KEPT: usize = 6;
/// 本地套接字地址最多补 4 条：每多一条只是一次额外连接尝试，名额留给观测与手填出口。
const CAND_LOCAL_KEPT: usize = 4;
/// 对端撒包覆盖的出口 IP 上限 4 个：撒包按 IP × 端口表展开，IP 越多每张表命中概率越低。
const MAX_SWEEP_IPS: usize = 4;

/// 本端公布给对端的候选与出口 IP，优先级固定：STUN 观测 → 手填出口 → 本地套接字地址。
fn build_candidates(
    sockets: &SocketSet,
    plan: &SessionPlan,
    observed: &[SocketAddr],
    first_port: u16,
) -> (Vec<SocketAddr>, Vec<IpAddr>) {
    let mut candidates: Vec<SocketAddr> = Vec::new();
    // 1) STUN 观测：最可信的「别人看到的我」，但双出口下可能不是对端该用的那个。
    for addr in observed.iter().take(CAND_OBSERVED_KEPT) {
        push_unique(&mut candidates, *addr);
    }
    // 2) 用户手填的出口（含 Preserve 策略展开出来的「IP + 本机端口」）。
    let local_probe = SocketAddr::new(plan.family.unspecified(), first_port);
    let (extra_addrs, _extra_predictions, skipped) =
        hrafnspan_punch::expand_extra_ips(&plan.extra, observed, local_probe);
    if skipped > 0 {
        tracing::warn!(
            event = "punch_extra_skipped",
            skipped,
            family = plan.family.name(),
            "手填出口 IP 与本机打洞套接字的地址族不同，已跳过"
        );
    }
    for addr in extra_addrs.iter().take(CAND_EXTRA_KEPT) {
        push_unique(&mut candidates, *addr);
    }
    let extra_kept = extra_addrs
        .iter()
        .filter(|addr| candidates.contains(&hrafnspan_punch::unmap_addr(**addr)))
        .count();
    // 3) 剩下的名额才用本地套接字地址补：每路是一张独立的 NAT 映射票据，但没必要全塞。
    let mut local_kept = 0usize;
    if AddrFamily::of(plan.local_ip) == plan.family {
        for addr in sockets.local_addrs() {
            if local_kept >= CAND_LOCAL_KEPT
                || candidates.len() >= hrafnspan_punch::MAX_CANDIDATES_V2
            {
                break;
            }
            let before = candidates.len();
            push_unique(&mut candidates, SocketAddr::new(plan.local_ip, addr.port()));
            if candidates.len() > before {
                local_kept += 1;
            }
        }
    }
    candidates.truncate(hrafnspan_punch::MAX_CANDIDATES_V2);
    tracing::info!(
        event = "punch_sym_cand",
        cand = ?redact_all(&candidates),
        extra_kept,
        extra_total = extra_addrs.len(),
        local_kept,
        observed = observed.len(),
        limit = hrafnspan_punch::MAX_CANDIDATES_V2,
        "本端候选已确定（优先保留手填出口）"
    );

    // 出口 IP 同步按同一优先级：观测 → 手填（对端要靠它撒包）→ 本机地址。
    let mut ips: Vec<IpAddr> = Vec::new();
    for addr in observed.iter().take(CAND_OBSERVED_KEPT) {
        if AddrFamily::of(addr.ip()) == plan.family && !ips.contains(&addr.ip()) {
            ips.push(addr.ip());
        }
    }
    for addr in extra_addrs.iter() {
        if AddrFamily::of(addr.ip()) == plan.family && !ips.contains(&addr.ip()) {
            ips.push(addr.ip());
        }
    }
    if AddrFamily::of(plan.local_ip) == plan.family
        && !plan.local_ip.is_unspecified()
        && !ips.contains(&plan.local_ip)
    {
        ips.push(plan.local_ip);
    }
    let ips_total = ips.len();
    let ips_dropped: Vec<IpAddr> = ips.iter().skip(MAX_SWEEP_IPS).copied().collect();
    ips.truncate(MAX_SWEEP_IPS);
    if !ips_dropped.is_empty() {
        // 说明白丢了哪些：真机对不上时，先看这条日志就能排除「出口被截掉」。
        tracing::info!(
            event = "punch_sym_ips",
            kept = MAX_SWEEP_IPS,
            total = ips_total,
            dropped = ?ips_dropped,
            "出口 IP 超过撒包上限，只保留前几个"
        );
    }
    (candidates, ips)
}

fn push_unique(list: &mut Vec<SocketAddr>, addr: SocketAddr) {
    let addr = hrafnspan_punch::unmap_addr(addr);
    if !list.contains(&addr) {
        list.push(addr);
    }
}

/// 按中继 TCP 那条路径选套接字族。与 crate::punch_via_relay_multi 同一套判断。
fn plan_family(relay_local_ip: IpAddr, stun: &Option<Vec<SocketAddr>>) -> (AddrFamily, IpAddr) {
    let mut family = AddrFamily::of(relay_local_ip);
    let mut local_ip = relay_local_ip;
    let has_v4_stun = stun.iter().flatten().any(|addr| addr.is_ipv4());
    // 例外：中继走 v4、STUN 只有 AAAA——公网映射只有 v6 拿得到，改用 v6 套接字。
    if family == AddrFamily::V4 && !has_v4_stun {
        if let Some(stun_v6) = stun.iter().flatten().find(|addr| addr.is_ipv6()).copied() {
            if let Some(ip) = crate::local_ipv6_towards(stun_v6) {
                family = AddrFamily::V6;
                local_ip = IpAddr::V6(ip);
            }
        }
    }
    // 本机可能关了 IPv6：只有中继本来就是 v4 时才能安全退回。
    if family == AddrFamily::V6
        && hrafnspan_punch::bind_socket_family(0, family).is_err()
        && relay_local_ip.is_ipv4()
    {
        tracing::debug!(
            event = "punch_sym_family_fallback",
            "IPv6 套接字不可用，退回 IPv4"
        );
        family = AddrFamily::V4;
        local_ip = relay_local_ip;
    }
    (family, local_ip)
}

/// 「仅使用物理网络设备」打开时选一块物理网卡；选择失败只 warn 一次并退回默认绑定。
fn pick_bind(punch: &PunchConfig) -> Option<hrafnspan_punch::PhysicalIface> {
    if !punch.physical_only {
        return None;
    }
    match hrafnspan_punch::physical_iface() {
        Some(iface) => {
            tracing::info!(
                event = "punch_physical_iface",
                iface = %iface.name,
                ip = %iface.ip,
                "仅使用物理网络设备：打洞套接字将绑到这块网卡"
            );
            Some(iface)
        }
        None => {
            tracing::warn!(
                event = "punch_physical_iface_missing",
                "仅使用物理网络设备已打开，但没找到可用的物理网卡；退回默认绑定"
            );
            None
        }
    }
}

/// 把候选 IP 换成物理网卡地址；只在 v4 族替换，v6 会话的本机地址本身就是链路地址。
fn bind_local_ip(
    family: AddrFamily,
    local_ip: IpAddr,
    bind: Option<&hrafnspan_punch::PhysicalIface>,
) -> IpAddr {
    match (family, bind) {
        (AddrFamily::V4, Some(iface)) => IpAddr::V4(iface.ip),
        _ => local_ip,
    }
}

/// 只保留与套接字同族的 STUN 服务器（跨族在 Windows 上 send_to 直接报错）。
fn plan_stun_servers(family: AddrFamily, lists: &[&Option<Vec<SocketAddr>>]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for list in lists {
        let Some(addrs) = list.as_ref() else { continue };
        let Some(addr) = hrafnspan_punch::pick_server_for_family(addrs, family) else {
            continue;
        };
        let text = addr.to_string();
        if !out.contains(&text) {
            out.push(text);
        }
    }
    out
}

/// 会话 dev 的底座：调用方注入的安装标识优先，否则用进程级兜底（统一成 `&str` 以便在调用点合并）。
fn dev_base(opts: &SymPunchOptions) -> &str {
    match opts.dev.as_deref() {
        Some(dev) if !dev.is_empty() => dev,
        _ => process_dev(),
    }
}

/// 进程级稳定兜底 dev（16 位十六进制），同一进程内所有会话必须一致，否则自配对检查失效。
/// 按「本进程首次打洞时刻 + 主机名」派生；跨重启稳定性交给安装标识。
fn process_dev() -> &'static str {
    static DEV: OnceLock<String> = OnceLock::new();
    DEV.get_or_init(|| {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let host = std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .unwrap_or_else(|_| "unknown-host".to_string());
        format!("{:016x}", dev_seed(&format!("{stamp}|{host}")))
    })
}

/// 会话 dev：安装标识（或进程兜底）再掺进角色，仍是 16 位十六进制；掺角色才不会把同机的另一端误判成自配对。
fn session_dev(base: &str, role: Role) -> String {
    let tag = match role {
        Role::Host => 'h',
        Role::Client => 'c',
        Role::Punch => 'p',
    };
    format!("{:016x}", dev_seed(&format!("{base}|{tag}")))
}

/// 打洞会话槽的键：中继地址 + 角色（**不含房间**）。
/// 连接竞速会并发发起多条房间名不同的尝试，按房间分槽等于多条会话同时抢配对。
type SlotKey = (String, u8);

fn punch_slots() -> &'static Mutex<HashMap<SlotKey, Arc<tokio::sync::Mutex<()>>>> {
    static SLOTS: OnceLock<Mutex<HashMap<SlotKey, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 取「本进程内该中继该角色唯一」的打洞会话票；已有会话在跑就等它结束。
/// 否则同设备两条会话会各占一个中继等待位并被配到一起假打通；不用全局锁是因为不同角色可并行。
async fn acquire_punch_slot(relay_addr: &str, role: Role) -> tokio::sync::OwnedMutexGuard<()> {
    let key: SlotKey = (relay_addr.to_string(), role as u8);
    let slot = {
        let mut map = punch_slots().lock().unwrap_or_else(|e| e.into_inner());
        // 长跑进程会见过很多房间名：超过上限时顺手回收已经没人的槽。
        if map.len() > 512 {
            map.retain(|_, slot| Arc::strong_count(slot) > 1);
        }
        map.entry(key)
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    match Arc::clone(&slot).try_lock_owned() {
        Ok(guard) => guard,
        Err(_) => {
            tracing::info!(
                event = "punch_sym_serialize",
                role = ?role,
                "同中继同角色已有打洞会话在跑，等它结束（避免两条会话在中继里互相配对）"
            );
            let began = Instant::now();
            let guard = slot.lock_owned().await;
            tracing::info!(
                event = "punch_sym_serialize",
                role = ?role,
                waited_ms = began.elapsed().as_millis() as u64,
                "前一条打洞会话已结束，开始本次会话"
            );
            guard
        }
    }
}

/// 由 dev 文本派生端口表种子（FNV-1a）。两端 dev 不同，端口表就不会同步推进。
fn dev_seed(dev: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in dev.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn redact_all(addrs: &[SocketAddr]) -> Vec<String> {
    addrs
        .iter()
        .copied()
        .map(hrafnspan_punch::redact_addr)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn public_only_rejects_private_shared_reserved_and_mapped_addresses() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "127.0.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "100.127.255.254",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "203.0.113.1",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:192.168.1.1",
            "::ffff:100.64.0.1",
        ] {
            assert!(!public_candidate_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(public_candidate_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn public_only_filters_all_hello_address_sources() {
        let mut hello = test_hello("unit-public");
        hello.cand = vec![
            "192.168.1.1:9000".parse().unwrap(),
            "1.1.1.1:9000".parse().unwrap(),
        ];
        hello.obs = vec![
            "100.64.0.1:9001".parse().unwrap(),
            "8.8.8.8:9001".parse().unwrap(),
        ];
        hello.ips = vec![
            "10.1.2.3".parse().unwrap(),
            "2606:4700:4700::1111".parse().unwrap(),
        ];
        retain_public_hello(&mut hello);
        assert_eq!(
            hello.cand,
            vec!["1.1.1.1:9000".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(
            hello.obs,
            vec!["8.8.8.8:9001".parse::<SocketAddr>().unwrap()]
        );
        assert_eq!(
            hello.ips,
            vec!["2606:4700:4700::1111".parse::<IpAddr>().unwrap()]
        );
    }

    #[test]
    fn public_only_cannot_punch_an_available_loopback_peer() {
        let peer_socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let mut peer = test_hello("different-peer");
        peer.cand.push(peer_socket.local_addr().unwrap());
        peer.ips.push(IpAddr::V4(Ipv4Addr::LOCALHOST));
        let mut opts = test_opts();
        opts.public_only = true;
        let plan = test_plan("local-public-test", opts);
        let sockets = SocketSet::new_on(1, AddrFamily::V4, None).unwrap();
        let err = punch_against(
            &plan,
            sockets,
            &test_hello("local"),
            &peer,
            false,
            None,
            Instant::now(),
        )
        .err()
        .expect("Local peer must be rejected before sending");
        assert!(err.to_string().contains("没有可用候选"), "{err}");
        peer_socket.set_nonblocking(true).unwrap();
        assert_eq!(
            peer_socket.recv_from(&mut [0; 64]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    /// 一对已连通的回环 TCP：打洞通道（中继已被替换成这对连接）。
    fn tcp_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定回环监听");
        let addr = listener.local_addr().expect("监听地址");
        let client = TcpStream::connect(addr).expect("连回环");
        let (server, _) = listener.accept().expect("接受回环连接");
        (client, server)
    }

    /// 单测用的小节奏：套接字与撒包数压到最小，等待窗口几百毫秒。
    fn test_opts() -> SymPunchOptions {
        test_opts_with(2)
    }

    fn test_opts_with(sockets: usize) -> SymPunchOptions {
        SymPunchOptions {
            public_only: false,
            sym: SymConfig {
                sockets,
                sweep: 4,
                per_round_wait: Duration::from_millis(300),
                total_budget: Duration::from_secs(5),
                keepalive: Duration::from_millis(100),
                ..SymConfig::default()
            },
            startup_probe: Duration::from_millis(120),
            hello_wait: Duration::from_secs(2),
            hello_step: Duration::from_millis(300),
            hello_attempts: 3,
            legacy_timeout: Duration::from_secs(2),
            stun_timeout: Duration::from_millis(200),
            dev: None,
        }
    }

    fn test_plan(dev: &str, opts: SymPunchOptions) -> SessionPlan {
        SessionPlan {
            family: AddrFamily::V4,
            local_ip: IpAddr::from([127, 0, 0, 1]),
            bind: None,
            stun_servers: Vec::new(),
            stun_timeout: Duration::from_millis(200),
            extra: Vec::new(),
            dev: dev.to_string(),
            nonce: *b"unitnonc",
            role: Role::Host,
            opts,
            relay_addr: String::new(),
            room: "unit-room".to_string(),
            relay_token: None,
        }
    }

    /// 跨网不可达判据：私网/环回/链路本地/未指定都算，公网不算。
    #[test]
    fn cross_net_unreachable_covers_private_and_loopback() {
        for ip in [
            "10.95.192.126",
            "192.168.1.7",
            "172.16.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "0.0.0.0",
            "::1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(
                is_cross_net_unreachable(ip.parse().unwrap()),
                "{ip} 应当算跨网不可达"
            );
        }
        for ip in ["39.185.147.24", "183.134.225.13", "8.8.8.8", "2408:8000::1"] {
            assert!(
                !is_cross_net_unreachable(ip.parse().unwrap()),
                "{ip} 是公网地址"
            );
        }
    }

    /// 撒包目标：混有公网地址时只留公网；全是私网（同局域网）时全部保留。
    /// 私网目标跨网不可达，会平分撒包预算。
    #[test]
    fn sweep_targets_drops_private_only_when_a_public_one_exists() {
        let public: IpAddr = "39.185.147.24".parse().unwrap();
        let private: IpAddr = "10.95.192.126".parse().unwrap();
        let (kept, dropped) = sweep_targets(&[public, private]);
        assert_eq!(kept, vec![public], "私网目标不能占撒包预算");
        assert_eq!(dropped, 1);
        // 同局域网：只有私网地址时它们就是唯一可达的目标，一条都不能剔。
        let lan: IpAddr = "192.168.1.7".parse().unwrap();
        let (kept, dropped) = sweep_targets(&[private, lan]);
        assert_eq!(kept, vec![private, lan]);
        assert_eq!(dropped, 0, "全私网时必须原样保留");
    }

    /// 端口邻域基准只用对端公布过的**公网**端口，且去重。
    #[test]
    fn sweep_bases_skip_private_ports() {
        let addrs: Vec<SocketAddr> = [
            "39.185.147.24:41152",
            "10.95.192.126:41153",
            "39.185.147.24:41152",
        ]
        .iter()
        .map(|text| text.parse().unwrap())
        .collect();
        assert_eq!(sweep_bases(&addrs), vec![41152u16]);
    }

    #[test]
    fn same_dev_is_rejected_as_self_pairing() {
        let (near, far) = tcp_pair();
        let dev = "0011223344556677";
        let far_plan = test_plan(dev, test_opts());
        let handle = std::thread::spawn(move || run_session_blocking(far, &far_plan));
        let near_err = match run_session_blocking(near, &test_plan(dev, test_opts())) {
            Ok(_) => panic!("同一个 dev 的两端必须被判成自配对"),
            Err(e) => e.to_string(),
        };
        assert!(
            near_err.contains("中继把本端和自己配到一起"),
            "错误信息要能直接指认原因，实际 {near_err}"
        );
        let far_err = match handle.join().expect("线程不应 panic") {
            Ok(_) => panic!("对侧也必须判成自配对"),
            Err(e) => e.to_string(),
        };
        assert!(far_err.contains("中继把本端和自己配到一起"), "{far_err}");
    }

    #[test]
    fn legacy_peer_takes_the_single_socket_path() {
        let (mine, mut peer) = tcp_pair();
        let udp = UdpSocket::bind("127.0.0.1:0").expect("绑定老对端 UDP");
        udp.set_read_timeout(Some(Duration::from_secs(3)))
            .expect("设读超时");
        let peer_addr = udp.local_addr().expect("老对端地址");

        let fake = std::thread::spawn(move || {
            // 一期实现：连上就写候选行，然后再读回对端那一行。
            peer.write_all(format!("PUNCH {peer_addr}\n").as_bytes())
                .expect("写候选行");
            peer.flush().expect("flush");
            let mut line = Vec::new();
            let mut byte = [0u8; 1];
            loop {
                peer.read_exact(&mut byte).expect("读回本端候选行");
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            let text = String::from_utf8(line).expect("候选行是 UTF-8");
            // 收到打洞包就原样回一个：nonce 在包体里，原样回就能让 punch_multi 认出来。
            let mut packet = [0u8; 64];
            let (len, from) = udp.recv_from(&mut packet).expect("收打洞包");
            udp.send_to(&packet[..len], from).expect("回打洞包");
            text
        });

        let punched = match run_session_blocking(mine, &test_plan("aabbccddeeff0011", test_opts()))
        {
            Ok(punched) => punched,
            Err(e) => panic!("旧对端应当能打通: {e}"),
        };
        let first_line = fake.join().expect("老对端线程不应 panic");
        assert!(
            first_line.starts_with("PUNCH "),
            "回给老对端的第一行必须是候选行（不能是 PUNCH2），实际 {first_line}"
        );
        assert_eq!(
            punched.peer.port(),
            peer_addr.port(),
            "命中地址应当是老对端的 UDP 端口"
        );
    }

    #[test]
    fn two_sym_sessions_punch_through_on_loopback() {
        let (near, far) = tcp_pair();
        let far_plan = test_plan("bbbbbbbbbbbbbbbb", test_opts());
        let handle = std::thread::spawn(move || run_session_blocking(far, &far_plan));
        let near = match run_session_blocking(near, &test_plan("aaaaaaaaaaaaaaaa", test_opts())) {
            Ok(punched) => punched,
            Err(e) => panic!("驱动侧打洞失败: {e}"),
        };
        let far = match handle.join().expect("线程不应 panic") {
            Ok(punched) => punched,
            Err(e) => panic!("跟随侧打洞失败: {e}"),
        };
        assert!(
            near.peer.ip().is_loopback() && far.peer.ip().is_loopback(),
            "两端都在回环上，命中地址也应当是回环"
        );
    }

    /// 交出套接字后必须真能收发：用单 socket 配置，保证四元组在收发同一路时自洽。
    #[test]
    fn handoff_socket_carries_data_both_ways() {
        let (near, far) = tcp_pair();
        let far_plan = test_plan("bbbbbbbbbbbbbbbb", test_opts_with(1));
        let handle = std::thread::spawn(move || run_session_blocking(far, &far_plan));
        let near =
            match run_session_blocking(near, &test_plan("aaaaaaaaaaaaaaaa", test_opts_with(1))) {
                Ok(punched) => punched,
                Err(e) => panic!("驱动侧打洞失败: {e}"),
            };
        let far = match handle.join().expect("线程不应 panic") {
            Ok(punched) => punched,
            Err(e) => panic!("跟随侧打洞失败: {e}"),
        };
        near.socket.send_to(b"ping", near.peer).expect("发包");
        let mut buf = [0u8; 16];
        let mut got = false;
        for _ in 0..100 {
            match far.socket.recv_from(&mut buf) {
                Ok((n, from)) => {
                    if n == 4 && &buf[..4] == b"ping" {
                        assert_eq!(
                            from.port(),
                            near.socket.local_addr().unwrap().port(),
                            "收到的包应当来自驱动侧交出的套接字"
                        );
                        got = true;
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("收包失败: {e}"),
            }
        }
        assert!(got, "打通后应当能直接收到对端的数据包");
    }

    /// 造一个只用于测纯函数（round_combos）的撒包状态机。
    fn test_punching<'a>(
        sockets: &'a SocketSet,
        control: &'a mut Control,
        targets: &[IpAddr],
        sym: SymConfig,
    ) -> Punching<'a> {
        Punching {
            public_only: false,
            sockets,
            control: Some(control),
            table: PortTable::new(7),
            idx: 0,
            rounds: 0,
            nonce: *b"unitnonc",
            tid: 0,
            my_ips: Vec::new(),
            peer_ips: targets.to_vec(),
            peer_direct: Vec::new(),
            peer_packet_ips: targets.to_vec(),
            locals: Vec::new(),
            cone_cone: false,
            poll_window: sym.per_round_wait,
            deadline: Instant::now() + sym.total_budget,
            sym,
            backoff: BackOff::sym(),
            sweep_ips: targets.to_vec(),
            sweep_dropped: 0,
            sweep_socket: 0,
            sweep_socket_auto: false,
            sweep_sent: 0,
            limiter: SendLimiter::new(sym.max_packets, sym.max_pps),
        }
    }

    /// 每轮组合数按「剩余时间 × 速率」估，且必须被三样东西夹住：
    /// 一轮上限、会话剩余配额、显式覆盖。
    #[test]
    fn round_combos_scale_with_the_remaining_budget() {
        let sockets = SocketSet::new(1, AddrFamily::V4).expect("建套接字");
        let (mine, _peer) = tcp_pair();
        let mut control = Control::new(mine);
        let target = [IpAddr::from([127, 0, 0, 1])];
        // 生产默认 sweep=0（自适应）；test_opts 里是为联调压小的 4，这里显式归零。
        let mut sym = test_opts().sym;
        sym.sweep = 0;
        let mut p = test_punching(&sockets, &mut control, &target, sym);

        // 5 s 预算 × 2000 pps 远超上限：默认必须夹到 MAX_ROUND_COMBOS。
        assert_eq!(p.round_combos(&target), sym::MAX_ROUND_COMBOS);
        // 显式覆盖：联调把一轮压到 4 个组合，两侧必须照办。
        p.sym.sweep = 4;
        assert_eq!(p.round_combos(&target), 4);
        // 配额只剩 3 包时，绝不能按时间估出上千个组合。
        p.sym.sweep = 0;
        p.limiter = SendLimiter::new(3, 2_000);
        assert_eq!(p.round_combos(&target), 3);
        // 没有目标就没有组合（别把预算花在空集上）。
        assert_eq!(p.round_combos(&[]), 0);
    }

    /// 端口表跨轮推进：撒包改为 PortSweep 之后，游标语义必须不变。
    #[test]
    fn port_table_advances_across_rounds() {
        let sockets = SocketSet::new(1, AddrFamily::V4).expect("建套接字");
        let table = PortTable::new(7);
        let nonce = *b"advancet";
        let target = [IpAddr::from([127, 0, 0, 1])];
        let sweep = PortSweep::new(&sockets, &table, &target, &nonce, 0);
        let mut limiter = SendLimiter::new(1_000, 100_000);
        let (first_idx, sent) = sweep.run(0, 4, &mut limiter);
        assert_eq!(first_idx, 4, "一轮 4 个端口应当推进 4 格");
        assert_eq!(sent, 4, "4 个组合 = 4 个包（每组合 1 份）");
        let (second_idx, sent2) = sweep.run(first_idx, 4, &mut limiter);
        assert_eq!(second_idx, 8, "下一轮从上一轮的末尾继续");
        assert_eq!(sent2, 4);
        let first: Vec<u16> = (0..4).map(|i| table.port_at(i)).collect();
        let second: Vec<u16> = (4..8).map(|i| table.port_at(i)).collect();
        assert!(
            first.iter().all(|port| !second.contains(port)),
            "两轮不应重复扫同一批端口"
        );
    }

    #[test]
    fn backoff_gap_grows_then_sticks() {
        let mut with_sym = BackOff::sym();
        let gaps: Vec<u64> = (0..4)
            .map(|_| with_sym.next_delay().as_millis() as u64)
            .collect();
        assert_eq!(gaps, vec![1000, 1000, 2000, 4000], "退避前四档对齐上游");
        assert_eq!(with_sym.step(), 4, "每取一次就推进一档");
        // 锥形对锥形没有 64 s 那档：只有含对称侧才值得等那么久。
        let mut cone = BackOff::cone();
        let mut longest = Duration::ZERO;
        for _ in 0..10 {
            longest = longest.max(cone.next_delay());
        }
        assert_eq!(longest, Duration::from_secs(16));
    }

    /// 假中继：顺序接受 `conns` 条连接，每条交给 `handler(idx, conn)`，用于摆出「第一条配到陈旧对端」的时序。
    fn fake_relay<F>(conns: usize, handler: F) -> (SocketAddr, std::thread::JoinHandle<()>)
    where
        F: Fn(usize, TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("绑定假中继");
        let addr = listener.local_addr().expect("假中继地址");
        let thread = std::thread::spawn(move || {
            for idx in 0..conns {
                let Ok((conn, _)) = listener.accept() else {
                    return;
                };
                handler(idx, conn);
            }
        });
        (addr, thread)
    }

    /// 带超时地读一行 PUNCH2 帧（不含换行）；重连后本端先补 8 字节中继 hello，所以从 `PUNCH2` 处截取。
    fn read_line(conn: &mut TcpStream, timeout: Duration) -> String {
        conn.set_read_timeout(Some(timeout)).expect("设读超时");
        let mut all = Vec::new();
        let mut byte = [0u8; 1];
        while conn.read_exact(&mut byte).is_ok() {
            all.push(byte[0]);
            if byte[0] == b'\n' {
                break;
            }
        }
        let text = String::from_utf8_lossy(&all).to_string();
        match text.find("PUNCH2") {
            Some(pos) => text[pos..].trim().to_string(),
            None => text.trim().to_string(),
        }
    }

    /// 本端 Hello（内容不影响配对逻辑，dev 要与 plan.dev 一致）。
    fn test_hello(dev: &str) -> Hello {
        Hello {
            dev: dev.to_string(),
            nat: NatClass::Sym,
            socks: 2,
            cand: Vec::new(),
            ips: Vec::new(),
            obs: Vec::new(),
        }
    }

    #[test]
    fn dev_is_stable_in_process_and_scoped_by_role() {
        // 兜底 dev 必须一次算好、处处一致，否则同设备两条会话拿到不同 dev，自配对检查失效。
        let first = process_dev();
        assert_eq!(first, process_dev(), "同一进程内的兜底 dev 必须稳定");
        assert_eq!(first.len(), 16, "dev 固定 16 位十六进制，实际 {first}");
        assert!(
            first
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
            "dev 只能是小写十六进制: {first}"
        );

        // 同一安装标识 + 同一角色 → 同 dev（自配对检查才拦得住）。
        let base = "0011223344556677";
        assert_eq!(session_dev(base, Role::Host), session_dev(base, Role::Host));
        // 同一台机器上被控端与控制端共用同一个安装标识；它们真配对时不能被误判。
        assert_ne!(
            session_dev(base, Role::Host),
            session_dev(base, Role::Client),
            "角色必须掺进 dev，否则同机 host/client 正常配对会被当成自配对"
        );
        // 不同安装 → 不同 dev。
        assert_ne!(
            session_dev(base, Role::Host),
            session_dev("8899aabbccddeeff", Role::Host)
        );
        assert_eq!(session_dev(base, Role::Client).len(), 16);
    }

    /// 双出口现场：手填出口必须挤进 Hello.cand，否则永远打在错的出口上。
    #[test]
    fn extra_egress_survives_candidate_truncation() {
        let sockets = SocketSet::new(12, AddrFamily::V4).expect("开打洞套接字");
        let first_port = sockets.local_addrs()[0].port();
        let mut plan = test_plan("0011223344556677", test_opts());
        // 生产里这是中继那条 TCP 的本地地址（本机网卡 IP）；它的每个端口都会占候选名额。
        plan.local_ip = IpAddr::from([192, 168, 1, 10]);
        plan.extra = vec![hrafnspan_punch::ExtraEgress::with_nat(
            "39.185.147.24".parse().expect("手填出口 IP"),
            hrafnspan_punch::NatKind::Preserve,
        )];
        let observed: Vec<SocketAddr> = vec!["183.134.225.13:40000".parse().expect("STUN 观测")];

        let (cand, ips) = build_candidates(&sockets, &plan, &observed, first_port);
        assert!(
            cand.len() <= hrafnspan_punch::MAX_CANDIDATES_V2,
            "候选不能超过协议上限，实际 {} 条",
            cand.len()
        );
        assert_eq!(cand[0], observed[0], "STUN 观测仍排第一");
        let want: SocketAddr = format!("39.185.147.24:{first_port}")
            .parse()
            .expect("期望候选");
        assert!(
            cand.contains(&want),
            "手填出口（端口保持）必须进候选，实际 {cand:?}"
        );
        assert!(
            ips.contains(&want.ip()),
            "ips 里也要有手填出口 IP，对端要靠它撒包，实际 {ips:?}"
        );
        // 本地地址最多补 CAND_LOCAL_KEPT 条，不能靠数量把候选摊薄。
        assert_eq!(
            cand.iter().filter(|a| a.ip() == plan.local_ip).count(),
            CAND_LOCAL_KEPT,
            "本地地址只补固定名额"
        );
    }

    /// 同房间同角色的两条打洞会话必须排队：它们是「同一设备的两条会话」，
    /// 并行去中继占位就会互相配对、在局域网里假打通。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_attempts_on_one_room_take_turns() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            tasks.push(tokio::spawn(async move {
                let _slot = acquire_punch_slot("relay.test:7000", Role::Client).await;
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(120)).await;
                active.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        let began = Instant::now();
        for task in tasks {
            task.await.expect("串行化任务不应 panic");
        }
        let took = began.elapsed();
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "同房间同角色只能有一条打洞会话在场，实际并发过 {}",
            peak.load(Ordering::SeqCst)
        );
        assert!(
            took >= Duration::from_millis(230),
            "第二条必须等第一条跑完，实际只用了 {took:?}"
        );
    }

    /// 连接竞速的真实形态：同一角色、**不同房间**的多条尝试也必须排队，否则会同时在中继抢配对。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn racing_attempts_with_different_rooms_still_take_turns() {
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for i in 0..3 {
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            tasks.push(tokio::spawn(async move {
                let room = format!("race-room-{i}");
                let _slot = acquire_punch_slot("relay.test:7000", Role::Client).await;
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(80)).await;
                active.fetch_sub(1, Ordering::SeqCst);
                room
            }));
        }
        for task in tasks {
            task.await.expect("竞速任务不应 panic");
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "不同房间的同角色尝试也必须串行，实际并发过 {}",
            peak.load(Ordering::SeqCst)
        );
    }

    /// 反过来：同一进程里的被控端与控制端角色不同，在中继里本来就不会互相配对，
    /// 不能因为串行化把它们也挡住（集成测试、同机联调都靠这个）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn different_roles_do_not_block_each_other() {
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut tasks = Vec::new();
        for role in [Role::Host, Role::Client] {
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                let _slot = acquire_punch_slot("relay.test:7000", role).await;
                if tokio::time::timeout(Duration::from_secs(2), barrier.wait())
                    .await
                    .is_err()
                {
                    panic!("{role:?} 被另一角色的打洞会话挡住了");
                }
            }));
        }
        for task in tasks {
            task.await.expect("不同角色之间不该互相等待");
        }
    }

    /// 陈旧配对的自愈：第 1 条连接上的对端永不说话，2 秒内就该关掉重连，
    /// 在第 2 条连接上换到新鲜对端——而不是双方各干等 10 秒然后一起超时。
    #[test]
    fn hello_timeout_reopens_into_a_fresh_pairing() {
        let (relay_addr, relay) = fake_relay(2, |idx, mut conn| {
            if idx == 0 {
                // 陈旧配对：对端上一轮残留的连接，永远不会写 Hello。
                let line = read_line(&mut conn, Duration::from_secs(2));
                assert!(
                    line.starts_with("PUNCH2"),
                    "第 1 条连接上应当写了 Hello，实际 {line}"
                );
                std::thread::sleep(Duration::from_millis(600));
                return;
            }
            // 新鲜对端：收下 Hello 后立刻回一个 dev 不同的 Hello。
            let line = read_line(&mut conn, Duration::from_secs(2));
            assert!(
                line.starts_with("PUNCH2"),
                "第 2 条连接上应当写了 Hello，实际 {line}"
            );
            let peer = Frame::Hello(test_hello("feedfacecafebeef"));
            conn.write_all(format!("{}\n", control::encode(&peer)).as_bytes())
                .expect("回 Hello");
            conn.flush().expect("flush");
            std::thread::sleep(Duration::from_millis(100));
        });

        let conn = TcpStream::connect(relay_addr).expect("连假中继");
        let mut plan = test_plan("0011223344556677", test_opts());
        plan.relay_addr = relay_addr.to_string();
        let hello = test_hello(&plan.dev);
        let deadline = Instant::now() + plan.opts.hello_wait;
        let began = Instant::now();
        let (control, opening) = match open_with_reopen(Control::new(conn), &hello, &plan, deadline)
        {
            Ok(pair) => pair,
            Err(e) => panic!("重连之后应当拿到新鲜对端: {e}"),
        };
        let took = began.elapsed();
        match opening {
            Opening::Sym(peer) => assert_eq!(peer.dev, "feedfacecafebeef", "拿到的必须是新鲜对端"),
            Opening::Legacy(addrs) => panic!("不该按一期老路径处理: {addrs:?}"),
        }
        assert!(
            took >= plan.opts.hello_step,
            "第一条连接上必须等满一个 hello_step 才重连，实际 {took:?}"
        );
        assert!(
            took < plan.opts.hello_wait,
            "重连后不该把总预算等完，实际 {took:?}"
        );
        drop(control);
        relay.join().expect("假中继线程不应 panic");
    }

    /// 三次尝试都换不到会说话的对端时，总时长必须受 hello_wait 约束（不是 3×10 秒）。
    #[test]
    fn hello_timeout_attempts_are_bounded_by_the_total_budget() {
        let (relay_addr, relay) = fake_relay(3, |idx, mut conn| {
            let line = read_line(&mut conn, Duration::from_secs(2));
            assert!(
                line.starts_with("PUNCH2"),
                "第 {} 条连接上应当写了 Hello，实际 {line}",
                idx + 1
            );
            // 模拟始终保持连接的静默对端，让控制端自己的超时决定何时关闭。
            std::io::copy(&mut conn, &mut std::io::sink()).expect("等待控制端结束尝试");
        });

        let conn = TcpStream::connect(relay_addr).expect("连假中继");
        let mut plan = test_plan("0011223344556677", test_opts());
        plan.relay_addr = relay_addr.to_string();
        let hello = test_hello(&plan.dev);
        let deadline = Instant::now() + plan.opts.hello_wait;
        let began = Instant::now();
        let err = match open_with_reopen(Control::new(conn), &hello, &plan, deadline) {
            Ok(_) => panic!("三条连接上都没人说话，不该成功"),
            Err(e) => e.to_string(),
        };
        let took = began.elapsed();
        assert!(
            err.contains("等对端 Hello 超时"),
            "重连用完时要给出明确原因，实际 {err}"
        );
        assert!(
            took < plan.opts.hello_wait,
            "总时长必须留在 hello_wait（{:?}）以内，实际 {took:?}",
            plan.opts.hello_wait
        );
        relay.join().expect("假中继线程不应 panic");
    }
}
