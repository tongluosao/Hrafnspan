//! Windows 入向 UDP 放行。
//!
//! 打洞必须能从公网收到**第一个**包，而 Windows 防火墙默认丢弃未放行的入向流量——没放行时表现是
//! 「发得出去、永远收不到」（sent>0, rx=0），看起来像 NAT 打不通。
//!
//! 放行范围按「程序 + UDP」给，不按网卡、不全协议：攻击面就是本程序运行期间自己绑的那几个 UDP 端口。
//! 规则名带程序名（`Hrafnspan Punch (UDP) - agent.exe`），按名字判重，已存在就不重复添加。
//! 首次添加需要管理员权限：没有提权时返回 FirewallStatus::NeedsElevation，由调用方提示用户跑脚本或手动放行。
//!
//! 直连端口（TCP/UDP 监听口）走另一套规则：程序 + 协议 + 端口都得对上（见 port_rule_name / check_inbound / ensure_inbound）。
//! 两套不合并：混成一个前缀后 check_inbound 分不清「端口放行了」还是「只是 UDP 全放行了」。

use std::path::Path;
use std::process::Command;

/// 规则名前缀。完整名字见 {@link rule_name}。
pub const RULE_PREFIX: &str = "Hrafnspan Punch (UDP)";

/// 某个程序的规则名：前缀 + 文件名。用文件名而不是全路径，是因为规则名里
/// 带反斜杠时 netsh 的输出不好读，而同一台机器上同名程序几乎不会是两个。
pub fn rule_name(exe: &Path) -> String {
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".into());
    format!("{RULE_PREFIX} - {name}")
}

/// 放行尝试的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirewallStatus {
    /// 规则已存在（本次没动它）。
    AlreadyAllowed,
    /// 本次新建了规则。
    Added,
    /// 需要管理员权限，已尝试拉起提权窗口；用户确认后规则才会出现。
    NeedsElevation,
    /// 不是 Windows，或系统没有 netsh。
    Unsupported,
    /// 其它失败（带上原始错误，便于现场排查）。
    Failed(String),
}

impl FirewallStatus {
    /// 给日志用的一句话。
    pub fn describe(&self) -> String {
        match self {
            Self::AlreadyAllowed => "入向 UDP 规则已存在".into(),
            Self::Added => "已添加入向 UDP 规则".into(),
            Self::NeedsElevation => {
                "缺少管理员权限，未能添加入向 UDP 规则（请运行 scripts/windows-allow-udp.ps1 或以管理员身份重试）".into()
            }
            Self::Unsupported => "当前平台无需/不支持防火墙放行".into(),
            Self::Failed(e) => format!("添加入向 UDP 规则失败：{e}"),
        }
    }
}

/// 确保当前可执行文件的入向 UDP 已放行。
/// `elevate` 为真时权限不足会拉起提权窗口（弹 UAC）；为假时只返回 NeedsElevation，不打扰用户。
pub fn ensure(elevate: bool) -> FirewallStatus {
    #[cfg(not(windows))]
    {
        let _ = elevate;
        FirewallStatus::Unsupported
    }
    #[cfg(windows)]
    {
        let exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => return FirewallStatus::Failed(format!("取当前程序路径失败：{e}")),
        };
        ensure_for(&exe, elevate)
    }
}

/// 同上，但显式指定要放行的程序（安装器/脚本复用）。
#[cfg(windows)]
pub fn ensure_for(exe: &Path, elevate: bool) -> FirewallStatus {
    let name = rule_name(exe);
    if rule_exists(&name) {
        return FirewallStatus::AlreadyAllowed;
    }
    match add_rule(&name, exe) {
        Ok(()) => FirewallStatus::Added,
        Err(e) if is_access_denied(&e) && elevate => {
            spawn_elevated_add(&name, exe);
            FirewallStatus::NeedsElevation
        }
        Err(e) if is_access_denied(&e) => FirewallStatus::NeedsElevation,
        Err(e) => FirewallStatus::Failed(e),
    }
}

#[cfg(not(windows))]
pub fn ensure_for(_exe: &Path, _elevate: bool) -> FirewallStatus {
    FirewallStatus::Unsupported
}

/// 规则是否已存在。`netsh ... show rule` 在没有匹配项时退出码非 0。
#[cfg(windows)]
fn rule_exists(name: &str) -> bool {
    let out = Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "show",
            "rule",
            &format!("name={name}"),
        ])
        .output();
    matches!(out, Ok(o) if o.status.success() && !o.stdout.is_empty())
}

