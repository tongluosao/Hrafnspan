//! 显示器模式（分辨率 / 刷新率）的读取与修改。
//!
//! 远端的采集分辨率等于屏幕分辨率，「把远端改成 1920x1080 再传」是最常见的诉求。改模式是全局副作用，所以要先用 `CDS_TEST`
//! 只验证不生效——非法组合不该让屏幕闪一下再恢复；真正切换后把原模式记在 [`ModeRestore`] 里、进程退出时恢复；失败返回人话。
//! 改的是物理显示模式，没有「只改这一条链路」的选项，所以被控端默认关闭，必须显式打开才声明能力位。
#![cfg(windows)]

use windows::core::PCWSTR;
use windows::Win32::Devices::Display::{
    GetDisplayConfigBufferSizes, QueryDisplayConfig, SetDisplayConfig, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_PATH_INFO, QDC_ONLY_ACTIVE_PATHS, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
};
use windows::Win32::Graphics::Gdi::{
    ChangeDisplaySettingsExW, EnumDisplaySettingsW, CDS_TEST, CDS_TYPE, DEVMODEW,
    DM_DISPLAYFREQUENCY, DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS,
    ENUM_DISPLAY_SETTINGS_MODE,
};

use crate::CaptureError;
use serde::{Deserialize, Serialize};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

/// 一条显示模式的三个数。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModeInfo {
    pub width: u32,
    pub height: u32,
    /// 0 表示系统没有报告刷新率（部分虚拟显示器）。
    pub refresh: u32,
}

impl ModeInfo {
    pub fn describe(&self) -> String {
        if self.refresh == 0 {
            format!("{}x{}", self.width, self.height)
        } else {
            format!("{}x{}@{}", self.width, self.height, self.refresh)
        }
    }
}

/// 把设备名转成以 NUL 结尾的宽字符串。
fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读当前模式，同时把完整的 DEVMODEW 带回去（切换时要在它的基础上改）。
fn read_devmode(device: &str) -> Result<DEVMODEW, CaptureError> {
    let name = wide(device);
    // SAFETY: 传入的宽字符串以自己的 NUL 结尾，DEVMODEW 由本函数栈上持有且已清零，
    // dmSize 设为结构体大小（EnumDisplaySettingsW 要求）。
    unsafe {
        let mut mode: DEVMODEW = std::mem::zeroed();
        mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
        let ok = EnumDisplaySettingsW(
            PCWSTR(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode as *mut DEVMODEW,
        );
        if !ok.as_bool() {
            return Err(CaptureError::Platform(format!(
                "读不到显示器 {device} 的当前模式（EnumDisplaySettingsW 失败）"
            )));
        }
        Ok(mode)
    }
}

fn describe_change(code: i32) -> &'static str {
    match code {
        0 => "成功",
        1 => "需要重启才生效",
        -1 => "显示驱动报告通用失败",
        -2 => "该分辨率/刷新率组合不被显示器支持",
        -3 => "驱动没有更新注册表中的模式",
        -4 => "标志位非法",
        -5 => "参数非法",
        -6 => "在双视图（克隆）配置下无法切换模式",
        _ => "未知错误",
    }
}

/// 当前模式。
pub fn current_mode(device: &str) -> Result<ModeInfo, CaptureError> {
    let mode = read_devmode(device)?;
    Ok(ModeInfo {
        width: mode.dmPelsWidth,
        height: mode.dmPelsHeight,
        refresh: mode.dmDisplayFrequency,
    })
}

/// 枚举某块显示器上报的所有模式。
/// 空列表本身是一条证据：驱动把模式表清空了（IDD 卡死、只剩一个「假当前模式」）时 `ChangeDisplaySettingsExW` 一定失败且报错含糊，
/// 诊断命令先打印模式数就能把「环境坏了」与「我们切错了」分开。
pub fn list_modes(device: &str) -> Result<Vec<ModeInfo>, CaptureError> {
    /// 上限只是防驱动返回无限序列，正常显示器几百条就到底了。
    const MAX_ENUM_MODES: u32 = 4096;
    let name = wide(device);
    let mut modes: Vec<ModeInfo> = Vec::new();
    for index in 0..MAX_ENUM_MODES {
        // SAFETY: 宽字符串以 NUL 结尾；DEVMODEW 每次重新清零并把 dmSize 设为结构体大小。
        let info = unsafe {
            let mut mode: DEVMODEW = std::mem::zeroed();
            mode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
            if !EnumDisplaySettingsW(
                PCWSTR(name.as_ptr()),
                ENUM_DISPLAY_SETTINGS_MODE(index),
                &mut mode as *mut DEVMODEW,
            )
            .as_bool()
            {
                break;
            }
            ModeInfo {
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
                refresh: mode.dmDisplayFrequency,
            }
        };
        if !modes.contains(&info) {
            modes.push(info);
        }
    }
    Ok(modes)
}

