//! 提权采集助手 / 服务入口：probe、capture、spawn、watch、helper（安全桌面串流）、install/uninstall/service。
//! 产品路径由服务自动驱动，这些子命令主要给诊断用。

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;

use hrafnspan_elevate::{desk, helper, inject, log_line, png, shot, svc, token};

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-elevate", version, about = "安全桌面采集与注入")]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// 打印当前会话的桌面/输出/采集能力（不改变任何状态）
    Probe {
        /// 采集尝试的超时
        #[arg(long, default_value_t = 1500)]
        timeout_ms: u32,
    },
    /// 在（子进程被放进来的）桌面上采一帧、可选注入一次点击
    Capture {
        #[arg(long)]
        png: PathBuf,
        #[arg(long)]
        click: Option<String>,
        /// 采完后按一次键，例如 esc（等价于 UAC 的「否/取消」）、alt-n、enter
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        log: Option<PathBuf>,
        /// 要求当前线程必须在安全桌面上；不满足就退出码 3，不做"采了普通桌面还报成功"
        #[arg(long, default_value_t = false)]
        expect_secure: bool,
    },
    /// 取 SYSTEM 令牌并把 capture 子进程放到安全桌面上（必须在 SYSTEM 下运行）
    Spawn {
        #[arg(long)]
        session: Option<u32>,
        #[arg(long)]
        png: PathBuf,
        #[arg(long)]
        click: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        log: Option<PathBuf>,
        #[arg(long, default_value = token::WINLOGON_DESKTOP)]
        desktop: String,
    },
    /// 守护循环：看到安全桌面就起一次助手
    Watch {
        #[arg(long)]
        session: Option<u32>,
        #[arg(long)]
        out_dir: Option<PathBuf>,
        #[arg(long)]
        click: Option<String>,
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        log: Option<PathBuf>,
        /// 只跑一轮（采到一次就退出）
        #[arg(long, default_value_t = false)]
        once: bool,
        /// 串流目标帧率（助手再钳到 15..=30）
        #[arg(long, default_value_t = helper::DEFAULT_FPS)]
        fps: u32,
        /// 是否允许注入 Ctrl+Alt+Del：--sas off 关掉
        #[arg(long, default_value = "on")]
        sas: String,
    },
    /// 安全桌面串流助手：持续采帧写共享内存 + 控制管道收注入（由服务以 SYSTEM 派生）
    Helper {
        #[arg(long)]
        session: u32,
        /// 画面期随机数，十六进制（与服务写进 episode.json 的值一致）
        #[arg(long)]
        nonce: String,
        #[arg(long)]
        out_dir: PathBuf,
        #[arg(long, default_value_t = helper::DEFAULT_FPS)]
        fps: u32,
        /// 是否允许注入 Ctrl+Alt+Del：off 关掉
        #[arg(long, default_value = "on")]
        sas: String,
    },
    /// Privileged input on the interactive Default desktop (service-owned).
    InputHelper {
        #[arg(long)]
        session: u32,
        #[arg(long)]
        nonce: String,
        #[arg(long)]
        out_dir: PathBuf,
    },
    /// 注册服务（需要管理员）
    Install {
        #[arg(long)]
        exe: Option<PathBuf>,
        /// 注册后立即启动（安装包用；e2e 脚本不带这个参数，它自己 sc start）
        #[arg(long)]
        start: bool,
    },
    /// 注销服务（需要管理员；没装过也算成功）
    Uninstall,
    /// SCM 入口（由服务控制管理器调用，不要手工执行）
    Service,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let code = match run(args)? {
        true => 0,
        false => 3,
    };
    std::process::exit(code);
}

