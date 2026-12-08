//! 连接路线编排：把「局域网发现 / 上次地址 / presence 上报 / 账号信令 / 连接码」排成一个有序计划。
//!
//! 给定各来源拿到的候选，产出**去重且顺序固定**的计划，并把「最终走了哪条」写进日志；拨号仍由调用方执行。

use crate::{Client, ClientConfig, ClientError, DecoderSlot};
use std::fmt;
use std::time::Duration;

/// 一条连接路线。顺序就是优先级，priority() 越小越先尝试。
///
/// **变体的声明顺序必须与 priority() 一致**：派生 Ord 用声明顺序，分叉后 sort() 与 finish() 会给出不同先后。
/// 顺序本身是契约，调用方只管 push，不要自己排序。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    /// 同网段发现（UDP 广播 / 扫描）。
    Lan,
    /// 上次成功连接过的地址（信任清单里记的 last_addr）。
    Cached,
    /// 无账号 presence 服务：配对时落地的身份换来的「对端此刻的地址」。
    ///
    /// 与 Account 只差一层登录态；排在 Cached 之后（缓存地址是本地事实，更新鲜）、Account 之前（失败面更小）。
    Presence,
    /// 账号模式：服务端信令换来的候选地址。
    Account,
    /// 连接码：对方刚生成、带指纹与有效期的兜底。
    LinkCode,
    /// 经部署者自建中继（服务端 /api/relay 下发）。
    Relay,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Lan => "lan",
            Route::Cached => "cached",
            Route::Presence => "presence",
            Route::Account => "account",
            Route::LinkCode => "linkcode",
            Route::Relay => "relay",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Route::Lan => 0,
            Route::Cached => 1,
            Route::Presence => 2,
            Route::Account => 3,
            Route::LinkCode => 4,
            Route::Relay => 5,
        }
    }
}

impl fmt::Display for Route {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 对外（外壳、日志、文档）的路线名。
///
/// 与 Route 分工不同：Route 决定先拨谁（内部排序键），RouteKind 是给用户看的「最终走了哪条路」。
/// 局域网与上次地址对外合并成 local；中继不是地址候选，只有调用方（看 ClientConfig）才知道，须显式指定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    /// 高级设置开启的公网打洞调试模式。
    Punch,
    /// 直连：局域网发现、用户给的地址、上次成功地址都算这条。
    Local,
    /// 无账号 presence 服务换来的对端地址（配对后免连接码）。
    Presence,
    /// 连接码（带指纹与有效期的兜底）。
    LinkCode,
    /// 账号信令换来的候选地址。
    Account,
    /// 经部署者自建中继。
    Relay,
    /// 中继 + TURN 打洞（媒体仍走中继）。v1 只保留名字。
    RelayTurn,
}

impl RouteKind {
    /// 写进 IPC 状态行与日志的字面量。一旦发布就不再改：外壳按它分支。
    pub fn as_str(self) -> &'static str {
        match self {
            RouteKind::Punch => "punch",
            RouteKind::Local => "local",
            RouteKind::Presence => "presence",
            RouteKind::LinkCode => "linkcode",
            RouteKind::Account => "account",
            RouteKind::Relay => "relay",
            RouteKind::RelayTurn => "relay-turn",
        }
    }
}

impl From<Route> for RouteKind {
    fn from(route: Route) -> Self {
        match route {
            Route::Lan | Route::Cached => RouteKind::Local,
            Route::Presence => RouteKind::Presence,
            Route::Account => RouteKind::Account,
            Route::LinkCode => RouteKind::LinkCode,
            Route::Relay => RouteKind::Relay,
        }
    }
}

impl fmt::Display for RouteKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 只认已发布的字面量，大小写与拼写都不放宽：这些字符串是 IPC 契约，宽松解析只会把拼错藏到线上。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownRouteName(String);

impl fmt::Display for UnknownRouteName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "未知的路线名：{}", self.0)
    }
}

impl std::error::Error for UnknownRouteName {}

impl std::str::FromStr for Route {
    type Err = UnknownRouteName;

