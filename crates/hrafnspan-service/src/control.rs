//! Windows 服务控制（SCM）：安装/卸载/状态查询与控制分发。
//!
//! 服务入口必须是 SCM 认识的形状：StartServiceCtrlDispatcherW + 一个控制处理器，中间不能有 clap 的门槛，故 --scm 是唯一入口。

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use tracing::{info, warn};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceConfigW, QueryServiceStatus,
    RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
    QUERY_SERVICE_CONFIGW, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
    SERVICE_CONFIG_DELAYED_AUTO_START_INFO, SERVICE_CONFIG_DESCRIPTION,
    SERVICE_CONTROL_INTERROGATE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL,
    SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STOP,
    SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
};

use crate::eventlog::{self, Level};
use crate::manager;
use crate::supervise::supervise;
use crate::ServiceMode;

pub const SERVICE_NAME: &str = "HrafnspanService";

/// 标准权限 DELETE（0x00010000）。windows crate 里它有类型包装且在 Storage::FileSystem 下，
/// 这里只要数值，直接写字面量并注明来源。
const DELETE_ACCESS: u32 = 0x0001_0000;
const DISPLAY_NAME: &str = "Hrafnspan 被控端服务";
const DESCRIPTION: &str = "维护用户会话里的 Hrafnspan helper，接受远程控制连接。";

/// SCM 的服务入口没有参数可传，配置只能落在这里。
static CONFIG: OnceLock<ServiceMode> = OnceLock::new();
/// 状态句柄不是 Send/Sync，用原子存数值，需要时再包回句柄。
static STATUS_HANDLE: AtomicIsize = AtomicIsize::new(0);
static STOP_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Win32 命令行参数里带空格时要用双引号包住（SCM 按 CommandLineToArgvW 的规则拆）。
/// 只处理空格与双引号：我们的参数是 URL 与 64 位十六进制公钥，不会出现反斜杠结尾这类边角情形。
fn quote_arg(arg: &str) -> String {
    if arg.is_empty() {
        return "\"\"".to_string();
    }
    if arg.chars().any(|c| c.is_whitespace() || c == '"') {
        let mut out = String::with_capacity(arg.len() + 2);
        out.push('"');
        for c in arg.chars() {
            if c == '"' {
                out.push('\\');
            }
            out.push(c);
        }
        out.push('"');
        out
    } else {
        arg.to_string()
    }
}

/// 拼服务的 ImagePath：可执行文件 + --scm + 追加参数（更新地址/公钥走这里）。
/// 抽成函数是为了能单测：这段写错时症状是"服务启动后参数全没了"，而 SCM 不会报任何错。
fn image_path(exe: &std::path::Path, extra_args: &[String]) -> String {
    let mut text = format!(r#""{}" --scm"#, exe.display());
    for arg in extra_args {
        text.push(' ');
        text.push_str(&quote_arg(arg));
    }
    text
}

/// 安装服务（需要管理员）：注册二进制路径、延迟自动启动、描述与事件源。
///
/// extra_args 会写进服务的 ImagePath：SCM 启动服务时没有参数可传，更新地址/公钥只能落在这里。
pub fn install(exe: &std::path::Path, extra_args: &[String]) -> Result<()> {
    let name = wide(SERVICE_NAME);
    let display = wide(DISPLAY_NAME);
    let bin_text = image_path(exe, extra_args);
    let bin = wide(&bin_text);
    let desc = wide(DESCRIPTION);

    // SAFETY: 所有字符串都是本函数内有效的 NUL 结尾缓冲区；句柄在下方逐一关闭。
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CREATE_SERVICE)
            .context("打开服务管理器失败（需要以管理员身份运行）")?;
        let result = (|| -> Result<()> {
            let svc = CreateServiceW(
                scm,
                PCWSTR(name.as_ptr()),
                PCWSTR(display.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(bin.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
            .context("创建服务失败（服务是否已存在？先 --uninstall）")?;

            let delayed = SERVICE_DELAYED_AUTO_START_INFO {
                fDelayedAutostart: true.into(),
            };
            // 延迟启动：开机时抢资源会让用户看到明显的登录卡顿，而远程控制并不需要抢跑。
            ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
                Some(&delayed as *const _ as *const c_void),
            )
            .context("设置延迟自动启动失败")?;

            let description = SERVICE_DESCRIPTIONW {
                lpDescription: PWSTR(desc.as_ptr() as *mut u16),
            };
            ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_DESCRIPTION,
                Some(&description as *const _ as *const c_void),
            )
            .context("设置服务描述失败")?;

            let _ = CloseServiceHandle(svc);
            Ok(())
        })();
        let _ = CloseServiceHandle(scm);
        result?;
    }

    // 事件源要写 HKLM，同样需要管理员；失败不该让安装整体失败（服务仍可跑，只是看不到事件）。
    match eventlog::register_source(exe) {
        Ok(()) => info!(
            event = "service_event_source",
            source = eventlog::SOURCE_NAME,
            "事件源已注册"
        ),
        Err(e) => {
            warn!(event = "service_event_source_failed", error = %e, "注册事件源失败，事件日志可能不可见")
        }
    }
    eventlog::log(Level::Info, eventlog::EVENT_INSTALL, "Hrafnspan 服务已安装");
    println!("服务已安装：{SERVICE_NAME}（延迟自动启动）");
    Ok(())
}

