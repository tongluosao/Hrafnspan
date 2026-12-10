//! 安装器入口。
//!
//! 用法：
//!   hrafnspan-setup --install [--dir <路径>] [--service on|off] [--dry-run]
//!   hrafnspan-setup --uninstall [--keep-files]
//!   hrafnspan-setup --status
//!   hrafnspan-setup --vdd install|repair|uninstall|status   （驱动装/卸需要管理员）
//!   hrafnspan-setup --apply-pending [--pending-dir <路径>] [--pending-pubkey <公钥>] [--pending-args "/S"] [--dry-run]

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;

use hrafnspan_setup::*;

/// 与 hrafnspan-service 里的服务名保持一致。
const SERVICE_NAME: &str = "HrafnspanService";

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-setup", version, about = "Hrafnspan 安装器")]
struct Args {
    /// 安装到指定目录（默认 %LOCALAPPDATA%\Programs\Hrafnspan）。
    #[arg(long)]
    dir: Option<PathBuf>,

    /// 安装（不指定任何动作时的默认行为）。
    #[arg(long, default_value_t = false)]
    install: bool,

    /// 卸载：删除快捷方式、卸载项与安装目录（数据目录保留）。
    #[arg(long, default_value_t = false)]
    uninstall: bool,

    /// 只打印计划，不落任何文件。
    #[arg(long, default_value_t = false)]
    dry_run: bool,

    /// 是否顺带注册 Windows 服务（需要管理员；默认 off）。
    #[arg(long, default_value = "off")]
    service: String,

    /// 卸载时保留程序文件（只清快捷方式与卸载项）。
    #[arg(long, default_value_t = false)]
    keep_files: bool,

    /// 打印当前安装位置与是否存在。
    #[arg(long, default_value_t = false)]
    status: bool,

    /// 虚拟显示器驱动：install / uninstall / status（装/卸需要管理员权限）。
    #[arg(long, value_name = "ACTION", value_parser = ["install", "repair", "repair-needed", "uninstall", "status", "service"])]
    vdd: Option<String>,

    /// Install/repair or uninstall the privileged input and secure desktop service.
    #[arg(long, value_parser = ["install", "uninstall", "status"])]
    elevation: Option<String>,

    /// 绿包所在目录（默认本 exe 所在目录）。
    #[arg(long)]
    source: Option<PathBuf>,

    /// 应用已下载并校验过的更新（读 updates 目录里的 pending.json）。
    #[arg(long, default_value_t = false)]
    apply_pending: bool,

    /// pending.json 所在目录（默认 %LOCALAPPDATA%\Hrafnspan\updates）。
    #[arg(long)]
    pending_dir: Option<PathBuf>,

    /// 应用更新时验签用的公钥（默认用内置公钥；留空即拒绝任何更新）。
    #[arg(long)]
    pending_pubkey: Option<String>,

    /// 传给安装包的参数（默认静默安装 /S；按空白切分，不要写带空格的路径）。
    #[arg(long, default_value = "/S")]
    pending_args: String,

    /// 注册服务时一并写入的更新清单地址（要与 --update-pubkey 同时给才生效）。
    #[arg(long, default_value = "")]
    update_url: String,

    /// 注册服务时一并写入的更新验签公钥（64 位十六进制）。
    #[arg(long, default_value = "")]
    update_pubkey: String,

    /// 服务端自动检查更新的周期（秒）；0 表示只在启动时查一次。
    #[arg(long, default_value_t = 21600)]
    update_interval_secs: u64,

    /// 使用 --service on 注册服务时，设置设备地址服务 URL。
    #[arg(long)]
    presence: Option<String>,
}

fn main() -> Result<()> {
    hrafnspan_common::init_logging();
    hrafnspan_common::crash::install_panic_hook("setup");
    let args = Args::parse();
    let layout = Layout::resolve(args.dir.clone());

    if let Some(action) = &args.elevation {
        elevation_command(action)?;
        if args.vdd.is_none() {
            return Ok(());
        }
    }

    // 驱动动作单独成路：它不碰安装目录，也不该因为 --status 之类的组合被跳过。
    if let Some(action) = args.vdd.clone() {
        return vdd_command(&action, &args);
    }

    if args.status {
        let installed = layout.installed();
        println!("install_dir={}", layout.install_dir.display());
        println!("installed={}", installed);
        // 单应用：入口只有一个，而且必须是外壳。脚本直接断言这一行，
        // 不必去解析 .lnk（解析快捷方式要 COM，脚本里做不到）。
        println!("entry=hrafnspan-shell.exe");
        println!("shortcut={}", layout.shortcut.display());
        println!("uninstall_key={}", layout.uninstall_key);
        return Ok(());
    }

    if args.apply_pending {
        return apply_pending(&args);
    }

    if args.uninstall {
        return uninstall(&layout, args.keep_files, args.dry_run);
    }

    let source = match args.source.clone() {
        Some(dir) => dir,
        None => std::env::current_exe()?
            .parent()
            .context("无法定位安装器自身目录")?
            .to_path_buf(),
    };
    install(&layout, &source, &args)
}

