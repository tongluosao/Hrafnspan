//! VIIPER 子进程托管：解析可执行文件、随机回环端口、Job 对象、日志滚动。
//!
//! 1. **端口绝不用固定的 :3241/:3242**：用户可能自己开着 VIIPER，固定端口会静默抢输；每次启动
//!    都向系统要一个空闲回环端口（控制面已走命名管道不占端口，管道名带随机后缀）。
//! 2. **Job 对象 + KILL_ON_JOB_CLOSE**：agent 崩溃时靠句柄关闭让内核收拾子进程，否则残留的
//!    VIIPER 会继续占着设备与端口，下次启动起不来。
//! 3. **stdout/stderr 落到文件**：VIIPER 的日志是排障第一手证据（"usbip.exe not found"只出现在它自己的 stderr）。

use std::io::Write;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config::{self, HidConfig};
use crate::HidError;

/// 日志滚动阈值：单文件 4 MiB。VIIPER 的 info 日志在长会话里会持续增长。
pub const LOG_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// 等就绪时的轮询间隔。50 ms 足够快，又不会把 CPU 烧掉。
const READY_POLL: Duration = Duration::from_millis(50);

/// CREATE_NO_WINDOW：不弹控制台窗口。被控端在用户桌面上跑，
/// 突然冒出一个黑框会让人以为中毒。
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// VIIPER 子进程。
pub struct ViiperProcess {
    child: Child,
    /// Job 句柄：Drop 时 CloseHandle → 内核杀掉整个 Job。
    /// 前缀下划线：唯一作用是活到进程结束，没有读取方；去掉就没有随 agent 退出的保证。
    #[cfg(windows)]
    _job: Option<win::JobHandle>,
    /// 控制面命名管道完整路径（`\\.\pipe\...`）。API 只在这条管道上，没有 TCP 端口。
    pub pipe: String,
    /// **永远是 0**：管道模式没有 TCP API 端口；保留字段是因为 `hrafnspan-agent` 的日志/状态代码在读它。
    pub api_port: u16,
    pub usb_port: u16,
    pub exe: PathBuf,
    pub log: PathBuf,
    terminated: bool,
}

impl std::fmt::Debug for ViiperProcess {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ViiperProcess")
            .field("exe", &self.exe)
            .field("pipe", &self.pipe)
            .field("usb_port", &self.usb_port)
            .field("pid", &self.child.id())
            .field("terminated", &self.terminated)
            .finish()
    }
}