fn run(args: Args) -> Result<bool> {
    match args.command {
        Command::InputHelper {
            session,
            nonce,
            out_dir,
        } => {
            hrafnspan_elevate::desktop_input::run(
                session,
                u64::from_str_radix(&nonce, 16)?,
                &out_dir,
            )?;
            Ok(true)
        }
        Command::Probe { timeout_ms } => probe(timeout_ms),
        Command::Capture {
            png,
            click,
            key,
            log,
            expect_secure,
        } => capture(
            &png,
            click.as_deref(),
            key.as_deref(),
            log.as_deref(),
            expect_secure,
        ),
        Command::Spawn {
            session,
            png,
            click,
            key,
            log,
            desktop,
        } => spawn(
            session,
            &png,
            click.as_deref(),
            key.as_deref(),
            log.as_deref(),
            &desktop,
        ),
        Command::Watch {
            session,
            out_dir,
            click,
            key,
            log,
            once,
            fps,
            sas,
        } => {
            let out_dir = out_dir.unwrap_or_else(hrafnspan_elevate::default_out_dir);
            let log = log.unwrap_or_else(|| out_dir.join("elevate.jsonl"));
            let key = match key {
                Some(spec) => Some((spec.clone(), inject::parse_key(&spec)?)),
                None => None,
            };
            let cfg = svc::WatchConfig {
                session,
                out_dir,
                click: click.as_deref().map(inject::parse_xy).transpose()?,
                key,
                log,
                once,
                fps,
                sas: parse_sas(&sas)?,
            };
            eprintln!(
                "watch: out_dir={} log={} once={}",
                cfg.out_dir.display(),
                cfg.log.display(),
                once
            );
            svc::watch(&cfg)?;
            Ok(true)
        }
        Command::Helper {
            session,
            nonce,
            out_dir,
            fps,
            sas,
        } => {
            let nonce = u64::from_str_radix(nonce.trim(), 16)
                .with_context(|| format!("--nonce {nonce:?} 不是十六进制"))?;
            let opts = helper::HelperOptions {
                session,
                nonce,
                out_dir,
                max_fps: fps,
                sas_enabled: parse_sas(&sas)?,
            };
            eprintln!(
                "helper: session={} nonce={nonce:x} out_dir={} fps={} sas={}",
                opts.session,
                opts.out_dir.display(),
                opts.fps(),
                opts.sas_enabled
            );
            helper::run(opts)?;
            Ok(true)
        }
        Command::Install { exe, start } => {
            let exe = exe.map(Ok).unwrap_or_else(std::env::current_exe)?;
            svc::install(&exe)?;
            println!(
                "install: service={} exe={}",
                svc::SERVICE_NAME,
                exe.display()
            );
            if start {
                svc::start()?;
                println!("install: service={} 已启动", svc::SERVICE_NAME);
            }
            Ok(true)
        }
        Command::Uninstall => {
            svc::uninstall()?;
            println!(
                "uninstall: service={} 已注销（不存在也算成功）",
                svc::SERVICE_NAME
            );
            Ok(true)
        }
        Command::Service => {
            svc::run_service()?;
            Ok(true)
        }
    }
}

/// 命令行只接受 on/off 两种写法，其它值直接报错——静默取默认会让"我明明关了 SAS"变成悬案。
fn parse_sas(text: &str) -> Result<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" | "1" | "true" | "yes" => Ok(true),
        "off" | "0" | "false" | "no" => Ok(false),
        other => Err(anyhow::anyhow!(
            "--sas 只接受 on/off，收到 {other:?}（服务侧同名环境变量是 HRAFNSPAN_ELEVATE_SAS）"
        )),
    }
}