    /// 与 [Route::as_str] 严格互逆：round-trip 由单测守着。
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "lan" => Ok(Route::Lan),
            "cached" => Ok(Route::Cached),
            "presence" => Ok(Route::Presence),
            "account" => Ok(Route::Account),
            "linkcode" => Ok(Route::LinkCode),
            "relay" => Ok(Route::Relay),
            other => Err(UnknownRouteName(other.to_string())),
        }
    }
}

impl std::str::FromStr for RouteKind {
    type Err = UnknownRouteName;

    /// 与 [RouteKind::as_str] 严格互逆；注意这里没有 lan / cached，
    /// 两者在对外口径里合并成 local（见上面的类型注释）。
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match text {
            "punch" => Ok(RouteKind::Punch),
            "local" => Ok(RouteKind::Local),
            "presence" => Ok(RouteKind::Presence),
            "account" => Ok(RouteKind::Account),
            "linkcode" => Ok(RouteKind::LinkCode),
            "relay" => Ok(RouteKind::Relay),
            "relay-turn" => Ok(RouteKind::RelayTurn),
            other => Err(UnknownRouteName(other.to_string())),
        }
    }
}

/// 计划里的一跳：路线 + 目标 + 来源（日志里区分「服务端设备记录给的地址」与「信令会话换来的候选」）。
///
/// 地址型路线放 host:port，连接码路线放码文本；source 只影响日志/describe()，排序看 route.priority()。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    pub route: Route,
    pub target: String,
    pub source: &'static str,
}

/// 有序连接计划。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    hops: Vec<Hop>,
}

impl Plan {
    pub fn new() -> Self {
        Self { hops: Vec::new() }
    }

    /// 追加一跳。同一目标只保留优先级最高的那条路线：
    /// 「局域网发现」和「上次地址」经常是同一个地址，重复拨号只会白等一轮超时。
    pub fn push(&mut self, route: Route, target: impl Into<String>) {
        self.push_sourced(route, target, route.as_str());
    }

    /// 追加一跳并标注来源（endpoint / signal / lan / cached / linkcode……）。
    ///
    /// 同目标去重时保留优先级更高的路线；同优先级保留先到的那条与它的来源（调用方顺序即优先级）。
    pub fn push_sourced(&mut self, route: Route, target: impl Into<String>, source: &'static str) {
        let target = target.into();
        let target = target.trim().to_string();
        if target.is_empty() {
            return;
        }
        let source = if source.trim().is_empty() {
            route.as_str()
        } else {
            source
        };
        if let Some(existing) = self.hops.iter_mut().find(|h| h.target == target) {
            if route.priority() < existing.route.priority() {
                existing.route = route;
                existing.source = source;
            }
            return;
        }
        self.hops.push(Hop {
            route,
            target,
            source,
        });
    }

    /// 按优先级稳定排序。同优先级保持调用方给的顺序（发现列表本身的顺序有意义）。
    pub fn finish(mut self) -> Self {
        self.hops.sort_by_key(|h| h.route.priority());
        self
    }

    pub fn hops(&self) -> &[Hop] {
        &self.hops
    }

    pub fn is_empty(&self) -> bool {
        self.hops.is_empty()
    }

    pub fn len(&self) -> usize {
        self.hops.len()
    }

