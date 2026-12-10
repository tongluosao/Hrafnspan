//! 自带的 SCM 服务：注册/注销、服务主函数，以及「看到安全桌面就起一次助手」的守护循环。
//! 提权采集是独立的权限边界（LocalSystem + SeDebugPrivilege），不该让主服务多背这份权限；
//! 生命周期也不同——主服务常驻，这里按需起助手、采完即退。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, Context, Result};
use serde_json::json;
use windows::core::{HSTRING, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_NOT_ACTIVE,
};
use windows::Win32::System::Services::{
    ChangeServiceConfigW, CloseServiceHandle, ControlService, CreateServiceW, DeleteService,
    OpenSCManagerW, OpenServiceW, QueryServiceStatus, RegisterServiceCtrlHandlerExW,
    SetServiceStatus, StartServiceCtrlDispatcherW, StartServiceW, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
    SC_MANAGER_CONNECT, SC_MANAGER_CREATE_SERVICE, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS,
    SERVICE_AUTO_START, SERVICE_CHANGE_CONFIG, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_ERROR, SERVICE_ERROR_NORMAL, SERVICE_NO_CHANGE, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
    SERVICE_START, SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE,
    SERVICE_STATUS_HANDLE, SERVICE_STOP, SERVICE_STOPPED, SERVICE_STOP_PENDING,
    SERVICE_TABLE_ENTRYW, SERVICE_USER_DEFINED_CONTROL, SERVICE_WIN32_OWN_PROCESS,
};

use crate::desk;
use crate::{log_line, token};

pub const SERVICE_NAME: &str = "HrafnspanElevation";
const VDD_SERVICE_NAME: &str = "HrafnspanVdd";
const SERVICE_DISPLAY: &str = "Hrafnspan Elevation";
const ENABLE_MTT: u32 = 128;
const DISABLE_MTT: u32 = 129;

/// 守护循环的停止标志（SCM 收到 Stop 时置位）。
pub static STOP: AtomicBool = AtomicBool::new(false);
static STATUS_HANDLE: AtomicUsize = AtomicUsize::new(0);

fn win32_code(e: &windows::core::Error) -> u32 {
    // windows-rs 的 Error::code() 是 HRESULT；来自 Win32 的错误都是
    // HRESULT_FROM_WIN32(码)，低 16 位就是原始错误码。
    (e.code().0 as u32) & 0xFFFF
}

fn bin_path(exe: &Path, arguments: &str) -> String {
    format!("\"{}\" {arguments}", exe.display())
}

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        // SAFETY: Each wrapper owns one live SCM handle.
        let _ = unsafe { CloseServiceHandle(self.0) };
    }
}

fn service_status(service: &ScHandle) -> Result<SERVICE_STATUS> {
    let mut status = SERVICE_STATUS::default();
    // SAFETY: The owned service handle and stack output buffer are live.
    unsafe { QueryServiceStatus(service.0, &mut status) }.context("查询安全桌面服务状态失败")?;
    Ok(status)
}