/// DXGI 输出编号对应的 Windows 设备名（形如 `\\.\DISPLAY5`）。
pub fn device_name(output: usize) -> Result<String, CaptureError> {
    let outputs = crate::dxgi::list_outputs()?;
    let index = u32::try_from(output).unwrap_or(u32::MAX);
    outputs
        .iter()
        .find(|o| o.index == index)
        .map(|o| o.device_name.clone())
        .ok_or_else(|| {
            CaptureError::Platform(format!(
                "显示器 {output} 不存在：当前共 {} 块",
                outputs.len()
            ))
        })
}

/// 在给定的 DEVMODEW 上写入目标模式（只改三个字段，其余沿用当前设置）。
fn with_mode(mut mode: DEVMODEW, width: u32, height: u32, refresh: u32) -> DEVMODEW {
    mode.dmPelsWidth = width;
    mode.dmPelsHeight = height;
    if refresh > 0 {
        mode.dmDisplayFrequency = refresh;
    }
    mode.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY;
    mode
}

/// 只验证目标模式是否可行，不改变任何东西。
pub fn probe_mode(device: &str, width: u32, height: u32, refresh: u32) -> Result<(), CaptureError> {
    let name = wide(device);
    let mode = with_mode(read_devmode(device)?, width, height, refresh);
    // SAFETY: name 以 NUL 结尾；mode 指向栈上的 DEVMODEW，调用期间有效；CDS_TEST 不改变系统状态。
    let code = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            Some(&mode as *const DEVMODEW),
            None,
            CDS_TEST,
            None,
        )
    };
    if code.0 == 0 {
        Ok(())
    } else {
        Err(CaptureError::Platform(format!(
            "显示器不支持 {}x{}@{}：{}（{}）",
            width,
            height,
            refresh,
            describe_change(code.0),
            code.0
        )))
    }
}

/// 切换模式，返回实际生效的模式。
pub fn apply_mode(
    device: &str,
    width: u32,
    height: u32,
    refresh: u32,
) -> Result<ModeInfo, CaptureError> {
    probe_mode(device, width, height, refresh)?;
    let name = wide(device);
    let mode = with_mode(read_devmode(device)?, width, height, refresh);
    // SAFETY: 同上；CDS_TYPE(0) 表示立即应用（不写注册表、不要求重启）。
    let code = unsafe {
        ChangeDisplaySettingsExW(
            PCWSTR(name.as_ptr()),
            Some(&mode as *const DEVMODEW),
            None,
            CDS_TYPE(0),
            None,
        )
    };
    if code.0 != 0 {
        return Err(CaptureError::Platform(format!(
            "切换 {}x{}@{} 失败：{}（{}）",
            width,
            height,
            refresh,
            describe_change(code.0),
            code.0
        )));
    }
    tracing::info!(
        device,
        width,
        height,
        refresh,
        "显示模式已切换（进程退出时恢复）"
    );
    current_mode(device)
}

/// 在驱动枚举出的模式表里挑一个最接近请求的模式。
/// 虚拟显示器/不同面板上报的模式表并不保证包含用户要的那一条，ChangeDisplaySettingsExW 这时只回一个含糊的 -1。
/// 顺序：完全一致 → 同分辨率换刷新率 → 分辨率最接近（并列时刷新率最接近）。
pub fn pick_mode(modes: &[ModeInfo], width: u32, height: u32, refresh: u32) -> Option<ModeInfo> {
    if modes.is_empty() {
        return None;
    }
    // refresh = 0 表示「随便哪个刷新率」，此时同分辨率第一条就是答案。
    if let Some(m) = modes
        .iter()
        .find(|m| m.width == width && m.height == height && (refresh == 0 || m.refresh == refresh))
    {
        return Some(*m);
    }
    if let Some(m) = modes
        .iter()
        .filter(|m| m.width == width && m.height == height)
        .min_by_key(|m| (i64::from(m.refresh) - i64::from(refresh)).abs())
    {
        return Some(*m);
    }
    let target_area = u64::from(width) * u64::from(height);
    modes
        .iter()
        .min_by_key(|m| {
            let area = u64::from(m.width) * u64::from(m.height);
            (
                area.abs_diff(target_area),
                (i64::from(m.refresh) - i64::from(refresh)).unsigned_abs(),
            )
        })
        .copied()
}