/// 虚拟显示器驱动（第三方 VDD，pin 26.12.3）的安装 / 卸载 / 状态。
/// 提权动作只放在 setup.exe：agent、外壳、服务都以普通用户权限运行，需要管理员的路径只剩这一条。
/// 卸载时不删 TrustedPublisher 里的签名证书（其他驱动可能依赖该信任状态），只打印指纹供人工决定。
fn vdd_command(action: &str, args: &Args) -> Result<()> {
    use hrafnspan_vdd::{backend, detect, payload, BackendKind, MttState};

    match action {
        "service" => hrafnspan_elevate::svc::run_vdd_service(),
        "repair-needed" => {
            if !hrafnspan_vdd::provision::repair_needed()? {
                std::process::exit(1);
            }
            Ok(())
        }
        "repair" => {
            if !args.dry_run && hrafnspan_vdd::provision::repair_needed()? {
                hrafnspan_vdd::provision::repair_idle(10_000)?;
                install_vdd_service()?;
            }
            Ok(())
        }
        "status" => {
            let detected = detect();
            let names: Vec<&str> = detected.iter().map(|kind| kind.short()).collect();
            println!(
                "vdd: detected={}",
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names.join(",")
                }
            );
            println!("vdd: elevated={}", hrafnspan_vdd::provision::is_elevated());
            if hrafnspan_vdd::mtt::adapter_disabled()? {
                println!("vdd: mtt=standby displays=0");
            } else {
                match hrafnspan_vdd::mtt::probe() {
                    MttState::Installed {
                        version,
                        config_dir,
                    } => {
                        println!(
                            "vdd: mtt=installed({}) config={}",
                            version.as_deref().unwrap_or("unknown"),
                            config_dir.display()
                        );
                        match hrafnspan_vdd::mtt::list_displays() {
                            Ok(displays) => println!("vdd: mtt_displays={}", displays.len()),
                            Err(e) => println!("vdd: mtt_displays=error reason={e}"),
                        }
                    }
                    MttState::NotInstalled => println!("vdd: mtt=not-installed"),
                    MttState::DriverError(reason) => {
                        println!("vdd: mtt=driver-error reason={reason}")
                    }
                }
            }
            println!("vdd: install_dir={}", payload::install_dir().display());
            match bundled_payload_dir(args) {
                Some(dir) => match payload::verify_dir(&dir) {
                    Ok(report) => println!(
                        "vdd: payload=ok dir={} files={}",
                        dir.display(),
                        report.files.len()
                    ),
                    // 哈希不符不是"没法装"，是"不许装"：打印出来并让调用方失败。
                    Err(e) => println!("vdd: payload=invalid dir={} reason={e}", dir.display()),
                },
                None => println!("vdd: payload=missing"),
            }
            Ok(())
        }
        "install" => {
            if !hrafnspan_vdd::provision::is_elevated() {
                anyhow::bail!(
                    "安装虚拟显示器驱动需要管理员权限：请以管理员身份运行 hrafnspan-setup.exe --vdd install。当前会话不是管理员，未做任何修改。"
                );
            }
            let dir = bundled_payload_dir(args)
                .context("找不到随包的 third_party\\vdd，拒绝安装未经校验的驱动")?;
            let options = hrafnspan_vdd::InstallOptions {
                source_dir: Some(dir),
                verify_signature: true,
                wait_ms: 10_000,
                dry_run: args.dry_run,
            };
            let report = backend(BackendKind::Mtt).install(&options)?;
            if report.applied && hrafnspan_vdd::provision::repair_needed()? {
                install_vdd_service()?;
            }
            println!(
                "vdd: install applied={} dir={} config={} displays={} thumbprints={}",
                report.applied,
                report.install_dir.display(),
                report
                    .config_dir
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "-".to_string()),
                report.display_count,
                if report.thumbprints.is_empty() {
                    "-".to_string()
                } else {
                    report.thumbprints.join(",")
                }
            );
            if !report.applied {
                println!("vdd: dry-run，未落任何文件、未改任何注册表");
            }
            Ok(())
        }
        "uninstall" => {
            if !hrafnspan_vdd::provision::is_elevated() {
                anyhow::bail!(
                    "卸载虚拟显示器驱动需要管理员权限：请以管理员身份运行 hrafnspan-setup.exe --vdd uninstall。当前会话不是管理员，未做任何修改。"
                );
            }
            if !args.dry_run {
                hrafnspan_elevate::svc::uninstall_vdd_service()?;
                let exe = vdd_service_exe()?;
                if exe.exists() {
                    std::fs::remove_file(exe)?;
                }
            }
            let report = backend(BackendKind::Mtt).uninstall(args.dry_run)?;
            println!(
                "vdd: uninstall applied={} removed_devices={} install_dir_removed={} kept_certs={}",
                report.applied,
                report.removed_devices,
                report.install_dir_removed,
                if report.kept_thumbprints.is_empty() {
                    "-".to_string()
                } else {
                    report.kept_thumbprints.join(",")
                }
            );
            println!("vdd: 签名证书按要求保留在 TrustedPublisher（卸载不删信任状态）");
            Ok(())
        }
        other => anyhow::bail!("未知的 --vdd 动作：{other}"),
    }
}