fn wait_while(service: &ScHandle, pending: SERVICE_STATUS_CURRENT_STATE) -> Result<SERVICE_STATUS> {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let status = service_status(service)?;
        if status.dwCurrentState != pending {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            anyhow::bail!("等待安全桌面服务切换状态超时（状态 {}）", pending.0);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 注册或更新服务，保留现有注册记录和服务 ACL。
pub fn install(exe: &Path) -> Result<()> {
    install_service(exe, SERVICE_NAME, SERVICE_DISPLAY, "service")
}

pub fn install_vdd_service(exe: &Path) -> Result<()> {
    install_service(
        exe,
        VDD_SERVICE_NAME,
        "Hrafnspan Virtual Display",
        "--vdd service",
    )?;
    start_service(VDD_SERVICE_NAME)
}

fn install_service(exe: &Path, name: &str, display: &str, arguments: &str) -> Result<()> {
    let exe = std::path::absolute(exe).context("解析安全桌面服务程序路径")?;
    if !exe.is_file() {
        return Err(anyhow!("服务程序不存在：{}", exe.display()));
    }
    let cmd = HSTRING::from(bin_path(&exe, arguments));
    let name = HSTRING::from(name);
    // SAFETY: Owned handles and HSTRING arguments remain live during SCM calls.
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)
            .map(ScHandle)
            .map_err(|e| anyhow!("OpenSCManagerW 失败：{e}（需要管理员）"))?;

        match OpenServiceW(
            scm.0,
            &name,
            SERVICE_CHANGE_CONFIG | SERVICE_QUERY_STATUS | SERVICE_STOP,
        ) {
            Ok(existing) => {
                let service = ScHandle(existing);
                let mut status = wait_while(&service, SERVICE_START_PENDING)?;
                if status.dwCurrentState != SERVICE_STOPPED
                    && status.dwCurrentState != SERVICE_STOP_PENDING
                {
                    match ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) {
                        Ok(()) => {}
                        Err(e) if win32_code(&e) == ERROR_SERVICE_NOT_ACTIVE.0 => {}
                        Err(e) => return Err(e).context("停止旧版安全桌面服务失败"),
                    }
                }
                if wait_while(&service, SERVICE_STOP_PENDING)?.dwCurrentState != SERVICE_STOPPED {
                    anyhow::bail!("安全桌面服务未停止，无法更新");
                }
                ChangeServiceConfigW(
                    service.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR(SERVICE_NO_CHANGE),
                    &cmd,
                    PCWSTR::null(),
                    None,
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )
                .context("更新安全桌面服务配置失败")?;
                return Ok(());
            }
            Err(e) if win32_code(&e) == ERROR_SERVICE_DOES_NOT_EXIST.0 => {}
            Err(e) => return Err(e).context("打开已注册的安全桌面服务失败"),
        }

        let display = HSTRING::from(display);
        let _created = ScHandle(
            CreateServiceW(
                scm.0,
                &name,
                &display,
                SERVICE_QUERY_STATUS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                &cmd,
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
            )
            .context("注册安全桌面服务失败")?,
        );
    }
    Ok(())
}

/// 启动服务。幂等：已在运行（ERROR_SERVICE_ALREADY_RUNNING=1056）也算成功。
/// 不把 start 塞进 install：安装包、e2e 脚本、手工重装要能分别验证「安装 → sc start」。
pub fn start() -> Result<()> {
    start_service(SERVICE_NAME)
}

pub fn start_service(name: &str) -> Result<()> {
    // SAFETY: SCM/服务句柄成对关闭；HSTRING 在调用期间有效。
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_CONNECT)
            .map(ScHandle)
            .map_err(|e| anyhow!("OpenSCManagerW 失败：{e}（需要管理员）"))?;
        let name = HSTRING::from(name);
        let service = OpenServiceW(scm.0, &name, SERVICE_START | SERVICE_QUERY_STATUS)
            .map(ScHandle)
            .context("打开安全桌面服务失败")?;
        let status = wait_while(&service, SERVICE_STOP_PENDING)?;
        if status.dwCurrentState != SERVICE_RUNNING
            && status.dwCurrentState != SERVICE_START_PENDING
        {
            match StartServiceW(service.0, None) {
                Ok(()) => {}
                Err(e) if win32_code(&e) == ERROR_SERVICE_ALREADY_RUNNING.0 => {}
                Err(e) => return Err(e).context("启动安全桌面服务失败"),
            }
        }
        let status = wait_while(&service, SERVICE_START_PENDING)?;
        if status.dwCurrentState != SERVICE_RUNNING {
            anyhow::bail!(
                "安全桌面服务未进入运行状态（Windows 错误 {}）",
                status.dwWin32ExitCode
            );
        }
        Ok(())
    }
}

/// Ask the local SCM to change the state of the fixed MTT adapter.
pub fn set_mtt_enabled(enabled: bool) -> Result<()> {
    let result = send_mtt_control(VDD_SERVICE_NAME, enabled);
    if result
        .as_ref()
        .err()
        .and_then(|error| error.downcast_ref::<windows::core::Error>())
        .is_some_and(|error| win32_code(error) == ERROR_SERVICE_DOES_NOT_EXIST.0)
    {
        return send_mtt_control(SERVICE_NAME, enabled);
    }
    result
}

