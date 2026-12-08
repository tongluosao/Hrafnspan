//! hrafnspan-service：被控端服务进程。
//!
//! 开关式命令行而非子命令树：--scm 是 SCM 唯一会调用的入口，服务模式与手工模式走同一段守护逻辑（supervise）。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use hrafnspan_common::{init_logging, init_logging_to_file, install_panic_hook};
use hrafnspan_proto::{
    pipe_name, ServiceHello, ServiceMessage, SessionStatus, StartSession, StopSession,
};
use hrafnspan_service::serve::{handle_helper, SessionOptions};
use hrafnspan_service::session::{SessionInfo, SessionState};
use hrafnspan_service::{
    accept_helper, build_command_line, list_sessions, spawn_helper, spawn_helper_plain,
    ManagerConfig, ServiceMode,
};
use tracing::{info, warn};

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-service", about = "Hrafnspan 被控端服务")]
struct Args {
    /// 列出本机所有 Windows 会话（不需要管理员权限）。
    #[arg(long)]
    list_sessions: bool,
    /// 输出包含用户、会话 ID 和锁定状态的结构化本机会话目录。
    #[arg(long)]
    list_sessions_json: bool,

    /// 启用设备会话代理（实验性，需要多会话守护；旧用户监听保持独立）。
    #[arg(long)]
    session_broker_listen: Option<std::net::SocketAddr>,

    /// 设备代理的受限身份目录；必须为绝对路径，拒绝已有宽权限目录。
    #[arg(long)]
    session_broker_data_dir: Option<std::path::PathBuf>,

    /// 建一条 helper 管道并等它连上来（手工模式，不负责拉起 helper）。
    #[arg(long)]
    serve: bool,

    /// 目标会话号；不给就从当前登录会话里自动挑一个。
    #[arg(long)]
    session: Option<u32>,

    /// helper 可执行文件（--serve / --supervise / --scm 都需要）。
    #[arg(long)]
    helper_exe: Option<String>,

    /// 下发给 helper 的监听地址。
    #[arg(long, default_value = "0.0.0.0:9500")]
    listen: String,

    /// 自测：本进程内起服务端与客户端，走一遍完整握手后退出。
    #[arg(long)]
    pipe_selftest: bool,

    /// 诊断：不校验 helper 上报的会话号（自测时 helper 是当前 shell 起的）。
    #[arg(long)]
    any_session: bool,

    /// 下发 StartSession 之后再过这么多秒发送 StopSession（验证停止链路，不需要 SYSTEM）。
    #[arg(long)]
    stop_after: Option<u64>,

    /// 透传给 helper 的单个参数，可重复（例如 --helper-arg --no-auth --helper-arg --capture）。
    /// 一次一个值：要让 --no-auth 这类**前导横线**的值也能透传必须开 allow_hyphen_values，而多值形式会吞掉后面的服务参数。
    #[arg(long = "helper-arg", allow_hyphen_values = true, action = clap::ArgAction::Append)]
    helper_args: Vec<String>,
    /// 启用已配对设备的地址服务。安装时保存到服务配置，运行时传给被控端。
    #[arg(long, value_parser = parse_presence_url)]
    presence: Option<String>,

    /// 透传给被控端：把本会话的监听端口映射到公网（on / off，默认 off）。
    ///
    /// 服务只负责转发；映射仍由 agent 的 direct_upnp 执行。安装时保存，重启服务后生效。
    #[arg(long, default_value = "off")]
    upnp: String,

    /// 安装为 Windows 服务（需要管理员）。
    #[arg(long)]
    install: bool,

    /// 卸载服务（需要管理员）。
    #[arg(long)]
    uninstall: bool,

    /// 安装器卸载：仅删除当前目录所属的服务，保留其他安装。
    #[arg(long, conflicts_with = "uninstall")]
    uninstall_owned: bool,

    /// 打印服务状态（STOPPED / RUNNING / …）。
    #[arg(long)]
    status: bool,

    /// SCM 入口：只能由服务控制管理器调用。
    #[arg(long)]
    scm: bool,

    /// 控制台守护模式：拉起 helper 并在它崩溃后按退避重启（Ctrl+C 结束）。
    #[arg(long)]
    supervise: bool,

    /// 诊断：在当前会话里直接起 helper，而不是走 CreateProcessAsUser（不需要 SYSTEM）。
    #[arg(long)]
    helper_plain: bool,