// STOPPED can precede the last process image/DLL handle being released.
fn retry_service_file<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> Result<T> {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(error)
                if (error.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(error.raw_os_error(), Some(32 | 33)))
                    && std::time::Instant::now() < until =>
            {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

fn elevation_command(action: &str) -> Result<()> {
    if action == "status" {
        println!("{:?}", hrafnspan_elevate::feed::service_state());
        return Ok(());
    }
    anyhow::ensure!(
        hrafnspan_vdd::provision::is_elevated(),
        "安全桌面服务安装/卸载需要管理员权限"
    );
    let destination = program_files_dir()?
        .join("Hrafnspan")
        .join("hrafnspan-elevate.exe");
    if action == "uninstall" {
        hrafnspan_elevate::svc::uninstall()?;
        if destination.exists() {
            retry_service_file(|| std::fs::remove_file(&destination))?;
        }
        return Ok(());
    }
    let source = std::env::current_exe()?.with_file_name("hrafnspan-elevate.exe");
    anyhow::ensure!(source.is_file(), "安装包缺少 hrafnspan-elevate.exe");
    hrafnspan_elevate::svc::stop_elevation_service()?;
    std::fs::create_dir_all(destination.parent().unwrap())?;
    if source != destination {
        retry_service_file(|| std::fs::copy(&source, &destination))?;
    }
    // The service runs outside the per-user package, so carry its bundled CRT.
    for dll in ["vcruntime140.dll", "vcruntime140_1.dll"] {
        let bundled = std::env::current_exe()?.with_file_name(dll);
        let installed = destination.with_file_name(dll);
        if bundled.is_file() && bundled != installed {
            retry_service_file(|| std::fs::copy(&bundled, &installed))?;
        }
    }
    hrafnspan_elevate::svc::install(&destination)?;
    hrafnspan_elevate::svc::start_service(hrafnspan_elevate::svc::SERVICE_NAME)?;
    println!("安全桌面服务已安装并启动");
    Ok(())
}

fn program_files_dir() -> Result<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath, KF_FLAG_DEFAULT};

    // The SYSTEM service must point outside the per-user installation directory.
    let path = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramFiles, KF_FLAG_DEFAULT, None)? };
    let result = unsafe { path.to_string() };
    unsafe { CoTaskMemFree(Some(path.0.cast())) };
    Ok(PathBuf::from(result?))
}

fn vdd_service_exe() -> Result<PathBuf> {
    Ok(program_files_dir()?
        .join("Hrafnspan VDD")
        .join("hrafnspan-vdd-service.exe"))
}