fn send_mtt_control(name: &str, enabled: bool) -> Result<()> {
    // SAFETY: The local SCM and service handles are owned by the wrappers.
    unsafe {
        let scm = ScHandle(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        let service = ScHandle(OpenServiceW(
            scm.0,
            &HSTRING::from(name),
            SERVICE_USER_DEFINED_CONTROL,
        )?);
        ControlService(
            service.0,
            if enabled { ENABLE_MTT } else { DISABLE_MTT },
            &mut SERVICE_STATUS::default(),
        )
        .context("请求 Hrafnspan 服务切换 MTT 设备失败")?;
    }
    Ok(())
}

/// 注销服务。服务不存在视为成功（卸载要能重复执行）。
pub fn uninstall() -> Result<()> {
    stop_elevation_service()?;
    uninstall_service(SERVICE_NAME)
}

pub fn stop_elevation_service() -> Result<()> {
    stop_service(SERVICE_NAME)
}

pub fn stop_vdd_service() -> Result<()> {
    stop_service(VDD_SERVICE_NAME)
}

fn stop_service(name: &str) -> Result<()> {
    // SAFETY: local SCM handles are closed by their wrappers.
    unsafe {
        let scm = ScHandle(OpenSCManagerW(None, None, SC_MANAGER_CONNECT)?);
        let service = match OpenServiceW(
            scm.0,
            &HSTRING::from(name),
            SERVICE_STOP | SERVICE_QUERY_STATUS,
        ) {
            Ok(handle) => ScHandle(handle),
            Err(e) if win32_code(&e) == ERROR_SERVICE_DOES_NOT_EXIST.0 => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let mut status = wait_while(&service, SERVICE_START_PENDING)?;
        if status.dwCurrentState != SERVICE_STOPPED && status.dwCurrentState != SERVICE_STOP_PENDING
        {
            ControlService(service.0, SERVICE_CONTROL_STOP, &mut status)?;
        }
        if wait_while(&service, SERVICE_STOP_PENDING)?.dwCurrentState != SERVICE_STOPPED {
            anyhow::bail!("服务 {name} 未停止");
        }
    }
    Ok(())
}

pub fn uninstall_vdd_service() -> Result<()> {
    stop_vdd_service()?;
    uninstall_service(VDD_SERVICE_NAME)
}

fn uninstall_service(name: &str) -> Result<()> {
    // SAFETY: 同 install，句柄成对关闭。
    unsafe {
        let scm = OpenSCManagerW(None, None, SC_MANAGER_ALL_ACCESS)
            .map_err(|e| anyhow!("OpenSCManagerW 失败：{e}（需要管理员）"))?;
        let name = HSTRING::from(name);
        let service = match OpenServiceW(scm, &name, SERVICE_ALL_ACCESS) {
            Ok(service) => service,
            Err(e) if win32_code(&e) == 1060 => {
                let _ = CloseServiceHandle(scm);
                return Ok(());
            }
            Err(e) => {
                let _ = CloseServiceHandle(scm);
                return Err(anyhow!("OpenServiceW 失败：{e}（码 {}）", win32_code(&e)));
            }
        };
        let mut status = SERVICE_STATUS::default();
        let _ = ControlService(service, SERVICE_CONTROL_STOP, &mut status);
        let deleted = DeleteService(service);
        let _ = CloseServiceHandle(service);
        let _ = CloseServiceHandle(scm);
        deleted.map_err(|e| anyhow!("DeleteService 失败：{e}（码 {}）", win32_code(&e)))?;
    }
    Ok(())
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, accept: u32) {
    let raw = STATUS_HANDLE.load(Ordering::SeqCst);
    if raw == 0 {
        return;
    }
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accept,
        dwWin32ExitCode: 0,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: 0,
    };
    // SAFETY: 句柄由 RegisterServiceCtrlHandlerExW 写入，存在即有效。
    unsafe {
        let _ = SetServiceStatus(
            SERVICE_STATUS_HANDLE(raw as *mut core::ffi::c_void),
            &status,
        );
    }
}

/// SCM 控制码的动作。独立成纯函数是给回归测试留落点：handler 依赖 SCM 状态句柄，
/// 在单测里跑不起来，但"停止要报哪个状态"是这条 bug 的核心，必须能被钉住。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlAction {
    Ignore,
    Stop,
}

fn control_action(control: u32) -> ControlAction {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        ControlAction::Stop
    } else {
        ControlAction::Ignore
    }
}

/// 停止请求时回报给 SCM 的状态。
/// 不能直接报 SERVICE_STOPPED：handler 里一报，StartServiceCtrlDispatcherW 会在几毫秒内返回、进程随即退出，
/// watch 来不及收尾，活动中的 SYSTEM 助手会变成 Winlogon 桌面上的孤儿；先报 STOP_PENDING，收尾完成后再报 STOPPED。
const STOP_REPORT_STATE: SERVICE_STATUS_CURRENT_STATE = SERVICE_STOP_PENDING;

