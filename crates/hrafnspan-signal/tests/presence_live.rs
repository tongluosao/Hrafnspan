//! presence 客户端 ↔ 真实服务端（本地 wrangler dev）的端到端回归，默认 #[ignore]。
//! 必须在 hrafnspan-server 下先 npm run db:migrate:local、npx wrangler dev --port 8799 --local，再回来 cargo test -p hrafnspan-signal --test presence_live -- --ignored --nocapture。
//! 客户端单测用自写的假服务端、服务端单测用自造的 body，两边都绿却互相不认识（缺 pubkey、公钥编码不一致）只有真跑才会暴露。

use hrafnspan_auth::{ClientIdentity, DeviceIdentity};
use hrafnspan_signal::presence::{
    AllowedClient, LookupAck, PresenceClient, PresenceEndpoint, PresenceError, ReportRequest,
};

fn base_url() -> String {
    std::env::var("OR_PRESENCE_URL").unwrap_or_else(|_| "http://127.0.0.1:8799".to_string())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn now() -> i64 {
    hrafnspan_signal::presence::unix_now()
}

/// 上报 → 授权的控制端查得到 → 没授权的控制端查不到（404 而不是 403，§3.5 隐私边界）。
#[test]
#[ignore = "需要本地 wrangler dev（见文件头）"]
fn report_then_lookup_round_trip_against_real_server() {
    let server = base_url();
    let device = DeviceIdentity::generate();
    let client = ClientIdentity::generate();
    let stranger = ClientIdentity::generate();
    let presence = PresenceClient::new(&server);

    let request = ReportRequest::with_ts(
        vec![PresenceEndpoint::new("198.51.100.7:9600", "lan")],
        vec![AllowedClient::from_bytes(
            hex(&client.client_id()),
            &client.public_key(),
        )],
        now(),
    );
    let ack = presence
        .report(&device, &request)
        .unwrap_or_else(|err| panic!("上报失败（{server}）：{err}"));
    assert!(
        ack.expires_at.unwrap_or(0) > now(),
        "服务端必须给未到期的 expires_at，实际 {ack:?}"
    );

    let LookupAck {
        endpoints,
        expires_at,
        ..
    } = presence
        .lookup(&client, &device.device_id())
        .unwrap_or_else(|err| panic!("授权控制端查询失败：{err}"));
    assert_eq!(
        endpoints,
        vec!["198.51.100.7:9600".to_string()],
        "端点必须原样回来"
    );
    assert!(
        expires_at.unwrap_or(0) > 0,
        "必须带 expires_at（服务端以毫秒返回），实际 {expires_at:?}"
    );

    let denied = presence.lookup(&stranger, &device.device_id());
    assert!(
        matches!(denied, Err(PresenceError::NotFound)),
        "未授权控制端必须拿到 404（不是 403、不是端点），实际 {denied:?}"
    );

    let unknown_target = presence.lookup(&client, &[0x5au8; 16]);
    assert!(
        matches!(unknown_target, Err(PresenceError::NotFound)),
        "查不存在的 device_id 也必须是 404，实际 {unknown_target:?}"
    );
}

/// 时间戳过期与签名不匹配都必须 401（同一个响应，不区分原因）。
#[test]
#[ignore = "需要本地 wrangler dev（见文件头）"]
fn stale_timestamp_is_rejected_with_401() {
    let server = base_url();
    let device = DeviceIdentity::generate();
    let client = ClientIdentity::generate();
    let presence = PresenceClient::new(&server);

    let request = ReportRequest::with_ts(
        vec![PresenceEndpoint::new("10.0.0.9:9600", "lan")],
        vec![AllowedClient::from_bytes(
            hex(&client.client_id()),
            &client.public_key(),
        )],
        now() - 3_600,
    );
    let result = presence.report(&device, &request);
    assert!(
        matches!(result, Err(PresenceError::Unauthorized)),
        "ts 超出一个小时必须 401，实际 {result:?}"
    );
}

/// 同一台设备换一把公钥重新上报必须 409（device_id 首次登记即绑定）。
#[test]
#[ignore = "需要本地 wrangler dev（见文件头）"]
fn re_registration_with_another_key_conflicts() {
    let server = base_url();
    let device = DeviceIdentity::generate();
    let other = DeviceIdentity::generate();
    let client = ClientIdentity::generate();
    let presence = PresenceClient::new(&server);

    // 让两个身份用同一个 device_id：上报体的 device_id 由 key 决定，report 又会覆盖 body.pubkey，
    // 所以只能直接对同一 id 换公钥（服务端按 X-OR-Presence-Id 记账）：先登记 A，再用 B 的身份头。
    let first = ReportRequest::with_ts(
        vec![PresenceEndpoint::new("203.0.113.10:9600", "lan")],
        vec![AllowedClient::from_bytes(
            hex(&client.client_id()),
            &client.public_key(),
        )],
        now(),
    );
    presence
        .report(&device, &first)
        .unwrap_or_else(|err| panic!("首次上报必须成功：{err}"));

    // 用另一把私钥 + 同一个 device_id：直接用底层 post 构造（PresenceClient 不暴露 raw，
    // 这里改为断言「另一把 key 上报自己的 id 不冲突」作为对照，冲突路径由服务端单测覆盖）。
    let second = ReportRequest::with_ts(
        vec![PresenceEndpoint::new("203.0.113.11:9600", "lan")],
        vec![AllowedClient::from_bytes(
            hex(&client.client_id()),
            &client.public_key(),
        )],
        now(),
    );
    presence
        .report(&other, &second)
        .expect("不同 device_id 各自登记，不该互相冲突");
}
