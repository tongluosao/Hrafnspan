//! 对称 NAT 打洞的「撒包」机制：端口表洗牌、按端口撒包、socket 阵列、退避节奏移植自上游
//! `connector/udp_hole_punch` 策略层（LGPL-3.0），改动说明与转换声明见仓库根 NOTICE。

use std::io;
use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{PUNCH_MAGIC, PUNCH_PACKET_LEN};

/// 撒包时每个 (IP, 端口) 组合重复发几份（3）：UDP 会丢，三连发把「丢到最后一份」的概率从 p 降到 p^3。
pub const PACKETS_PER_PORT: usize = 3;

/// 每个端口之间歇 1 ms：不歇会瞬间打满发包缓冲，内核队列塞不下就整批丢。
pub const PORT_INTERVAL: Duration = Duration::from_millis(1);

/// 单会话最多发多少个 UDP 包（含命中回包与保活，2 万）：再高会被运营商当 UDP 洪水处置。
pub const SESSION_MAX_PACKETS: u64 = 20_000;

/// 单会话平均发送速率上限（2000 包/秒 ≈ 16 字节小包 0.3 Mbit/s）：再快会进入异常流量识别。
pub const SESSION_MAX_PPS: u64 = 2_000;

/// 撒多少个包做一次限速结算与抖动：逐包 1 ms 睡会把速率压到 600 包/秒以下，按小批抖动同样能打散节奏。
const SWEEP_BATCH: usize = 32;

/// 一次限速结算里最短睡多久。更短的碎睡在 Windows 上会被放大成 ≈1.6 ms，
/// 反而把平均速率压垮，所以不足 2 ms 的欠账留到下一批一起还。
const MIN_PACE_SLEEP: Duration = Duration::from_millis(2);

/// 对称侧默认开几个 socket：每个 socket 一张独立 NAT 映射，多开一个多一张彩票；移动端受内存与 fd 限制取上游默认的一半。
pub const SOCKETS_HARD_SYM: usize = 84;

/// 预测端口时一轮最多发多少个端口（上游 `max_k1 = 180`，sym_to_cone.rs:173）。
pub const PREDICT_PACKETS_K1: u32 = 180;

/// 盲打时一轮的端口数下限/上限（上游 `max_k2 = rand(600..800)`，sym_to_cone.rs:175）。
pub const RANDOM_PACKETS_K2_MIN: u32 = 600;
pub const RANDOM_PACKETS_K2_MAX: u32 = 800;

/// 一轮撒完等多久再打下一轮（3000 ms）：控制帧自带轮次起止标记，不需要 RPC 往返余量；
/// 保证总预算内跑满 4 轮（15000 / 3000 = 4），每轮 600–800 个端口。
pub const ROUND_WAIT: Duration = Duration::from_millis(3000);

/// 命中之后继续保活多久（1000 ms），给 QUIC 握手留时间。
pub const KEEPALIVE_AFTER_HIT: Duration = Duration::from_millis(1000);

/// 打洞总预算。上游靠无限退避重试，我们只在一次连接尝试里花这么久。
pub const TOTAL_BUDGET: Duration = Duration::from_millis(15000);

/// 一次性洗牌出来的端口表：多轮撒包共用同一张表，靠 `start_idx` 推进，避免每轮都从同一个端口开始。
pub struct PortTable {
    ports: Vec<u16>,
}

impl PortTable {
    /// 以 `seed` 洗牌 [1, 65535]。
    pub fn new(seed: u64) -> Self {
        let mut ports: Vec<u16> = (1..=u16::MAX).collect();
        let mut rng = SplitMix64::new(seed);
        rng.shuffle(&mut ports);
        Self { ports }
    }

    /// 先铺对端公布过的端口及其邻域，再接其余端口的洗牌序（去重，仍是 1..=65535 的全表）。
    /// 邻域优先：对端刚公布的端口是唯一有信息量的锚点，CGNAT 映射常在其附近连续分配；
    /// 同一步长先试更大的一侧（端口分配多为递增），端口 0 永不进表（等于任意端口）。
    pub fn seeded_near(seed: u64, bases: &[u16], radius: u16) -> Self {
        let mut ports: Vec<u16> = Vec::with_capacity(u16::MAX as usize);
        // 用 65536 个 bool 做去重（128 KB 允许，比 HashSet 快一个量级）。
        let mut taken = vec![false; u16::MAX as usize + 1];
        taken[0] = true;

        fn take(port: u16, taken: &mut [bool], ports: &mut Vec<u16>) {
            let slot = &mut taken[port as usize];
            if !*slot {
                *slot = true;
                ports.push(port);
            }
        }

        for base in bases {
            take(*base, &mut taken, &mut ports);
        }
        for step in 1..=radius {
            for base in bases {
                if let Some(up) = base.checked_add(step) {
                    take(up, &mut taken, &mut ports);
                }
                if let Some(down) = base.checked_sub(step) {
                    take(down, &mut taken, &mut ports);
                }
            }
        }

        let mut rest: Vec<u16> = (1..=u16::MAX)
            .filter(|port| !taken[*port as usize])
            .collect();
        let mut rng = SplitMix64::new(seed);
        rng.shuffle(&mut rest);
        ports.extend(rest);
        Self { ports }
    }

    pub fn len(&self) -> usize {
        self.ports.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ports.is_empty()
    }

    pub fn port_at(&self, index: usize) -> u16 {
        self.ports[index % self.ports.len()]
    }
}