unsafe extern "system" fn handler(
    control: u32,
    _event: u32,
    _data: *mut core::ffi::c_void,
    _ctx: *mut core::ffi::c_void,
) -> u32 {
    if matches!(control, ENABLE_MTT | DISABLE_MTT) {
        if let Err(error) = hrafnspan_vdd::mtt::set_adapter_enabled(control == ENABLE_MTT) {
            log_line(
                &WatchConfig::from_env().log,
                json!({"event": "mtt_device_change_failed", "enable": control == ENABLE_MTT, "error": error.to_string()}),
            );
            return windows::Win32::Foundation::ERROR_GEN_FAILURE.0;
        }
        return 0;
    }
    if control_action(control) == ControlAction::Stop {
        STOP.store(true, Ordering::SeqCst);
        report(STOP_REPORT_STATE, 0);
        return 0;
    }
    if control == windows::Win32::System::Services::SERVICE_CONTROL_INTERROGATE {
        return 0;
    }
    windows::Win32::Foundation::ERROR_CALL_NOT_IMPLEMENTED.0
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    run_service_main(false);
}

unsafe extern "system" fn vdd_service_main(_argc: u32, _argv: *mut PWSTR) {
    run_service_main(true);
}

fn run_service_main(vdd_only: bool) {
    let name = HSTRING::from(if vdd_only {
        VDD_SERVICE_NAME
    } else {
        SERVICE_NAME
    });
    // SAFETY: 注册回调；失败时服务无法向 SCM 报状态，直接退出。
    match unsafe { RegisterServiceCtrlHandlerExW(&name, Some(handler), None) } {
        Ok(handle) => {
            STATUS_HANDLE.store(handle.0 as usize, Ordering::SeqCst);
        }
        Err(_) => return,
    }
    report(SERVICE_START_PENDING, 0);
    report(SERVICE_RUNNING, SERVICE_ACCEPT_STOP);
    if vdd_only {
        while !STOP.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
        report(SERVICE_STOPPED, 0);
        return;
    }
    let cfg = WatchConfig::from_env();
    if let Err(e) = watch(&cfg) {
        log_line(
            &cfg.log,
            json!({"event": "watch_failed", "error": e.to_string()}),
        );
    }
    report(SERVICE_STOPPED, 0);
}

/// 接管服务控制（由 SCM 调用，正常路径不会返回）。
pub fn run_service() -> Result<()> {
    run_dispatcher(SERVICE_NAME, service_main)
}

pub fn run_vdd_service() -> Result<()> {
    run_dispatcher(VDD_SERVICE_NAME, vdd_service_main)
}

fn run_dispatcher(name: &str, main: unsafe extern "system" fn(u32, *mut PWSTR)) -> Result<()> {
    let mut name: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_mut_ptr()),
            lpServiceProc: Some(main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR::null(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: table 以空项结尾，name 缓冲活到调用返回（本函数阻塞到服务停止）。
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
        .map_err(|e| anyhow!("StartServiceCtrlDispatcherW 失败：{e}（不是由 SCM 启动的？）"))
}

/// 守护循环参数。环境变量给服务用（SCM 不传命令行），命令行给诊断用。
#[derive(Debug, Clone)]
pub struct WatchConfig {
    pub session: Option<u32>,
    pub out_dir: PathBuf,
    pub click: Option<(i32, i32)>,
    /// 采完要不要按一下键（原文 + 解析结果）。默认关：没人配置时绝不替用户动 UAC 对话框。
    pub key: Option<(String, crate::inject::KeyPress)>,
    pub log: PathBuf,
    pub once: bool,
    /// 串流目标帧率（助手内部再钳到 15..=30）。
    pub fps: u32,
    /// 是否允许注入 Ctrl+Alt+Del（默认开；装了策略不让改的场景可关）。
    pub sas: bool,
}

impl WatchConfig {
    pub fn from_env() -> Self {
        let out_dir = crate::default_out_dir();
        let log = std::env::var_os("HRAFNSPAN_ELEVATE_LOG")
            .map(PathBuf::from)
            .unwrap_or_else(|| out_dir.join("elevate.jsonl"));
        let click = std::env::var("HRAFNSPAN_ELEVATE_CLICK")
            .ok()
            .and_then(|t| crate::inject::parse_xy(&t).ok());
        // 按键默认关：只有显式设置 HRAFNSPAN_ELEVATE_KEY 才会去按，避免服务替用户
        // 关掉一个正在等待答复的 UAC 对话框。e2e 脚本用它做「输入被系统接受」的证明。
        let key = std::env::var("HRAFNSPAN_ELEVATE_KEY")
            .ok()
            .and_then(|spec| match crate::inject::parse_key(&spec) {
                Ok(press) => Some((spec, press)),
                Err(e) => {
                    eprintln!("watch: HRAFNSPAN_ELEVATE_KEY={spec:?} 解析失败，忽略：{e}");
                    None
                }
            });
        let session = std::env::var("HRAFNSPAN_ELEVATE_SESSION")
            .ok()
            .and_then(|s| s.parse().ok());
        Self {
            session,
            out_dir,
            click,
            key,
            log,
            once: false,
            fps: fps_from_env(),
            sas: std::env::var("HRAFNSPAN_ELEVATE_SAS")
                .map(|v| {
                    !matches!(
                        v.trim().to_ascii_lowercase().as_str(),
                        "off" | "0" | "false" | "no"
                    )
                })
                .unwrap_or(true),
        }
    }
}

/// 安全桌面串流的阶段。Idle→Arming→Spawning→Streaming→Draining，回来又是 Idle。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Arming,
    Spawning,
    Streaming,
    Draining,
}