/// 卸载服务（需要管理员）：先停再删，删之前等服务真正停下。
pub fn uninstall() -> Result<()> {
    uninstall_checked(None)
}

/// Installer cleanup must not remove a service belonging to another checkout.
pub fn uninstall_owned() -> Result<()> {
    let executable = std::env::current_exe().context("无法确认当前安装目录")?;
    uninstall_checked(Some(&executable))
}

fn uninstall_checked(owner: Option<&std::path::Path>) -> Result<()> {
    let name = wide(SERVICE_NAME);
    // SAFETY: name 是本函数内有效的 NUL 结尾缓冲区；句柄在下方关闭。
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .context("打开服务管理器失败（需要以管理员身份运行）")?;
        let result = (|| -> Result<()> {
            if let Some(owner) = owner {
                let probe = match OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_CONFIG) {
                    Ok(service) => service,
                    Err(error) if error.code() == windows::core::HRESULT::from_win32(1060) => {
                        return Ok(())
                    }
                    Err(error) => return Err(error).context("无法读取已注册服务归属"),
                };
                let belongs =
                    service_image(probe).and_then(|image| image_belongs_to(&image, owner));
                let _ = CloseServiceHandle(probe);
                if !belongs? {
                    println!("服务属于其他安装目录，已保留：{SERVICE_NAME}");
                    return Ok(());
                }
            }
            let opened = OpenServiceW(
                scm,
                PCWSTR(name.as_ptr()),
                SERVICE_STOP
                    | SERVICE_QUERY_STATUS
                    | DELETE_ACCESS
                    | if owner.is_some() {
                        SERVICE_QUERY_CONFIG
                    } else {
                        0
                    },
            );
            let svc = match opened {
                Ok(svc) => svc,
                Err(error)
                    if owner.is_some()
                        && error.code() == windows::core::HRESULT::from_win32(1060) =>
                {
                    return Ok(())
                }
                Err(error) => return Err(error).context("打开服务失败（可能没安装过）"),
            };
            struct ServiceHandle(SC_HANDLE);
            impl Drop for ServiceHandle {
                fn drop(&mut self) {
                    let _ = unsafe { CloseServiceHandle(self.0) };
                }
            }
            let _service_handle = ServiceHandle(svc);
            if let Some(owner) = owner {
                let image = service_image(svc)?;
                if !image_belongs_to(&image, owner)? {
                    println!("服务属于其他安装目录，已保留：{SERVICE_NAME}");
                    return Ok(());
                }
            }
            let mut status = SERVICE_STATUS::default();
            QueryServiceStatus(svc, &mut status).context("卸载前无法读取服务状态")?;
            if status.dwCurrentState != SERVICE_STOPPED
                && status.dwCurrentState != SERVICE_STOP_PENDING
            {
                ControlService(svc, SERVICE_CONTROL_STOP, &mut status)
                    .context("无法停止服务，已保留服务注册")?;
            }
            // Never mark a still-running service for deletion. The SCM stop
            // handler permits 30 seconds for helpers and display restoration.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while status.dwCurrentState != SERVICE_STOPPED && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
                QueryServiceStatus(svc, &mut status).context("等待服务停止时读取状态失败")?;
            }
            anyhow::ensure!(
                status.dwCurrentState == SERVICE_STOPPED,
                "服务尚未停止，已保留服务注册，请稍后重试"
            );
            DeleteService(svc).context("删除服务失败")?;
            println!("服务已卸载：{SERVICE_NAME}");
            Ok(())
        })();
        let _ = CloseServiceHandle(scm);
        result?;
    }
    Ok(())
}