fn install_vdd_service() -> Result<()> {
    anyhow::ensure!(
        hrafnspan_vdd::provision::is_elevated(),
        "安装虚拟显示器服务需要管理员权限"
    );
    let destination = vdd_service_exe()?;
    hrafnspan_elevate::svc::stop_vdd_service()?;
    std::fs::create_dir_all(destination.parent().context("无法定位虚拟显示器服务目录")?)?;
    std::fs::copy(std::env::current_exe()?, &destination)?;
    hrafnspan_elevate::svc::install_vdd_service(&destination)
}

/// 找随包的 third_party\vdd：优先 --source 指定的绿包目录（开发时直接指向仓库），
/// 否则用安装器自身的 third_party\vdd。
fn bundled_payload_dir(args: &Args) -> Option<PathBuf> {
    if let Some(source) = &args.source {
        let candidate = source.join("third_party").join("vdd");
        if candidate.is_dir() {
            return Some(candidate);
        }
    }
    hrafnspan_vdd::payload::locate_bundled()
}

/// 应用一次已经「检查 + 下载 + 校验」完成的更新。
/// 会重新验签并重算摘要：pending.json 与安装包在磁盘上放了一段时间，期间任何人都可能改过它们。
fn apply_pending(args: &Args) -> Result<()> {
    use hrafnspan_update::Version;

    let dir = args
        .pending_dir
        .clone()
        .unwrap_or_else(hrafnspan_update::default_updates_dir);
    let pubkey = args.pending_pubkey.clone().unwrap_or_default();
    let pending = match hrafnspan_update::read_pending(&dir, &pubkey) {
        Ok(Some(pending)) => pending,
        Ok(None) => {
            println!("apply-pending: none dir={}", dir.display());
            return Ok(());
        }
        // 校验失败一律不启动安装器：宁可这次不更新，也不能执行来历不明的包。
        Err(e) => anyhow::bail!("pending 校验失败，拒绝应用（现有安装不受影响）：{e}"),
    };

    let remote = pending.version()?;
    let current = Version::parse(env!("CARGO_PKG_VERSION"))?;
    if remote < current {
        anyhow::bail!("拒绝降级：pending 是 {remote}，当前是 {current}");
    }
    let package = pending.package_path().to_path_buf();
    println!("apply-pending: version={remote} current={current}");
    println!("apply-pending: package={}", package.display());
    if args.dry_run {
        println!("apply-pending: dry-run，不启动安装器");
        return Ok(());
    }

    // .msi 交给 msiexec；其余当成可执行安装包直接启动。
    let is_msi = package
        .extension()
        .map(|e| e.eq_ignore_ascii_case("msi"))
        .unwrap_or(false);
    let mut command = if is_msi {
        let mut c = std::process::Command::new("msiexec");
        c.arg("/i").arg(&package);
        c
    } else {
        std::process::Command::new(&package)
    };
    for arg in args.pending_args.split_whitespace() {
        command.arg(arg);
    }
    println!("apply-pending: running {:?}", command);
    let status = command
        .status()
        .with_context(|| format!("启动安装包失败: {}", package.display()))?;
    if !status.success() {
        // 安装器失败时**保留 pending.json**：下次启动可以重试，也方便排查。
        anyhow::bail!("安装包退出码非 0：{status}（pending.json 保留）");
    }
    hrafnspan_update::clear_pending(&dir)?;
    println!("apply-pending: applied version={remote}");
    Ok(())
}