/// 添加规则。`profile=any` 覆盖域/专用/公用三种网络配置。
#[cfg(windows)]
fn add_rule(name: &str, exe: &Path) -> Result<(), String> {
    let exe = exe.to_string_lossy();
    let out = Command::new("netsh")
        .args([
            "advfirewall",
            "firewall",
            "add",
            "rule",
            &format!("name={name}"),
            "dir=in",
            "action=allow",
            &format!("program={exe}"),
            "protocol=udp",
            "profile=any",
            "enable=yes",
        ])
        .output()
        .map_err(|e| format!("调不起 netsh：{e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    Err(format!("{}{}", stdout.trim(), stderr.trim())
        .trim()
        .to_string())
}

/// 权限不足的判据：netsh 中英文的「拒绝访问」/ "Access is denied" / "requires elevation" 都认。
/// 普通用户连 `show rule` 都不许看（同样报这个错），把它当成「权限不足」而不是「查询失败」，调用方才走得到「提示用户放行」。
#[cfg(windows)]
fn is_access_denied(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("access is denied")
        || lower.contains("denied")
        || lower.contains("requires elevation")
        || msg.contains("拒绝访问")
        || msg.contains("需要提升")
}

/// 拉起一个提权的 netsh 窗口。失败也不返回错误：现场最多是「没弹出来」，
/// 调用方仍会拿到 {@link FirewallStatus::NeedsElevation} 并提示手动处理。
#[cfg(windows)]
fn spawn_elevated_add(name: &str, exe: &Path) {
    let exe = exe.to_string_lossy().replace('\'', "''");
    let script = format!(
        "Start-Process -FilePath netsh -Verb RunAs -WindowStyle Hidden -ArgumentList \
         'advfirewall','firewall','add','rule','name={name}','dir=in','action=allow',\
         'program={exe}','protocol=udp','profile=any','enable=yes'"
    );
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &script])
        .spawn();
}

/// 给用户的现场提示（日志/控制台用）。没放行时打洞的死法很难和 NAT 区分，
/// 所以命中失败时把这句话带上。
pub fn blocked_hint() -> &'static str {
    "若本机是 Windows：入向 UDP 可能被防火墙拦了；请运行 scripts/windows-allow-udp.ps1（管理员）后重试"
}

/// 直连监听口的规则名前缀，与打洞的 RULE_PREFIX 分开：打洞是「程序 + UDP 全端口」，直连是「程序 + 协议 + 端口」。
pub const HOST_RULE_PREFIX: &str = "Hrafnspan Host";

/// 入向规则覆盖的协议。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Proto {
    /// netsh 认的协议名（小写）。
    pub fn as_netsh(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }

    /// 规则名与日志里给人看的大写形式。
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Tcp => "TCP",
            Self::Udp => "UDP",
        }
    }

    /// 直连端口要同时放行 TCP（--transport tcp）与 UDP（--transport quic）：
    /// 同一个端口在两种传输下都用得上，用户换传输不该再去点一次「放行」。
    pub fn all() -> [Self; 2] {
        [Self::Tcp, Self::Udp]
    }
}

/// 端口校验：0 既不能监听，也不该写进规则（netsh 的 localport=0 表示「任意端口」，
/// 那等于把本程序所有端口一起放开）。纯函数，边界由单测钉住。
pub fn validate_port(port: u16) -> Result<u16, String> {
    if port == 0 {
        Err("端口 0 既不能监听也不能放行".into())
    } else {
        Ok(port)
    }
}

/// 直连规则名，例如 `Hrafnspan Host (TCP) - hrafnspan-agent.exe - 9500`。
/// 协议与端口都写进名字：判存只按名字查，不解析本地化的 netsh 输出（按标题解析会在另一种语言下静默失效）。
pub fn port_rule_name(exe: &Path, proto: Proto, port: u16) -> Result<String, String> {
    let port = validate_port(port)?;
    let name = exe
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".into());
    Ok(format!(
        "{HOST_RULE_PREFIX} ({}) - {name} - {port}",
        proto.as_label()
    ))
}

/// netsh advfirewall firewall add rule 的参数（不含 netsh 本身）：放行范围是本程序 + 本协议 + 本端口。
pub fn add_rule_args(
    name: &str,
    exe: &Path,
    proto: Proto,
    port: u16,
) -> Result<Vec<String>, String> {
    let port = validate_port(port)?;
    Ok(vec![
        "advfirewall".into(),
        "firewall".into(),
        "add".into(),
        "rule".into(),
        format!("name={name}"),
        "dir=in".into(),
        "action=allow".into(),
        format!("program={}", exe.display()),
        format!("protocol={}", proto.as_netsh()),
        format!("localport={port}"),
        "profile=any".into(),
        "enable=yes".into(),
    ])
}