    /// helper 连续崩溃多少次后放弃重启。
    #[arg(long, default_value_t = 3)]
    max_restarts: u32,

    /// 控制台多会话守护：按本机会话表自动为每个活动会话拉起 helper（需要 SYSTEM，除非 --helper-plain）。
    #[arg(long)]
    sessions: bool,

    /// SCM 模式下按会话表守护多个会话（off 则只守 --session 指定的那一个，或自动挑一个活动会话）。
    #[arg(long, default_value = "on")]
    multi_session: String,

    /// 诊断：用脚本化会话表跑一遍多会话守护（登录→拉起→注销→停止），不需要 SYSTEM 也不需要真的有人登录。
    #[arg(long)]
    sessions_selftest: bool,

    /// 多会话守护轮询会话表的周期（毫秒）。
    #[arg(long, default_value_t = 2000)]
    session_poll_ms: u64,

    /// 自动更新的清单地址（https://… 或 file://…）；留空则不自动检查。
    #[arg(long, default_value = "")]
    update_url: String,

    /// 自动更新的验签公钥（64 位十六进制）；为空时 fail-closed，不做任何检查。
    #[arg(long, default_value = "")]
    update_pubkey: String,

    /// 自动检查更新的周期（秒）；0 表示只在启动时查一次。
    #[arg(long, default_value_t = 21600)]
    update_interval_secs: u64,
}