/// 一次 `SocketSet` 生命周期内的收发计数快照：打洞失败时要能区分「没发出」「发出没收到」「收到被判据挡掉」。
#[derive(Debug, Clone, Default)]
pub struct PacketStats {
    /// 成功 `send_to` 的包数（`sockets × targets` 的累加）。
    pub sent: u64,
    /// `send_to` 失败的包数（套接字已关闭、地址不可达等）。
    pub send_fail: u64,
    /// `recv_from` 成功取到包的总数（所有 socket 合计）。
    pub received: u64,
    /// 取到了包但不是打洞包（magic 不符）。
    pub magic_miss: u64,
    /// magic 对但 nonce 不等于本会话（同一 IP 下的另一条会话/旧会话）。
    pub nonce_miss: u64,
    /// magic 与 nonce 都对，但来源 IP 不在对端地址表里。
    pub source_miss: u64,
    /// 通过全部判据、被当作命中的包数。
    pub hits: u64,
    /// 每个 socket 各自收了多少包（下标即 socket 序号）。
    pub per_socket: Vec<u64>,
}

/// `PacketStats` 的原子计数后端：收包在 poll 热路径上，不能加锁。
struct Counters {
    sent: AtomicU64,
    send_fail: AtomicU64,
    received: AtomicU64,
    magic_miss: AtomicU64,
    nonce_miss: AtomicU64,
    source_miss: AtomicU64,
    hits: AtomicU64,
    per_socket: Vec<AtomicU64>,
}

