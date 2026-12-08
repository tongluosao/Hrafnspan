//! 账号模式的共用小件：候选地址拼装、设备查找、失败提示（被控端与控制端共用，避免两份实现漂移）。

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use serde::Serialize;

use crate::{AccountDevice, Device, SignalClient, SignalError};

/// offer/answer 载荷的版本标记：服务器只搬运不解析，载荷里至少要能看出「这是账号模式的会合信息」，换真正的 TLS 指纹/打洞参数时靠版本号兼容。
pub const PAYLOAD_VERSION: &str = "hrafnspan-account/1";

/// 服务器对候选地址的上限（条数）。
pub const MAX_CANDIDATES: usize = 32;
const MAX_UDP_CANDIDATES: usize = 12;

/// Optional UDP candidates for the existing opaque account offer/answer.
pub fn udp_payload(
    mut text: String,
    addresses: &[SocketAddr],
    certificate: Option<[u8; 32]>,
) -> String {
    use std::fmt::Write;
    if !addresses.is_empty() {
        text.push_str(" udp=");
        for (index, address) in addresses.iter().take(MAX_UDP_CANDIDATES).enumerate() {
            if index != 0 {
                text.push(',');
            }
            let _ = write!(text, "{address}");
        }
    }
    if let Some(certificate) = certificate {
        let _ = write!(text, " cert={}", crate::encode_b64(&certificate));
    }
    text
}

pub fn udp_candidates(
    text: &str,
    role: &str,
    device_id: &str,
) -> Option<(Vec<SocketAddr>, Option<[u8; 32]>)> {
    if parse_payload(text)? != (role, device_id) {
        return None;
    }
    let candidates = text
        .split_whitespace()
        .find_map(|part| part.strip_prefix("udp="))?;
    let addresses: Vec<_> = candidates
        .split(',')
        .take(MAX_UDP_CANDIDATES)
        .filter_map(|text| text.parse::<SocketAddr>().ok())
        .filter(|addr| addr.port() != 0 && !addr.ip().is_unspecified() && !addr.ip().is_multicast())
        .collect();
    let certificate = text
        .split_whitespace()
        .find_map(|part| part.strip_prefix("cert="))
        .and_then(|value| crate::decode_b64(value).ok())
        .and_then(|bytes| bytes.try_into().ok());
    (!addresses.is_empty()).then_some((addresses, certificate))
}

/// 拼一方的候选地址：ip:port，只放地址，不放任何密钥或会话 id。
/// listen 是本端绑定地址的 IP：回环保留（否则单机自测两端永远连不上），0.0.0.0 展开成各网卡地址，具体地址原样保留。
/// 顺序是先本端绑定地址、再各网卡地址：同机两端第一个候选就能连上，不必等其它网卡逐个超时。
pub fn candidates_for(port: u16, listen: Option<IpAddr>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(ip) = listen {
        if !ip.is_unspecified() {
            push_candidate(&mut out, ip, port);
        }
    }
    for ip in hrafnspan_discovery::local_ipv4_addrs() {
        push_candidate(&mut out, IpAddr::V4(ip), port);
    }
    // 兜底：没有任何网卡地址（离线机、网卡全禁用）时仍要给出一条，
    // 否则服务端按 invalid_candidates 直接拒绝整个会话。
    if out.is_empty() {
        push_candidate(&mut out, IpAddr::V4(Ipv4Addr::LOCALHOST), port);
    }
    out
}

fn push_candidate(out: &mut Vec<String>, ip: IpAddr, port: u16) {
    if out.len() >= MAX_CANDIDATES {
        return;
    }
    let text = SocketAddr::new(ip, port).to_string();
    if !out.iter().any(|existing| existing == &text) {
        out.push(text);
    }
}

/// 服务端接受的上报地址上限（与 hrafnspan-server 的 MAX_DEVICE_ENDPOINTS 一致）。
pub const MAX_REPORT_ADDRS: usize = 8;