impl ViiperProcess {
    /// 解析可执行文件路径并启动 server。
    ///
    /// 解析顺序（与文档一致）：配置里的 `viiper_path` → 随包安装目录 → PATH。
    pub fn spawn(cfg: &HidConfig) -> Result<Self, HidError> {
        cfg.validate()?;
        let exe = resolve_viiper_exe(cfg)?;
        // 控制面：命名管道，不 reserve 任何端口（API 从此不占 TCP 端口）。
        let pipe = resolve_pipe_full_path(cfg);
        // USB/IP 仍然必须是 TCP：usbip-win2 的已签名驱动只认 TCP。
        let usb_port = reserve_loopback_port(cfg.usb_addr.port())?;

        let log = config::log_path();
        if let Some(dir) = log.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                HidError::Spawn(format!("创建日志目录失败：{}（{e}）", dir.display()))
            })?;
        }
        rotate_log_if_needed(&log);
        let log_file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
            .map_err(|e| {
                HidError::Spawn(format!("打开 VIIPER 日志失败：{}（{e}）", log.display()))
            })?;
        let log_err = log_file
            .try_clone()
            .map_err(|e| HidError::Spawn(format!("复制日志句柄失败：{e}")))?;

        let args = build_server_args(&pipe, usb_port);
        let mut command = Command::new(&exe);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_file))
            .stderr(Stdio::from(log_err));
        #[cfg(windows)]
        {
            // 隐藏控制台窗口；参数只是一个位标志，不需要 unsafe。
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }

        let child = command.spawn().map_err(|e| {
            HidError::Spawn(format!(
                "启动 {} 失败：{e}（参数：{}）",
                exe.display(),
                args.join(" ")
            ))
        })?;
        tracing::info!(
            event = "hid_viiper_spawned",
            exe = %exe.display(),
            pid = child.id(),
            pipe = %pipe,
            usb_port,
            "已启动 VIIPER server（控制面命名管道 + USB/IP 回环端口）"
        );

        #[cfg(windows)]
        let job = {
            // Job 绑定失败不致命：最多是 agent 崩溃时留个孤儿进程。
            match win::JobHandle::assign(&child) {
                Ok(job) => Some(job),
                Err(e) => {
                    tracing::warn!(error = %e, "为 VIIPER 绑定 Job 对象失败，agent 异常退出可能残留子进程");
                    None
                }
            }
        };

        Ok(Self {
            child,
            #[cfg(windows)]
            _job: job,
            pipe,
            api_port: 0,
            usb_port,
            exe,
            log,
            terminated: false,
        })
    }

    /// 轮询 API 直到 ping 通；超时或进程提前退出都算失败。
    pub fn wait_ready(
        &mut self,
        api: &crate::api::ViiperApi,
        timeout: Duration,
    ) -> Result<(), HidError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                // 进程已经退了：把它自己的日志尾巴带出来，比"超时"有用得多。
                return Err(HidError::NotReady {
                    timeout_ms: timeout.as_millis() as u64,
                    detail: format!(
                        "进程已退出（{status}），日志末尾：{}",
                        tail_of_log(&self.log, 400)
                    ),
                });
            }
            let last_error = match api.ping() {
                Ok(reply) => {
                    tracing::info!(
                        server = %reply.server,
                        version = %reply.version,
                        pipe = %self.pipe,
                        "VIIPER API 已就绪"
                    );
                    return Ok(());
                }
                Err(e) => e,
            };
            if Instant::now() >= deadline {
                return Err(HidError::NotReady {
                    timeout_ms: timeout.as_millis() as u64,
                    // 用"刚刚这次失败"的原文：它就是超时前最后一帧证据，不需要另存一份状态。
                    detail: format!(
                        "最后一次 ping：{}，日志末尾：{}",
                        last_error.brief(),
                        tail_of_log(&self.log, 400)
                    ),
                });
            }
            std::thread::sleep(READY_POLL);
        }
    }

    /// 进程是否已退出（不阻塞）。
    pub fn try_wait(&mut self) -> Result<Option<i32>, HidError> {
        match self.child.try_wait() {
            Ok(Some(status)) => Ok(Some(status.code().unwrap_or(-1))),
            Ok(None) => Ok(None),
            Err(e) => Err(HidError::Spawn(format!("查询 VIIPER 进程状态失败：{e}"))),
        }
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    /// 终止进程：先 kill 再 wait，避免留下僵尸。
    pub fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Job 句柄在 Drop 里关闭；即便这里 kill 失败，Job 关闭也会兜底。
        tracing::info!(pid = self.child.id(), "已终止 VIIPER 子进程");
    }
}

impl Drop for ViiperProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// 构造 server 参数。`--api.auto-attach-local-client` 是必需的：设备加到总线后必须由 usbip 挂进本机 USB 栈。
/// `pipe` 必须是完整路径（`\\.\pipe\名字`）：VIIPER 直接把它交给 `winio.ListenPipe`，不会二次补前缀。
pub fn build_server_args(pipe: &str, usb_port: u16) -> Vec<String> {
    vec![
        "server".to_string(),
        "--usb.addr".to_string(),
        format!("127.0.0.1:{usb_port}"),
        // 控制面：命名管道（IPC）。用管道就**不再**传 --api.addr，
        // 于是 fork 出来的 VIIPER 不会创建任何 TCP API 监听器。
        "--api.pipe".to_string(),
        pipe.to_string(),
        "--api.auto-attach-local-client".to_string(),
        // 设备加到总线后 5 秒内没有 USBIP 连接就被删；真机首次枚举偶尔要 6 秒以上，
        // 会和 native IOCTL 的 2 秒挂载赛跑，输掉就报 409（设备已消失）。
        // 放宽到 15 秒，仍然只影响"加了设备却没人连"的异常情况。
        "--api.device-handler-connect-timeout".to_string(),
        "15s".to_string(),
        // 显式固定：走 usbip-win2 的 native IOCTL，不依赖 PATH 里的 usbip.exe。
        "--api.auto-attach-windows-native=true".to_string(),
        "--update-notify=none".to_string(),
        // 被控端是后台进程，托盘图标会凭空出现在用户的系统托盘里。
        "--no-tray".to_string(),
    ]
}