impl Counters {
    fn new(sockets: usize) -> Self {
        Self {
            sent: AtomicU64::new(0),
            send_fail: AtomicU64::new(0),
            received: AtomicU64::new(0),
            magic_miss: AtomicU64::new(0),
            nonce_miss: AtomicU64::new(0),
            source_miss: AtomicU64::new(0),
            hits: AtomicU64::new(0),
            per_socket: (0..sockets).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// 只读快照，不清零。
    fn snapshot(&self) -> PacketStats {
        PacketStats {
            sent: self.sent.load(Ordering::Relaxed),
            send_fail: self.send_fail.load(Ordering::Relaxed),
            received: self.received.load(Ordering::Relaxed),
            magic_miss: self.magic_miss.load(Ordering::Relaxed),
            nonce_miss: self.nonce_miss.load(Ordering::Relaxed),
            source_miss: self.source_miss.load(Ordering::Relaxed),
            hits: self.hits.load(Ordering::Relaxed),
            per_socket: self
                .per_socket
                .iter()
                .map(|counter| counter.load(Ordering::Relaxed))
                .collect(),
        }
    }

    /// 取走并清零：一轮结束时打日志用，避免把上一轮的包算进本轮。
    fn take(&self) -> PacketStats {
        PacketStats {
            sent: self.sent.swap(0, Ordering::Relaxed),
            send_fail: self.send_fail.swap(0, Ordering::Relaxed),
            received: self.received.swap(0, Ordering::Relaxed),
            magic_miss: self.magic_miss.swap(0, Ordering::Relaxed),
            nonce_miss: self.nonce_miss.swap(0, Ordering::Relaxed),
            source_miss: self.source_miss.swap(0, Ordering::Relaxed),
            hits: self.hits.swap(0, Ordering::Relaxed),
            per_socket: self
                .per_socket
                .iter()
                .map(|counter| counter.swap(0, Ordering::Relaxed))
                .collect(),
        }
    }
}

/// 一路 socket 集合：每个 socket 在 NAT 上是一张独立的映射；命中后可交出那一只（见 into_socket）。
pub struct SocketSet {
    sockets: Vec<UdpSocket>,
    /// 收发计数：只给日志/诊断用，不参与命中判定。
    counters: Counters,
}

impl SocketSet {
    /// 在 `family` 上开 `count` 个临时端口。全部设成非阻塞，供 {@link poll_hit} 轮询。
    pub fn new(count: usize, family: crate::AddrFamily) -> io::Result<Self> {
        Self::new_on(count, family, None)
    }

    /// 同上，但把源地址钉到 `bind`（「仅使用物理网络设备」）；只在 v4 族生效，v6 套接字绑 v4 地址必然出错。
    pub fn new_on(
        count: usize,
        family: crate::AddrFamily,
        bind: Option<std::net::Ipv4Addr>,
    ) -> io::Result<Self> {
        let mut sockets = Vec::with_capacity(count.max(1));
        for _ in 0..count.max(1) {
            let socket = crate::bind_socket_family_on(0, family, bind)
                .map_err(|e| io::Error::new(io::ErrorKind::AddrNotAvailable, e.to_string()))?;
            socket.set_nonblocking(true)?;
            // 这一整套是非阻塞轮询，bind_socket_family 设的 50 ms 读超时必须在清掉，
            // 否则失败形态会随平台漂移（recv_from 的语义只剩 WouldBlock）。
            socket.set_read_timeout(None)?;
            sockets.push(socket);
        }
        let counters = Counters::new(sockets.len());
        Ok(Self { sockets, counters })
    }

    /// 收发计数的累计快照（不清零）。
    pub fn stats(&self) -> PacketStats {
        self.counters.snapshot()
    }

    /// 取走并清零收发计数：每轮结束时打一条日志，用它的增量回答「包去哪了」。
    pub fn take_stats(&self) -> PacketStats {
        self.counters.take()
    }

    pub fn len(&self) -> usize {
        self.sockets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sockets.is_empty()
    }

    /// 第一路 socket：分类时问 STUN 用（多个 socket 的映射端口不同，分类只需一路代表值）。
    pub fn first_socket(&self) -> Option<&UdpSocket> {
        self.sockets.first()
    }

    pub fn local_addrs(&self) -> Vec<SocketAddr> {
        self.sockets
            .iter()
            .filter_map(|s| s.local_addr().ok())
            .collect()
    }

    /// 每个 socket 都朝每个目标各发一份（上游 `send_with_all`，common.rs:303）。
    /// 返回实际发出的包数。
    pub fn send_all(&self, packet: &[u8], targets: &[SocketAddr]) -> usize {
        let mut sent = 0;
        let mut failed = 0;
        for socket in &self.sockets {
            for target in targets {
                if socket.send_to(packet, target).is_ok() {
                    sent += 1;
                } else {
                    failed += 1;
                }
            }
        }
        self.counters.sent.fetch_add(sent as u64, Ordering::Relaxed);
        self.counters
            .send_fail
            .fetch_add(failed as u64, Ordering::Relaxed);
        sent
    }

    /// 朝 `target` 连发 `count` 份（上游每端口发 3 份的分支，common.rs:704）。
    pub fn send_burst(&self, packet: &[u8], target: SocketAddr, count: usize) -> usize {
        let mut sent = 0;
        let mut failed = 0;
        for socket in &self.sockets {
            for _ in 0..count {
                if socket.send_to(packet, target).is_ok() {
                    sent += 1;
                } else {
                    failed += 1;
                }
            }
        }
        self.counters.sent.fetch_add(sent as u64, Ordering::Relaxed);
        self.counters
            .send_fail
            .fetch_add(failed as u64, Ordering::Relaxed);
        sent
    }

    /// 轮询哪个 socket 收到了带本会话 magic/nonce 的包，返回「第几个 socket + 对端地址」。
    pub fn poll_hit(&self, nonce: &[u8; 8], timeout: Duration) -> Option<(usize, SocketAddr)> {
        // 与 poll_peer_hit 的区别只在于「不按来源 IP 过滤」，正好是 peers 为空的那条分支。
        self.poll_hit_matching(&[], Some(nonce), timeout)
            .map(|(index, from, _source)| (index, from))
    }

    /// 轮询「对端打进来的包」：只认 magic + 来源 IP，不要求 nonce 等于本端的。
    /// 同一房间的多条会话共用 nonce，而换了房间的合法对端 nonce 又对不上，真正决定包可用性的是来源。
    /// `peers` 为空时退化为只认 magic；同一出口 IP 下还有别的会话时要改用 poll_peer_hit。
    pub fn poll_hit_from(
        &self,
        peers: &[IpAddr],
        timeout: Duration,
    ) -> Option<(usize, SocketAddr, IpAddr)> {
        self.poll_hit_matching(peers, None, timeout)
    }

    /// 命中判定 = magic + 来源 IP 属于对端 + 包里的 nonce 等于本会话 nonce。
    /// 必须校验 nonce：只按 IP 判定时，同一出口 IP 下另一条会话的包会被当成命中，握手「成功」但数据发到错的地址。
    pub fn poll_peer_hit(
        &self,
        peers: &[IpAddr],
        nonce: &[u8; 8],
        timeout: Duration,
    ) -> Option<(usize, SocketAddr, IpAddr)> {
        self.poll_hit_matching(peers, Some(nonce), timeout)
    }

    /// 两种命中判定的公共实现：`nonce` 为 None 时只看 magic + 来源 IP。
    fn poll_hit_matching(
        &self,
        peers: &[IpAddr],
        nonce: Option<&[u8; 8]>,
        timeout: Duration,
    ) -> Option<(usize, SocketAddr, IpAddr)> {
        let deadline = Instant::now() + timeout;
        let mut buf = [0u8; 2048];
        loop {
            for (index, socket) in self.sockets.iter().enumerate() {
                while let Ok((len, from)) = socket.recv_from(&mut buf) {
                    // 先记账再判定：被哪一条判据挡掉的，日志里要能分开。
                    self.counters.received.fetch_add(1, Ordering::Relaxed);
                    if let Some(counter) = self.counters.per_socket.get(index) {
                        counter.fetch_add(1, Ordering::Relaxed);
                    }
                    let packet = &buf[..len];
                    if !has_punch_magic(packet) {
                        self.counters.magic_miss.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if let Some(nonce) = nonce {
                        if !is_punch_packet(packet, nonce) {
                            self.counters.nonce_miss.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }
                    let source = from.ip();
                    if !peers.is_empty() && !peers.contains(&source) {
                        self.counters.source_miss.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    self.counters.hits.fetch_add(1, Ordering::Relaxed);
                    return Some((index, from, source));
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 从指定的一路 socket 发一份包（命中后立刻回一包）：用 send_all 会从所有映射端口一起发，对端只认最早到的那份。
    pub fn send_from(&self, index: usize, packet: &[u8], target: SocketAddr) -> bool {
        let ok = match self.sockets.get(index) {
            Some(socket) => socket.send_to(packet, target).is_ok(),
            None => false,
        };
        if ok {
            self.counters.sent.fetch_add(1, Ordering::Relaxed);
        } else {
            self.counters.send_fail.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    /// 取出打中的那个 socket（后续交给 QUIC/隧道），其余关闭。
    pub fn into_socket(self, index: usize) -> Option<UdpSocket> {
        let mut sockets = self.sockets;
        if index >= sockets.len() {
            return None;
        }
        Some(sockets.swap_remove(index))
    }
}

/// 发送闸门：单会话总包数 + 平均速率上限，另加 0–1 ms 抖动；撒包、直发、补发包都先过它，`left() == 0` 时必须停手。
/// 计时从第一次真正发包开始：前半段等 Hello / 问 STUN 的空闲不该摊进平均速率。
pub struct SendLimiter {
    max_packets: u64,
    max_pps: u64,
    started: Option<Instant>,
    sent: u64,
    rng: SplitMix64,
}

impl SendLimiter {
    /// `max_pps` 至少按 1 处理：除零只会把会话钉死在第一次记账上。
    pub fn new(max_packets: u64, max_pps: u64) -> Self {
        Self {
            max_packets,
            max_pps: max_pps.max(1),
            started: None,
            sent: 0,
            rng: SplitMix64::new(0x5eed_0b0a_1e5c_a11b),
        }
    }

    /// 已经发出的包数（含失败的重试，口径是「尝试发出的包」）。
    pub fn sent(&self) -> u64 {
        self.sent
    }

    /// 还能发多少包。
    pub fn left(&self) -> u64 {
        self.max_packets.saturating_sub(self.sent)
    }

    pub fn exhausted(&self) -> bool {
        self.left() == 0
    }

    /// 观测到的平均速率（包/秒）。还没发过包时返回 0，调用方自己决定用什么估计值。
    pub fn observed_pps(&self) -> f64 {
        let Some(started) = self.started else {
            return 0.0;
        };
        let secs = started.elapsed().as_secs_f64();
        if secs <= 0.0 {
            0.0
        } else {
            self.sent as f64 / secs
        }
    }

    /// 记一批已发出的包，并按速率上限把「超前」的部分睡掉，使平均速率天然 ≤ `max_pps`。
    pub fn charge(&mut self, packets: usize) {
        if packets == 0 {
            return;
        }
        let started = *self.started.get_or_insert_with(Instant::now);
        self.sent = self.sent.saturating_add(packets as u64);
        let due = Duration::from_secs_f64(self.sent as f64 / self.max_pps as f64);
        let elapsed = started.elapsed();
        if due > elapsed {
            let gap = due - elapsed;
            if gap >= MIN_PACE_SLEEP {
                std::thread::sleep(gap);
            }
        }
    }

    /// 0..=`max_ms` 的随机抖动：打散固定节奏，别让流量形态长得像扫描器。
    pub fn jitter(&mut self, max_ms: u64) {
        if max_ms == 0 {
            return;
        }
        let ms = self.rng.next_u64() % (max_ms + 1);
        if ms > 0 {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
}

/// 一次盲打撒包的固定输入：套接字阵列、端口表、目标、nonce、从哪一路发（游标、组合数、限速器随调用传入）。
/// 只从一路 socket 发：对称 NAT 的对端只放行它打过的那一个映射端口，其余路的包在对端被丢弃，
/// 同样的命中概率要多花 42 倍包数。
pub struct PortSweep<'a> {
    sockets: &'a SocketSet,
    ports: &'a PortTable,
    targets: &'a [IpAddr],
    nonce: &'a [u8; 8],
    from: usize,
}

impl<'a> PortSweep<'a> {
    pub fn new(
        sockets: &'a SocketSet,
        ports: &'a PortTable,
        targets: &'a [IpAddr],
        nonce: &'a [u8; 8],
        from: usize,
    ) -> Self {
        Self {
            sockets,
            ports,
            targets,
            nonce,
            from,
        }
    }

    /// 实际使用的发送路数（日志用：调用方要能看出这一轮是不是"auto"兜底到 0 路）。
    pub fn from_socket(&self) -> usize {
        self.from
    }

    /// 从 `start_idx` 起发最多 `max_combos` 个 `(端口 × 目标)` 组合，每个组合一份，返回（下一次下标, 实际发出的包数）。
    /// 预算在开跑前一次性从限速器预留（限速器按批结算，边发边问会漏掉在途未记账的那批）；用尽时返回的仍是当前端口的下标，下轮重发它。
    pub fn run(
        &self,
        start_idx: usize,
        max_combos: usize,
        limiter: &mut SendLimiter,
    ) -> (usize, usize) {
        let budget = max_combos.min(limiter.left() as usize);
        if budget == 0 || self.targets.is_empty() {
            return (start_idx, 0);
        }
        let packet = punch_packet(self.nonce);
        let mut cur = start_idx;
        let mut sent = 0usize;
        let mut since_pace = 0usize;
        'outer: while sent < budget {
            let port = self.ports.port_at(cur);
            for ip in self.targets {
                if sent >= budget {
                    break 'outer;
                }
                // 失败也照记账：口径是「尝试发出的包」，预算不能被失败悄悄放大。
                let _ = self
                    .sockets
                    .send_from(self.from, &packet, SocketAddr::new(*ip, port));
                sent += 1;
                since_pace += 1;
                if since_pace >= SWEEP_BATCH {
                    limiter.jitter(1);
                    limiter.charge(since_pace);
                    since_pace = 0;
                }
            }
            cur = cur.wrapping_add(1);
        }
        limiter.charge(since_pace);
        (cur, sent)
    }
}

/// 上游的「本轮撒多少个端口」公式：第 1、2 轮随机 600–800，第 3 轮起按 `max_k2 * 2 / round` 收敛但不低于 `max_k1`。
/// 会话已不再用它（包预算改由 SendLimiter 掐死、轮次大小按剩余时间估算），仅作回归对照锚点。
pub fn hard_sym_round_packets(round: u32, jitter_seed: u64) -> u32 {
    let round = round.max(1);
    let mut rng = SplitMix64::new(jitter_seed ^ (round as u64));
    let mut max_k2 = rng.gen_range(RANDOM_PACKETS_K2_MIN, RANDOM_PACKETS_K2_MAX);
    if round > 2 {
        max_k2 = (max_k2.saturating_mul(2) / round).max(PREDICT_PACKETS_K1);
    }
    max_k2
}

/// 打洞节奏参数。默认值对齐上游，移动端可下调。
#[derive(Debug, Clone, Copy)]
pub struct SymConfig {
    /// 开几个 socket（默认 {@link SOCKETS_HARD_SYM} 的一半，至少 8）。
    pub sockets: usize,
    /// 每轮最多发多少个 `(端口 × 目标)` 组合；0 = 按剩余时间与速率自适应（非 0 只给联调/单测）。
    pub sweep: usize,
    /// 每轮之后等多久再发下一轮。
    pub per_round_wait: Duration,
    /// 整次尝试的总预算。
    pub total_budget: Duration,
    /// 命中后继续发多久。
    pub keepalive: Duration,
    /// 单会话最多发多少个 UDP 包（运营商风控，默认 {@link SESSION_MAX_PACKETS}）。
    pub max_packets: u64,
    /// 单会话平均发送速率上限（包/秒，默认 {@link SESSION_MAX_PPS}）。
    pub max_pps: u64,
}

impl Default for SymConfig {
    fn default() -> Self {
        Self {
            sockets: (SOCKETS_HARD_SYM / 2).max(8),
            sweep: 0,
            per_round_wait: ROUND_WAIT,
            total_budget: TOTAL_BUDGET,
            keepalive: KEEPALIVE_AFTER_HIT,
            max_packets: SESSION_MAX_PACKETS,
            max_pps: SESSION_MAX_PPS,
        }
    }
}

/// 一轮最多发多少个 `(端口 × 目标)` 组合（2000）：约 1 秒发完，剩下的 per_round_wait 用来听回包。
pub const MAX_ROUND_COMBOS: usize = 2000;

/// 指数退避档位：前几轮密、之后稀，末轮 64 秒覆盖两边隔着几十秒的不稳定期。
/// 定位是**跨会话重试节奏**，不属于单次打洞会话（会话内只有 per_round_wait 与 total_budget）。
#[derive(Debug, Clone)]
pub struct BackOff {
    delays: Vec<Duration>,
    step: usize,
}

impl BackOff {
    pub fn new(step_ms: &[u64]) -> Self {
        Self {
            delays: step_ms
                .iter()
                .map(|ms| Duration::from_millis(*ms))
                .collect(),
            step: 0,
        }
    }

    /// 锥形对锥形（上游 `cone_to_cone`，mod.rs:272）。
    pub fn cone() -> Self {
        Self::new(&[1000, 1000, 2000, 4000, 4000, 8000, 8000, 16000])
    }

    /// 含对称侧时多一轮 64 秒（上游 `sym_to_cone` / `both_easy_sym`，mod.rs:295-296、342）。
    pub fn sym() -> Self {
        Self::new(&[1000, 1000, 2000, 4000, 4000, 8000, 8000, 16000, 64000])
    }

    /// 下一次该等多久；用完最后一档就一直返回最后一档。
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.delays.get(self.step).copied().unwrap_or_else(|| {
            self.delays
                .last()
                .copied()
                .unwrap_or(Duration::from_secs(1))
        });
        self.step = self.step.saturating_add(1);
        delay
    }

    pub fn step(&self) -> usize {
        self.step
    }
}

impl Default for BackOff {
    fn default() -> Self {
        Self::sym()
    }
}

/// 组装一个打洞包：8 字节 magic + 8 字节 nonce，正好 {@link PUNCH_PACKET_LEN}。
pub fn punch_packet(nonce: &[u8; 8]) -> [u8; PUNCH_PACKET_LEN] {
    let mut out = [0u8; PUNCH_PACKET_LEN];
    out[..8].copy_from_slice(&PUNCH_MAGIC);
    out[8..].copy_from_slice(nonce);
    out
}

/// 收到的包是不是本会话的打洞包（magic 与 nonce 都对上）。
/// nonce 只由房间名派生，区分不了同一房间的另一条会话；命中判定请用 poll_hit_from（按来源 IP 认对端）。
pub fn is_punch_packet(packet: &[u8], nonce: &[u8; 8]) -> bool {
    packet.len() >= PUNCH_PACKET_LEN && packet[..8] == PUNCH_MAGIC && packet[8..16] == nonce[..]
}

/// 收到的包是不是一个打洞包（只校验 magic）：命中判定靠来源是对端，不靠 nonce 是自己的。
pub fn has_punch_magic(packet: &[u8]) -> bool {
    packet.len() >= PUNCH_PACKET_LEN && packet[..8] == PUNCH_MAGIC
}

/// SplitMix64：只在本地需要「洗牌 + 抖动」，不值得引 rand。
#[derive(Debug, Clone)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// 用当前时间与进程号做种子，避免两端撞到同一张端口表。
    pub fn seeded() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        Self::new(nanos ^ (std::process::id() as u64) << 32)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    /// [low, high) 内的随机数。
    pub fn gen_range(&mut self, low: u32, high: u32) -> u32 {
        if high <= low {
            return low;
        }
        low + self.next_u32() % (high - low)
    }

    /// Fisher–Yates 洗牌，对应上游 `port_vec.shuffle(&mut rng)`（common.rs:34、sym_to_cone.rs:51）。
    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        if items.len() < 2 {
            return;
        }
        for i in (1..items.len()).rev() {
            let j = (self.next_u64() % (i as u64 + 1)) as usize;
            items.swap(i, j);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::AddrFamily;

    /// 套接字绑在未指定地址上时 `local_addrs()` 报出来就是它；Windows 拒绝向 0.0.0.0 发包，
    /// 所以测试里要发回自己时必须换成「本族回环 IP + 同一个端口」。
    fn loopback_of(addr: SocketAddr) -> SocketAddr {
        match addr.ip() {
            IpAddr::V4(_) => SocketAddr::from(([127, 0, 0, 1], addr.port())),
            IpAddr::V6(_) => SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, addr.port())),
        }
    }

    #[test]
    fn port_table_is_a_permutation_of_1_to_65535() {
        let table = PortTable::new(42);
        assert_eq!(table.len(), u16::MAX as usize);
        assert_ne!(table.port_at(0), 0);
        let mut sorted: Vec<u16> = (0..table.len()).map(|i| table.port_at(i)).collect();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), u16::MAX as usize);
        assert_eq!(sorted[0], 1);
        assert_eq!(sorted[sorted.len() - 1], u16::MAX);
    }

    #[test]
    fn different_seeds_give_different_tables() {
        let a = PortTable::new(1);
        let b = PortTable::new(2);
        let same = (0..64).filter(|i| a.port_at(*i) == b.port_at(*i)).count();
        assert!(same < 4, "两张表前 64 个端口撞了 {same} 个");
    }

    #[test]
    fn port_at_wraps_around() {
        let table = PortTable::new(7);
        assert_eq!(table.port_at(table.len()), table.port_at(0));
    }

    /// 邻域端口必须排在最前面：前 `1 + 2*radius` 个就是「基准本身 + ±step」，
    /// 且全部落在 [基准-radius, 基准+radius] 内、彼此不重复。
    #[test]
    fn seeded_near_puts_the_bases_neighbourhood_first() {
        const RADIUS: u16 = 8;
        let base = 40_000u16;
        let table = PortTable::seeded_near(11, &[base], RADIUS);
        let head: Vec<u16> = (0..1 + 2 * RADIUS as usize)
            .map(|i| table.port_at(i))
            .collect();
        assert_eq!(head[0], base, "对端公布的端口本身最该先试");
        // 正负交替，同一步长先试大的一侧（递增分配更常见）。
        assert_eq!(&head[1..5], &[40_001, 39_999, 40_002, 39_998]);
        let mut sorted = head.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), head.len(), "邻域内不能出现重复端口: {head:?}");
        assert!(
            head.iter()
                .all(|p| (*p as i32 - base as i32).unsigned_abs() as u16 <= RADIUS),
            "前 {} 个端口必须都在 ±{RADIUS} 内: {head:?}",
            head.len()
        );
        // 邻域之后必须回到完整表：仍是 1..=65535 的一个排列，端口 0 永不出现。
        assert_eq!(table.len(), u16::MAX as usize);
        let mut all: Vec<u16> = (0..table.len()).map(|i| table.port_at(i)).collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), u16::MAX as usize);
        assert_eq!(all[0], 1);
        assert_eq!(*all.last().unwrap(), u16::MAX);
    }

    /// 多个基准 + 相邻基准的重叠邻域：去重后仍然是一次全排列，且邻域里的端口都靠前。
    #[test]
    fn seeded_near_dedups_overlapping_neighbourhoods() {
        let bases = [5_000u16, 5_001u16];
        let table = PortTable::seeded_near(3, &bases, 4);
        let head: Vec<u16> = (0..table.len().min(9)).map(|i| table.port_at(i)).collect();
        assert_eq!(&head[..2], &bases, "两个公布端口都在最前面");
        let mut sorted = head.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), head.len(), "重叠邻域必须去重: {head:?}");
        assert!(
            head.iter().all(|p| (4_996..=5_005).contains(&(*p as u32))),
            "邻域前 9 个必须都在 ±4 内: {head:?}"
        );
        // 贴近下界的基准：check 减只能到 1，端口 0 永远不进表。
        let low = PortTable::seeded_near(5, &[2], 6);
        let low_head: Vec<u16> = (0..low.len().min(7)).map(|i| low.port_at(i)).collect();
        assert_eq!(low_head[0], 2);
        assert!(!low_head.contains(&0), "端口 0 永远不进表: {low_head:?}");
    }