/// 状态机节拍：300 ms 轮询一次（UAC 桌面平均存在 3~10 秒，300 ms 足够快又几乎不占 CPU）。
pub const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// 命中后等 350 ms 再确认：consent.exe 已经起来但界面还在画，立刻派生会采到半张图。
pub const ARM_DEBOUNCE: Duration = Duration::from_millis(350);
/// Spawning 超过这个时间还看不到就绪标记就记一条错误（不杀，助手自己会退或超时）。
/// 锁屏时输入桌面切到 Winlogon 可能要 10 秒左右，不能按 UAC 的 3 秒算。
pub const READY_DEADLINE: Duration = Duration::from_secs(15);
/// Draining 阶段给助手自己退出的上限，超过就强杀（安全桌面已经没了，它没理由还活着）。
pub const DRAIN_DEADLINE: Duration = Duration::from_millis(2000);

/// 一轮正在跑的助手及其阶段。
struct Live {
    helper: token::Spawned,
    session: u32,
    nonce: u64,
    phase: Phase,
    since: std::time::Instant,
    ready_warned: bool,
    had_stream: bool,
}

/// 守护循环：安全桌面出现 → 写 episode.json + 派生串流助手 → 跟踪 Streaming →
/// 安全桌面消失/助手退出 → Draining（≤2 s 强杀）→ 等桌面回到 Default 再武装。
/// 必须等回 Default：consent 桌面关闭后可能立刻切到另一个安全桌面，每 300 ms 起一个 SYSTEM 助手会把机器打满。
pub fn watch(cfg: &WatchConfig) -> Result<()> {
    let mut armed = true;
    let mut rounds = 0u32;
    let mut live: Option<Live> = None;
    let mut desktop_input = crate::desktop_input::Supervisor::default();
    log_line(
        &cfg.log,
        json!({
            "event": "watch_start",
            "out_dir": cfg.out_dir.display().to_string(),
            "click": cfg.click,
            // 把按键配置也写进日志：跑完可以证明「这次确实按了 esc」，
            // 而不是事后靠环境变量猜。
            "key": cfg.key.as_ref().map(|(spec, _)| spec.clone()),
            "fps": cfg.fps,
            "sas": cfg.sas,
            // 配了 click/key 就走老的「一次性 PNG」路径：scripts/elevation-e2e.ps1 靠它
            // 拿到一张能肉眼复核的图，串流路径只写共享内存，e2e 没法留证。
            "mode": if legacy_mode(cfg) { "png_once" } else { "stream" },
        }),
    );
    loop {
        if STOP.load(Ordering::SeqCst) {
            if let Some(mut l) = live.take() {
                let _ = l.helper.kill();
                drain(cfg, &mut l, "service_stop");
            }
            log_line(&cfg.log, json!({"event": "watch_stop", "rounds": rounds}));
            return Ok(());
        }
        desktop_input.maintain(&cfg.out_dir);
        if legacy_mode(cfg) {
            // 老路径：一次一轮，采完即退，不改状态机（e2e 依赖它的阻塞语义）。
            match secure_trigger() {
                Some(why) if armed => {
                    armed = false;
                    std::thread::sleep(ARM_DEBOUNCE);
                    if secure_trigger().is_some() {
                        rounds += 1;
                        log_line(
                            &cfg.log,
                            json!({"event": "secure_desktop_seen", "trigger": why, "round": rounds}),
                        );
                        if let Err(e) = spawn_secure_once(cfg) {
                            log_line(
                                &cfg.log,
                                json!({"event": "secure_capture_failed", "error": e.to_string()}),
                            );
                        }
                    } else {
                        armed = true;
                    }
                }
                Some(_) => {}
                None => armed = true,
            }
            if cfg.once && rounds >= 1 {
                log_line(
                    &cfg.log,
                    json!({"event": "watch_done_once", "rounds": rounds}),
                );
                return Ok(());
            }
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }

        // 串流路径：有助手在跑就把它的阶段往前推。
        if let Some(mut l) = live.take() {
            if let Some(code) = l.helper.wait(0) {
                log_line(
                    &cfg.log,
                    json!({"event": "helper_exit", "pid": l.helper.pid, "code": code,
                           "nonce": format!("{:x}", l.nonce)}),
                );
                drain(cfg, &mut l, "helper_exit");
                // 助手退出不代表安全桌面一定没了（也可能它自己出错），要等桌面回到 Default 再武装，
                // 否则一个崩溃的助手会被立刻重启成死循环。丢掉 Live 是必须的：已退出的进程句柄
                // 每次 wait(0) 都立刻返回 WAIT_OBJECT_0，放回 live 会让每轮重复命中同一个退出。
                armed = false;
                live = None;
                std::thread::sleep(POLL_INTERVAL);
                continue;
            } else {
                let secure = secure_trigger().is_some();
                match l.phase {
                    Phase::Spawning => {
                        if helper_ready(&cfg.out_dir, l.nonce) {
                            l.phase = Phase::Streaming;
                            l.since = std::time::Instant::now();
                            l.had_stream = true;
                            log_line(
                                &cfg.log,
                                json!({"event": "streaming_started", "pid": l.helper.pid,
                                       "nonce": format!("{:x}", l.nonce), "session": l.session}),
                            );
                        } else if !l.ready_warned && l.since.elapsed() >= READY_DEADLINE {
                            l.ready_warned = true;
                            log_line(
                                &cfg.log,
                                json!({"event": "helper_not_ready", "pid": l.helper.pid,
                                       "nonce": format!("{:x}", l.nonce),
                                       "error": "15 秒内没看到 ready.<nonce> 就绪标记，助手可能还没建好段或已经失败"}),
                            );
                        }
                    }
                    Phase::Streaming if !secure => {
                        // 安全桌面消失：助手下一轮采帧会自己发现并退出，这里只是把状态
                        // 先降级，给它一个 2 秒的体面退出窗口。
                        log_line(
                            &cfg.log,
                            json!({"event": "secure_desktop_gone", "pid": l.helper.pid,
                                   "nonce": format!("{:x}", l.nonce)}),
                        );
                        l.phase = Phase::Draining;
                        l.since = std::time::Instant::now();
                    }
                    Phase::Draining if l.since.elapsed() >= DRAIN_DEADLINE => {
                        if let Err(e) = l.helper.kill() {
                            log_line(
                                &cfg.log,
                                json!({"event": "helper_kill_failed", "error": e.to_string()}),
                            );
                        }
                        drain(cfg, &mut l, "drain_timeout");
                        // 已经强杀，不必再等一次退出：句柄随 l 释放，下一轮从 Idle 重新武装。
                        armed = false;
                        std::thread::sleep(POLL_INTERVAL);
                        continue;
                    }
                    _ => {}
                }
                if !secure {
                    armed = false;
                } else if l.phase == Phase::Idle {
                    armed = true;
                }
            }
            live = Some(l);
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }

        match (armed, secure_trigger()) {
            (true, Some(why)) => {
                std::thread::sleep(ARM_DEBOUNCE);
                if secure_trigger().is_some() {
                    armed = false;
                    rounds += 1;
                    log_line(
                        &cfg.log,
                        json!({"event": "secure_desktop_seen", "trigger": why, "round": rounds}),
                    );
                    match start_stream(cfg) {
                        Ok(l) => live = Some(l),
                        Err(e) => {
                            log_line(
                                &cfg.log,
                                json!({"event": "secure_stream_failed", "error": e.to_string()}),
                            );
                        }
                    }
                } else {
                    armed = true;
                }
            }
            (_, None) => armed = true,
            (false, Some(_)) => {}
        }
        if cfg.once && rounds >= 1 && live.is_none() {
            log_line(
                &cfg.log,
                json!({"event": "watch_done_once", "rounds": rounds}),
            );
            return Ok(());
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// 配了 click/key 就用老的一次性 PNG 路径（见 watch_start 里的 mode 字段）。
fn legacy_mode(cfg: &WatchConfig) -> bool {
    cfg.click.is_some() || cfg.key.is_some()
}

fn fps_from_env() -> u32 {
    std::env::var("HRAFNSPAN_ELEVATE_FPS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(crate::helper::DEFAULT_FPS)
}

/// 助手是否已经准备好：助手在段 + 控制管道都建好后写 ready.<nonce> 标记。
/// 不能用 FrameReader::open 判断：服务在 Session 0，看不到会话 1 的 Local\ 段。
fn helper_ready(out_dir: &Path, nonce: u64) -> bool {
    out_dir.join(format!("ready.{nonce:x}")).is_file()
}

/// 收尾：删 episode.json。共享内存与管道是助手句柄带走的，进程死了内核就回收，
/// 这里没有"清理"动作要做；能残留的只有磁盘上的 episode.json。
fn drain(cfg: &WatchConfig, live: &mut Live, reason: &str) {
    crate::episode::clear(&cfg.out_dir);
    let _ = std::fs::remove_file(cfg.out_dir.join(format!("ready.{:x}", live.nonce)));
    log_line(
        &cfg.log,
        json!({
            "event": "episode_end",
            "reason": reason,
            "pid": live.helper.pid,
            "nonce": format!("{:x}", live.nonce),
            "streamed": live.had_stream,
        }),
    );
    live.phase = Phase::Idle;
}

/// 起一轮：写 episode.json（先于 agent 轮询）→ 以 SYSTEM 派生串流助手。
fn start_stream(cfg: &WatchConfig) -> Result<Live> {
    let session = match cfg.session {
        Some(session) => session,
        None => token::console_session().ok_or_else(|| {
            anyhow!("没有活动控制台会话（WTSGetActiveConsoleSessionId=0xFFFFFFFF）")
        })?,
    };
    let winlogon_pid =
        token::process_in_session(token::WINLOGON_EXE, session)?.ok_or_else(|| {
            anyhow!(
                "会话 {session} 里没有 {}，无法取 SYSTEM 令牌",
                token::WINLOGON_EXE
            )
        })?;
    let token_handle = token::system_token(session)?;
    let nonce = crate::episode::new_nonce();
    let exe = std::env::current_exe().context("无法定位自身 exe")?;
    let mut args = vec![
        "helper".to_string(),
        "--session".to_string(),
        session.to_string(),
        "--nonce".to_string(),
        format!("{nonce:x}"),
        "--out-dir".to_string(),
        cfg.out_dir.display().to_string(),
        "--fps".to_string(),
        cfg.fps.to_string(),
    ];
    if !cfg.sas {
        args.push("--sas".to_string());
        args.push("off".to_string());
    }
    let spawned = token::spawn_on_desktop(token_handle, &exe, &args, token::WINLOGON_DESKTOP);
    // SAFETY: token_handle 由 system_token 复制出来，子进程已带自己的句柄。
    unsafe {
        let _ = CloseHandle(token_handle);
    }
    let spawned = spawned?;
    let info = crate::episode::EpisodeInfo {
        session,
        nonce,
        pid: spawned.pid,
        secure: true,
        started_at: iso_utc(),
    };
    if let Err(e) = crate::episode::write(&cfg.out_dir, &info) {
        // 写不出 episode.json 就别让它跑：agent 永远不知道该连哪个段，白白占着
        // Winlogon 桌面和一个 SYSTEM 进程。
        let _ = spawned.kill();
        return Err(e.context("写 episode.json 失败，助手已强杀"));
    }
    log_line(
        &cfg.log,
        json!({
            "event": "helper_spawned",
            "pid": spawned.pid,
            "session": session,
            "source_pid": winlogon_pid,
            "desktop": token::WINLOGON_DESKTOP,
            "mode": "stream",
            "nonce": format!("{nonce:x}"),
            "shm": crate::shm::shm_name(session, nonce),
            "pipe": crate::ctl::pipe_name(session, nonce),
            "episode": crate::episode::path(&cfg.out_dir).display().to_string(),
        }),
    );
    Ok(Live {
        helper: spawned,
        session,
        nonce,
        phase: Phase::Spawning,
        since: std::time::Instant::now(),
        ready_warned: false,
        had_stream: false,
    })
}

/// 当前是否处于「安全桌面」状态；返回触发依据，写进日志便于事后判断是哪条判据生效。
/// 不能只问 OpenInputDesktop：服务在会话 0，返回的永远是会话 0 自己的 Default，看不到会话 1 的 Winlogon 桌面。
/// 主判据是「只有安全桌面才出现的进程」：UAC 为 consent.exe，登录/解锁为 LogonUI.exe。
fn secure_trigger() -> Option<String> {
    for exe in ["consent.exe", "LogonUI.exe"] {
        if let Some(pid) = token::process_named(exe) {
            return Some(format!("process:{exe}:pid={pid}"));
        }
    }
    desk::input_desktop_name()
        .filter(|name| desk::is_secure(name))
        .map(|name| format!("desktop:{name}"))
}

/// 起一次助手：拿 SYSTEM 令牌 → CreateProcessAsUser 到 Winlogon 桌面 → 等退出。
pub fn spawn_secure_once(cfg: &WatchConfig) -> Result<()> {
    let session = match cfg.session {
        Some(session) => session,
        None => token::console_session().ok_or_else(|| {
            anyhow!("没有活动控制台会话（WTSGetActiveConsoleSessionId=0xFFFFFFFF）")
        })?,
    };
    let winlogon_pid =
        token::process_in_session(token::WINLOGON_EXE, session)?.ok_or_else(|| {
            anyhow!(
                "会话 {session} 里没有 {}，无法取 SYSTEM 令牌",
                token::WINLOGON_EXE
            )
        })?;
    let token_handle = token::system_token(session)?;
    log_line(
        &cfg.log,
        json!({
            "event": "system_token_acquired",
            "session": session,
            "source_pid": winlogon_pid,
            "source": token::WINLOGON_EXE,
        }),
    );

    let exe = std::env::current_exe().context("无法定位自身 exe")?;
    let (stamp, epoch) = timestamp();
    let png = cfg.out_dir.join(format!("uac-{stamp}.png"));
    let mut args = vec![
        "capture".to_string(),
        "--png".to_string(),
        png.display().to_string(),
        "--log".to_string(),
        cfg.log.display().to_string(),
        "--expect-secure".to_string(),
    ];
    if let Some((x, y)) = cfg.click {
        args.push("--click".to_string());
        args.push(format!("{x},{y}"));
    }
    if let Some((spec, _)) = &cfg.key {
        args.push("--key".to_string());
        args.push(spec.clone());
    }

    let spawned = token::spawn_on_desktop(token_handle, &exe, &args, token::WINLOGON_DESKTOP);
    // SAFETY: token_handle 由 system_token 复制出来，子进程已经拿到自己的句柄。
    unsafe {
        let _ = CloseHandle(token_handle);
    }
    let spawned = spawned?;
    log_line(
        &cfg.log,
        json!({
            "event": "helper_spawned",
            "pid": spawned.pid,
            "session": session,
            "desktop": token::WINLOGON_DESKTOP,
            "png": png.display().to_string(),
            "epoch": epoch,
        }),
    );

    match spawned.wait(20_000) {
        Some(code) => {
            log_line(
                &cfg.log,
                json!({"event": "helper_exit", "pid": spawned.pid, "code": code}),
            );
            Ok(())
        }
        None => Err(anyhow!(
            "助手 pid={} 20 秒内没有退出（可能卡在桌面切换上）",
            spawned.pid
        )),
    }
}

/// 生成 (文件名用的时间戳, unix 秒)。文件名只用 ASCII 数字，避免区域设置影响。
pub fn timestamp() -> (String, u64) {
    let epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    (format!("{epoch}"), epoch)
}

/// 给日志用的人读时间（UTC，不做时区换算——报告里统一标 UTC）。
pub fn iso_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Howard Hinnant 的 days→civil 算法（1970-01-01 起的天数）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_binary_path_is_quoted() {
        let path = Path::new(r"C:\Program Files\Hrafnspan\hrafnspan-elevate.exe");
        assert_eq!(
            bin_path(path, "service"),
            r#""C:\Program Files\Hrafnspan\hrafnspan-elevate.exe" service"#
        );
    }

    #[test]
    fn stop_control_reports_pending_not_stopped() {
        assert_eq!(control_action(SERVICE_CONTROL_STOP), ControlAction::Stop);
        assert_eq!(
            control_action(SERVICE_CONTROL_SHUTDOWN),
            ControlAction::Stop
        );
        assert_eq!(control_action(0), ControlAction::Ignore);
        // 直接报 STOPPED 会让 dispatcher 在 watch 收尾前几毫秒内返回，
        // 活动助手就成了孤儿。这条必须保持 PENDING，直到 service_main 收尾完成。
        assert_eq!(STOP_REPORT_STATE, SERVICE_STOP_PENDING);
        assert_ne!(STOP_REPORT_STATE, SERVICE_STOPPED);
    }

    #[test]
    fn civil_dates_are_correct() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_000), (2024, 10, 4));
    }
}