fn service_image(service: SC_HANDLE) -> Result<String> {
    let mut needed = 0;
    let _ = unsafe { QueryServiceConfigW(service, None, 0, &mut needed) };
    anyhow::ensure!(
        (std::mem::size_of::<QUERY_SERVICE_CONFIGW>() as u32..=65536).contains(&needed),
        "服务配置大小无效"
    );
    // usize storage provides the alignment required by QUERY_SERVICE_CONFIGW.
    let mut storage = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    let config = storage.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>();
    unsafe { QueryServiceConfigW(service, Some(config), needed, &mut needed) }
        .context("无法读取服务所属安装目录")?;
    let pointer = unsafe { (*config).lpBinaryPathName.0 };
    let begin = storage.as_ptr() as usize;
    let end = begin + storage.len() * std::mem::size_of::<usize>();
    let address = pointer as usize;
    anyhow::ensure!(
        address >= begin && address < end && address.is_multiple_of(2),
        "服务路径超出配置缓冲"
    );
    let text = unsafe { std::slice::from_raw_parts(pointer, (end - address) / 2) };
    let length = text
        .iter()
        .position(|&unit| unit == 0)
        .context("服务路径缺少结束符")?;
    String::from_utf16(&text[..length]).context("服务路径编码无效")
}

fn image_belongs_to(image: &str, executable: &std::path::Path) -> Result<bool> {
    use windows::Win32::{
        Foundation::{LocalFree, HLOCAL},
        UI::Shell::CommandLineToArgvW,
    };
    anyhow::ensure!(!image.trim().is_empty(), "服务路径为空");
    let encoded = wide(image);
    let mut count = 0;
    let parsed = unsafe { CommandLineToArgvW(PCWSTR(encoded.as_ptr()), &mut count) };
    anyhow::ensure!(!parsed.is_null() && count > 0, "无法解析服务路径");
    let first = unsafe { (*parsed).to_string() };
    let _ = unsafe { LocalFree(Some(HLOCAL(parsed.cast()))) };
    let first = std::path::PathBuf::from(first.context("服务路径编码无效")?);
    anyhow::ensure!(first.is_absolute(), "服务路径不是绝对路径");
    // Canonical paths also distinguish aliases/junctions and tolerate Windows
    // case differences; a missing binary cannot establish installation ownership.
    let registered = std::fs::canonicalize(first).context("无法确认已注册服务文件")?;
    let current = std::fs::canonicalize(executable).context("无法确认当前服务文件")?;
    Ok(registered
        .to_string_lossy()
        .eq_ignore_ascii_case(&current.to_string_lossy()))
}

/// 查询服务状态，给运维与验证脚本用。
pub fn query_state() -> Result<String> {
    let name = wide(SERVICE_NAME);
    // SAFETY: 同上；status 是有效出参。
    unsafe {
        let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
            .context("打开服务管理器失败")?;
        let svc = OpenServiceW(scm, PCWSTR(name.as_ptr()), SERVICE_QUERY_STATUS)
            .context("打开服务失败（可能没安装过）")?;
        let mut status = SERVICE_STATUS::default();
        let result = QueryServiceStatus(svc, &mut status).context("查询服务状态失败");
        let _ = CloseServiceHandle(svc);
        let _ = CloseServiceHandle(scm);
        result?;
        Ok(state_name(status.dwCurrentState).to_string())
    }
}

fn state_name(state: SERVICE_STATUS_CURRENT_STATE) -> &'static str {
    match state {
        SERVICE_STOPPED => "STOPPED",
        SERVICE_START_PENDING => "START_PENDING",
        SERVICE_STOP_PENDING => "STOP_PENDING",
        SERVICE_RUNNING => "RUNNING",
        _ => "OTHER",
    }
}