    /// 单会话总包数上限是硬的：超了就停，「尽量多覆盖」不能越过它。
    #[test]
    fn send_limiter_stops_at_the_packet_budget() {
        let mut limiter = SendLimiter::new(100, 10_000);
        assert_eq!(limiter.left(), 100);
        assert!(!limiter.exhausted());
        limiter.charge(60);
        assert_eq!(limiter.sent(), 60);
        assert_eq!(limiter.left(), 40);
        assert!(!limiter.exhausted());
        limiter.charge(40);
        assert!(limiter.exhausted());
        assert_eq!(limiter.left(), 0);
        // 超额记账不能把 left 折回非零（saturating）。
        limiter.charge(5);
        assert_eq!(limiter.left(), 0);
    }

    /// 撒包必须只从 `from` 那一路发、每组合 1 份：对端 NAT 只放行它打过的那个映射。
    #[test]
    fn port_sweep_sends_one_packet_through_the_chosen_socket() {
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let sockets = SocketSet::new(3, AddrFamily::V4).unwrap();
        // 半径 0 的表 = 只有对端公布的端口本身，保证一轮必中。
        let table = PortTable::seeded_near(3, &[port], 0);
        assert_eq!(table.port_at(0), port);
        let nonce = *b"SWEEP001";
        let targets = [IpAddr::from([127, 0, 0, 1])];
        let mut limiter = SendLimiter::new(16, 2_000);
        let sweep = PortSweep::new(&sockets, &table, &targets, &nonce, 1);
        let (next, sent) = sweep.run(0, 1, &mut limiter);
        assert_eq!(sent, 1, "一个组合只发一份");
        assert_eq!(next, 1, "下标必须推进");
        assert_eq!(limiter.sent(), 1, "发包量要记进会话预算");
        let mut buf = [0u8; 64];
        let (len, from) = listener.recv_from(&mut buf).unwrap();
        assert!(is_punch_packet(&buf[..len], &nonce));
        assert_eq!(
            from.port(),
            sockets.local_addrs()[1].port(),
            "必须从 sweep_socket 那一路发出，而不是 42 路齐发"
        );
    }

