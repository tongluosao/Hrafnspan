// SPDX-License-Identifier: AGPL-3.0-or-later
// Extracted from Hrafnspan hrafnspan-relay; original licensing retained.
//! Admission, room pairing and opaque forwarding. Punch-role channels only
//! carry candidate messages; all actual probing/sweeping runs in the clients.
use crate::bandwidth::ForwardBudget;
use crate::protocol::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex, OwnedSemaphorePermit, Semaphore};
fn redact_peer(peer: std::net::SocketAddr) -> String {
    match peer.ip() {
        std::net::IpAddr::V4(ip) if ip.is_loopback() => peer.to_string(),
        std::net::IpAddr::V4(ip) => {
            let p = ip.octets();
            format!("{}.{}.x.x:{}", p[0], p[1], peer.port())
        }
        std::net::IpAddr::V6(ip) => {
            let p = ip.segments();
            format!("{:x}:{:x}::x:{}", p[0], p[1], peer.port())
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct RelayLimits {
    pub max_connections: usize,
    pub max_connections_per_ip: usize,
    /// Aggregate encrypted payload, both directions; zero means unlimited.
    pub max_kbps: u32,
    /// Aggregate per paired tunnel, both directions; zero means unlimited.
    pub max_kbps_per_session: u32,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            max_connections: 2048,
            max_connections_per_ip: 128,
            max_kbps: 0,
            max_kbps_per_session: 0,
        }
    }
}

struct Quota {
    total: Arc<Semaphore>,
    by_ip: std::sync::Mutex<HashMap<std::net::IpAddr, usize>>,
    per_ip: usize,
}

struct Admission {
    _total: OwnedSemaphorePermit,
    quota: Arc<Quota>,
    ip: std::net::IpAddr,
}

impl Quota {
    fn admit(self: &Arc<Self>, ip: std::net::IpAddr) -> Option<Admission> {
        let permit = Arc::clone(&self.total).try_acquire_owned().ok()?;
        let mut counts = self.by_ip.lock().unwrap_or_else(|e| e.into_inner());
        let count = counts.entry(ip).or_default();
        if *count >= self.per_ip {
            return None;
        }
        *count += 1;
        Some(Admission {
            _total: permit,
            quota: Arc::clone(self),
            ip,
        })
    }
}

impl Drop for Admission {
    fn drop(&mut self) {
        let mut counts = self.quota.by_ip.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = counts.get_mut(&self.ip) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

type MatchedPeer = (TcpStream, Vec<u8>, Admission);

/// 客户端 hello 里携带的 token 证明（v2）。
struct HelloAuth {
    ts: i64,
    nonce: [u8; RELAY_AUTH_NONCE_LEN],
    tag: [u8; RELAY_AUTH_TAG_LEN],
}

/// 读 hello（中继侧）。返回角色、房间名、hello 后已预读的字节，以及可选的 token 证明。
async fn read_hello(
    stream: &mut TcpStream,
) -> Result<(Role, String, Vec<u8>, Option<HelloAuth>), RelayError> {
    let mut head = [0u8; 7];
    stream.read_exact(&mut head).await?;
    if head[0..4] != RELAY_MAGIC {
        return Err(RelayError::BadMagic);
    }
    let version = head[4];
    if version != RELAY_VERSION && version != RELAY_AUTH_VERSION {
        return Err(RelayError::BadVersion(version));
    }
    let role = Role::from_u8(head[5])?;
    let len = head[6] as usize;
    if len > MAX_ROOM_LEN {
        return Err(RelayError::BadRoom(format!("房间名过长: {len}")));
    }
    let mut room = vec![0u8; len];
    stream.read_exact(&mut room).await?;
    let room =
        String::from_utf8(room).map_err(|_| RelayError::BadRoom("房间名不是 UTF-8".into()))?;
    validate_room(&room)?;
    let proof = if version == RELAY_AUTH_VERSION {
        let mut fixed = [0u8; 8 + RELAY_AUTH_NONCE_LEN + RELAY_AUTH_TAG_LEN];
        stream.read_exact(&mut fixed).await?;
        let ts = i64::from_be_bytes(fixed[0..8].try_into().expect("8 字节时间戳"));
        let mut nonce = [0u8; RELAY_AUTH_NONCE_LEN];
        nonce.copy_from_slice(&fixed[8..8 + RELAY_AUTH_NONCE_LEN]);
        let mut tag = [0u8; RELAY_AUTH_TAG_LEN];
        tag.copy_from_slice(&fixed[8 + RELAY_AUTH_NONCE_LEN..]);
        Some(HelloAuth { ts, nonce, tag })
    } else {
        None
    };
    // 同一次读里可能已带回紧跟 hello 的字节：中继配对前谁也不读，不收下来配对后 splice 会把首包连同半关闭一起丢掉。
    let mut rest = Vec::new();
    match stream.try_read_buf(&mut rest) {
        // 此刻还没有额外字节：正常，业务首包会在配对之后到达。
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
        result => {
            result?;
        }
    }
    Ok((role, room, rest, proof))
}

/// 等待配对的一侧：id 只用于超时清理，只删自己那一份，否则会把重连后的新连接静默踢掉。
struct Pending {
    id: u64,
    role: Role,
    tx: oneshot::Sender<MatchedPeer>,
}

/// 给每次等待分配一个递增编号。
static NEXT_PENDING: AtomicU64 = AtomicU64::new(1);

type Rooms = Arc<Mutex<HashMap<String, Pending>>>;

/// 中继服务。
pub struct Relay {
    rooms: Rooms,
    punch_rooms: PunchRooms,
    quota: Arc<Quota>,
    bandwidth: ForwardBudget,
    /// 配置后只接受携带有效 token 证明的 v2 hello；None 时保持旧行为。
    auth_token: Option<Arc<[u8]>>,
    /// 已用过的 token nonce，用于在时间窗口内拒绝重放。
    auth_seen: Arc<std::sync::Mutex<HashMap<[u8; RELAY_AUTH_NONCE_LEN], std::time::Instant>>>,
}

impl Default for Relay {
    fn default() -> Self {
        Self::new()
    }
}

impl Relay {
    pub fn new() -> Self {
        Self::with_limits(RelayLimits::default())
    }

    pub fn with_limits(limits: RelayLimits) -> Self {
        Self {
            rooms: Arc::new(Mutex::new(HashMap::new())),
            punch_rooms: Arc::new(Mutex::new(HashMap::new())),
            quota: Arc::new(Quota {
                total: Arc::new(Semaphore::new(limits.max_connections.clamp(1, 1_000_000))),
                by_ip: std::sync::Mutex::new(HashMap::new()),
                per_ip: limits.max_connections_per_ip.max(1),
            }),
            bandwidth: ForwardBudget::new(limits.max_kbps, limits.max_kbps_per_session),
            auth_token: None,
            auth_seen: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// 要求所有客户端在 hello 里携带 token 证明（v2）；None 时接受 v1 无鉴权 hello。
    pub fn with_token(mut self, token: impl Into<Vec<u8>>) -> Self {
        let token = token.into();
        if token.is_empty() {
            self.auth_token = None;
        } else {
            self.auth_token = Some(Arc::from(token));
        }
        self
    }

    /// 是否要求 token。日志与调用方用它决定提示文案，不暴露 token 本身。
    pub fn requires_auth(&self) -> bool {
        self.auth_token.is_some()
    }

    /// 绑定并开始服务。返回后由调用方 await（永不返回）。
    pub async fn serve(self, listen: &str) -> Result<(), RelayError> {
        let listener = TcpListener::bind(listen).await?;
        let local = listener.local_addr()?;
        tracing::info!(event = "relay_listen", addr = %local, "中继已开始监听");
        self.serve_on(listener).await
    }

    /// 在已有 listener 上服务。测试里先 bind(0) 拿到随机端口再调它。
    pub async fn serve_on(self, listener: TcpListener) -> Result<(), RelayError> {
        loop {
            let (stream, peer) = listener.accept().await?;
            let Some(admission) = self.quota.admit(peer.ip()) else {
                // Reject before spawning or reading hello. Slow handshakes and
                // already-paired tunnels both consume the same bounded quota.
                drop(stream);
                continue;
            };
            let rooms = Arc::clone(&self.rooms);
            let punch_rooms = Arc::clone(&self.punch_rooms);
            let bandwidth = self.bandwidth.clone();
            let auth_token = self.auth_token.clone();
            let auth_seen = Arc::clone(&self.auth_seen);
            tokio::spawn(async move {
                if let Err(e) = handle_conn(
                    stream,
                    peer,
                    rooms,
                    punch_rooms,
                    admission,
                    bandwidth,
                    auth_token,
                    auth_seen,
                )
                .await
                {
                    tracing::debug!(peer = %redact_peer(peer), error = %e, "中继连接结束");
                }
            });
        }
    }
}

/// 打洞握手的一个等待位：同 (房间, 角色) 下可能排着多条（半开 TCP 里中继看不到 FIN），配对取最新那条。
struct PunchPending {
    /// 与 Pending::id 同一套编号，只用于「只清理自己这一条」。
    id: u64,
    tx: oneshot::Sender<MatchedPeer>,
}

/// 打洞握手专用的房间表：键是「房间名 + 角色」，不并进 rooms（否则同房间的连接会被判成同角色重复）。
type PunchRooms = Arc<Mutex<HashMap<(String, Role), Vec<PunchPending>>>>;

/// 打洞握手的配对等待上限（5 s）：打洞单次预算就是几秒，5 s 内没配上就重来一次，比干等更快。
const PUNCH_PAIR_TIMEOUT: Duration = Duration::from_secs(5);

/// 等待配对期间最多先收多少字节：为了边等边读、对端一关立刻发现；64 KiB 纯属防御。
const MAX_PUNCH_HEAD: usize = 64 * 1024;

/// 只清理自己这一条等待位；房间里若还有别的新连接，一条都不能动。
async fn remove_punch_pending(punch_rooms: &PunchRooms, key: &(String, Role), id: u64) {
    let mut rooms = punch_rooms.lock().await;
    if let Some(list) = rooms.get_mut(key) {
        list.retain(|pending| pending.id != id);
        if list.is_empty() {
            rooms.remove(key);
        }
    }
}

/// 处理一条打洞握手连接：与同房间的另一条配对，然后双向搬字节。
/// 两端各在自己的连接上写候选、读对端候选，全双工 TCP 允许这样；配对前收到的字节由 splice 一并交给对端。
async fn handle_punch_conn(
    mut stream: TcpStream,
    role: Role,
    room: String,
    head: Vec<u8>,
    punch_rooms: PunchRooms,
    mut admission: Admission,
    bandwidth: ForwardBudget,
) -> Result<(), RelayError> {
    let key = (room.clone(), role);
    let id = NEXT_PENDING.fetch_add(1, Ordering::Relaxed);
    let mut head = head;

    // 取最新 / 自己排队必须在**同一次** map 加锁里完成，中间不能有 await：
    // 分成「看一眼没人」再「排队」两步时，两端同时进来会双双排队、双双超时。
    // 取最新而不是先到先配：两端同时重连时，先到先配会把新连接配给旧连接。
    let mut queued_rx: Option<oneshot::Receiver<MatchedPeer>> = None;
    let mut requeue_tx: Option<oneshot::Sender<MatchedPeer>> = None;
    let (newest, evicted) = {
        let mut rooms = punch_rooms.lock().await;
        if !rooms.contains_key(&key) && rooms.len() >= MAX_ROOMS {
            return Err(RelayError::RoomUnavailable);
        }
        let mut had_waiter = false;
        let (newest, evicted) = {
            let list = rooms.entry(key.clone()).or_default();
            // 等方任务已经退出了（超时清理过、或任务被丢弃）的条目先扔掉。
            list.retain(|pending| !pending.tx.is_closed());
            let newest = list.pop();
            let evicted = list.len();
            list.clear();
            match &newest {
                Some(_) => had_waiter = true,
                None => {
                    // 没人在等：把这条连接的等待位就地排进去，与上面的判断同一次加锁。
                    let (tx, rx) = oneshot::channel();
                    queued_rx = Some(rx);
                    list.push(PunchPending { id, tx });
                }
            }
            (newest, evicted)
        };
        // 配对成功 / 驱逐完，桶就空了：顺手收掉。房间名一条会话一个，长跑的中继
        // 不该攒下成千上万个空 Vec。
        if had_waiter {
            rooms.remove(&key);
        }
        (newest, evicted)
    };
    if evicted > 0 {
        tracing::info!(
            event = "punch_evict_stale",
            %room,
            ?role,
            evicted,
            "打洞房间里还排着更旧的等待连接，已作废（优先与最新的一条配对）"
        );
    }
    if let Some(PunchPending { tx, .. }) = newest {
        match tx.send((stream, std::mem::take(&mut head), admission)) {
            Ok(()) => return Ok(()),
            // 对方任务刚好退出：把连接还回来，自己重新排队，别把这次握手直接丢掉。
            Err((back, back_head, back_admission)) => {
                stream = back;
                head = back_head;
                admission = back_admission;
                let (tx, rx) = oneshot::channel();
                queued_rx = Some(rx);
                requeue_tx = Some(tx);
            }
        }
    }
    if let Some(tx) = requeue_tx {
        punch_rooms
            .lock()
            .await
            .entry(key.clone())
            .or_default()
            .push(PunchPending { id, tx });
    }
    let _admission = admission;
    let mut rx = queued_rx.expect("要么已排队，要么退回重排");
    tracing::info!(
        event = "punch_wait",
        %room,
        ?role,
        id,
        timeout_ms = PUNCH_PAIR_TIMEOUT.as_millis() as u64,
        "打洞握手已排队，等待对端配对"
    );
    // 等待期间的结局。分成枚举而不是直接在 select 分支里 splice：分支里的 future
    // 借了 stream，分支体再借一次会和它打架。
    enum Waited {
        Paired(TcpStream, Vec<u8>, Admission),
        Timeout,
        PeerGone,
    }
    let deadline = tokio::time::Instant::now() + PUNCH_PAIR_TIMEOUT;
    let mut buf = [0u8; 4096];
    // 收够 MAX_PUNCH_HEAD 之后不再读，但仍要继续等配对。
    let mut reading = true;
    let waited = loop {
        tokio::select! {
            result = &mut rx => {
                break match result {
                    Ok((other, other_head, other_admission)) => Waited::Paired(other, other_head, other_admission),
                    // 等待位被清理/被驱逐：没有对端了。
                    Err(_) => Waited::Timeout,
                };
            }
            // 边等边读：对端关连接就立刻退出等待位，别拿半开 socket 去配对。
            read = stream.read(&mut buf), if reading => {
                match read {
                    Ok(0) => break Waited::PeerGone,
                    Ok(n) => {
                        if head.len() + n > MAX_PUNCH_HEAD {
                            // 缓冲满了：只保留已收到的部分，继续等配对，不再读。
                            reading = false;
                        } else {
                            head.extend_from_slice(&buf[..n]);
                        }
                    }
                    Err(e) => {
                        tracing::debug!(
                            event = "punch_peer_gone",
                            %room,
                            ?role,
                            error = %e,
                            "等待配对期间读失败，连接已不可用"
                        );
                        break Waited::PeerGone;
                    }
                }
            }
            _ = tokio::time::sleep_until(deadline) => break Waited::Timeout,
        }
    };

    match waited {
        Waited::Paired(mut other, mut other_head, _other_admission) => {
            tracing::info!(
                event = "punch_pair",
                %room,
                ?role,
                id,
                head = head.len(),
                peer_head = other_head.len(),
                "打洞握手配对成功，开始双向搬字节"
            );
            splice_both_ways(
                &mut stream,
                &mut head,
                &mut other,
                &mut other_head,
                &bandwidth,
            )
            .await;
            Ok(())
        }
        Waited::PeerGone => {
            remove_punch_pending(&punch_rooms, &key, id).await;
            Err(RelayError::PairTimeout)
        }
        Waited::Timeout => {
            remove_punch_pending(&punch_rooms, &key, id).await;
            Err(RelayError::PairTimeout)
        }
    }
}

/// 两条连接对着搬字节，配对前已读进缓冲的字节先写过去：否则半关闭的 EOF 会让对端以为对方什么都没说，候选丢失。
#[allow(clippy::too_many_arguments)]
async fn splice_both_ways(
    a: &mut TcpStream,
    a_head: &mut [u8],
    b: &mut TcpStream,
    b_head: &mut [u8],
    bandwidth: &ForwardBudget,
) {
    let _ = bandwidth.splice(a, a_head, b, b_head).await;
}

#[allow(clippy::too_many_arguments)]
async fn handle_conn(
    stream: TcpStream,
    peer: std::net::SocketAddr,
    rooms: Rooms,
    punch_rooms: PunchRooms,
    admission: Admission,
    bandwidth: ForwardBudget,
    auth_token: Option<Arc<[u8]>>,
    auth_seen: Arc<std::sync::Mutex<HashMap<[u8; RELAY_AUTH_NONCE_LEN], std::time::Instant>>>,
) -> Result<(), RelayError> {
    let _ = stream.set_nodelay(true);
    let mut stream = stream;
    // hello 必须很快到达；同一次读里可能已带回紧跟 hello 的字节，不收下来配对后 splice 会把候选连同半关闭一起丢掉。
    let hello = tokio::time::timeout(Duration::from_secs(5), read_hello(&mut stream)).await;
    let (role, room, head, proof) = match hello {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            return Err(RelayError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "等待 hello 超时",
            )))
        }
    };
    if let Some(token) = auth_token.as_deref() {
        let Some(proof) = proof else {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %redact_peer(peer),
                reason = "missing",
                "中继拒绝了没有 token 证明的连接"
            );
            return Err(RelayError::AuthRequired);
        };
        let now = now_unix_secs();
        if now.abs_diff(proof.ts) > RELAY_AUTH_WINDOW.as_secs() {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %redact_peer(peer),
                reason = "stale",
                "中继拒绝了时间戳超出窗口的连接"
            );
            return Err(RelayError::AuthStale);
        }
        // 兼容两种 token：部署级静态 token，与服务端按「房间 + 时间桶」派生的会话 token
        // （同时试当前桶与上一桶，容忍时钟差与跨桶）。
        let mut accepted = {
            let expected = relay_auth_tag(token, role, &room, proof.ts, &proof.nonce);
            constant_time_eq(&expected, &proof.tag)
        };
        let bucket = proof.ts / RELAY_SESSION_TOKEN_WINDOW_SECS;
        for candidate_bucket in [bucket, bucket - 1] {
            let session_token = relay_session_token(token, &room, candidate_bucket);
            let expected = relay_auth_tag(
                session_token.as_bytes(),
                role,
                &room,
                proof.ts,
                &proof.nonce,
            );
            accepted |= constant_time_eq(&expected, &proof.tag);
        }
        // 常量时间比较：不能按字节提前返回，否则标签可被逐字节试探。
        if !accepted {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %redact_peer(peer),
                reason = "bad_token",
                "中继拒绝了 token 证明错误的连接"
            );
            return Err(RelayError::AuthFailed);
        }
        let mut seen = auth_seen.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, at| at.elapsed() < RELAY_AUTH_WINDOW * 2);
        if seen.contains_key(&proof.nonce) {
            tracing::warn!(
                event = "relay_auth_rejected",
                %room,
                ?role,
                peer = %redact_peer(peer),
                reason = "replay",
                "中继拒绝了重放的 token nonce"
            );
            return Err(RelayError::AuthReplay);
        }
        seen.insert(proof.nonce, std::time::Instant::now());
        tracing::debug!(
            event = "relay_auth_ok",
            %room,
            ?role,
            peer = %redact_peer(peer),
            "中继 token 证明通过"
        );
    }

    if role.is_punch() {
        // 打洞握手独立成对：同一房间可以同时有一对 Punch 和一对 Host/Client，
        // 两者互不相干（见 PUNCH_ROOMS）。
        return handle_punch_conn(stream, role, room, head, punch_rooms, admission, bandwidth)
            .await;
    }

    // 先看房间里是否已经有另一个角色在等。
    let mut guard = rooms.lock().await;
    if let Some(pending) = guard.remove(&room) {
        if pending.role == role {
            // 同角色重连：后到的一方接管等待位，先来的那条连接 drop 掉 tx 自行收尾。
            // 先来的连接常常是对端已死的半开 TCP，若拒绝后到者会占满 PAIR_TIMEOUT，用户表现为「一直连不上」。
            tracing::info!(
                event = "relay_takeover",
                %room,
                ?role,
                peer = %redact_peer(peer),
                "同角色重连，接管等待位"
            );
            drop(pending.tx);
        } else {
            if guard.len() >= MAX_ROOMS {
                return Err(RelayError::RoomUnavailable);
            }
            drop(guard);
            tracing::info!(
                event = "relay_pair",
                %room,
                role = ?role,
                peer = %redact_peer(peer),
                "配对成功，开始转发（由先到的一方搬字节）"
            );
            // 连配对前已经读到的字节一起交过去：那是 hello 之后紧跟着的业务首包，
            // 只交半条连接会让先到的一方看到"对端什么都没写就关了"。
            let mut head = head;
            pending
                .tx
                .send((stream, std::mem::take(&mut head), admission))
                .map_err(|_| RelayError::RoomUnavailable)?;
            // 这一半的连接交给"配对成功的那一方"去 splice 了，这里直接返回。
            return Ok(());
        }
    }

    if guard.len() >= MAX_ROOMS {
        return Err(RelayError::RoomUnavailable);
    }
    let (tx, rx) = oneshot::channel();
    let id = NEXT_PENDING.fetch_add(1, Ordering::Relaxed);
    guard.insert(room.clone(), Pending { id, role, tx });
    drop(guard);
    tracing::info!(
        event = "relay_wait",
        %room,
        role = ?role,
        peer = %redact_peer(peer),
        "等待对端配对"
    );

    let _admission = admission;
    match tokio::time::timeout(PAIR_TIMEOUT, rx).await {
        Ok(Ok((mut other, mut other_head, _other_admission))) => {
            // 两半都在这里了：配对前攒下的字节也算在这条通道里，一起搬，谁先关都结束。
            let mut head = head;
            splice_both_ways(
                &mut stream,
                &mut head,
                &mut other,
                &mut other_head,
                &bandwidth,
            )
            .await;
            Ok(())
        }
        Ok(Err(_)) => Ok(()),
        Err(_) => {
            // 只清理本次等待占的那一条：房间可能已被重连的新连接接手，
            // 无条件 remove 会把新连接变成刚进来就被关，触发对端重连风暴。
            expire_pending(&rooms, &room, id).await;
            Err(RelayError::PairTimeout)
        }
    }
}
/// 超时清理：仅当房间里仍是本次等待（id 相同）时才移除。
async fn expire_pending(rooms: &Rooms, room: &str, id: u64) {
    let mut guard = rooms.lock().await;
    if guard.get(room).is_some_and(|pending| pending.id == id) {
        guard.remove(room);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_room_matches_vector_and_is_a_valid_room() {
        let room = device_room(&[7u8; 32]);
        assert_eq!(room, "7ba50e2134ba6fb09ba7555163cdc663");
        assert_eq!(room.len(), 32);
        validate_room(&room).expect("派生房间必须满足中继字符集");
        assert_ne!(room, device_room(&[8u8; 32]));
    }

    /// 与 hrafnspan-server/test/relay-token.test.ts 共用同一组固定向量。
    /// 任一端改了 context/分隔符/桶宽，这个测试会先失败。
    #[test]
    fn session_token_matches_server_vector() {
        assert_eq!(
            derive_session_token("0123456789abcdef-session", "s-abc", 1_700_000_000),
            "110699233146d2e5fe8492c3eeba7c41cd2db347eb2f47b7bab9ab4186cf2424"
        );
        assert_eq!(
            derive_session_token("0123456789abcdef-session", "s-abc", 1_700_000_300),
            "0ef838e9a90a1660cabf35f113d049e4d268daedcf110a15ba2f461f72a39cff"
        );
        assert_ne!(
            derive_session_token("0123456789abcdef-session", "s-abc", 1_700_000_000),
            derive_session_token("0123456789abcdef-session", "s-other", 1_700_000_000)
        );
    }

    #[tokio::test]
    async fn expired_pairing_does_not_remove_newer_pending() {
        let rooms: Rooms = Arc::new(Mutex::new(HashMap::new()));
        let (tx, _rx) = oneshot::channel();
        rooms.lock().await.insert(
            "demo".to_string(),
            Pending {
                id: 2,
                role: Role::Host,
                tx,
            },
        );
        // 旧等待（id=1）到点：不能动 id=2 这一条。
        expire_pending(&rooms, "demo", 1).await;
        assert!(
            rooms.lock().await.contains_key("demo"),
            "旧超时不应删掉重连后的新等待"
        );
        // 真正的 owner 到点才清理。
        expire_pending(&rooms, "demo", 2).await;
        assert!(!rooms.lock().await.contains_key("demo"));
    }

    /// 打洞房间排着多条等待连接时，新来的必须配给**最新**那条，更旧的当场作废：
    /// 残留连接上永远不会有人写 Hello，配过去只会让两边各等一轮后一起超时。
    #[tokio::test]
    async fn punch_pairing_prefers_newest_and_evicts_older_waiters() {
        let relay = Relay::new();
        let punch_rooms = Arc::clone(&relay.punch_rooms);
        let admission = relay
            .quota
            .admit(std::net::Ipv4Addr::LOCALHOST.into())
            .unwrap();
        let room = "room-evict";
        let key = (room.to_string(), Role::Punch);
        let (tx_old, rx_old) = oneshot::channel();
        let (tx_new, rx_new) = oneshot::channel();
        {
            // 直接摆两个等待位：生产上它们来自对端上一轮残留的半开连接。
            let mut rooms = punch_rooms.lock().await;
            rooms.insert(
                key.clone(),
                vec![
                    PunchPending { id: 1, tx: tx_old },
                    PunchPending { id: 2, tx: tx_new },
                ],
            );
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dialer = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            // 保持连接开着，直到配对完成后才丢掉。
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(stream);
        });
        let (server, _) = listener.accept().await.unwrap();
        let handler = tokio::spawn(handle_punch_conn(
            server,
            Role::Punch,
            room.to_string(),
            Vec::new(),
            Arc::clone(&punch_rooms),
            admission,
            ForwardBudget::new(0, 0),
        ));

        let paired = tokio::time::timeout(Duration::from_secs(2), rx_new)
            .await
            .expect("最新等待位应当立刻拿到连接")
            .expect("最新等待位不能被作废");
        assert_eq!(paired.1.len(), 0, "配对时不该多出字节");
        // 更旧的那条被驱逐：它的 sender 已随列表清空被丢弃。
        assert!(
            tokio::time::timeout(Duration::from_secs(2), rx_old)
                .await
                .expect("旧的等待位应当立刻有结论")
                .is_err(),
            "更旧的等待连接必须被驱逐，而不是继续排队等 5 秒"
        );
        handler.await.unwrap().expect("配对成功后应当正常返回");
        dialer.await.unwrap();
        assert!(
            punch_rooms.lock().await.get(&key).is_none(),
            "配对完成后房间里不该留下等待位"
        );
    }

    #[test]
    fn relay_auth_tag_binds_role_room_timestamp_and_nonce() {
        let token = b"unit-test-relay-token";
        let nonce = [9u8; RELAY_AUTH_NONCE_LEN];
        let base = relay_auth_tag(token, Role::Host, "room-a", 1_700_000_000, &nonce);
        assert_eq!(
            base,
            relay_auth_tag(token, Role::Host, "room-a", 1_700_000_000, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(token, Role::Client, "room-a", 1_700_000_000, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(token, Role::Host, "room-b", 1_700_000_000, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(token, Role::Host, "room-a", 1_700_000_001, &nonce)
        );
        assert_ne!(
            base,
            relay_auth_tag(
                token,
                Role::Host,
                "room-a",
                1_700_000_000,
                &[8u8; RELAY_AUTH_NONCE_LEN]
            )
        );
        assert!(constant_time_eq(&base, &base));
        assert!(!constant_time_eq(&base, &[0u8; RELAY_AUTH_TAG_LEN]));
    }
}