/// netsh advfirewall firewall show rule 的参数（不含 netsh 本身）。
pub fn show_rule_args(name: &str) -> Vec<String> {
    vec![
        "advfirewall".into(),
        "firewall".into(),
        "show".into(),
        "rule".into(),
        format!("name={name}"),
    ]
}

/// 现场可直接粘贴的放行命令（纯函数，便于单测）：脚本路径用相对写法，不猜安装目录。
pub fn allow_command(script: &str, port: u16, exe: &Path) -> String {
    format!(
        "powershell -NoProfile -ExecutionPolicy Bypass -File \"{script}\" -Apply -Port {port} -Exe \"{}\"",
        exe.display()
    )
}

/// 某个「程序 + 协议 + 端口」的入向规则现状。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InboundState {
    /// 规则存在（按名字判定）。
    Allowed,
    /// 规则不存在：直连会被防火墙静默丢弃。
    Missing,
    /// 不是 Windows，或系统没有 netsh。
    Unsupported,
    /// 查询本身失败（netsh 调不起来/非预期退出码），结论未知。
    Unknown(String),
}

impl InboundState {
    /// 给日志用的一句话。
    pub fn describe(&self) -> String {
        match self {
            Self::Allowed => "入向放行规则已存在".into(),
            Self::Missing => "缺少该端口的入向放行规则".into(),
            Self::Unsupported => "当前平台不支持防火墙放行".into(),
            Self::Unknown(e) => format!("查询入向规则失败：{e}"),
        }
    }
}