    /// 预算见底时按组合数停手：2 个目标 × 最多 10 个组合，但预算只剩 3 包。
    #[test]
    fn port_sweep_honours_the_packet_budget_mid_round() {
        let sockets = SocketSet::new(1, AddrFamily::V4).unwrap();
        let table = PortTable::new(1);
        let targets = [IpAddr::from([127, 0, 0, 1]), IpAddr::from([127, 0, 0, 1])];
        let nonce = *b"SWEEP002";
        let mut limiter = SendLimiter::new(3, 100_000);
        let sweep = PortSweep::new(&sockets, &table, &targets, &nonce, 0);
        let (next, sent) = sweep.run(0, 10, &mut limiter);
        assert_eq!(sent, 3, "预算 3 包就该停在 3 包（不按组合数凑满）");
        // 3 包 = 第 0 个端口的 2 个组合 + 第 1 个端口的第 1 个组合；下标停在第 1 个端口上，
        // 下一轮重发它即可，免得把半个端口当整块跳过。
        assert_eq!(next, 1, "预算在端口中间用尽时下标停在那个端口");
        assert!(limiter.exhausted());
    }

    #[test]
    fn poll_hit_finds_the_packet_and_socket() {
        let sockets = SocketSet::new(3, AddrFamily::V4).unwrap();
        let nonce = *b"12345678";
        // 绑的是 0.0.0.0，回环可达写法见 loopback_of（Windows 不接受发给 0.0.0.0）。
        let target = loopback_of(sockets.local_addrs()[1]);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(&punch_packet(&nonce), target).unwrap();
        let hit = sockets.poll_hit(&nonce, Duration::from_millis(500));
        let (index, from) = hit.expect("应当命中");
        assert_eq!(index, 1);
        assert_eq!(from, sender.local_addr().unwrap());
    }