/// 切到请求的模式；驱动不支持时退到模式表里最接近的一条。
/// 返回 (实际生效的模式, 是否发生了回退)；回退是产品行为而不是错误：用户要的是「尽量按这个分辨率跑」。
pub fn apply_mode_nearest(
    device: &str,
    width: u32,
    height: u32,
    refresh: u32,
) -> Result<(ModeInfo, bool), CaptureError> {
    match apply_mode(device, width, height, refresh) {
        Ok(applied) => Ok((applied, false)),
        Err(first) => {
            let modes = list_modes(device)?;
            match pick_mode(&modes, width, height, refresh) {
                Some(best) => {
                    let applied = apply_mode(device, best.width, best.height, best.refresh)?;
                    Ok((applied, true))
                }
                // 模式表是空的：连「最接近」都无从谈起，把原始错误抛回去（它带 -1 的上下文）。
                None => Err(first),
            }
        }
    }
}

/// 记住原模式，退出时恢复。
/// 用 Drop 而不是「记得在退出前调用」：退出路径有多条（StopSession、ctrl-c、采集线程 panic 后收尾），漏一条就把用户的屏幕留在别人选的分辨率上。
pub struct ModeRestore {
    device: String,
    original_info: ModeInfo,
    topology: TopologySnapshot,
    _lease: std::fs::File,
    journal: PathBuf,
    watchdog: Option<std::process::Child>,
    dirty: bool,
}

/// Complete active paths include monitor positions, primary output and refresh timings.
#[derive(Serialize, Deserialize)]
struct TopologySnapshot {
    // Keep zero-initialized, aligned backing storage so OS structure padding is never read
    // from a moved Rust value. These CCD records contain only numeric fields, no pointers.
    paths: Vec<u64>,
    modes: Vec<u64>,
    path_count: u32,
    mode_count: u32,
    #[serde(default)]
    scales: Vec<crate::dpi::SavedScale>,
}

fn words_for<T>(count: u32) -> usize {
    (std::mem::size_of::<T>() * count as usize).div_ceil(8)
}

#[derive(Serialize, Deserialize)]
struct DisplayJournal {
    version: u32,
    owner: u32,
    topology: TopologySnapshot,
}

fn journal_path() -> Result<PathBuf, CaptureError> {
    let mut session = 0;
    unsafe {
        windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            std::process::id(),
            &mut session,
        )
    }
    .map_err(|e| CaptureError::Platform(format!("读取登录会话失败：{e}")))?;
    let root = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| CaptureError::Platform("本机会话缺少用户数据目录".into()))?
        .join("Hrafnspan");
    std::fs::create_dir_all(&root).map_err(|e| CaptureError::Platform(e.to_string()))?;
    Ok(root.join(format!("display-session-{session}.json")))
}

fn display_lease(path: &Path) -> Result<std::fs::File, CaptureError> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(path.with_extension("lock"))
        .map_err(|e| CaptureError::Platform(format!("屏幕由另一个连接调整中：{e}")))
}

fn read_journal(path: &Path) -> Result<Option<DisplayJournal>, CaptureError> {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(CaptureError::Platform(e.to_string())),
    };
    if file
        .metadata()
        .map_err(|e| CaptureError::Platform(e.to_string()))?
        .len()
        > 1024 * 1024
    {
        return Err(CaptureError::Platform("屏幕恢复快照超过大小限制".into()));
    }
    let saved: DisplayJournal = serde_json::from_reader(file)
        .map_err(|e| CaptureError::Platform(format!("屏幕恢复快照损坏：{e}")))?;
    if saved.version != 1 || !saved.topology.valid() {
        return Err(CaptureError::Platform("屏幕恢复快照格式不兼容".into()));
    }
    Ok(Some(saved))
}

/// Called by a hidden child before the parent changes any display settings.
/// Waiting on a process handle avoids restoring a live process after PID reuse.
pub fn watch_parent_and_restore(pid: u32, path: &Path) -> Result<(), CaptureError> {
    use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };
    if path != journal_path()? {
        return Err(CaptureError::Platform(
            "屏幕恢复路径不属于本登录会话".into(),
        ));
    }
    match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) } {
        Ok(parent) => {
            use std::io::Write;
            println!("DISPLAY_RECOVERY_READY");
            let _ = std::io::stdout().flush();
            let wait = unsafe { WaitForSingleObject(parent, u32::MAX) };
            let _ = unsafe { CloseHandle(parent) };
            if wait != WAIT_OBJECT_0 {
                return Err(CaptureError::Platform("无法等待屏幕配置进程".into()));
            }
        }
        Err(e) if e.code().0 as u32 & 0xffff == 87 => {} // Parent already exited.
        Err(e) => return Err(CaptureError::Platform(format!("无法监视屏幕配置进程：{e}"))),
    }
    // The file lease closes automatically even when the owner is terminated.
    let _lease = display_lease(path)?;
    if let Some(saved) = read_journal(path)? {
        if saved.owner == pid {
            // Drivers may still be re-enumerating outputs after process death.
            // Retain the journal if recovery cannot complete, so a later service
            // start can retry rather than accepting a changed baseline.
            let mut failure = None;
            for _ in 0..30 {
                match saved.topology.restore() {
                    Ok(()) => {
                        failure = None;
                        break;
                    }
                    Err(error) => failure = Some(error),
                }
                std::thread::sleep(std::time::Duration::from_secs(1));
            }
            if let Some(error) = failure {
                return Err(error);
            }
            std::fs::remove_file(path).map_err(|e| CaptureError::Platform(e.to_string()))?;
            tracing::info!(owner = pid, "异常退出后已恢复连接前屏幕配置");
        }
    }
    Ok(())
}