/// 检查直连端口的入向规则是否存在：只按规则名判（名字带程序文件名 + 协议 + 端口），不解析本地化的 netsh 输出。
/// 只读；普通用户查策略会被 netsh 拒绝，那种情况按「缺失」处理。
#[cfg(windows)]
pub fn check_inbound(exe: &Path, proto: Proto, port: u16) -> InboundState {
    let name = match port_rule_name(exe, proto, port) {
        Ok(n) => n,
        Err(e) => return InboundState::Unknown(e),
    };
    let out = match Command::new("netsh").args(show_rule_args(&name)).output() {
        Ok(o) => o,
        Err(e) => return InboundState::Unknown(format!("调不起 netsh：{e}")),
    };
    if out.status.success() {
        return InboundState::Allowed;
    }
    // netsh 在没有匹配项时用退出码 1 收场（stderr 为空、stdout 是一句本地化提示）。
    // 其它退出码才当“查询失败”：把权限/服务异常误判成“没规则”会导致重复添加。
    if out.status.code() == Some(1) {
        return InboundState::Missing;
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let text = format!("{}{}", stdout.trim(), stderr.trim())
        .trim()
        .to_string();
    // 普通用户连 show 都无权。「查不到」不等于「已放行」：当成缺失交给调用方去尝试添加，
    // 添加同样被拒，最终落到 NeedsElevation，面板据此弹「放行防火墙」。
    if is_access_denied(&text) {
        return InboundState::Missing;
    }
    InboundState::Unknown(text)
}

#[cfg(not(windows))]
pub fn check_inbound(_exe: &Path, _proto: Proto, _port: u16) -> InboundState {
    InboundState::Unsupported
}

/// 放行某个端口的入向 TCP + UDP（程序级）。幂等：两个协议都已在时不调 netsh add。
/// 调用方只在已拿到管理员权限时用（服务模式跑在 SYSTEM 下，没有 UAC 可弹）；普通用户进程走 scripts/allow-firewall.ps1。
#[cfg(windows)]
pub fn ensure_inbound(exe: &Path, port: u16) -> FirewallStatus {
    if let Err(e) = validate_port(port) {
        return FirewallStatus::Failed(e);
    }
    let mut added = false;
    for proto in Proto::all() {
        match check_inbound(exe, proto, port) {
            InboundState::Allowed => {}
            InboundState::Unsupported => return FirewallStatus::Unsupported,
            InboundState::Unknown(e) => return FirewallStatus::Failed(e),
            InboundState::Missing => match add_rule_for(exe, proto, port) {
                Ok(()) => added = true,
                Err(e) if is_access_denied(&e) => return FirewallStatus::NeedsElevation,
                Err(e) => return FirewallStatus::Failed(e),
            },
        }
    }
    if added {
        FirewallStatus::Added
    } else {
        FirewallStatus::AlreadyAllowed
    }
}

#[cfg(not(windows))]
pub fn ensure_inbound(_exe: &Path, _port: u16) -> FirewallStatus {
    FirewallStatus::Unsupported
}

/// 按「程序 + 协议 + 端口」添加一条入向允许规则。
#[cfg(windows)]
fn add_rule_for(exe: &Path, proto: Proto, port: u16) -> Result<(), String> {
    let name = port_rule_name(exe, proto, port)?;
    let args = add_rule_args(&name, exe, proto, port)?;
    let out = Command::new("netsh")
        .args(&args)
        .output()
        .map_err(|e| format!("调不起 netsh：{e}"))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    Err(format!("{}{}", stdout.trim(), stderr.trim())
        .trim()
        .to_string())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn rule_name_carries_the_exe_name() {
        assert_eq!(
            rule_name(Path::new(r"C:\\Program Files\\Hrafnspan\\agent.exe")),
            "Hrafnspan Punch (UDP) - agent.exe"
        );
    }

    #[test]
    fn access_denied_matches_both_locales() {
        assert!(is_access_denied("Access is denied."));
        assert!(is_access_denied("拒绝访问。"));
        assert!(!is_access_denied("some other error"));
    }

    #[test]
    fn elevation_required_counts_as_denied() {
        // 普通用户跑 netsh show rule 的真实报错：这不是「没规则」，是「没权限看」。
        assert!(is_access_denied("请求的操作需要提升(作为管理员运行)。"));
        assert!(is_access_denied(
            "The requested operation requires elevation."
        ));
    }
}

#[cfg(test)]
mod cross_platform_tests {
    use super::*;

    #[test]
    fn unsupported_on_this_platform_still_describes() {
        let status = FirewallStatus::Unsupported;
        assert!(!status.describe().is_empty());
        assert!(!blocked_hint().is_empty());
    }

    #[test]
    fn rule_name_is_stable_for_a_bare_file_name() {
        assert_eq!(
            rule_name(Path::new("hrafnspan-agent.exe")),
            "Hrafnspan Punch (UDP) - hrafnspan-agent.exe"
        );
    }

    #[test]
    fn port_rule_name_carries_proto_and_port() {
        assert_eq!(
            port_rule_name(Path::new("hrafnspan-agent.exe"), Proto::Tcp, 9500).unwrap(),
            "Hrafnspan Host (TCP) - hrafnspan-agent.exe - 9500"
        );
        assert_eq!(
            port_rule_name(
                Path::new(r"D:\Program Files\Hrafnspan\agent.exe"),
                Proto::Udp,
                1
            )
            .unwrap(),
            "Hrafnspan Host (UDP) - agent.exe - 1"
        );
    }

    #[test]
    fn port_rules_reject_port_zero() {
        assert!(validate_port(0).is_err());
        assert!(port_rule_name(Path::new("agent.exe"), Proto::Tcp, 0).is_err());
        assert!(add_rule_args("n", Path::new("agent.exe"), Proto::Tcp, 0).is_err());
        // 边界值都必须能构造出规则名：65535 是合法端口。
        assert_eq!(validate_port(65535).unwrap(), 65535);
    }

    #[test]
    fn add_rule_args_pins_program_proto_and_port() {
        let args = add_rule_args(
            "Hrafnspan Host (TCP) - agent.exe - 9500",
            Path::new(r"C:\Apps\Hrafnspan\agent.exe"),
            Proto::Tcp,
            9500,
        )
        .unwrap();
        assert_eq!(
            args,
            vec![
                "advfirewall",
                "firewall",
                "add",
                "rule",
                "name=Hrafnspan Host (TCP) - agent.exe - 9500",
                "dir=in",
                "action=allow",
                r"program=C:\Apps\Hrafnspan\agent.exe",
                "protocol=tcp",
                "localport=9500",
                "profile=any",
                "enable=yes",
            ]
        );
    }

    #[test]
    fn show_rule_args_query_by_name_only() {
        assert_eq!(
            show_rule_args("Hrafnspan Host (UDP) - agent.exe - 9500"),
            vec![
                "advfirewall",
                "firewall",
                "show",
                "rule",
                "name=Hrafnspan Host (UDP) - agent.exe - 9500",
            ]
        );
    }

    #[test]
    fn allow_command_is_pasteable() {
        let cmd = allow_command(
            r"scripts\allow-firewall.ps1",
            9500,
            Path::new(r"C:\Apps\Hrafnspan\hrafnspan-agent.exe"),
        );
        assert!(cmd.starts_with("powershell -NoProfile -ExecutionPolicy Bypass -File"));
        assert!(cmd.contains(r"-Apply -Port 9500"));
        assert!(cmd.contains("-Exe \"C:\\Apps\\Hrafnspan\\hrafnspan-agent.exe\""));
    }

    #[test]
    fn inbound_state_describes_every_variant() {
        for state in [
            InboundState::Allowed,
            InboundState::Missing,
            InboundState::Unsupported,
            InboundState::Unknown("boom".into()),
        ] {
            assert!(!state.describe().is_empty());
        }
    }
}