fn install(layout: &Layout, source: &Path, args: &Args) -> Result<()> {
    let same_dir =
        std::fs::canonicalize(source).ok() == std::fs::canonicalize(&layout.install_dir).ok();
    if same_dir {
        anyhow::bail!(
            "安装源与安装目录是同一个目录，拒绝自我覆盖：{}",
            source.display()
        );
    }
    if !source.join("hrafnspan-agent.exe").exists() {
        anyhow::bail!(
            "安装源里没有 hrafnspan-agent.exe：{}（先跑 scripts/package.ps1 打绿包）",
            source.display()
        );
    }
    // 入口必须存在：缺了它装出来的目录"看起来装好了却点不开"，比直接失败更难查。
    if !source.join("hrafnspan-shell.exe").exists() {
        anyhow::bail!(
            "安装源里没有 hrafnspan-shell.exe：{}（单应用的唯一入口，先跑 scripts/build-ui.ps1）",
            source.display()
        );
    }

    println!("安装源:   {}", source.display());
    println!("安装目录: {}", layout.install_dir.display());
    println!("入口:     hrafnspan-shell.exe（安装器只创建这一个快捷方式）");
    println!("快捷方式: {}", layout.shortcut.display());
    println!("卸载项:   HKCU\\{}", layout.uninstall_key);
    if args.dry_run {
        println!("dry-run：不落任何文件");
        return Ok(());
    }

    // 先复制再写注册表：中途失败时磁盘上不会留下"能卸载但没装成"的中间态。
    let report = copy_payload(source, &layout.install_dir)?;
    println!(
        "已复制 {} 个文件 / {:.1} MiB",
        report.files,
        report.bytes as f64 / 1048576.0
    );

    let version = env!("CARGO_PKG_VERSION");
    write_uninstall_entry(
        &layout.uninstall_key,
        &layout.install_dir,
        version,
        "--uninstall",
    )
    .context("写卸载项失败")?;
    if let Some(parent) = layout.shortcut.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // 只建外壳的快捷方式。被控端面板（hrafnspan-agentui.exe）即使还在 bin 目录里，
    // 也不再有入口：它已经退役成外壳的「本机被控」页。
    create_shortcut(&layout.shortcut, &layout.shell_exe(), "")
        .context("创建开始菜单快捷方式失败")?;

    if args.service.eq_ignore_ascii_case("on") {
        // 注册服务要管理员：这里不弹 UAC，直接把真实错误交给用户（安装器替用户提权
        // 会让"我到底授权了什么"变得不可见）。
        match register_service(layout, args) {
            Ok(()) => println!("服务已注册（开机自启，Session 0 守护）"),
            Err(e) => println!("服务未注册：{e}（其余部分已装好，可用管理员重跑 --service on）"),
        }
    } else {
        println!("服务未注册（--service on 可注册，需要管理员）");
    }

    println!(
        "安装完成：开始菜单里只有一个 Hrafnspan（hrafnspan-shell.exe）——连别人与被连都在里面。"
    );
    Ok(())
}

fn uninstall(layout: &Layout, keep_files: bool, dry_run: bool) -> Result<()> {
    println!("卸载目录: {}", layout.install_dir.display());
    if dry_run {
        println!("dry-run：不删任何东西");
        return Ok(());
    }
    // 先注销服务：服务进程还在跑时删文件会失败（占用），而失败一半的卸载最难收拾。
    let service_exe = layout.service_exe();
    if service_exe.exists() && service_installed(SERVICE_NAME) {
        // 先停后删由 hrafnspan-service --uninstall 负责；这里只在确实注册过时才调用，
        // 否则"没装服务"会被当成卸载失败报给用户。
        if let Err(e) = unregister_service(&service_exe) {
            eprintln!("注销服务失败（可能需要管理员）：{e}");
        }
    }
    remove_shortcut(&layout.shortcut)?;
    remove_uninstall_entry(&layout.uninstall_key)?;
    if !keep_files && layout.install_dir.exists() {
        match std::fs::remove_dir_all(&layout.install_dir) {
            Ok(()) => println!("已删除程序目录"),
            Err(e) => {
                // 两种失败分开处理，否则会留下上百 MiB 的幽灵目录：
                // 1) 卸载由安装目录里的 setup.exe 触发（「设置 → 应用」就是这样），Windows 不允许删除正在运行的映像，
                //    只能交给父进程退出后才跑的清理进程，并如实告诉用户「退出后删除」；
                // 2) 其他程序还开着文件：我们不能替用户解决，报错并非零退出，别假装卸载成功。
                let self_inside = std::env::current_exe()
                    .ok()
                    .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
                    .map(|dir| same_dir(&dir, &layout.install_dir))
                    .unwrap_or(false);
                if self_inside {
                    schedule_dir_removal(&layout.install_dir)?;
                    println!(
                        "本进程就是安装目录里的 setup.exe，剩余文件将在退出后自动删除：{}",
                        layout.install_dir.display()
                    );
                } else {
                    anyhow::bail!(
                        "删除程序目录失败（可能有进程正在运行，先退出 Hrafnspan 再重试）：{e}"
                    );
                }
            }
        }
    }
    println!("卸载完成；配对身份与信任列表保留在 %LOCALAPPDATA%\\Hrafnspan（重装后免码）。");
    Ok(())
}

/// 两个路径是否指向同一个目录（大小写与尾分隔符都不敏感）。
fn same_dir(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .to_ascii_lowercase()
    };
    norm(a) == norm(b) && !norm(a).is_empty()
}