/// 解析 viiper.exe：配置 → 随包安装目录 → PATH。
pub fn resolve_viiper_exe(cfg: &HidConfig) -> Result<PathBuf, HidError> {
    if let Some(p) = &cfg.viiper_path {
        if p.is_file() {
            return Ok(p.clone());
        }
        return Err(HidError::Config(format!(
            "配置里的 viiper_path 不存在：{}",
            p.display()
        )));
    }
    let installed = config::installed_viiper_dir().join("viiper.exe");
    if installed.is_file() {
        return Ok(installed);
    }
    if let Some(found) = find_on_path(&["viiper.exe", "viiper"]) {
        return Ok(found);
    }
    Err(HidError::NotFound(format!(
        "没有找到 viiper.exe。请运行 third_party/hid/fetch.ps1 构建并校验（命名管道 fork），\
         或把它放到 {}，或在配置里写 viiper_path",
        config::installed_viiper_dir().display()
    )))
}

/// 在 PATH 里找一个可执行文件（不依赖外部 crate）。
fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 生成默认管道名：`Hrafnspan.VIIPER.<父进程pid>.<8 位随机 hex>`——子进程 pid 要 spawn 之后才有，
/// 而管道名必须先出现在命令行里；父进程 pid + 随机后缀足以避免同机互踩与 pid 复用。
pub fn default_pipe_name() -> String {
    use std::hash::BuildHasher;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let nonce =
        std::collections::hash_map::RandomState::new().hash_one((std::process::id(), nanos));
    format!(
        "Hrafnspan.VIIPER.{}.{:08x}",
        std::process::id(),
        nonce as u32
    )
}

/// 这次启动到底用哪条管道：配置优先（可写名字或完整路径），否则自动生成。
///
/// 两种情况都归一成完整路径，调用方（args / 连接 / 日志）拿到的永远是同一个串。
pub fn resolve_pipe_full_path(cfg: &HidConfig) -> String {
    let name = cfg
        .pipe
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(default_pipe_name);
    crate::pipe::normalize_name(&name)
}

/// 拿一个可用端口：优先用 `preferred`（非 0），否则让系统挑。
pub fn reserve_loopback_port(preferred: u16) -> Result<u16, HidError> {
    if preferred != 0 {
        if let Some(port) = try_bind(preferred) {
            return Ok(port);
        }
        tracing::warn!(
            port = preferred,
            "配置指定端口已被占用，改用系统分配的空闲端口（不会去抢别人的端口）"
        );
    }
    for _ in 0..8 {
        if let Some(port) = try_bind(0) {
            return Ok(port);
        }
    }
    Err(HidError::Spawn("找不到空闲的本机端口".into()))
}

fn try_bind(port: u16) -> Option<u16> {
    TcpListener::bind(("127.0.0.1", port))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|addr| addr.port())
}

/// 日志超过阈值就滚动到 `.1`（只保留一份历史，够排障又不无限增长）。
pub fn rotate_log_if_needed(path: &Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    if meta.len() <= LOG_MAX_BYTES {
        return;
    }
    let rotated = path.with_extension("log.1");
    // Windows 上 rename 覆盖已存在文件会失败，先删。
    let _ = std::fs::remove_file(&rotated);
    let _ = std::fs::rename(path, &rotated);
}

/// 读日志末尾若干字节（排障用）。
pub fn tail_of_log(path: &Path, max_bytes: u64) -> String {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return "<无日志>".to_string();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return "<日志读取失败>".to_string();
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).to_string();
    text.trim().to_string()
}

/// 追加一行到日志（我们自己的诊断信息，和 VIIPER 的日志放同一个文件）。
pub fn append_note(path: &Path, note: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "[hrafnspan] {note}");
    }
}

#[cfg(windows)]
mod win {
    use core::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    /// 只负责"关句柄就杀掉进程"的 Job 对象。
    #[derive(Debug)]
    pub struct JobHandle(HANDLE);

    // SAFETY: 内核句柄本身是进程级对象，可以跨线程使用；这里只有一处所有权
    // （`JobHandle` 独占，Drop 里关一次），不存在别名关闭。
    // 不这么写的话监督器就没法放进 `Mutex` 共享——因为 HANDLE 是裸指针类型。
    unsafe impl Send for JobHandle {}
    unsafe impl Sync for JobHandle {}