fn parse_presence_url(value: &str) -> std::result::Result<String, String> {
    let url = url::Url::parse(value)
        .map_err(|_| "设备地址服务需要有效的 HTTP 或 HTTPS 地址".to_string())?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("设备地址服务地址不能包含账号、查询参数或片段".into());
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn helper_arguments(args: &Args) -> Vec<String> {
    let mut forwarded = args.helper_args.clone();
    if let Some(url) = &args.presence {
        forwarded.extend(["--presence".to_string(), url.clone()]);
    }
    if !args.upnp.eq_ignore_ascii_case("off") {
        forwarded.extend(["--upnp".to_string(), args.upnp.clone()]);
    }
    forwarded
}

/// Persist runtime settings in SCM's ImagePath. Re-parsing the installed command
/// must reproduce the helper/listen/session configuration supplied at install.
fn installed_arguments(args: &Args) -> Result<Vec<String>> {
    parse_switch("--multi-session", &args.multi_session)?;
    parse_switch("--upnp", &args.upnp)?;
    let mut extra = vec![
        "--listen".into(),
        args.listen.clone(),
        "--multi-session".into(),
        args.multi_session.clone(),
        "--max-restarts".into(),
        args.max_restarts.to_string(),
        "--session-poll-ms".into(),
        args.session_poll_ms.to_string(),
    ];
    if let Some(listen) = args.session_broker_listen {
        extra.extend(["--session-broker-listen".into(), listen.to_string()]);
    }
    if let Some(dir) = &args.session_broker_data_dir {
        extra.extend([
            "--session-broker-data-dir".into(),
            dir.display().to_string(),
        ]);
    }
    if let Some(exe) = &args.helper_exe {
        extra.extend(["--helper-exe".into(), exe.clone()]);
    }
    if let Some(session) = args.session {
        extra.extend(["--session".into(), session.to_string()]);
    }
    for value in &args.helper_args {
        extra.push(format!("--helper-arg={value}"));
    }
    if let Some(url) = &args.presence {
        extra.extend(["--presence".into(), url.clone()]);
    }
    if !args.upnp.eq_ignore_ascii_case("off") {
        extra.extend(["--upnp".into(), args.upnp.clone()]);
    }
    let url = args.update_url.trim();
    let pubkey = args.update_pubkey.trim();
    if !url.is_empty() && !pubkey.is_empty() {
        extra.extend([
            "--update-url".into(),
            url.into(),
            "--update-pubkey".into(),
            pubkey.into(),
            "--update-interval-secs".into(),
            args.update_interval_secs.to_string(),
        ]);
    } else if !url.is_empty() || !pubkey.is_empty() {
        warn!(
            event = "service_install_update_ignored",
            "更新地址与公钥必须同时提供，已忽略更新配置"
        );
    }
    Ok(extra)
}

fn main() -> Result<()> {
    // 先解析参数再初始化日志：服务模式没有控制台，日志要落文件而不是 stderr。
    let args = Args::parse();
    let mut log_file = None;
    if args.scm || args.supervise || args.sessions {
        log_file = init_logging_to_file("Hrafnspan");
    } else {
        init_logging();
    }
    install_panic_hook("Hrafnspan");
    if let Some(path) = &log_file {
        info!(event = "service_log", path = %path.display(), "服务日志写入文件");
    }

    // 长驻模式下顺带跑更新检查：只下载并暂存（写 pending.json），不安装。
    // 放在最前面：--serve 等分支会在下面直接 return，晚了就永远轮不到。
    // 短命令（--status/--install/--list-sessions…）不进这里，不拖慢退出。
    if args.sessions || args.serve || args.scm || args.supervise {
        spawn_update_loop(&args);
    }

    // 安装/卸载/查询要在建 tokio 运行时之前完成：它们不跑异步逻辑，
    // 而且失败时要能立刻给出面向人的错误。
    if args.install {
        let exe = std::env::current_exe().context("取自身路径失败")?;
        let extra = installed_arguments(&args)?;
        return hrafnspan_service::install(&exe, &extra);
    }
    if args.uninstall {
        return hrafnspan_service::uninstall();
    }
    if args.uninstall_owned {
        return hrafnspan_service::uninstall_owned();
    }
    if args.status {
        println!("{}", hrafnspan_service::query_state()?);
        return Ok(());
    }

    if args.list_sessions || args.list_sessions_json {
        return print_sessions(args.list_sessions_json);
    }
    if args.pipe_selftest {
        let rt = runtime()?;
        return rt.block_on(pipe_selftest());
    }
    if args.serve {
        let rt = runtime()?;
        return rt.block_on(serve(args));
    }
    if args.sessions_selftest {
        let rt = runtime()?;
        return rt.block_on(sessions_selftest(&args));
    }
    if args.sessions {
        let cfg = manager_config(&args)?;
        info!(
            event = "service_sessions_start",
            listen_base = cfg.listen_base,
            plain = cfg.plain,
            poll_ms = cfg.poll.as_millis() as u64,
            "控制台多会话守护启动"
        );
        let rt = runtime()?;
        let stop = Arc::new(AtomicBool::new(false));
        return rt.block_on(async move {
            tokio::select! {
                r = hrafnspan_service::manager::run(cfg, stop) => r.map(|_| ()),
                _ = tokio::signal::ctrl_c() => {
                    warn!(event = "service_ctrl_c", "收到 Ctrl+C，停止多会话守护");
                    Ok(())
                }
            }
        });
    }
    if args.scm {
        let mode = service_mode(&args)?;
        match &mode {
            ServiceMode::Single(cfg) => info!(
                event = "service_scm_start",
                mode = "single",
                session = cfg.session,
                listen = cfg.listen,
                "SCM 入口启动"
            ),
            ServiceMode::Multi(cfg) => info!(
                event = "service_scm_start",
                mode = "multi",
                listen_base = cfg.listen_base,
                "SCM 入口启动（按会话表守护）"
            ),
        }
        return hrafnspan_service::run_dispatcher(mode);
    }
    if args.supervise {
        let cfg = supervise_config(&args)?;
        info!(
            event = "service_supervise_start",
            session = cfg.session,
            listen = cfg.listen,
            plain = cfg.plain,
            max_restarts = cfg.max_restarts,
            "控制台守护模式启动"
        );
        let rt = runtime()?;
        let stop = Arc::new(AtomicBool::new(false));
        return rt.block_on(async move {
            tokio::select! {
                r = hrafnspan_service::supervise(cfg, stop) => r,
                _ = tokio::signal::ctrl_c() => {
                    warn!(event = "service_ctrl_c", "收到 Ctrl+C，停止守护");
                    Ok(())
                }
            }
        });
    }

    bail!("没有指定动作：用 --list-sessions / --serve / --supervise / --install / --uninstall / --status，见 --help")
}

/// 起一个后台线程做周期性更新检查（检查、下载、校验、写 pending.json）。
/// 刻意不在服务进程里"安装"更新：服务以 SYSTEM 运行，安装留给用户会话里的安装器（`hrafnspan-setup --apply-pending`）。
fn spawn_update_loop(args: &Args) {
    use hrafnspan_update::{StageOutcome, StageRequest, Version};

    let url = args.update_url.trim().to_string();
    let pubkey = args.update_pubkey.trim().to_string();
    if url.is_empty() || pubkey.is_empty() {
        return;
    }
    let current = match Version::parse(env!("CARGO_PKG_VERSION")) {
        Ok(v) => v,
        Err(e) => {
            warn!(event = "update_bad_version", error = %e, "自身版本号不合法，跳过自动更新");
            return;
        }
    };
    let once = args.update_interval_secs == 0;
    // 周期下限 60 秒：更新检查要下载几十 MB，配成 5 秒只会把服务器和自己都拖垮。
    let interval = std::time::Duration::from_secs(args.update_interval_secs.max(60));
    info!(
        event = "update_loop_start",
        url,
        interval_secs = if once { 0 } else { interval.as_secs() },
        once,
        "自动更新检查已启动（只暂存，不安装）"
    );

    // 线程名带 update：日志里能一眼看出是更新线程，不是会话守护。
    let spawned = std::thread::Builder::new()
        .name("update-loop".to_string())
        .spawn(move || loop {
            let dir = hrafnspan_update::default_updates_dir();
            let req = StageRequest {
                current,
                manifest_url: &url,
                pubkey_hex: &pubkey,
                updates_dir: &dir,
                last_seen: None,
                allow_insecure: false,
            };
            match hrafnspan_update::check_and_stage(&req) {
                Ok(StageOutcome::Staged {
                    version,
                    package,
                    sha256,
                }) => info!(
                    event = "update_staged",
                    version = %version,
                    package = %package.display(),
                    sha256,
                    "已下载并校验新版本，等下次启动应用"
                ),
                Ok(StageOutcome::UpToDate { current, remote }) => tracing::debug!(
                    event = "update_up_to_date",
                    %current,
                    %remote,
                    "已是最新版本"
                ),
                Ok(StageOutcome::DowngradeBlocked {
                    current,
                    remote,
                    seen,
                }) => warn!(
                    event = "update_downgrade_blocked",
                    %current,
                    %remote,
                    %seen,
                    "拒绝把版本降级"
                ),
                Ok(StageOutcome::TooOld {
                    current,
                    min_supported,
                }) => warn!(
                    event = "update_too_old",
                    %current,
                    %min_supported,
                    "版本过旧，需要完整重装"
                ),
                Err(e) => {
                    warn!(event = "update_check_failed", error = %e, "检查更新失败，忽略本次")
                }
            }
            if once {
                break;
            }
            std::thread::sleep(interval);
        });
    if let Err(e) = spawned {
        warn!(event = "update_loop_spawn_failed", error = %e, "更新检查线程起不来");
    }
}

/// 服务运行形态：默认按会话表守护多个会话，显式 --session 或 --multi-session off 时退回单会话。
fn service_mode(args: &Args) -> Result<ServiceMode> {
    let multi = parse_switch("--multi-session", &args.multi_session)?;
    anyhow::ensure!(
        args.session_broker_listen.is_none() || (multi && args.session.is_none()),
        "设备会话代理需要多会话守护，不能固定 --session"
    );
    if multi && args.session.is_none() {
        return Ok(ServiceMode::Multi(manager_config(args)?));
    }
    Ok(ServiceMode::Single(supervise_config(args)?))
}

fn parse_switch(name: &str, raw: &str) -> Result<bool> {
    match raw.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" | "" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        other => bail!("{name} 只能是 on / off，收到 {other}"),
    }
}