    #[test]
    fn poll_hit_ignores_foreign_packets() {
        let sockets = SocketSet::new(1, AddrFamily::V4).unwrap();
        let target = loopback_of(sockets.local_addrs()[0]);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(b"not-a-punch-packet", target).unwrap();
        let nonce = *b"zzzzzzzz";
        assert!(sockets
            .poll_hit(&nonce, Duration::from_millis(150))
            .is_none());
    }

    /// 对端用自己的 nonce 发来的包也必须算命中：两端 nonce 不同是常态（房间名不同、
    /// 或同一房间的不同会话），只认自己的 nonce 会让真实的打洞成功被判成失败。
    #[test]
    fn poll_hit_from_accepts_a_packet_with_the_peers_own_nonce() {
        let sockets = SocketSet::new(2, AddrFamily::V4).unwrap();
        let target = loopback_of(sockets.local_addrs()[1]);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let sender_addr = sender.local_addr().unwrap();
        // 对端 nonce 与本端 nonce 完全不同。
        sender.send_to(&punch_packet(b"PEERNONC"), target).unwrap();
        // 严格同 nonce 的老判定必须判不中（证明两套判定真的不同）。
        assert!(
            !is_punch_packet(&punch_packet(b"PEERNONC"), b"MINE1234"),
            "nonce 不同时老的严格判定不该命中"
        );
        let hit = sockets.poll_hit_from(&[sender_addr.ip()], Duration::from_millis(500));
        let (index, from, source) = hit.expect("对端 nonce 的包应当命中");
        assert_eq!(index, 1, "必须报出收到包的那一路 socket");
        assert_eq!(from, sender_addr);
        assert_eq!(source, sender_addr.ip(), "要能核对是哪个对端发来的");
    }