    impl JobHandle {
        /// 建 Job、设置 KILL_ON_JOB_CLOSE、把子进程绑进去。
        pub fn assign(child: &Child) -> Result<Self, String> {
            // SAFETY: 两个参数都是"无属性/无名"，不涉及任何指针生命周期。
            let job = unsafe {
                CreateJobObjectW(None, PCWSTR::null())
                    .map_err(|e| format!("CreateJobObjectW: {e}"))?
            };
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: info 是栈上有效结构，长度按结构体大小给出，系统只读它。
            let set = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    &info as *const _ as *const c_void,
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if let Err(e) = set {
                // SAFETY: job 是我们刚创建的有效句柄，只关一次。
                unsafe {
                    let _ = CloseHandle(job);
                }
                return Err(format!("SetInformationJobObject: {e}"));
            }
            let process = HANDLE(child.as_raw_handle());
            // SAFETY: child 仍存活，process 句柄在 assign 期间有效。
            unsafe { AssignProcessToJobObject(job, process) }
                .map_err(|e| format!("AssignProcessToJobObject: {e}"))?;
            Ok(Self(job))
        }
    }

    impl Drop for JobHandle {
        fn drop(&mut self) {
            // SAFETY: 句柄只在这里关闭一次；关闭后 Job 里还有进程会被内核杀掉。
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_args_use_named_pipe_for_api_and_random_port_for_usbip() {
        let args = build_server_args(r"\\.\pipe\Hrafnspan.VIIPER.test", 41235);
        let joined = args.join(" ");
        assert!(
            joined.contains(r"--api.pipe \\.\pipe\Hrafnspan.VIIPER.test"),
            "{joined}"
        );
        assert!(
            !joined.contains("--api.addr"),
            "管道模式下绝不能还传 --api.addr：那会让 VIIPER 顺手开一个 TCP 监听器：{joined}"
        );
        assert!(joined.contains("--usb.addr 127.0.0.1:41235"), "{joined}");
        assert!(
            !joined.contains(":3241") && !joined.contains(":3242"),
            "绝不能使用固定的 VIIPER 默认端口：{joined}"
        );
        assert!(joined.contains("--api.auto-attach-local-client"));
        assert!(
            joined.contains("--api.device-handler-connect-timeout 15s"),
            "首次枚举可能超过默认 5s，设备会被提前删掉：{joined}"
        );
        assert!(
            joined.contains("--api.auto-attach-windows-native=true"),
            "必须固定 native IOCTL，不能依赖 usbip.exe 在 PATH：{joined}"
        );
        assert!(joined.contains("--update-notify=none"));
        assert!(joined.contains("--no-tray"));
        assert_eq!(args[0], "server");
    }

    #[test]
    fn reserved_port_is_free_and_nonzero() {
        let port = reserve_loopback_port(0).unwrap();
        assert!(port > 0);
        // 刚探测的端口应该还能被我们自己绑一次。
        let bound = TcpListener::bind(("127.0.0.1", port));
        assert!(bound.is_ok(), "探测端口 {port} 应可用");
    }

    #[test]
    fn occupied_preferred_port_falls_back_instead_of_failing() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let busy = listener.local_addr().unwrap().port();
        let got = reserve_loopback_port(busy).unwrap();
        assert_ne!(got, busy, "占用端口必须让位，而不是硬抢");
    }

    #[test]
    fn resolve_exe_reports_missing_path_with_context() {
        let cfg = HidConfig {
            enabled: true,
            viiper_path: Some(PathBuf::from(r"C:\definitely\not\here\viiper.exe")),
            ..Default::default()
        };
        let err = resolve_viiper_exe(&cfg).unwrap_err();
        assert!(matches!(err, HidError::Config(_)), "{err:?}");
        assert!(err.to_string().contains("viiper_path"));
    }

    #[test]
    fn log_rotation_keeps_one_previous_file() {
        let dir = std::env::temp_dir().join(format!("or-hid-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("viiper.log");
        // 造一个超过阈值的文件（稀疏写不现实，直接 truncate 到阈值+1）。
        let f = std::fs::File::create(&path).unwrap();
        f.set_len(LOG_MAX_BYTES + 1).unwrap();
        drop(f);
        rotate_log_if_needed(&path);
        assert!(!path.exists(), "超限日志应被移走");
        assert!(dir.join("viiper.log.1").exists(), "应保留一份历史日志");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_of_log_reads_the_end() {
        let dir = std::env::temp_dir().join(format!("or-hid-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.log");
        std::fs::write(&path, "line1\nline2\nline3\n").unwrap();
        let tail = tail_of_log(&path, 6);
        assert!(tail.ends_with("line3"), "{tail}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tail_of_missing_log_is_explicit() {
        assert_eq!(tail_of_log(Path::new(r"C:\nope\nope.log"), 10), "<无日志>");
    }
}