/// probe 的价值：在不需要任何特权的会话里，把"能看见什么 / 看不见什么"钉成证据。
/// 尤其是 OpenDesktop("Winlogon") 的错误码——它就是"必须拿 SYSTEM"的那条硬证据。
fn probe(timeout_ms: u32) -> Result<bool> {
    let input = desk::input_desktop_name();
    let thread = desk::thread_desktop_name();
    let (winlogon_ok, winlogon_err) = match desk::open("Winlogon") {
        Ok(handle) => {
            // SAFETY: 句柄由 open() 得到，这里只关一次。
            unsafe {
                use windows::Win32::System::StationsAndDesktops::CloseDesktop;
                let _ = CloseDesktop(handle);
            }
            (true, None)
        }
        Err(e) => (false, Some(e.to_string())),
    };
    let outputs = hrafnspan_capture::dxgi::list_outputs()
        .map(|list| list.len())
        .unwrap_or(0);
    let (grab_ok, grab_err) = match shot::grab(timeout_ms) {
        Ok(s) => (
            Some(json!({
                "backend": s.backend,
                "width": s.width,
                "height": s.height,
                "blank": s.is_blank(),
                "fallback_reason": s.fallback_reason,
            })),
            None,
        ),
        Err(e) => (None, Some(e.to_string())),
    };

    let line = json!({
        "event": "probe",
        "when": svc::iso_utc(),
        "session": token::console_session(),
        "input_desktop": input,
        "thread_desktop": thread,
        "winlogon_open_ok": winlogon_ok,
        "winlogon_open_error": winlogon_err,
        "dxgi_outputs": outputs,
        "grab": grab_ok,
        "grab_error": grab_err,
    });
    println!("{}", serde_json::to_string_pretty(&line)?);
    Ok(true)
}

/// 助手本体：站在这块桌面上采一帧，落 PNG，可选点一下。
fn capture(
    png_path: &std::path::Path,
    click: Option<&str>,
    key: Option<&str>,
    log: Option<&std::path::Path>,
    expect_secure: bool,
) -> Result<bool> {
    // 服务派生的助手已由 lpDesktop 落在 winsta0\\Winlogon 上；从管理员 shell 直接 spawn 的助手落在 Default，
    // 这里主动切到输入桌面，能打开就切过去再采，采不到如实报错。
    let mut attach: Option<serde_json::Value> = None;
    if expect_secure {
        let input = desk::input_desktop_name();
        if input.as_deref().is_some_and(desk::is_secure)
            && !desk::thread_desktop_name()
                .as_deref()
                .is_some_and(desk::is_secure)
        {
            match input
                .as_deref()
                .map(|name| desk::open(name).and_then(desk::set_thread))
            {
                Some(Ok(())) => attach = Some(json!({"ok": true, "desktop": input})),
                Some(Err(e)) => {
                    attach = Some(json!({"ok": false, "desktop": input, "error": e.to_string()}))
                }
                None => {}
            }
        }
    }
    let thread_desktop = desk::thread_desktop_name();
    let on_secure = thread_desktop.as_deref().is_some_and(desk::is_secure);
    if expect_secure && !on_secure {
        let line = json!({
            "event": "secure_capture_rejected",
            "when": svc::iso_utc(),
            "thread_desktop": thread_desktop,
            "attach": attach,
            "error": "要求安全桌面，但本线程不在安全桌面上（也切不过去）",
        });
        if let Some(log) = log {
            log_line(log, line.clone());
        }
        println!("{line}");
        return Ok(false);
    }

    let started = std::time::Instant::now();
    let frame = match shot::grab(2000) {
        Ok(frame) => frame,
        Err(e) => {
            // 失败也要落一行日志：助手以 CREATE_NO_WINDOW 起在 Winlogon 桌面上、stderr 没有接收者，
            // 不写日志就只剩退出码 1，分不清是 DXGI 不产帧、GDI BitBlt 失败还是桌面不该采。
            let line = json!({
                "event": "secure_capture_failed",
                "when": svc::iso_utc(),
                "phase": "grab",
                "thread_desktop": thread_desktop,
                "on_secure_desktop": on_secure,
                "expect_secure": expect_secure,
                "error": format!("{e:#}"),
                "session": token::session_of(std::process::id()),
            });
            if let Some(log) = log {
                log_line(log, line.clone());
            }
            println!("{line}");
            return Err(e.context("安全桌面采集失败"));
        }
    };
    let bytes = png::encode(frame.width, frame.height, frame.stride, &frame.bgra);
    if let Some(parent) = png_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    if let Err(e) = std::fs::write(png_path, &bytes) {
        let line = json!({
            "event": "secure_capture_failed",
            "when": svc::iso_utc(),
            "phase": "write_png",
            "png": png_path.display().to_string(),
            "error": format!("{e:#}"),
            "session": token::session_of(std::process::id()),
        });
        if let Some(log) = log {
            log_line(log, line.clone());
        }
        println!("{line}");
        return Err(anyhow::Error::new(e).context(format!("写 PNG 失败：{}", png_path.display())));
    }

    let mut click_report = serde_json::Value::Null;
    if let Some(text) = click {
        let (x, y) = inject::parse_xy(text)?;
        match inject::click(x, y) {
            Ok(backend) => {
                click_report = json!({"x": x, "y": y, "backend": backend, "ok": true});
            }
            Err(e) => {
                click_report = json!({"x": x, "y": y, "ok": false, "error": e.to_string()});
            }
        }
    }

    // 按键放在采图之后：先留证再动作，这样即使按键把对话框关掉了，PNG 已经是"看得见"的证据。
    let mut key_report = serde_json::Value::Null;
    if let Some(spec) = key {
        match inject::parse_key(spec).and_then(|press| inject::key(&press).map(|b| (press, b))) {
            Ok((press, backend)) => {
                key_report = json!({
                    "spec": spec,
                    "vk": press.vk,
                    "alt": press.alt,
                    "backend": backend,
                    "ok": true,
                });
            }
            Err(e) => key_report = json!({"spec": spec, "ok": false, "error": e.to_string()}),
        }
    }

    let line = json!({
        "event": "secure_capture",
        "when": svc::iso_utc(),
        "thread_desktop": thread_desktop,
        "on_secure_desktop": on_secure,
        "attach": attach,
        "backend": frame.backend,
        "fallback_reason": frame.fallback_reason,
        "width": frame.width,
        "height": frame.height,
        "blank": frame.is_blank(),
        "png": png_path.display().to_string(),
        "png_bytes": bytes.len(),
        "click": click_report,
        "key": key_report,
        "elapsed_ms": started.elapsed().as_millis() as u64,
        "session": token::session_of(std::process::id()),
    });
    if let Some(log) = log {
        log_line(log, line.clone());
    }
    println!("{}", serde_json::to_string_pretty(&line)?);
    Ok(true)
}