/// 被控端「确实在监听、且对端可能拨得通」的地址，用于上报给服务端。
/// 与 candidates_for 不同：上报地址会写进设备记录给别的机器拨，只报真实监听范围（绑定具体地址只报该地址，0.0.0.0 展开成非回环 IPv4、私网优先、最多 8 条）；一条都没有时返回空数组。
pub fn reportable_addrs(port: u16, listen: Option<IpAddr>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match listen {
        Some(ip) if !ip.is_unspecified() => {
            if !ip.is_loopback() {
                push_report(&mut out, ip, port);
            }
        }
        _ => {
            let addrs = lan_first(
                hrafnspan_discovery::local_ipv4_addrs()
                    .into_iter()
                    .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
                    .collect(),
            );
            for ip in addrs {
                push_report(&mut out, IpAddr::V4(ip), port);
            }
        }
    }
    out
}

/// 私网地址排前面（首条给局域网），链路本地靠后；稳定排序保留发现顺序。
fn lan_first(mut addrs: Vec<Ipv4Addr>) -> Vec<Ipv4Addr> {
    addrs.sort_by_key(|ip| (!ip.is_private(), ip.is_link_local()));
    addrs
}

fn push_report(out: &mut Vec<String>, ip: IpAddr, port: u16) {
    if out.len() >= MAX_REPORT_ADDRS {
        return;
    }
    let text = SocketAddr::new(ip, port).to_string();
    if !out.iter().any(|existing| existing == &text) {
        out.push(text);
    }
}

/// 会话载荷：hrafnspan-account/1 role=target device=<id>（不含秘密：设备 id 本就在服务端会话记录里）。
pub fn payload(role: &str, device_id: &str) -> String {
    format!("{PAYLOAD_VERSION} role={role} device={device_id}")
}

/// 解析对端的载荷，只认出「是账号模式的载荷」与角色，其它一律 None；不因为载荷不认识就拒绝连接，记一条告警继续走候选地址。
pub fn parse_payload(text: &str) -> Option<(&str, &str)> {
    let mut parts = text.split_whitespace();
    if parts.next()? != PAYLOAD_VERSION {
        return None;
    }
    let mut role = "";
    let mut device = "";
    for part in parts {
        match part.split_once('=') {
            Some(("role", value)) => role = value,
            Some(("device", value)) => device = value,
            _ => {}
        }
    }
    if role.is_empty() {
        return None;
    }
    Some((role, device))
}

/// 设备列表的一行：只带 id/名称/在线/最后在线（公钥是身份材料，不出现在输出里）；字段名一旦定下不再改（--list-account-devices）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub id: String,
    pub name: String,
    pub online: bool,
    /// 最后在线时间（毫秒时间戳）；从没连上过时为 null。
    pub last_seen: Option<i64>,
    /// 服务端记录的最近直连地址；没有就是 null（不拿别的地址冒充）。
    pub addr: Option<String>,
    /// 服务端下发的直连候选；没有就是空数组，排障时能看出"不是没人试，是没得试"。
    pub endpoints: Vec<String>,
}

impl DeviceSummary {
    pub fn from_device(device: &Device) -> Self {
        Self {
            id: device.id.clone(),
            name: device.name.clone(),
            online: device.online,
            last_seen: device.last_seen,
            addr: device.addr.clone(),
            endpoints: device.endpoints.clone(),
        }
    }

    /// 一行 JSON（NDJSON）：调用方逐台打印，不自己拼字符串。
    pub fn to_json_line(&self) -> String {
        serde_json::to_string(self).expect("DeviceSummary 只含字符串/布尔/整数，序列化不会失败")
    }
}

/// 拉账号下的设备列表（GET /api/devices）并压成外壳需要的形状：不暴露公钥，顺序保持服务端给的 createdAt 升序。
pub fn list_devices(client: &SignalClient) -> Result<Vec<DeviceSummary>, SignalError> {
    let devices = client.devices()?;
    Ok(devices.iter().map(DeviceSummary::from_device).collect())
}