/// Whether the named GDI display currently has an active CCD path.
/// 驱动重建输出后旧 \\.\\DISPLAYn 会立刻失效；调用方用它判断是否需要重读名字，而不是拿旧名字直接去 SetDisplayConfig（那会得到 87）。
pub fn device_exists(device: &str) -> bool {
    crate::dpi::find_source(device).is_ok()
}

/// Retain exactly the selected display as the active desktop. This does not
/// write the persistent CCD database; ModeRestore owns the original topology.
pub fn activate_only(device: &str) -> Result<(), CaptureError> {
    let (adapter, source) = crate::dpi::find_source(device)?;
    let snapshot = TopologySnapshot::capture()?;
    let all = unsafe {
        std::slice::from_raw_parts(
            snapshot.paths.as_ptr().cast::<DISPLAYCONFIG_PATH_INFO>(),
            snapshot.path_count as usize,
        )
    };
    let paths: Vec<_> = all
        .iter()
        .copied()
        .filter(|p| p.sourceInfo.adapterId == adapter && p.sourceInfo.id == source)
        .collect();
    if paths.len() != 1 {
        return Err(CaptureError::Platform("无法独占此虚拟显示器".into()));
    }
    let mut modes = snapshot.modes.clone();
    let records = unsafe {
        std::slice::from_raw_parts_mut(
            modes.as_mut_ptr().cast::<DISPLAYCONFIG_MODE_INFO>(),
            snapshot.mode_count as usize,
        )
    };
    let index = unsafe { paths[0].sourceInfo.Anonymous.modeInfoIdx } as usize;
    let mode = records
        .get_mut(index)
        .ok_or_else(|| CaptureError::Platform("虚拟屏模式索引无效".into()))?;
    if mode.infoType != windows::Win32::Devices::Display::DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
        return Err(CaptureError::Platform("虚拟屏源模式无效".into()));
    }
    mode.Anonymous.sourceMode.position.x = 0;
    mode.Anonymous.sourceMode.position.y = 0;
    let result = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(records),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
        )
    };
    if result != 0 {
        return Err(CaptureError::Platform(format!(
            "无法独占虚拟屏（{result}）"
        )));
    }
    let current = active_paths()?;
    if current.len() != 1
        || current[0].sourceInfo.adapterId != adapter
        || current[0].sourceInfo.id != source
    {
        return Err(CaptureError::Platform(
            "Windows 未应用虚拟屏独占布局".into(),
        ));
    }
    Ok(())
}

pub(crate) fn active_paths() -> Result<Vec<DISPLAYCONFIG_PATH_INFO>, CaptureError> {
    let snapshot = TopologySnapshot::capture()?;
    Ok(unsafe {
        std::slice::from_raw_parts(snapshot.paths.as_ptr().cast(), snapshot.path_count as usize)
    }
    .to_vec())
}

/// Remove the active desktop paths belonging to the given devices without touching
/// the rest of the layout. This is how an on-demand virtual display is put away:
/// MTT has no command to destroy a single monitor, but Windows can stop scanning it.
/// 拒绝移除最后一块活动显示器——只剩虚拟屏的无头机器必须留着它。返回移除的路径数。
pub fn deactivate_devices(devices: &[String]) -> Result<usize, CaptureError> {
    if devices.is_empty() {
        return Ok(0);
    }
    let mut targets = Vec::new();
    for device in devices {
        if let Ok(source) = crate::dpi::find_source(device) {
            targets.push(source);
        }
    }
    if targets.is_empty() {
        return Ok(0);
    }
    let snapshot = TopologySnapshot::capture()?;
    let all = unsafe {
        std::slice::from_raw_parts(
            snapshot.paths.as_ptr().cast::<DISPLAYCONFIG_PATH_INFO>(),
            snapshot.path_count as usize,
        )
    };
    let kept: Vec<DISPLAYCONFIG_PATH_INFO> = all
        .iter()
        .copied()
        .filter(|path| {
            !targets.iter().any(|(adapter, source)| {
                path.sourceInfo.adapterId == *adapter && path.sourceInfo.id == *source
            })
        })
        .collect();
    if kept.len() == all.len() {
        return Ok(0);
    }
    if kept.is_empty() {
        return Err(CaptureError::Platform(
            "拒绝关闭最后一个显示器：远程桌面会没有可采集的输出".into(),
        ));
    }
    let result = unsafe {
        SetDisplayConfig(
            Some(&kept),
            Some(std::slice::from_raw_parts(
                snapshot.modes.as_ptr().cast::<DISPLAYCONFIG_MODE_INFO>(),
                snapshot.mode_count as usize,
            )),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
        )
    };
    if result != 0 {
        return Err(CaptureError::Platform(format!(
            "关闭虚拟显示器失败（SetDisplayConfig 返回 {result}）"
        )));
    }
    Ok(all.len() - kept.len())
}