/// SYSTEM 侧诊断入口：不要经过服务，直接起一次助手（服务用的是同一套函数）。
fn spawn(
    session: Option<u32>,
    png_path: &std::path::Path,
    click: Option<&str>,
    key: Option<&str>,
    log: Option<&std::path::Path>,
    desktop: &str,
) -> Result<bool> {
    let session = match session {
        Some(session) => session,
        None => token::console_session().context("没有活动控制台会话，请用 --session 指定")?,
    };
    let winlogon_pid = token::process_in_session(token::WINLOGON_EXE, session)?
        .with_context(|| format!("会话 {session} 里没有 {}", token::WINLOGON_EXE))?;
    let handle = token::system_token(session)?;
    eprintln!("spawn: session={session} winlogon_pid={winlogon_pid} desktop={desktop}",);
    let exe = std::env::current_exe()?;
    let mut args = vec![
        "capture".to_string(),
        "--png".to_string(),
        png_path.display().to_string(),
        "--expect-secure".to_string(),
    ];
    if let Some(click) = click {
        args.push("--click".to_string());
        args.push(click.to_string());
    }
    if let Some(key) = key {
        args.push("--key".to_string());
        args.push(key.to_string());
    }
    if let Some(log) = log {
        args.push("--log".to_string());
        args.push(log.display().to_string());
    }
    let spawned = token::spawn_on_desktop(handle, &exe, &args, desktop);
    // SAFETY: 句柄由 system_token 复制出来，交给子进程之后本进程即可关闭。
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(handle);
    }
    let spawned = spawned?;
    eprintln!("spawn: helper_pid={}", spawned.pid);
    let code = spawned.wait(20_000);
    eprintln!("spawn: helper_exit={code:?}");
    Ok(matches!(code, Some(0)))
}