/// 让一个脱离本进程的 cmd 在几秒后删除目录。
/// 必须延迟：「设置 → 应用」卸载调用的是安装目录里的 hrafnspan-setup.exe，直接删只能删掉零散文件、
/// 留下残缺目录且用户看不到卸载项。spawn 出的 cmd 与父进程无句柄关系，父进程退出后照样跑；
/// DETACHED_PROCESS 保证不弹控制台窗口。
fn schedule_dir_removal(dir: &Path) -> Result<()> {
    // 两个细节决定命令能否删掉：
    // 1) 先 cd 到 %SystemRoot% 再删：cmd 继承父进程当前目录，而卸载器常在安装目录里启动，
    //    工作目录落在要删的目录里时 rmdir 必然失败；
    // 2) 重试 10 次、每次约 2 秒：父进程退出与句柄释放之间有延迟，一次 rmdir 常只删掉一部分。
    // 落一个 .bat 而不是直接 cmd /c "长命令"：cmd.exe 不认反斜杠转义，Rust 传参会把包路径的引号转义成 \"，
    // cmd 收到字面量 \" 后对着不存在的路径空转；写成批处理文件后引号由 cmd 自己解析，路径带空格也安全。
    let dir_text = dir.display().to_string();
    let bat = std::env::temp_dir().join(format!("hrafnspan-clean-{}.bat", std::process::id()));
    let body = format!(
        "@echo off\r\ncd /d \"%SystemRoot%\"\r\nfor /l %%i in (1,1,12) do (\r\n  rmdir /s /q \"{dir_text}\" 2>nul\r\n  if not exist \"{dir_text}\" goto done\r\n  ping -n 3 127.0.0.1 >nul\r\n)\r\n:done\r\ndel \"%~f0\"\r\n"
    );
    std::fs::write(&bat, body.as_bytes())
        .with_context(|| format!("无法写清理脚本 {}", bat.display()))?;
    let mut cmd = std::process::Command::new("cmd.exe");
    cmd.current_dir(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string()))
        .arg("/c")
        .arg(&bat)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // 只加 CREATE_NO_WINDOW：与 DETACHED_PROCESS 同时用会被拒绝（ERROR_INVALID_PARAMETER），
        // 而父进程马上退出，子进程拿到自己的隐藏控制台后就是独立的。
        cmd.creation_flags(0x0800_0000);
    }
    cmd.spawn()
        .context("无法启动退出后的清理进程（程序目录可能残留，请手动删除）")?;
    Ok(())
}

fn register_service(layout: &Layout, args: &Args) -> Result<()> {
    let exe = layout.service_exe();
    if !exe.exists() {
        anyhow::bail!("安装目录里没有 hrafnspan-service.exe");
    }
    let mut command = std::process::Command::new(&exe);
    command.arg("--install");
    if let Some(url) = &args.presence {
        command.arg("--presence").arg(url);
    }
    // 更新配置写进服务的 ImagePath；只配一半不写（服务侧也会忽略并警告）。
    if !args.update_url.trim().is_empty() && !args.update_pubkey.trim().is_empty() {
        command
            .arg("--update-url")
            .arg(&args.update_url)
            .arg("--update-pubkey")
            .arg(&args.update_pubkey)
            .arg("--update-interval-secs")
            .arg(args.update_interval_secs.to_string());
    }
    let status = command
        .status()
        .with_context(|| format!("无法运行 {}", exe.display()))?;
    if !status.success() {
        anyhow::bail!("服务安装命令返回 {}", status);
    }
    Ok(())
}

fn unregister_service(exe: &Path) -> Result<()> {
    let status = std::process::Command::new(exe)
        .arg("--uninstall-owned")
        .status()
        .with_context(|| format!("无法运行 {}", exe.display()))?;
    if !status.success() {
        anyhow::bail!("服务卸载命令返回 {}", status);
    }
    Ok(())
}

#[cfg(test)]
mod service_file_tests {
    use super::*;
    #[test]
    fn retries_service_image_release_race() {
        let mut calls = 0;
        let value = retry_service_file(|| {
            calls += 1;
            if calls < 3 {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                Ok(42)
            }
        })
        .unwrap();
        assert_eq!(value, 42);
        assert_eq!(calls, 3);
    }
    #[test]
    fn preserves_nontransient_install_error() {
        assert!(retry_service_file::<()>(|| Err(std::io::Error::from(
            std::io::ErrorKind::NotFound
        )))
        .is_err());
    }
}