/// 多会话守护的配置。会话号不在这里定：每个活动会话一个守护，端口与管道名由会话号派生。
fn manager_config(args: &Args) -> Result<ManagerConfig> {
    anyhow::ensure!(
        args.session_broker_listen.is_some() || args.session_broker_data_dir.is_none(),
        "身份目录需要同时配置会话代理监听地址"
    );
    let broker = args
        .session_broker_listen
        .map(|listen| hrafnspan_service::broker::BrokerConfig {
            listen,
            data_dir: args.session_broker_data_dir.clone().unwrap_or_else(|| {
                std::env::var_os("ProgramData")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| std::path::PathBuf::from(r"C:\ProgramData"))
                    .join("Hrafnspan-Broker")
            }),
        });
    let helper_exe = match &args.helper_exe {
        Some(exe) => exe.clone(),
        None => sibling_agent().context(
            "--sessions / --sessions-selftest 需要 --helper-exe 指向 hrafnspan-agent.exe",
        )?,
    };
    Ok(ManagerConfig {
        registry: broker
            .as_ref()
            .map(|_| hrafnspan_service::session_registry::SessionRegistry::new()),
        broker,
        helper_exe,
        helper_args: helper_arguments(args),
        listen_base: args.listen.clone(),
        max_restarts: args.max_restarts,
        plain: args.helper_plain,
        poll: Duration::from_millis(args.session_poll_ms),
    })
}