    /// 日志用的一行摘要：endpoint:203.0.113.9:9700,signal:10.0.0.9:9700。
    ///
    /// 前缀是**来源**而不是路线：账号模式下两种来源都归 Route::Account，只看路线名分不出来。
    pub fn describe(&self) -> String {
        self.hops
            .iter()
            .map(|h| format!("{}:{}", h.source, h.target))
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// 从三种地址来源（不含连接码）建计划。连接码是兜底，单独用 Plan::push 追加；
/// presence 端点要等查询返回，用 [push_presence] 追加（它的优先级夹在 cached 与 account 之间）。
pub fn plan(discovered: &[String], cached: Option<&str>, account: &[String]) -> Plan {
    let mut plan = Plan::new();
    for addr in discovered {
        plan.push(Route::Lan, addr.as_str());
    }
    if let Some(addr) = cached {
        plan.push(Route::Cached, addr);
    }
    for addr in account {
        plan.push(Route::Account, addr.as_str());
    }
    plan.finish()
}

/// 账号设备记录里的直连地址：addr + endpoints，规范化、去重，顺序保持不变。
///
/// 比会合拿到的候选更直接，调用方要把它们排在信令候选之前（都归 Route::Account，靠入列顺序区分）；非法/空值直接丢掉。
pub fn direct_candidates(addr: Option<&str>, endpoints: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in addr.into_iter().chain(endpoints.iter().map(String::as_str)) {
        let Some(target) = normalize_direct_addr(raw) else {
            continue;
        };
        let key = dedupe_key(&target);
        if out.iter().any(|existing| dedupe_key(existing) == key) {
            continue;
        }
        out.push(target);
    }
    out
}

/// 把账号设备记录里的直连地址推进计划（来源标 endpoint），返回真正新增的条数。
pub fn push_account_direct(plan: &mut Plan, addr: Option<&str>, endpoints: &[String]) -> usize {
    let mut added = 0;
    for target in direct_candidates(addr, endpoints) {
        let before = plan.len();
        plan.push_sourced(Route::Account, target, "endpoint");
        if plan.len() != before {
            added += 1;
        }
    }
    added
}

/// 把 presence 查到的端点推进计划（来源标 presence），返回真正新增的条数。
///
/// 端点先规范化（非法值丢掉）；同一地址若已被优先级更低的路线（Lan / Cached / Account）占用，会被就地升级成 Presence。
pub fn push_presence(plan: &mut Plan, endpoints: &[String]) -> usize {
    let mut added = 0;
    for raw in endpoints {
        let Some(target) = normalize_direct_addr(raw) else {
            continue;
        };
        let before = plan.len();
        plan.push_sourced(Route::Presence, target, "presence");
        if plan.len() != before {
            added += 1;
        }
    }
    added
}

/// 规范成可拨号的 host:port；明显非法的返回 None。
///
/// 接受的形状：host:port、[v6]:port、tcp://host:port（大小写不敏感）。
/// 不接受的：udp/quic 等本端 TCP 拨不了的协议、空主机、0/超范围端口、
/// 带路径或查询串的 URL、含空白/控制字符的值。
pub fn normalize_direct_addr(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() || text.len() > 256 {
        return None;
    }
    if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let text = match text.split_once("://") {
        Some((scheme, rest)) => {
            if !scheme.eq_ignore_ascii_case("tcp") {
                return None;
            }
            rest
        }
        None => text,
    };
    if text.contains('/') || text.contains('?') || text.contains('#') || text.contains('@') {
        return None;
    }
    let (host, port) = text.rsplit_once(':')?;
    if host.is_empty() || port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port.parse().ok()?;
    if port == 0 {
        return None;
    }
    let v6 = host.starts_with('[') && host.ends_with(']');
    let host_ok = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '[' | ']' | ':'));
    if !host_ok || (host.contains(':') && !v6) {
        return None;
    }
    Some(format!("{host}:{port}"))
}

/// 去重键：主机名大小写不敏感，端口按数值（规范化后已经是十进制）。
fn dedupe_key(target: &str) -> String {
    match target.rsplit_once(':') {
        Some((host, port)) => format!("{}:{}", host.to_ascii_lowercase(), port),
        None => target.to_ascii_lowercase(),
    }
}

/// 一次成功的计划拨号。
pub struct Planned {
    pub client: Client,
    /// 实际生效的那条路线。
    pub route: Route,
    /// 实际连上的地址（连接码路线是码里解析出的候选地址）。
    pub target: String,
    /// 连接码路线才有：码里声明的对端指纹（已由 Client::connect_code 核对过），供调用方在连上后做 TOFU 记账。
    pub fingerprint: Option<[u8; 8]>,
}

/// 失败摘要里最多列几条候选：排障时用户看的是"为什么都不通"，不是全量清单。
const MAX_REPORTED_FAILURES: usize = 12;

/// 按计划顺序逐个拨号，第一个连上的就返回。
///
/// 每个普通候选最多等 attempt_timeout，连接码内部另有自己的一轮候选与超时。
/// 全部失败时把每条候选的失败原因拼进错误摘要，只留最后一条会看不出问题在哪。
pub async fn connect_planned(
    cfg: &ClientConfig,
    plan: &Plan,
    attempt_timeout: Duration,
    slot: &DecoderSlot,
) -> Result<Planned, ClientError> {
    let policy = crate::race::RacePolicy::from_env();
    connect_planned_with_policy(cfg, plan, attempt_timeout, slot, &policy).await
}