/// 控制分发器：SCM 从这里进入，阻塞到服务停止。
pub fn run_dispatcher(mode: ServiceMode) -> Result<()> {
    CONFIG
        .set(mode)
        .map_err(|_| anyhow!("服务配置只能设置一次"))?;
    let name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_ptr() as *mut u16),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: 表以全零项结尾，name 的缓冲区活到调用结束；本调用阻塞到服务停止。
    let ok = unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) };
    ok.context("连接服务控制管理器失败（这个入口只能由 SCM 调用，手工跑请用 --supervise）")?;
    Ok(())
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let name = wide(SERVICE_NAME);
    // SAFETY: 服务名以 NUL 结尾；处理器函数是 extern system 且指针在进程生命周期内有效。
    let handle = match unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(service_control), None)
    } {
        Ok(h) => h,
        Err(e) => {
            eventlog::log(
                Level::Error,
                eventlog::EVENT_SERVICE_ERROR,
                &format!("注册控制处理器失败: {e}"),
            );
            return;
        }
    };
    STATUS_HANDLE.store(handle.0 as isize, Ordering::SeqCst);
    report_status(SERVICE_START_PENDING, 0, 10_000);

    let stop = Arc::new(AtomicBool::new(false));
    let _ = STOP_FLAG.set(stop.clone());
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let worker_stop = stop.clone();
    let cfg = CONFIG.get().cloned();
    std::thread::spawn(move || {
        let Some(cfg) = cfg else {
            let _ = tx.send("缺少服务配置".to_string());
            return;
        };
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = tx.send(format!("创建运行时失败: {e}"));
                return;
            }
        };
        let outcome = match cfg {
            ServiceMode::Single(cfg) => match rt.block_on(supervise(cfg, worker_stop)) {
                Ok(()) => "ok".to_string(),
                Err(e) => format!("守护循环失败: {e}"),
            },
            ServiceMode::Multi(cfg) => match rt.block_on(manager::run(cfg, worker_stop)) {
                Ok(stats) => format!(
                    "多会话守护结束 started={} stopped={}",
                    stats.started, stats.stopped
                ),
                Err(e) => format!("多会话守护失败: {e}"),
            },
        };
        let _ = tx.send(outcome);
    });

    report_status(
        SERVICE_RUNNING,
        SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN,
        0,
    );
    eventlog::log(
        Level::Info,
        eventlog::EVENT_SERVICE_STARTED,
        "Hrafnspan 服务已启动",
    );

    let outcome = rx.recv().unwrap_or_else(|_| "守护线程异常退出".to_string());
    report_status(SERVICE_STOPPED, 0, 0);
    eventlog::log(
        Level::Info,
        eventlog::EVENT_SERVICE_STOPPED,
        &format!("Hrafnspan 服务已停止：{outcome}"),
    );
}

unsafe extern "system" fn service_control(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            if let Some(flag) = STOP_FLAG.get() {
                flag.store(true, Ordering::SeqCst);
            }
            // 30 秒够 helper 收尾（投 Bye、退出）；超时 SCM 会强杀整个进程树。
            report_status(SERVICE_STOP_PENDING, 0, 30_000);
        }
        SERVICE_CONTROL_INTERROGATE => {}
        _ => {}
    }
    0
}

fn report_status(state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, wait_hint: u32) {
    let raw = STATUS_HANDLE.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: wait_hint,
    };
    // SAFETY: 句柄来自 RegisterServiceCtrlHandlerExW；status 是完整初始化的栈上结构。
    let _ = unsafe { SetServiceStatus(SERVICE_STATUS_HANDLE(raw as _), &status) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installer_uninstall_requires_the_registered_executable_not_a_matching_argument() {
        let directory = std::env::temp_dir().join(format!(
            "hrafnspan service owner {} {}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let own = directory.join("this install/hrafnspan-service.exe");
        let other = directory.join("other install/hrafnspan-service.exe");
        for executable in [&own, &other] {
            std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
            std::fs::write(executable, b"test fixture").unwrap();
        }
        assert!(image_belongs_to(
            &image_path(&own, &["--notes".into(), "quoted value".into()]),
            &own
        )
        .unwrap());
        assert!(image_belongs_to(&image_path(&own, &[]).to_uppercase(), &own).unwrap());
        assert!(!image_belongs_to(
            &image_path(&other, &["--helper-exe".into(), own.display().to_string()]),
            &own
        )
        .unwrap());
        assert!(image_belongs_to("relative.exe --scm", &own).is_err());
        assert!(image_belongs_to(&image_path(&directory.join("missing.exe"), &[]), &own).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn image_path_appends_update_args() {
        let exe = std::path::Path::new(r"C:\Program Files\Hrafnspan\hrafnspan-service.exe");
        let args = vec![
            "--update-url".to_string(),
            "https://example.invalid/hrafnspan.json".to_string(),
            "--update-pubkey".to_string(),
            "ab".repeat(32),
            "--update-interval-secs".to_string(),
            "21600".to_string(),
        ];
        let text = image_path(exe, &args);
        assert!(text.starts_with(r#""C:\Program Files\Hrafnspan\hrafnspan-service.exe" --scm"#));
        assert!(text.contains("--update-url https://example.invalid/hrafnspan.json"));
        assert!(text.contains("--update-interval-secs 21600"));
    }

    #[test]
    fn image_path_quotes_args_with_spaces() {
        let exe = std::path::Path::new(r"C:\o\hrafnspan-service.exe");
        let args = vec!["--notes".to_string(), "a b c".to_string()];
        let text = image_path(exe, &args);
        assert!(text.ends_with(r#"--notes "a b c""#), "实际: {text}");
    }

    #[test]
    fn quote_arg_escapes_inner_quotes() {
        assert_eq!(quote_arg("plain"), "plain");
        assert_eq!(quote_arg(""), "\"\"");
        assert_eq!(quote_arg("a\"b c"), "\"a\\\"b c\"");
    }
}