/// helper 默认就是同目录下的 hrafnspan-agent.exe：安装器把它们放在一起，用户不该还要记住路径。
fn sibling_agent() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let candidate = exe.parent()?.join("hrafnspan-agent.exe");
    candidate.exists().then(|| candidate.display().to_string())
}

/// 脚本化会话表的多会话自测：登录进来 → helper 被拉起 → 会话消失 → helper 被停。
/// 会话表由闭包给，整条编排路径（plan → supervise → 管道 → StopSession）都能在普通权限下跑通。
async fn sessions_selftest(args: &Args) -> Result<()> {
    let mut cfg = manager_config(args)?;
    // 自测永远在当前会话里起 helper：CreateProcessAsUser 需要 SYSTEM，自测不该要求提权。
    cfg.plain = true;
    cfg.poll = Duration::from_millis(if args.session_poll_ms == 2000 {
        200
    } else {
        args.session_poll_ms.clamp(50, 1000)
    });
    info!(
        event = "sessions_selftest_start",
        helper = cfg.helper_exe,
        listen_base = cfg.listen_base,
        poll_ms = cfg.poll.as_millis() as u64,
        "多会话自测开始"
    );
    // 会话 7 实际会用到的监听地址：端口 = 基端口 + 7。
    let listen = hrafnspan_service::sessionmgr::session_listen(&cfg.listen_base, 7)
        .map_err(|e| anyhow::anyhow!(e))?;
    // 真的去连一下：能连上才说明 helper 已经在那个端口上监听，而不只是「进程起来了」。
    // 只有端口探测能把「服务下发了地址」和「helper 照做了」这两件事连起来。
    let probed = Arc::new(AtomicBool::new(false));
    let probe_flag = probed.clone();
    let probe_addr = listen.clone();
    let mut ticks = 0u32;
    let stats =
        hrafnspan_service::manager::run_with(cfg, Arc::new(AtomicBool::new(false)), move || {
            ticks += 1;
            let active = || {
                Some(Ok(vec![SessionInfo {
                    id: 7,
                    name: "selftest".to_string(),
                    state: SessionState::Active,
                }]))
            };
            // 第 1..=5 轮：会话 7 处于活动状态，helper 有时间连管道并开始监听。
            if ticks <= 5 {
                // 第 2..=4 轮里顺带探一次端口（此时 helper 应该已经在监听了）。
                if (2..=4).contains(&ticks) {
                    if let Ok(sock) = probe_addr.parse() {
                        if std::net::TcpStream::connect_timeout(&sock, Duration::from_millis(300))
                            .is_ok()
                        {
                            probe_flag.store(true, Ordering::SeqCst);
                        }
                    }
                }
                return active();
            }
            // 第 6..=10 轮：会话消失（注销）。留出时间让 helper 收尾退出。
            if ticks <= 10 {
                return Some(Ok(Vec::new()));
            }
            // 之后结束轮询，守护收尾退出。
            None
        })
        .await?;
    let reachable = probed.load(Ordering::SeqCst);
    println!("listen probe: {}", if reachable { "ok" } else { "failed" });
    println!(
        "sessions selftest ok: started={} stopped={} listen={} reachable={}",
        stats.started, stats.stopped, listen, reachable
    );
    if !reachable {
        bail!("helper 没有在 {listen} 上监听（端口探测失败），拉起链路是断的");
    }
    if stats.started != 1 || stats.stopped != 1 {
        bail!(
            "多会话自测结果不符合预期：started={} stopped={}（应为 1/1）",
            stats.started,
            stats.stopped
        );
    }
    Ok(())
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("创建 tokio 运行时")
}