impl TopologySnapshot {
    fn capture() -> Result<Self, CaptureError> {
        for _ in 0..4 {
            let mut path_count = 0;
            let mut mode_count = 0;
            // SAFETY: buffers are sized by Windows and owned until the query completes.
            let size = unsafe {
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            };
            if size.0 != 0 || path_count == 0 || path_count > 256 || mode_count > 1024 {
                return Err(CaptureError::Platform(format!(
                    "无法记录屏幕拓扑（{}）",
                    size.0
                )));
            }
            let mut paths = vec![0u64; words_for::<DISPLAYCONFIG_PATH_INFO>(path_count)];
            let mut modes = vec![0u64; words_for::<DISPLAYCONFIG_MODE_INFO>(mode_count)];
            let result = unsafe {
                QueryDisplayConfig(
                    QDC_ONLY_ACTIVE_PATHS,
                    &mut path_count,
                    paths.as_mut_ptr().cast(),
                    &mut mode_count,
                    modes.as_mut_ptr().cast(),
                    None,
                )
            };
            if result.0 == 122 {
                continue;
            } // Hotplug changed the buffer sizes; take a fresh snapshot.
            if result.0 != 0 {
                return Err(CaptureError::Platform(format!(
                    "无法记录屏幕拓扑（{}）",
                    result.0
                )));
            }
            paths.truncate(words_for::<DISPLAYCONFIG_PATH_INFO>(path_count));
            modes.truncate(words_for::<DISPLAYCONFIG_MODE_INFO>(mode_count));
            let scales = crate::dpi::snapshot(unsafe {
                std::slice::from_raw_parts(paths.as_ptr().cast(), path_count as usize)
            });
            return Ok(Self {
                paths,
                modes,
                path_count,
                mode_count,
                scales,
            });
        }
        Err(CaptureError::Platform(
            "显示器正在变化，请稍后再调整".into(),
        ))
    }