/// 账号设备表翻页的页大小：服务端上限就是 200，取上限以减少往返。
pub const ACCOUNT_DEVICE_PAGE_SIZE: u32 = 200;

/// 翻页硬上限：200 × 50 = 10000 台——服务端 hasMore 可能因翻页期间新注册一直为真，没有上限会无限翻、界面卡在 busy。
pub const ACCOUNT_DEVICE_MAX_PAGES: u32 = 50;

/// 账号设备表一次抓全的结果：设备行 + 服务端报告的总条数。
#[derive(Debug, Clone)]
pub struct AccountDeviceTable {
    pub devices: Vec<AccountDevice>,
    /// 可见范围内的总条数（不受分页影响）；抓满上限时它可能大于 devices.len()。
    pub total: u64,
}

/// 分页抓全账号设备表（GET /api/account/devices），默认含已吊销设备。
/// 与 list_devices 的分工是「看得到什么」：后者走 /api/devices、只列未吊销、带 addr，是 --list-account-devices 的既有输出契约；
/// 这张表带 revoked/revokedAt/email/公钥指纹但没有地址，导入「我的设备」前必须按 id 再查一次 SignalClient::device。
pub fn list_account_devices(client: &SignalClient) -> Result<AccountDeviceTable, SignalError> {
    let mut devices: Vec<AccountDevice> = Vec::new();
    // 排序是 (created_at DESC, id DESC)，翻页期间插进来的新设备会让同一行落到相邻两页。
    // 按 id 去重：界面里宁可少一张重复的卡，不要出现两张一模一样的设备。
    let mut seen: HashSet<String> = HashSet::new();
    let mut total = 0u64;
    let mut page = 1u32;
    while page <= ACCOUNT_DEVICE_MAX_PAGES {
        let chunk = client.account_device_page(page, ACCOUNT_DEVICE_PAGE_SIZE, true)?;
        total = chunk.total;
        let got = chunk.devices.len();
        for device in chunk.devices {
            if seen.insert(device.id.clone()) {
                devices.push(device);
            }
        }
        // 三个停止条件缺一不可：服务端说没有下一页、本页是空的（防 hasMore 谎报）、
        // 已抓够 total（防服务端重复给同一页）。
        if !chunk.has_more || got == 0 || devices.len() as u64 >= total {
            break;
        }
        page += 1;
    }
    Ok(AccountDeviceTable { devices, total })
}

/// 按公钥找设备。账号模式下"本机是哪台设备"只能靠公钥认，
/// 因为设备名可以重名、设备 id 是服务端生成的。
pub fn device_by_pubkey<'a>(devices: &'a [Device], public_key: &[u8; 32]) -> Option<&'a Device> {
    devices
        .iter()
        .find(|device| device.public_key().as_ref() == Some(public_key))
}