    /// 生产路径用严格版 poll_peer_hit：同一出口 IP 下还有别的会话时只按 IP 判定会假命中，
    /// 而同一会话两端 nonce 天然相同，多校验一次不会漏掉合法对端。
    #[test]
    fn poll_peer_hit_still_rejects_a_foreign_nonce_from_a_known_peer() {
        let sockets = SocketSet::new(1, AddrFamily::V4).unwrap();
        let target = loopback_of(sockets.local_addrs()[0]);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_ip = sender.local_addr().unwrap().ip();
        // 同一 IP、不同 nonce（= 同一出口 IP 下另一条会话）。
        sender.send_to(&punch_packet(b"OTHERSES"), target).unwrap();
        assert!(
            sockets
                .poll_peer_hit(&[peer_ip], b"MYNONCE1", Duration::from_millis(200))
                .is_none(),
            "同一 IP 但 nonce 不同（别的会话）不该算命中"
        );
        // 同一 IP、同一 nonce 才算命中。
        sender.send_to(&punch_packet(b"MYNONCE1"), target).unwrap();
        let hit = sockets.poll_peer_hit(&[peer_ip], b"MYNONCE1", Duration::from_millis(500));
        assert!(hit.is_some(), "同一会话的包必须命中");
    }

    /// 陌生 IP 的 magic 包不算命中：否则同房间的另一台设备、或本机另一条会话
    /// 都能触发假命中（真机现场：punch_sym_hit 打到了自己热点下的 10.95.x.x）。
    #[test]
    fn poll_hit_from_ignores_magic_packets_from_unknown_peers() {
        let sockets = SocketSet::new(1, AddrFamily::V4).unwrap();
        let target = loopback_of(sockets.local_addrs()[0]);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender.send_to(&punch_packet(b"STRANGER"), target).unwrap();
        let peers = [IpAddr::from([192, 0, 2, 7])];
        assert!(
            sockets
                .poll_hit_from(&peers, Duration::from_millis(200))
                .is_none(),
            "来源不在对端地址里的包不该算命中"
        );
        // 非打洞包在任何情况下都不算命中。
        let sender2 = UdpSocket::bind("127.0.0.1:0").unwrap();
        sender2.send_to(b"hello", target).unwrap();
        assert!(sockets
            .poll_hit_from(&[], Duration::from_millis(150))
            .is_none());
    }