    fn restore(&self) -> Result<(), CaptureError> {
        if !self.valid() {
            return Err(CaptureError::Platform("屏幕恢复快照无效".into()));
        }
        // No ALLOW_CHANGES: silently substituting a different layout would lose the baseline.
        let result = unsafe {
            SetDisplayConfig(
                Some(std::slice::from_raw_parts(
                    self.paths.as_ptr().cast(),
                    self.path_count as usize,
                )),
                Some(std::slice::from_raw_parts(
                    self.modes.as_ptr().cast(),
                    self.mode_count as usize,
                )),
                SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
            )
        };
        if result != 0 {
            return Err(CaptureError::Platform(format!(
                "恢复屏幕拓扑失败（{result}）"
            )));
        }
        crate::dpi::restore(&self.scales)?;
        let expected = self
            .layout()
            .ok_or_else(|| CaptureError::Platform("屏幕恢复快照布局无效".into()))?;
        for _ in 0..5 {
            if Self::capture()?.layout().as_ref() == Some(&expected) {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        Err(CaptureError::Platform(
            "Windows 未恢复连接前的完整屏幕布局".into(),
        ))
    }

    fn layout(&self) -> Option<Vec<String>> {
        if !self.valid() {
            return None;
        }
        let paths = unsafe {
            std::slice::from_raw_parts(
                self.paths.as_ptr().cast::<DISPLAYCONFIG_PATH_INFO>(),
                self.path_count as usize,
            )
        };
        let modes = unsafe {
            std::slice::from_raw_parts(
                self.modes.as_ptr().cast::<DISPLAYCONFIG_MODE_INFO>(),
                self.mode_count as usize,
            )
        };
        let mut result = Vec::new();
        for path in paths {
            let source = path.sourceInfo;
            let target = path.targetInfo;
            let mode = modes.get(unsafe { source.Anonymous.modeInfoIdx } as usize)?;
            if mode.infoType
                != windows::Win32::Devices::Display::DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            {
                return None;
            }
            let size = unsafe { mode.Anonymous.sourceMode };
            let refresh = if target.refreshRate.Denominator == 0 {
                0
            } else {
                u64::from(target.refreshRate.Numerator) * 1000
                    / u64::from(target.refreshRate.Denominator)
            };
            result.push(format!(
                "{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}:{}",
                source.adapterId.HighPart,
                source.adapterId.LowPart,
                source.id,
                target.adapterId.HighPart,
                target.adapterId.LowPart,
                target.id,
                size.position.x,
                size.position.y,
                size.width,
                size.height,
                refresh,
                target.rotation.0
            ));
        }
        result.sort();
        Some(result)
    }

    fn valid(&self) -> bool {
        crate::dpi::valid(&self.scales)
            && self.path_count > 0
            && self.path_count <= 256
            && self.mode_count > 0
            && self.mode_count <= 1024
            && self.paths.len() == words_for::<DISPLAYCONFIG_PATH_INFO>(self.path_count)
            && self.modes.len() == words_for::<DISPLAYCONFIG_MODE_INFO>(self.mode_count)
    }
}

impl ModeRestore {
    /// 记下当前模式并把屏幕切到目标模式。
    pub fn change(
        device: &str,
        width: u32,
        height: u32,
        refresh: u32,
    ) -> Result<(Self, ModeInfo), CaptureError> {
        let mut restore = Self::capture(device)?;
        let applied = restore.apply(device, width, height, refresh)?;
        Ok((restore, applied))
    }

    /// Capture once at connection start, before any mode or virtual output changes.
    pub fn capture(device: &str) -> Result<Self, CaptureError> {
        let journal = journal_path()?;
        let lease = display_lease(&journal)?;
        // A service restart can race the watchdog; whichever owns the lease restores first.
        if let Some(saved) = read_journal(&journal)? {
            // 上一次异常退出留下的快照可能已经指向被驱动重建掉的输出（SetDisplayConfig
            // 返回 87）。恢复失败不能把后续所有连接都堵死：留证据、隔离快照、按当前
            // 桌面继续，并明确记一条错误让用户知道基线没恢复。
            match saved.topology.restore() {
                Ok(()) => {
                    std::fs::remove_file(&journal)
                        .map_err(|e| CaptureError::Platform(e.to_string()))?;
                }
                Err(error) => {
                    let quarantine = journal.with_extension(format!(
                        "failed-{}-{}",
                        std::process::id(),
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0)
                    ));
                    let _ = std::fs::rename(&journal, &quarantine);
                    tracing::error!(
                        error = %error,
                        journal = %quarantine.display(),
                        "上一次屏幕恢复快照已失效，已隔离；本次按当前桌面继续"
                    );
                }
            }
        }
        let original = read_devmode(device)?;
        let topology = TopologySnapshot::capture()?;
        let original_info = ModeInfo {
            width: original.dmPelsWidth,
            height: original.dmPelsHeight,
            refresh: original.dmDisplayFrequency,
        };
        Ok(Self {
            device: device.to_string(),
            original_info,
            topology,
            _lease: lease,
            journal,
            watchdog: None,
            dirty: false,
        })
    }

    /// Further changes retain the first connection's baseline, including changes on other outputs.
    pub fn apply(
        &mut self,
        device: &str,
        width: u32,
        height: u32,
        refresh: u32,
    ) -> Result<ModeInfo, CaptureError> {
        probe_mode(device, width, height, refresh)?;
        self.prepare_change()?;
        apply_mode(device, width, height, refresh)
    }

    pub fn apply_scale(
        &mut self,
        device: &str,
        percent: u32,
    ) -> Result<crate::dpi::ScaleInfo, CaptureError> {
        // A newly-created virtual output needs no persistent baseline: it is
        // removed on disconnect. All pre-existing outputs must be captured.
        let (adapter, source) = crate::dpi::find_source(device)?;
        let original_paths = unsafe {
            std::slice::from_raw_parts(
                self.topology
                    .paths
                    .as_ptr()
                    .cast::<DISPLAYCONFIG_PATH_INFO>(),
                self.topology.path_count as usize,
            )
        };
        let existed = original_paths
            .iter()
            .any(|p| p.sourceInfo.adapterId == adapter && p.sourceInfo.id == source);
        if existed && !crate::dpi::captured_device(&self.topology.scales, device) {
            return Err(CaptureError::Platform(
                "无法记录此显示器连接前的缩放，已取消调整".into(),
            ));
        }
        self.prepare_change()?;
        crate::dpi::set_device(device, percent)
    }

    /// Durable checkpoint + recovery process must exist before the first global change.
    pub fn prepare_change(&mut self) -> Result<(), CaptureError> {
        if self.dirty {
            if let Some(child) = self.watchdog.as_mut() {
                if matches!(child.try_wait(), Ok(None)) {
                    return Ok(());
                }
            }
            return Err(CaptureError::Platform(
                "屏幕恢复助手已退出，已取消调整".into(),
            ));
        }
        #[derive(Serialize)]
        struct BorrowedJournal<'a> {
            version: u32,
            owner: u32,
            topology: &'a TopologySnapshot,
        }
        let snapshot = BorrowedJournal {
            version: 1,
            owner: std::process::id(),
            topology: &self.topology,
        };
        let temp = self
            .journal
            .with_extension(format!("{}.tmp", std::process::id()));
        let mut file =
            std::fs::File::create(&temp).map_err(|e| CaptureError::Platform(e.to_string()))?;
        serde_json::to_writer(&mut file, &snapshot)
            .map_err(|e| CaptureError::Platform(e.to_string()))?;
        file.sync_all()
            .map_err(|e| CaptureError::Platform(e.to_string()))?;
        drop(file);
        std::fs::rename(&temp, &self.journal).map_err(|e| CaptureError::Platform(e.to_string()))?;
        self.dirty = true;
        let exe = std::env::current_exe().map_err(|e| CaptureError::Platform(e.to_string()))?;
        let mut child = std::process::Command::new(exe)
            .arg("--display-watchdog")
            .arg(std::process::id().to_string())
            .arg("--display-journal")
            .arg(&self.journal)
            .creation_flags(0x08000000)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| CaptureError::Platform(format!("无法启动屏幕恢复助手：{e}")))?;
        let output = child.stdout.take().expect("piped watchdog stdout");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let mut line = String::new();
            let _ = std::io::BufReader::new(output).read_line(&mut line);
            let _ = tx.send(line.trim() == "DISPLAY_RECOVERY_READY");
        });
        if rx.recv_timeout(std::time::Duration::from_secs(8)) != Ok(true) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CaptureError::Platform(
                "屏幕恢复助手未就绪，已取消调整".into(),
            ));
        }
        self.watchdog = Some(child);
        Ok(())
    }

    /// 切换前的模式（恢复目标，日志里也用得上）。
    pub fn original(&self) -> ModeInfo {
        self.original_info
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    /// 立即恢复；调用后不再重复恢复。
    pub fn restore(&mut self) -> Result<(), CaptureError> {
        if !self.dirty {
            return Ok(());
        }
        self.topology.restore()?;
        std::fs::remove_file(&self.journal).map_err(|e| CaptureError::Platform(e.to_string()))?;
        self.dirty = false;
        if let Some(mut child) = self.watchdog.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        {
            tracing::info!(
                device = %self.device,
                mode = %self.original_info.describe(),
                "已恢复原来的显示模式"
            );
            Ok(())
        }
    }

    /// Make the saved outputs available for unplugging, then restore again once
    /// Windows has processed the PnP change. Keep the snapshot until both finish.
    pub fn restore_with_cleanup(
        &mut self,
        cleanup: impl FnOnce(bool) -> Result<(), CaptureError>,
    ) -> Result<(), CaptureError> {
        let restore_failed = self.dirty && self.topology.restore().is_err();
        let cleanup_result = cleanup(restore_failed);
        if cleanup_result.is_err() {
            if self.dirty {
                let _ = self.topology.restore();
            }
            return cleanup_result;
        }
        self.restore()
    }
}