/// 与 [connect_planned] 相同，但由调用方指定连接码候选的竞速策略（viewer CLI 与手机 JNI 都从这里进）。
///
/// 计划内不同路线之间仍是串行：路线是优先级语义选择，并发会让低优先级路线抢到本该高优先级建立的会话；
/// 真正会爆炸成 N 倍耗时的是连接码内部的候选列表，那一层在 [crate::race] 里并发。
pub async fn connect_planned_with_policy(
    cfg: &ClientConfig,
    plan: &Plan,
    attempt_timeout: Duration,
    slot: &DecoderSlot,
    policy: &crate::race::RacePolicy,
) -> Result<Planned, ClientError> {
    if plan.is_empty() {
        return Err(ClientError::Protocol("没有可用的连接候选".into()));
    }
    let attempt_timeout = if cfg.session_broker {
        attempt_timeout.max(Duration::from_secs(180))
    } else if cfg.punch_only {
        Duration::from_secs(60)
    } else {
        attempt_timeout
    };
    let mut failures: Vec<String> = Vec::new();
    // 鉴权失败/协议错误是「对端说得明明白白」，不能被后面的「都连不上」盖成可重试结论（否则配对码输错会无限重试）。
    // 这里记住第一个这类错误，循环结束后原样抛出。
    let mut permanent: Option<ClientError> = None;
    for hop in plan.hops() {
        tracing::info!(
            event = "route_attempt",
            route = hop.route.as_str(),
            target = %hop.target,
            "尝试连接路线"
        );
        if hop.route == Route::LinkCode {
            match Client::connect_code_with_policy(cfg, &hop.target, attempt_timeout, policy).await
            {
                Ok((client, code, addr)) => {
                    tracing::info!(
                        event = "route_connected",
                        route = "linkcode",
                        target = %addr,
                        "路线连上了"
                    );
                    return Ok(Planned {
                        client,
                        route: Route::LinkCode,
                        target: addr,
                        fingerprint: Some(*code.fingerprint()),
                    });
                }
                Err(e) => {
                    // 连接码里所有候选都失败才会走到这里，摘要已经足够定位。
                    if permanent.is_none() && is_permanent(&e) {
                        permanent = Some(rebuild_permanent(&e));
                    }
                    failures.push(format!("linkcode：{e}"));
                    tracing::warn!(event = "route_failed", route = "linkcode", error = %e, "路线失败");
                }
            }
            continue;
        }
        let mut attempt = cfg.clone();
        attempt.connect = hop.target.clone();
        if hop.route == Route::Presence {
            if attempt.trusted_peer.is_none() {
                return Err(ClientError::Auth(
                    "设备地址服务需要已保存的设备身份和证书".into(),
                ));
            }
            attempt.pair_code = None;
            attempt.relay = None;
            attempt.punch = None;
        }
        match tokio::time::timeout(
            attempt_timeout,
            Client::connect_with_decoder(&attempt, slot),
        )
        .await
        {
            Ok(Ok(client)) => {
                tracing::info!(
                    event = "route_connected",
                    route = hop.route.as_str(),
                    target = %hop.target,
                    "路线连上了"
                );
                return Ok(Planned {
                    client,
                    route: hop.route,
                    target: hop.target.clone(),
                    fingerprint: None,
                });
            }
            Ok(Err(e)) => {
                if cfg.punch_only {
                    return Err(e);
                }
                if permanent.is_none() && is_permanent(&e) {
                    permanent = Some(rebuild_permanent(&e));
                }
                failures.push(format!("{}:{}：{e}", hop.route.as_str(), hop.target));
                tracing::warn!(event = "route_failed", route = hop.route.as_str(), error = %e, "路线失败");
            }
            Err(_) => {
                failures.push(format!(
                    "{}:{}：{} 秒内没连上",
                    hop.route.as_str(),
                    hop.target,
                    attempt_timeout.as_secs_f32()
                ));
                tracing::warn!(
                    event = "route_failed",
                    route = hop.route.as_str(),
                    target = %hop.target,
                    error = "超时",
                    "路线失败"
                );
            }
        }
    }
    // 有永久性失败（鉴权/协议）就原样抛出，让上层直接给出原因，不要退避重试。
    if let Some(err) = permanent {
        return Err(err);
    }
    // 否则这是"现在连不上"，不是"对端协议不对"：必须让上层按退避重试，
    // 而不是当成致命错误直接退出（先起控制端、后起被控端的场景）。
    Err(ClientError::NoRoute(describe_failures(plan, &failures)))
}