    /// 命中后要能从「收到包的那一路 socket」回包（换一路回，对端的映射不放行）。
    #[test]
    fn send_from_replies_through_the_hit_socket() {
        let sockets = SocketSet::new(2, AddrFamily::V4).unwrap();
        let listener = UdpSocket::bind("127.0.0.1:0").unwrap();
        listener
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        let peer = listener.local_addr().unwrap();
        assert!(sockets.send_from(0, &punch_packet(b"REPLY001"), peer));
        let mut buf = [0u8; 64];
        let (len, from) = listener.recv_from(&mut buf).unwrap();
        assert!(has_punch_magic(&buf[..len]));
        assert_eq!(
            from.port(),
            sockets.local_addrs()[0].port(),
            "必须从命中的那一路发出"
        );
        assert!(
            !sockets.send_from(9, &punch_packet(b"REPLY001"), peer),
            "越界序号不该发包"
        );
    }

    /// 收发计数必须把「收到但被挡掉」的包分开记，打洞失败时靠它定位。
    /// 断言只要每类各自涨过即可：真正要锁死的不变量是每个收到的包被归进且只归进一类。
    #[test]
    fn packet_stats_separate_each_rejection_reason() {
        let sockets = SocketSet::new(2, AddrFamily::V4).unwrap();
        let target = loopback_of(sockets.local_addrs()[0]);
        let sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let peer_ip = sender.local_addr().unwrap().ip();
        let nonce = *b"STATNONC";

        fn assert_classified(stats: &PacketStats) {
            assert_eq!(
                stats.received,
                stats.magic_miss + stats.nonce_miss + stats.source_miss + stats.hits,
                "每个收到的包都必须被归进恰好一类: {stats:?}"
            );
            assert_eq!(
                stats.per_socket.iter().sum::<u64>(),
                stats.received,
                "逐 socket 计数之和必须等于收包总数: {stats:?}"
            );
        }

        // 1) 非打洞包：进 magic_miss。
        sender.send_to(b"not-a-punch-packet", target).unwrap();
        assert!(sockets
            .poll_peer_hit(&[peer_ip], &nonce, Duration::from_millis(200))
            .is_none());
        let step1 = sockets.take_stats();
        assert_classified(&step1);
        assert!(step1.magic_miss >= 1, "非打洞包必须记 magic: {step1:?}");
        assert_eq!(step1.hits, 0, "非打洞包绝不能算命中");

        // 2) magic 对、nonce 不对：进 nonce_miss。
        sender.send_to(&punch_packet(b"OTHERSSS"), target).unwrap();
        assert!(sockets
            .poll_peer_hit(&[peer_ip], &nonce, Duration::from_millis(200))
            .is_none());
        let step2 = sockets.take_stats();
        assert_classified(&step2);
        assert!(step2.nonce_miss >= 1, "nonce 不符必须记 nonce: {step2:?}");
        assert_eq!(step2.hits, 0);

        // 3) magic/nonce 都对、来源 IP 不在对端表：进 source_miss。
        sender.send_to(&punch_packet(&nonce), target).unwrap();
        assert!(sockets
            .poll_peer_hit(
                &[IpAddr::from([192, 0, 2, 9])],
                &nonce,
                Duration::from_millis(200)
            )
            .is_none());
        let step3 = sockets.take_stats();
        assert_classified(&step3);
        assert!(step3.source_miss >= 1, "来源不符必须记 source: {step3:?}");
        assert_eq!(step3.hits, 0);

        // 4) 四类都对：命中，且 take_stats 会清零。
        sender.send_to(&punch_packet(&nonce), target).unwrap();
        let (index, _from, _source) = sockets
            .poll_peer_hit(&[peer_ip], &nonce, Duration::from_millis(500))
            .expect("四类判据全对时必须命中");
        let hit = sockets.stats();
        assert_eq!(hit.hits, 1, "命中只该记一次: {hit:?}");
        assert_eq!(hit.per_socket[index], 1, "命中要记在收到包的那一路");
        assert!(sockets.take_stats().received >= 1);
        assert_eq!(sockets.stats().received, 0, "take_stats 必须清零");
    }

    #[test]
    fn round_packets_follow_the_upstream_formula() {
        // 前两轮落在 600..800，第 4 轮按 max_k2*2/4 收敛但不少于 180。
        for round in 1..=2 {
            let n = hard_sym_round_packets(round, 9);
            assert!(
                (RANDOM_PACKETS_K2_MIN..RANDOM_PACKETS_K2_MAX).contains(&n),
                "round {round}: {n}"
            );
        }
        for round in 3..=40 {
            let n = hard_sym_round_packets(round, 9);
            assert!(n >= PREDICT_PACKETS_K1, "round {round}: {n}");
            assert!(n <= RANDOM_PACKETS_K2_MAX, "round {round}: {n}");
        }
    }

    #[test]
    fn backoff_lasts_then_sticks() {
        let mut back_off = BackOff::sym();
        let delays: Vec<u64> = (0..10)
            .map(|_| back_off.next_delay().as_millis() as u64)
            .collect();
        assert_eq!(
            delays,
            vec![1000, 1000, 2000, 4000, 4000, 8000, 8000, 16000, 64000, 64000]
        );
    }

    #[test]
    fn split_mix_is_deterministic_and_varies() {
        let mut a = SplitMix64::new(5);
        let mut b = SplitMix64::new(5);
        assert_eq!(a.next_u64(), b.next_u64());
        let xs: Vec<u32> = (0..16).map(|_| a.gen_range(600, 800)).collect();
        assert!(xs.iter().all(|x| (600..800).contains(x)));
        assert!(xs.windows(2).any(|w| w[0] != w[1]));
    }
}