/// 守护/服务模式的配置。没给 --session 时自动挑一个「正在用的」会话：服务自己跑在 Session 0，
/// 把 0 当成目标会话会让 helper 在没有桌面的会话里启动。
fn supervise_config(args: &Args) -> Result<hrafnspan_service::SuperviseConfig> {
    let helper_exe = args
        .helper_exe
        .clone()
        .context("--supervise / --scm 需要 --helper-exe 指向 hrafnspan-agent.exe")?;
    let session = match args.session {
        Some(id) => id,
        None => list_sessions()?
            .into_iter()
            .find(|s| s.wants_helper())
            .map(|s| s.id)
            .context("没有活动会话可以拉起 helper（用户还没登录？）")?,
    };
    // u32::MAX 是给 supervise 的「不校验会话号」哨兵，管道名仍需一个确定值。
    let checked = if args.any_session { u32::MAX } else { session };
    Ok(hrafnspan_service::SuperviseConfig {
        registry: None,
        session: checked,
        pipe: pipe_name(if args.any_session { 0 } else { session }),
        listen: args.listen.clone(),
        helper_exe,
        helper_args: helper_arguments(args),
        plain: args.helper_plain,
        max_restarts: args.max_restarts,
    })
}

fn print_sessions(as_json: bool) -> Result<()> {
    let details = hrafnspan_service::session::list_session_details().context("枚举会话失败")?;
    if as_json {
        let sessions: Vec<_> = details.iter().map(|entry| serde_json::json!({
            "id":entry.session.id,"name":entry.session.name,"state":entry.session.state.as_str(),
            "username":entry.username,"domain":entry.domain,"locked":entry.locked,
            "owner":entry.owner,"logonTime":entry.logon_time.map(|time|time.to_string()),
            "helperEligible":entry.session.wants_helper() && entry.username.is_some(),
        })).collect();
        println!("{}", serde_json::json!({"sessions":sessions}));
        return Ok(());
    }
    let sessions: Vec<_> = details.iter().map(|entry| &entry.session).collect();
    if sessions.is_empty() {
        println!("没有枚举到会话");
        return Ok(());
    }
    println!("共 {} 个会话", sessions.len());
    for s in &sessions {
        // 手写对齐而不是引第三方表格库：这里只有三列。
        println!(
            "  session={:<3} state={:<13} helper={:<3} name={}",
            s.id,
            s.state.as_str(),
            if s.wants_helper() { "yes" } else { "no" },
            s.name
        );
    }
    Ok(())
}

async fn serve(args: Args) -> Result<()> {
    let session = args.session.unwrap_or(0);
    let name = pipe_name(session);
    if let Some(exe) = &args.helper_exe {
        // --helper 在被控端是 on/off 开关：漏掉 on 会让 clap 把下一个选项当成它的值。
        let mut helper_args = vec![
            "--helper".to_string(),
            "on".to_string(),
            "--pipe".to_string(),
            name.clone(),
        ];
        helper_args.extend(helper_arguments(&args));
        info!(
            event = "service_spawn",
            session, exe, "在用户会话里拉起 helper"
        );
        let cmd = build_command_line(exe, &helper_args);
        info!(event = "service_spawn_cmd", cmd, "helper 命令行");
        // --helper-plain 是手工/诊断模式：在当前会话里直接起 helper，不需要 SYSTEM 提权。
        let spawned = if args.helper_plain {
            spawn_helper_plain(exe, &helper_args)
        } else {
            spawn_helper(session, exe, &helper_args)
        };
        match spawned {
            Ok(pid) => info!(event = "service_spawned", pid, "helper 已启动"),
            Err(e) => {
                warn!(event = "service_spawn_failed", error = %e, "拉起 helper 失败")
            }
        }
    }

    info!(event = "service_wait", pipe = name, "等待 helper 连接管道");
    let conn = accept_helper(&name, 0).await?;
    let deadline = args
        .stop_after
        .map(|secs| tokio::time::Instant::now() + Duration::from_secs(secs));
    let opts = SessionOptions {
        registry: None,
        expected_pid: None,
        listen: &args.listen,
        expected_session: if args.any_session {
            None
        } else {
            Some(session)
        },
        deadline,
        stopping: None,
    };
    let outcome = handle_helper(conn, opts).await?;
    info!(event = "service_serve_end", outcome = ?outcome, "服务侧会话结束");
    Ok(())
}