/// 这条错误是不是「重试也没用」：对端明确拒绝（鉴权失败）或说的是别的协议。
/// 其余（连不上、超时、TLS 握手抖动、QUIC 建链失败）都值得按退避再试。
fn is_permanent(e: &ClientError) -> bool {
    e.is_auth_error() || matches!(e, ClientError::Protocol(_))
}

/// 复制一条永久性失败（只搬字符串，ClientError 本身没有 Clone）。
fn rebuild_permanent(e: &ClientError) -> ClientError {
    match e {
        ClientError::Auth(m) => ClientError::Auth(m.clone()),
        ClientError::PairCodeRequired => ClientError::PairCodeRequired,
        ClientError::PairCodeRejected(m) => ClientError::PairCodeRejected(m.clone()),
        ClientError::Protocol(m) => ClientError::Protocol(m.clone()),
        other => ClientError::Protocol(other.to_string()),
    }
}

/// 把所有候选的失败原因拼成一句可读的摘要。
fn describe_failures(plan: &Plan, failures: &[String]) -> String {
    let omitted = failures.len().saturating_sub(MAX_REPORTED_FAILURES);
    let shown = &failures[..failures.len().min(MAX_REPORTED_FAILURES)];
    let mut text = if shown.is_empty() {
        "（没有记录到失败原因）".to_string()
    } else {
        shown.join("；")
    };
    if omitted > 0 {
        text.push_str(&format!("；…（另有 {omitted} 条未列出）"));
    }
    format!("所有候选都没连上（共 {} 条）：{text}", plan.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permanent_failures_are_not_downgraded_to_retry() {
        // 配对码输错属于「对端明确拒绝」：不能混进「都连不上」的可重试结论，
        // 否则控制端会无限退避重试、外壳也拿不到失败原因（2026-11-27 验证踩到）。
        assert!(is_permanent(&ClientError::Auth("凭据不正确".into())));
        assert!(is_permanent(&ClientError::Protocol("协议不符".into())));
        assert!(!is_permanent(&ClientError::NoRoute("都连不上".into())));
        assert!(!is_permanent(&ClientError::Tls("握手失败".into())));
        match rebuild_permanent(&ClientError::Auth("凭据不正确".into())) {
            ClientError::Auth(m) => assert!(m.contains("凭据")),
            other => panic!("鉴权错误被改写成别的变体: {other}"),
        }
    }

    #[test]
    fn orders_lan_before_cached_before_account() {
        let p = plan(
            &["10.0.0.5:9700".to_string()],
            Some("10.0.0.9:9700"),
            &["203.0.113.7:9700".to_string()],
        );
        let routes: Vec<_> = p.hops().iter().map(|h| h.route).collect();
        assert_eq!(routes, vec![Route::Lan, Route::Cached, Route::Account]);
    }

    #[test]
    fn orders_presence_between_cached_and_account() {
        // 新增的 Presence 只允许插在 Cached 与 Account 之间，不能挤歪既有四条路线的相对顺序（这是契约）。
        let mut p = Plan::new();
        p.push(Route::Relay, "relay.example:9802");
        p.push(Route::LinkCode, "OR1-AAAA-BBBB");
        p.push(Route::Account, "203.0.113.7:9700");
        p.push(Route::Presence, "198.51.100.7:9700");
        p.push(Route::Cached, "10.0.0.9:9700");
        p.push(Route::Lan, "10.0.0.5:9700");
        let p = p.finish();
        let routes: Vec<_> = p.hops().iter().map(|h| h.route).collect();
        assert_eq!(
            routes,
            vec![
                Route::Lan,
                Route::Cached,
                Route::Presence,
                Route::Account,
                Route::LinkCode,
                Route::Relay,
            ],
            "完整顺序必须是 Lan < Cached < Presence < Account < LinkCode < Relay"
        );
        assert_eq!(
            p.describe(),
            "lan:10.0.0.5:9700,cached:10.0.0.9:9700,presence:198.51.100.7:9700,\
account:203.0.113.7:9700,linkcode:OR1-AAAA-BBBB,relay:relay.example:9802",
            "route_plan 的标签要能看出 presence: 前缀"
        );
    }

    #[test]
    fn priorities_and_derived_order_agree() {
        // priority() 是手写的，Ord 是派生自变体声明顺序的：契约要求两者同向，
        // 否则 finish()（按 priority）与 sort()（按 Ord）会给出不同的先后。
        let by_priority = [
            Route::Lan,
            Route::Cached,
            Route::Presence,
            Route::Account,
            Route::LinkCode,
            Route::Relay,
        ];
        let mut by_ord = [
            Route::Relay,
            Route::Account,
            Route::Lan,
            Route::LinkCode,
            Route::Presence,
            Route::Cached,
        ];
        by_ord.sort();
        assert_eq!(by_ord, by_priority, "派生 Ord 与变体声明顺序不一致");
        for (expected, route) in by_priority.iter().enumerate() {
            assert_eq!(
                route.priority() as usize,
                expected,
                "{} 的优先级档位不对",
                route.as_str()
            );
        }
    }

    #[test]
    fn dedupes_same_address_and_keeps_better_route() {
        let p = plan(&["10.0.0.5:9700".to_string()], Some("10.0.0.5:9700"), &[]);
        assert_eq!(p.len(), 1);
        assert_eq!(p.hops()[0].route, Route::Lan);
    }

    #[test]
    fn account_address_already_discovered_is_not_repeated() {
        let p = plan(&[], Some("1.2.3.4:9700"), &["1.2.3.4:9700".to_string()]);
        assert_eq!(p.len(), 1);
        assert_eq!(p.hops()[0].route, Route::Cached);
    }

    #[test]
    fn link_code_is_last_resort() {
        let mut p = plan(&["10.0.0.5:9700".to_string()], None, &[]);
        p.push(Route::LinkCode, "OR1-AAAA-BBBB");
        let p = p.finish();
        assert_eq!(p.hops().last().unwrap().route, Route::LinkCode);
        assert!(p.describe().ends_with("linkcode:OR1-AAAA-BBBB"));
    }

    #[test]
    fn blank_targets_are_ignored() {
        let mut p = Plan::new();
        p.push(Route::Cached, "   ");
        assert!(p.is_empty());
    }

    #[test]
    fn normalizes_direct_addresses() {
        assert_eq!(
            normalize_direct_addr(" 203.0.113.9:9700 ").as_deref(),
            Some("203.0.113.9:9700")
        );
        assert_eq!(
            normalize_direct_addr("tcp://Example.COM:9700").as_deref(),
            Some("Example.COM:9700")
        );
        assert_eq!(
            normalize_direct_addr("[::1]:9700").as_deref(),
            Some("[::1]:9700")
        );
        for bad in [
            "",
            "   ",
            "no-port",
            "host:0",
            "host:99999",
            "host:",
            ":9700",
            "udp:1.2.3.4:9700",
            "quic://host:9700",
            "http://host:9700",
            "host:9700/path",
            "user@host:9700",
            "two words:9700",
            "::1:9700",
        ] {
            assert_eq!(normalize_direct_addr(bad), None, "应判非法: {bad:?}");
        }
    }

    #[test]
    fn direct_candidates_keep_order_and_drop_junk() {
        let endpoints = vec![
            "203.0.113.10:9700".to_string(),
            "not an address".to_string(),
            "203.0.113.9:9700".to_string(),
            "203.0.113.10:9700".to_string(),
            "TCP://203.0.113.11:9700".to_string(),
        ];
        let list = direct_candidates(Some("203.0.113.9:9700"), &endpoints);
        assert_eq!(
            list,
            vec![
                "203.0.113.9:9700".to_string(),
                "203.0.113.10:9700".to_string(),
                "203.0.113.11:9700".to_string(),
            ],
            "addr 在前、endpoints 保序、重复与非法值丢掉"
        );
    }

    #[test]
    fn account_endpoints_come_before_signal_candidates() {
        let mut plan = Plan::new();
        let added = push_account_direct(
            &mut plan,
            Some("203.0.113.9:9700"),
            &["203.0.113.8:9700".to_string(), "junk".to_string()],
        );
        assert_eq!(added, 2);
        plan.push_sourced(Route::Account, "10.0.0.5:9700", "signal");
        // 与设备记录里重复的信令候选不该再出现。
        plan.push_sourced(Route::Account, "203.0.113.9:9700", "signal");
        let plan = plan.finish();
        let targets: Vec<_> = plan.hops().iter().map(|h| h.target.as_str()).collect();
        assert_eq!(
            targets,
            vec!["203.0.113.9:9700", "203.0.113.8:9700", "10.0.0.5:9700"]
        );
        assert_eq!(
            plan.describe(),
            "endpoint:203.0.113.9:9700,endpoint:203.0.113.8:9700,signal:10.0.0.5:9700"
        );
        assert!(plan.hops().iter().all(|h| h.route == Route::Account));
    }

    #[test]
    fn presence_hops_are_labelled_and_upgrade_account() {
        let mut plan = Plan::new();
        push_account_direct(&mut plan, Some("203.0.113.9:9700"), &[]);
        // 同一地址 presence 也给了：不算新增，但要就地升级成优先级更高的路线。
        let added = push_presence(
            &mut plan,
            &[
                "203.0.113.9:9700".to_string(),
                "198.51.100.7:9700".to_string(),
                "junk".to_string(),
            ],
        );
        assert_eq!(added, 1, "重复地址与非法值不算新增");
        assert_eq!(plan.len(), 2);
        let plan = plan.finish();
        assert_eq!(
            plan.describe(),
            "presence:203.0.113.9:9700,presence:198.51.100.7:9700",
            "presence 要压过同一地址的 account，并带上 presence: 前缀"
        );
        assert!(plan.hops().iter().all(|h| h.route == Route::Presence));
    }

    #[test]
    fn signal_candidate_already_planned_keeps_first_source() {
        let mut plan = Plan::new();
        push_account_direct(&mut plan, None, &["1.2.3.4:9700".to_string()]);
        plan.push_sourced(Route::Account, "1.2.3.4:9700", "signal");
        assert_eq!(plan.len(), 1);
        assert_eq!(plan.hops()[0].source, "endpoint");
    }

    #[test]
    fn stable_order_within_same_route() {
        let p = plan(
            &["a:1".to_string(), "b:2".to_string(), "c:3".to_string()],
            None,
            &[],
        );
        let targets: Vec<_> = p.hops().iter().map(|h| h.target.as_str()).collect();
        assert_eq!(targets, vec!["a:1", "b:2", "c:3"]);
    }

    #[tokio::test]
    async fn connect_planned_reports_every_candidate_failure() {
        // 先占一个端口再放掉：保证这个地址上没有人监听，连接会立刻被拒。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("绑本地端口");
        let dead = listener.local_addr().expect("取地址");
        drop(listener);

        let cfg = ClientConfig {
            connect: String::new(),
            ..ClientConfig::default()
        };
        let p = plan(&[dead.to_string()], None, &[]);
        let err = match connect_planned(&cfg, &p, Duration::from_millis(500), &DecoderSlot::new())
            .await
        {
            Ok(_) => panic!("死地址不该连上"),
            Err(e) => e,
        };
        let text = err.to_string();
        assert!(text.contains("所有候选都没连上"), "错误摘要不对: {text}");
        assert!(text.contains("lan"), "摘要里要看得出是哪条路线: {text}");
    }

    #[test]
    fn route_kinds_use_the_documented_names() {
        // 外壳按这些字面量分支，改名等于破坏 IPC 契约。
        assert_eq!(RouteKind::from(Route::Lan).as_str(), "local");
        assert_eq!(RouteKind::from(Route::Cached).as_str(), "local");
        assert_eq!(RouteKind::from(Route::Presence).as_str(), "presence");
        assert_eq!(RouteKind::from(Route::Account).as_str(), "account");
        assert_eq!(RouteKind::from(Route::LinkCode).as_str(), "linkcode");
        assert_eq!(RouteKind::from(Route::Relay).as_str(), "relay");
        assert_eq!(RouteKind::Relay.as_str(), "relay");
        assert_eq!(RouteKind::RelayTurn.as_str(), "relay-turn");
        assert_eq!(RouteKind::Presence.as_str(), "presence");
    }

    #[test]
    fn route_names_round_trip() {
        use std::str::FromStr;
        for route in [
            Route::Lan,
            Route::Cached,
            Route::Presence,
            Route::Account,
            Route::LinkCode,
            Route::Relay,
        ] {
            assert_eq!(
                Route::from_str(route.as_str()),
                Ok(route),
                "{} 不能回读",
                route.as_str()
            );
            assert_eq!(
                Route::from_str(&route.to_string()),
                Ok(route),
                "Display 与 FromStr 必须互逆"
            );
        }
        for kind in [
            RouteKind::Local,
            RouteKind::Punch,
            RouteKind::Presence,
            RouteKind::Account,
            RouteKind::LinkCode,
            RouteKind::Relay,
            RouteKind::RelayTurn,
        ] {
            assert_eq!(
                RouteKind::from_str(kind.as_str()),
                Ok(kind),
                "{} 不能回读",
                kind.as_str()
            );
        }
        // 取值是契约：拼错、大小写不同都要失败，而不是猜一个最像的。
        for bad in ["", "Presence", "virtual"] {
            assert!(Route::from_str(bad).is_err(), "route 不该接受 {bad:?}");
        }
        for bad in ["", "Presence", "lan", "cached"] {
            assert!(
                RouteKind::from_str(bad).is_err(),
                "对外口径里没有 {bad:?}（lan/cached 都归 local）"
            );
        }
    }

    #[tokio::test]
    async fn connect_planned_names_every_failed_candidate() {
        // 两个地址都必须出现在摘要里；保留两个监听直到取到不同地址——Windows 会立刻复用刚关闭的临时端口，
        // 把两跳计划去重成一条候选。
        let first_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let second_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let first = first_listener.local_addr().unwrap().to_string();
        let second = second_listener.local_addr().unwrap().to_string();
        drop((first_listener, second_listener));

        let cfg = ClientConfig {
            connect: String::new(),
            ..ClientConfig::default()
        };
        let p = plan(
            std::slice::from_ref(&first),
            None,
            std::slice::from_ref(&second),
        );
        let err = match connect_planned(&cfg, &p, Duration::from_millis(400), &DecoderSlot::new())
            .await
        {
            Ok(_) => panic!("死地址不该连上"),
            Err(e) => e,
        };
        let text = err.to_string();
        assert!(text.contains(&first), "缺少第一条候选: {text}");
        assert!(text.contains(&second), "缺少第二条候选: {text}");
        assert!(text.contains("lan:"), "要标出路线: {text}");
        assert!(text.contains("account:"), "要标出路线: {text}");
        assert!(text.contains("共 2 条"), "要说明试了几条: {text}");
    }

    #[test]
    fn failure_summary_is_bounded_but_counts_all() {
        let p = plan(&["a:1".to_string()], None, &[]);
        let failures: Vec<String> = (0..20)
            .map(|i| format!("lan:10.0.0.{i}:9700：拒绝"))
            .collect();
        let text = describe_failures(&p, &failures);
        assert!(text.contains("另有 8 条未列出"), "截断要说明白: {text}");
        assert!(text.contains("10.0.0.0"), "前几条要保留: {text}");
    }

    #[tokio::test]
    async fn connect_planned_rejects_empty_plan() {
        let cfg = ClientConfig::default();
        let empty = plan(&[], None, &[]);
        let err = match connect_planned(
            &cfg,
            &empty,
            Duration::from_millis(200),
            &DecoderSlot::new(),
        )
        .await
        {
            Ok(_) => panic!("空计划必须直接失败"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("没有可用的连接候选"));
    }
}