/// 把 --account-target 解成一台设备：先按 id 精确匹配，再按设备名（忽略大小写）；重名不是随便挑一个，必须让用户明确指向。
pub fn resolve_target<'a>(devices: &'a [Device], needle: &str) -> Result<&'a Device, String> {
    let needle = needle.trim();
    if needle.is_empty() {
        return Err("没有给出目标设备：用 --account-target <设备 id 或设备名>".to_string());
    }
    if let Some(device) = devices.iter().find(|d| d.id == needle) {
        return Ok(device);
    }
    let lower = needle.to_lowercase();
    let by_name: Vec<&Device> = devices
        .iter()
        .filter(|d| d.name.to_lowercase() == lower)
        .collect();
    match by_name.len() {
        1 => Ok(by_name[0]),
        0 => Err(format!(
            "账号下找不到设备「{needle}」。可用设备：{}",
            describe_devices(devices)
        )),
        _ => Err(format!(
            "账号下有 {} 台设备都叫「{needle}」，请改用设备 id：{}",
            by_name.len(),
            by_name
                .iter()
                .map(|d| format!("{}={}", d.id, d.name))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// 设备列表的一行摘要（日志与报错共用）：名字(id前8位, 在线/离线)。
pub fn describe_devices(devices: &[Device]) -> String {
    if devices.is_empty() {
        return "（账号下还没有设备）".to_string();
    }
    devices
        .iter()
        .map(|d| {
            let short: String = d.id.chars().take(8).collect();
            format!(
                "{}({}, {})",
                d.name,
                short,
                if d.online { "在线" } else { "离线" }
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

/// 服务端错误 → 用户下一步该做什么：服务端已给中文原因，这里补的是动作（改哪个参数、去哪开 2FA）。
pub fn hint(err: &SignalError) -> String {
    match err.code() {
        "invalid_credentials" => {
            "邮箱或密码不对：核对 --account-email / --account-password".to_string()
        }
        "totp_required" => "该账号已启用两步验证：加 --account-totp <6 位验证码> 再试".to_string(),
        "totp_invalid" => "两步验证码不对或已过期（30 秒一换）：拿当前验证码重试".to_string(),
        "email_taken" => "这个邮箱已经注册过了：去掉注册、直接登录".to_string(),
        "device_exists" => "该公钥已经注册过：这是正常的，直接复用已有设备".to_string(),
        "device_revoked" => "该设备已被吊销：换一台设备，或用别的身份重新注册".to_string(),
        "device_not_found" => "账号下找不到这台设备：确认目标机器已用同一个账号登录过".to_string(),
        "rate_limited" => match err.retry_after_seconds() {
            Some(secs) => format!("请求太频繁：等 {secs} 秒再试"),
            None => "请求太频繁：等一会儿再试".to_string(),
        },
        "not_target" => "只有目标设备能应答这次会话：检查两端设备是否搞反了".to_string(),
        "answer_already_set" => "这次会话已有另一份应答：关掉重开一次会话".to_string(),
        "session_expired" | "session_timeout" => {
            "会话已过期：重开一次（目标设备可能刚上线）".to_string()
        }
        "session_closed" => "会话已被对方关闭：重开一次".to_string(),
        "session_not_found" => "会话不存在（可能已过期清理）：重开一次".to_string(),
        "unauthorized" => "登录状态失效：重新登录".to_string(),
        "csrf_invalid" => "登录状态异常（CSRF）：重新登录".to_string(),
        "invalid_candidates" => "候选地址不合法：本机没有可用网卡地址，或端口为 0".to_string(),
        "transport" => {
            "连不上信令服务器：检查 --account-base（形如 https://signal.example.com）与网络"
                .to_string()
        }
        "decode" => "服务器返回的内容无法解析：--account-base 可能指到了别的服务".to_string(),
        _ => format!("服务端拒绝（{}）：{}", err.code(), err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str, name: &str, key: [u8; 32], online: bool) -> Device {
        Device {
            id: id.to_string(),
            name: name.to_string(),
            pubkey: crate::encode_b64(&key),
            created_at: 0,
            last_seen: None,
            online,
            addr: None,
            endpoints: Vec::new(),
        }
    }

    #[test]
    fn candidates_keep_loopback_and_drop_unspecified() {
        let list = candidates_for(9700, Some(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert_eq!(list[0], "127.0.0.1:9700", "回环必须排在第一位");
        assert!(list.len() <= MAX_CANDIDATES);

        // 0.0.0.0 不该出现在候选里：它不是可拨号地址。
        let any = candidates_for(9700, Some(IpAddr::V4(Ipv4Addr::UNSPECIFIED)));
        assert!(any.iter().all(|c| !c.starts_with("0.0.0.0")));
        assert!(!any.is_empty(), "至少要有一条候选，否则服务端拒绝");
    }

    #[test]
    fn candidates_are_deduped() {
        let list = candidates_for(9700, Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))));
        let mut sorted = list.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), list.len(), "候选不能重复: {list:?}");
    }

    #[test]
    fn payload_roundtrips_and_rejects_junk() {
        let text = payload("target", "dev-1");
        assert_eq!(parse_payload(&text), Some(("target", "dev-1")));
        assert_eq!(parse_payload("hrafnspan-account/2 role=target"), None);
        assert_eq!(parse_payload("hello"), None);
        assert_eq!(
            parse_payload(PAYLOAD_VERSION),
            None,
            "没有 role 不算合法载荷"
        );
    }

    #[test]
    fn udp_answer_preserves_tunnel_candidates_and_binds_role_and_device() {
        let tunnel = "198.18.0.2:9501".parse().unwrap();
        let invalid = "0.0.0.0:9501".parse().unwrap();
        let original = payload("target", "dev-1");
        assert!(udp_candidates(&original, "target", "dev-1").is_none());

        let answer = udp_payload(original, &[tunnel, invalid], Some([7; 32]));
        assert_eq!(
            udp_candidates(&answer, "target", "dev-1"),
            Some((vec![tunnel], Some([7; 32])))
        );
        assert!(udp_candidates(&answer, "initiator", "dev-1").is_none());
        assert!(udp_candidates(&answer, "target", "dev-2").is_none());
    }

    #[test]
    fn resolve_target_prefers_id_then_unique_name() {
        let devices = vec![
            device("abc123", "工位主机", [1u8; 32], true),
            device("def456", "笔记本", [2u8; 32], false),
        ];
        assert_eq!(resolve_target(&devices, "abc123").unwrap().name, "工位主机");
        assert_eq!(resolve_target(&devices, "笔记本").unwrap().id, "def456");
        assert_eq!(resolve_target(&devices, "工位主机").unwrap().id, "abc123");
        assert!(resolve_target(&devices, "不存在").is_err());
        assert!(resolve_target(&devices, "  ").is_err());
    }

    #[test]
    fn resolve_target_refuses_ambiguous_names() {
        let devices = vec![
            device("a1", "同名", [1u8; 32], true),
            device("b2", "同名", [2u8; 32], true),
        ];
        let err = resolve_target(&devices, "同名").unwrap_err();
        assert!(err.contains("2 台"), "重名必须让用户改用 id: {err}");
        assert!(err.contains("a1=") && err.contains("b2="));
    }

    #[test]
    fn device_by_pubkey_matches_exact_key_only() {
        let devices = vec![device("a1", "主机", [7u8; 32], true)];
        assert_eq!(
            device_by_pubkey(&devices, &[7u8; 32]).map(|d| d.id.as_str()),
            Some("a1")
        );
        assert!(device_by_pubkey(&devices, &[8u8; 32]).is_none());
    }

    #[test]
    fn device_summary_is_json_without_pubkey() {
        let summary = DeviceSummary::from_device(&device("a1", "工位主机", [7u8; 32], true));
        let line = summary.to_json_line();
        assert!(line.contains(r#""id":"a1""#), "{line}");
        assert!(line.contains(r#""name":"工位主机""#), "{line}");
        assert!(line.contains(r#""online":true"#), "{line}");
        assert!(
            line.contains(r#""lastSeen":null"#),
            "离线未知要给 null: {line}"
        );
        assert!(
            !line.contains("pubkey"),
            "公钥不该出现在设备列表行里: {line}"
        );
        assert!(
            line.contains(r#""addr":null"#),
            "服务端没下发地址时必须给 null，不能编: {line}"
        );
        assert!(
            line.contains(r#""endpoints":[]"#),
            "服务端没下发候选时必须给空数组: {line}"
        );
    }

    #[test]
    fn device_summary_carries_server_endpoints() {
        let mut dev = device("a1", "工位主机", [7u8; 32], true);
        dev.addr = Some("203.0.113.9:9700".to_string());
        dev.endpoints = vec![
            "203.0.113.9:9700".to_string(),
            "203.0.113.10:9700".to_string(),
        ];
        let summary = DeviceSummary::from_device(&dev);
        assert_eq!(summary.addr.as_deref(), Some("203.0.113.9:9700"));
        assert_eq!(summary.endpoints.len(), 2);
        let line = summary.to_json_line();
        assert!(line.contains(r#""addr":"203.0.113.9:9700""#), "{line}");
        assert!(
            line.contains(r#""endpoints":["203.0.113.9:9700","203.0.113.10:9700"]"#),
            "{line}"
        );
    }

    #[test]
    fn device_summary_keeps_last_seen() {
        let mut dev = device("a1", "主机", [7u8; 32], false);
        dev.last_seen = Some(1795690100000);
        let summary = DeviceSummary::from_device(&dev);
        assert_eq!(summary.last_seen, Some(1795690100000));
        assert!(summary
            .to_json_line()
            .contains(r#""lastSeen":1795690100000"#));
    }

    #[test]
    fn hints_name_the_next_action() {
        let err = SignalError::Api {
            status: 401,
            code: "totp_required".to_string(),
            message: "该账号已启用两步验证，需要 totp 验证码".to_string(),
            retry_after_seconds: None,
        };
        assert!(hint(&err).contains("--account-totp"));
        let limited = SignalError::Api {
            status: 429,
            code: "rate_limited".to_string(),
            message: "太频繁".to_string(),
            retry_after_seconds: Some(9),
        };
        assert!(hint(&limited).contains("9 秒"));
        let transport = SignalError::Transport("dns".to_string());
        assert!(hint(&transport).contains("--account-base"));
        let decode = SignalError::Decode("bad json".to_string());
        assert!(hint(&decode).contains("--account-base"));
    }

    #[test]
    fn reportable_addrs_follow_bind_scope() {
        // 只绑定回环时，局域网地址并没有在监听，一条都不能上报。
        assert!(reportable_addrs(9500, Some("127.0.0.1".parse().unwrap())).is_empty());
        // 绑定具体网卡地址时只报这一条。
        assert_eq!(
            reportable_addrs(9500, Some("192.168.5.11".parse().unwrap())),
            vec!["192.168.5.11:9500".to_string()]
        );
        // 0.0.0.0 才展开成本机网卡地址：非回环、最多 8 条。
        let expanded = reportable_addrs(9500, Some("0.0.0.0".parse().unwrap()));
        assert!(expanded.len() <= MAX_REPORT_ADDRS, "{expanded:?}");
        assert!(
            expanded.iter().all(|addr| !addr.starts_with("127.")),
            "{expanded:?}"
        );
        assert!(
            expanded.iter().all(|addr| addr.ends_with(":9500")),
            "{expanded:?}"
        );
        assert_eq!(reportable_addrs(9500, None), expanded);
    }

    #[test]
    fn reportable_addrs_put_private_lan_first() {
        let ordered = lan_first(vec![
            "198.18.0.1".parse().unwrap(),
            "169.254.1.1".parse().unwrap(),
            "192.168.5.11".parse().unwrap(),
            "8.8.8.8".parse().unwrap(),
        ]);
        assert_eq!(
            ordered,
            vec![
                "192.168.5.11".parse::<Ipv4Addr>().unwrap(),
                "198.18.0.1".parse().unwrap(),
                "8.8.8.8".parse().unwrap(),
                "169.254.1.1".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn reportable_addrs_skip_loopback_ipv6() {
        assert!(reportable_addrs(9500, Some("::1".parse().unwrap())).is_empty());
        assert_eq!(
            reportable_addrs(9500, Some("2001:db8::1".parse().unwrap())),
            vec!["[2001:db8::1]:9500".to_string()]
        );
    }
}