/// 本进程内跑一遍握手：不需要 SYSTEM，也不占端口，只为了验证管道 + 帧格式两端一致。
async fn pipe_selftest() -> Result<()> {
    let name = format!(r"\\.\pipe\hrafnspan.selftest.{}", std::process::id());
    info!(event = "selftest_start", pipe = name, "管道自测开始");

    let server = tokio::spawn({
        let name = name.clone();
        async move {
            let mut conn = accept_helper(&name, 0).await?;
            let hello = conn.recv().await?;
            let ServiceMessage::Hello(h) = hello else {
                anyhow::bail!("服务端收到的第一条不是 Hello");
            };
            anyhow::ensure!(h.session_id == 7, "会话号不对: {}", h.session_id);
            conn.send(&ServiceMessage::StartSession(StartSession::new(
                "0.0.0.0:9500",
            )))
            .await?;
            let status = conn.recv().await?;
            anyhow::ensure!(matches!(status, ServiceMessage::Status(_)), "没收到心跳");
            conn.send(&ServiceMessage::StopSession(StopSession::new("自测结束")))
                .await?;
            Ok::<_, anyhow::Error>(h.pid)
        }
    });

    // 服务端建管道是异步的，客户端要重试：这是真实部署里也会遇到的时序（helper 可能先起）。
    let mut client = None;
    for _ in 0..50 {
        match hrafnspan_service::connect_to_service(&name) {
            Ok(c) => {
                client = Some(c);
                break;
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    let mut client = client.context("2 秒内没能连上自测管道")?;

    client
        .send(&ServiceMessage::Hello(ServiceHello::new(
            7,
            std::process::id(),
            "selftest",
        )))
        .await?;
    let started = client.recv().await?;
    let ServiceMessage::StartSession(s) = started else {
        bail!("客户端收到的第一条不是 StartSession");
    };
    info!(
        event = "selftest_start_session",
        listen = s.listen_addr,
        "收到监听地址"
    );
    client
        .send(&ServiceMessage::Status(SessionStatus::new(1, 60, 8000)))
        .await?;
    let stop = client.recv().await?;
    let ServiceMessage::StopSession(stop) = stop else {
        bail!("客户端没收到 StopSession");
    };

    let pid = server.await.context("服务端任务 panic")??;
    println!(
        "pipe selftest ok: session=7 pid={pid} reason={}",
        stop.reason
    );
    Ok(())
}

#[cfg(test)]
mod installation_tests {
    use super::*;

    #[test]
    fn installed_broker_configuration_survives_scm_roundtrip_and_rejects_fixed_session() {
        let args = Args::try_parse_from([
            "service",
            "--install",
            "--session-broker-listen",
            "127.0.0.1:19590",
            "--session-broker-data-dir",
            r"C:\ProgramData\Hrafnspan Broker",
        ])
        .unwrap();
        let installed = Args::try_parse_from(
            ["service".to_string(), "--scm".to_string()]
                .into_iter()
                .chain(installed_arguments(&args).unwrap()),
        )
        .unwrap();
        assert_eq!(installed.session_broker_listen, args.session_broker_listen);
        assert_eq!(
            installed.session_broker_data_dir,
            args.session_broker_data_dir
        );
        let invalid = Args::try_parse_from([
            "service",
            "--scm",
            "--session",
            "1",
            "--session-broker-listen",
            "127.0.0.1:19590",
        ])
        .unwrap();
        assert!(service_mode(&invalid).is_err());
    }

    #[test]
    fn scm_command_preserves_runtime_configuration_and_hyphenated_helper_values() {
        let original = Args::try_parse_from([
            "service",
            "--install",
            "--listen",
            "127.0.0.1:19603",
            "--helper-exe",
            r"C:\Program Files\Hrafnspan\hrafnspan-agent.exe",
            "--helper-arg=--capture",
            "--helper-arg=dxgi",
            "--helper-arg=--input",
            "--helper-arg=dry-run",
            "--session",
            "1",
            "--multi-session",
            "off",
            "--max-restarts",
            "7",
            "--session-poll-ms",
            "750",
            "--presence",
            "https://example.com",
            "--upnp",
            "on",
        ])
        .unwrap();
        let installed = Args::try_parse_from(
            ["service".to_string(), "--scm".to_string()]
                .into_iter()
                .chain(installed_arguments(&original).unwrap()),
        )
        .unwrap();
        assert!(installed.scm && !installed.install);
        assert_eq!(installed.listen, original.listen);
        assert_eq!(installed.helper_exe, original.helper_exe);
        assert_eq!(installed.helper_args, original.helper_args);
        assert_eq!(installed.session, Some(1));
        assert_eq!(installed.multi_session, "off");
        assert_eq!(installed.max_restarts, 7);
        assert_eq!(installed.session_poll_ms, 750);
        assert_eq!(installed.upnp, "on");
        assert!(helper_arguments(&installed).contains(&"--upnp".to_string()));
        assert_eq!(helper_arguments(&installed), helper_arguments(&original));
    }
}