impl Drop for ModeRestore {
    fn drop(&mut self) {
        if let Err(e) = self.restore() {
            // 这里只能记日志：析构里再 panic 会直接 abort，用户的屏幕就永远留在错误模式上。
            tracing::error!(error = %e, "恢复显示模式失败，请手动改回");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Capture;

    #[test]
    fn topology_snapshot_storage_roundtrips_without_changing_displays() {
        let Ok(snapshot) = TopologySnapshot::capture() else {
            return;
        };
        let bytes = serde_json::to_vec(&snapshot).unwrap();
        let decoded: TopologySnapshot = serde_json::from_slice(&bytes).unwrap();
        assert!(decoded.valid());
        assert_eq!(decoded.paths, snapshot.paths);
        assert_eq!(decoded.modes, snapshot.modes);
        assert_eq!(decoded.path_count, snapshot.path_count);
    }

    #[test]
    fn malformed_snapshot_never_reaches_display_api() {
        let malformed = TopologySnapshot {
            paths: vec![],
            modes: vec![],
            path_count: 1,
            mode_count: 1,
            scales: vec![],
        };
        assert!(!malformed.valid());
        assert!(malformed.restore().is_err());
        let oversized = TopologySnapshot {
            path_count: u32::MAX,
            ..malformed
        };
        assert!(!oversized.valid());
    }

    /// 只读路径：本机一定有至少一块显示器时能读到合理尺寸。
    /// 无显示器（无头 CI）时允许失败，不算测试失败。
    #[test]
    fn current_mode_is_sane_when_an_output_exists() {
        let Ok(name) = device_name(0) else {
            return;
        };
        let mode = current_mode(&name).expect("能列显示器就该读得到模式");
        assert!(mode.width >= 320, "宽度异常: {}", mode.width);
        assert!(mode.height >= 200, "高度异常: {}", mode.height);
    }

    /// 只读：device_name 对不存在的编号必须报错而不是返回空串。
    #[test]
    fn device_name_rejects_missing_output() {
        assert!(device_name(9999).is_err());
    }

    #[test]
    fn describe_includes_refresh_only_when_known() {
        assert_eq!(
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 60
            }
            .describe(),
            "1920x1080@60"
        );
        assert_eq!(
            ModeInfo {
                width: 800,
                height: 600,
                refresh: 0
            }
            .describe(),
            "800x600"
        );
    }

    #[test]
    fn pick_mode_prefers_exact_then_same_size_then_nearest() {
        let modes = vec![
            ModeInfo {
                width: 1280,
                height: 720,
                refresh: 60,
            },
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 60,
            },
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 144,
            },
            ModeInfo {
                width: 3840,
                height: 2160,
                refresh: 60,
            },
        ];
        assert_eq!(pick_mode(&modes, 1920, 1080, 60).unwrap().refresh, 60);
        // 同分辨率换刷新率：没有 75，取最近的 60。
        assert_eq!(pick_mode(&modes, 1920, 1080, 75).unwrap().refresh, 60);
        // 完全没有 1600x900：按面积差 1280x720（差 518400）比 1920x1080（差 633600）更近。
        assert_eq!(pick_mode(&modes, 1600, 900, 60).unwrap().width, 1280);
        // 2560x1440 离 1920x1080 更近（面积差 1612800 vs 4608000）。
        assert_eq!(pick_mode(&modes, 2560, 1440, 60).unwrap().width, 1920);
        assert!(pick_mode(&[], 1920, 1080, 60).is_none());
    }

    /// 真机实验：先关掉复制会话，再改模式，然后重新打开采集器能否出帧。
    /// 复制会话活着时改模式会进入 ACCESS_LOST 重建风暴、几十秒出不了帧，这段测试验证「先释放、再改、再重开」是否可行。
    #[test]
    #[ignore = "会短暂改变物理显示模式"]
    fn probe_mode_change_after_dropping_capture() {
        let device = device_name(0).expect("需要一块显示器");
        let before = current_mode(&device).expect("读当前模式");
        println!("before: {}", before.describe());

        // 1) 先有一个活着的复制会话，然后立刻丢掉它（模拟被控端释放采集器）。
        {
            let mut cap = crate::dxgi::DxgiCapture::new(0).expect("打开采集器");
            let frame = cap.next_frame(2000).expect("取第一帧");
            println!("capture opened: first_frame={}", frame.is_some());
        }
        // Drop 之后给驱动一点时间真正释放。
        std::thread::sleep(std::time::Duration::from_millis(500));

        // 2) 改模式（失败就直接报出来，说明这台机器不支持这个组合）。
        let target = if before.width != 1920 {
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 60,
            }
        } else {
            ModeInfo {
                width: 1600,
                height: 900,
                refresh: 60,
            }
        };
        let (mut restore, applied) =
            ModeRestore::change(&device, target.width, target.height, target.refresh)
                .expect("切换模式");
        println!("applied: {}", applied.describe());
        std::thread::sleep(std::time::Duration::from_millis(800));

        // 3) 重新打开采集器：应该直接拿到新尺寸的帧。
        let result = {
            let mut cap = crate::dxgi::DxgiCapture::new(0).expect("重新打开采集器");
            let size = cap.size();
            let frame = cap.next_frame(3000);
            (size, frame.map(|f| f.is_some()))
        };
        println!("reopened: size={:?} frame={:?}", result.0, result.1);

        // 4) 恢复原模式，并确认采集器还能用。
        restore.restore().expect("恢复模式");
        std::thread::sleep(std::time::Duration::from_millis(800));
        let after = {
            let mut cap = crate::dxgi::DxgiCapture::new(0).expect("恢复后打开采集器");
            let size = cap.size();
            let frame = cap.next_frame(3000);
            (size, frame.map(|f| f.is_some()))
        };
        println!("after restore: size={:?} frame={:?}", after.0, after.1);
    }

    /// 真机：切到当前就有的某个模式再恢复（不改变最终状态）。
    /// 用 `cargo test -p hrafnspan-capture -- --ignored probe_mode_roundtrip` 手动跑。
    #[test]
    #[ignore = "会短暂改变物理显示模式"]
    fn probe_mode_roundtrip() {
        let name = device_name(0).expect("需要一块显示器");
        let before = current_mode(&name).expect("读当前模式");
        println!("before: {}", before.describe());
        // CDS_TEST 只验证不生效：拿它自己当前模式去问一定是可行的。
        probe_mode(&name, before.width, before.height, before.refresh).expect("当前模式必须可行");
        println!("probe ok: {}", before.describe());
    }
}
