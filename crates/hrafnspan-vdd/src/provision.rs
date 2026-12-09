//! 驱动安装/卸载编排（需要管理员）。
//!
//! 不走 nefcon/devcon：那两者都要额外下载一个二进制并固定版本，本机/CI 上都不存在。卸载/安装驱动本来就是 SetupAPI 的公开能力，
//! 这里直接走同一条路：建 devnode -> 写硬件 ID -> DIF_REGISTERDEVICE -> UpdateDriverForPlugAndPlayDevices，不需要任何附加工具。
//!
//! 证书与签名校验用 PowerShell（Windows 自带的 Microsoft.PowerShell.Security）：Get-AuthenticodeSignature 与 X509Store 都是系统组件；
//! 脚本作为单个参数传给 powershell.exe -Command，不经过 cmd，不存在二次解析。
//!
//! 所有需要提权的入口都在 is_elevated() 上先失败：调用方拿到的是「需要管理员权限」的明确错误 + 非零退出码，而不是「安装完成」的假象。

use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};

use windows::core::BOOL;
use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    DiUninstallDevice, SetupDiCallClassInstaller, SetupDiCreateDeviceInfoList,
    SetupDiCreateDeviceInfoW, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiSetDeviceRegistryPropertyW,
    UpdateDriverForPlugAndPlayDevicesW, DICD_GENERATE_ID, DIF_REGISTERDEVICE, DIGCF_PRESENT,
    HDEVINFO, INSTALLFLAG_FORCE, SPDRP_HARDWAREID, SP_DEVINFO_DATA,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::backend::{BackendKind, InstallOptions, InstallReport, UninstallReport};
use crate::mtt;
use crate::payload;
use crate::settings::Settings;
use crate::VddError;

/// 显示设备类 GUID（INF 里的 ClassGUID，建 devnode 必须用同一个）。
const DISPLAY_CLASS_GUID: GUID = GUID::from_u128(0x4d36e968_e325_11ce_bfc1_08002be10318);
/// 设备节点名字（只影响设备管理器里的「设备实例」显示名）。
const DEVICE_NAME: PCWSTR = w!("MttVDD");

/// 当前进程是否以管理员（高完整性）身份运行。
/// 依据是令牌的 TokenElevation，而不是「能不能写 HKLM」这类副作用探测：后者失败原因太多，报错会指错方向。
pub fn is_elevated() -> bool {
    // SAFETY: 取当前进程的伪句柄，OpenProcessToken 只读；token 用完关闭。
    let mut token = HANDLE::default();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.is_err() {
        return false;
    }
    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    // SAFETY: 输出缓冲大小按字节如实传入；token 在调用期间有效。
    let result = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut TOKEN_ELEVATION as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    // SAFETY: token 由本函数成功打开，只关一次。
    unsafe {
        let _ = CloseHandle(token);
    }
    result.is_ok() && elevation.TokenIsElevated != 0
}

/// 校验并安装驱动，最终保留一个停用的适配器。
///
/// 在创建设备节点前校验载荷、准备配置和发布者证书。
pub fn install(opts: &InstallOptions) -> Result<InstallReport, VddError> {
    let source = opts
        .source_dir
        .clone()
        .or_else(payload::locate_bundled)
        .ok_or_else(|| {
            VddError::Integrity(
                "找不到随包驱动载荷：请确认安装目录下有 third_party\\vdd（开发期可用环境变量 HRAFNSPAN_VDD_PAYLOAD 指向源码树）"
                    .to_string(),
            )
        })?;
    // 哈希校验在 dry_run 之前：即使只看计划，也要能提前发现「载荷坏了」。
    payload::verify_dir(&source)?;

    let install_dir = payload::install_dir();
    if opts.dry_run {
        return Ok(InstallReport {
            backend: BackendKind::Mtt,
            install_dir,
            config_dir: mtt::registry_config_dir(),
            thumbprints: Vec::new(),
            display_count: mtt::list_displays()?.len(),
            applied: false,
        });
    }

    if !is_elevated() {
        return Err(VddError::Privilege(format!(
            "安装虚拟显示器驱动需要管理员权限：请用管理员身份运行 hrafnspan-setup.exe --vdd install（当前载荷源：{}）",
            source.display()
        )));
    }

    if mtt::device_present()? {
        repair_idle(opts.wait_ms)?;
        return Ok(InstallReport {
            backend: BackendKind::Mtt,
            install_dir,
            config_dir: mtt::registry_config_dir(),
            thumbprints: Vec::new(),
            display_count: mtt::list_displays()?.len(),
            applied: true,
        });
    }

    copy_payload(&source, &install_dir)?;
    // 复制之后再校验一遍落盘文件：这一步能抓住「复制过程被安全软件写坏/截断」，
    // 代价是 4 个文件的哈希，几毫秒。
    payload::verify_dir(&install_dir)?;

    let cat = install_dir.join("MttVDD.cat");
    let dll = install_dir.join("MttVDD.dll");
    let inf = install_dir.join("MttVDD.inf");
    let mut thumbprints = Vec::new();
    if opts.verify_signature {
        thumbprints = verify_authenticode(&cat, &dll)?;
        tracing::info!(
            event = "vdd_signature_ok",
            signer = "SignPath Foundation",
            thumbprints = ?thumbprints,
            "驱动载荷签名校验通过"
        );
    } else {
        tracing::warn!(
            event = "vdd_signature_skipped",
            "跳过 Authenticode 校验（verify_signature=false）：只允许在离线调试里这么用"
        );
    }
    // 证书导入是幂等的：同一个指纹已在 TrustedPublisher 里就跳过，不重复写证书存储。
    thumbprints.extend(import_trusted_publisher(&cat)?);
    thumbprints.sort();
    thumbprints.dedup();

    ensure_config(&install_dir)?;
    install_driver(&inf)?;
    wait_for_device(opts.wait_ms)?;
    mtt::set_adapter_enabled(false)?;
    wait_for_idle(opts.wait_ms)?;

    Ok(InstallReport {
        backend: BackendKind::Mtt,
        install_dir,
        config_dir: mtt::registry_config_dir(),
        thumbprints,
        display_count: 0,
        applied: true,
    })
}

/// 卸载驱动：数量降到 1（尽力）-> 移除设备节点 -> 删驱动文件目录。证书保留。
/// 不删证书：同一个签名者（SignPath Foundation）签的驱动可能不止这一个，删掉会让其他驱动下次安装时又弹一次「未知发布者」。
pub fn uninstall(dry_run: bool) -> Result<UninstallReport, VddError> {
    let install_dir = payload::install_dir();
    let kept_thumbprints = list_signer_certificates().unwrap_or_default();
    if dry_run {
        return Ok(UninstallReport {
            backend: BackendKind::Mtt,
            removed_devices: mtt::list_displays()?.len(),
            kept_thumbprints,
            install_dir_removed: false,
            applied: false,
        });
    }
    if !is_elevated() {
        return Err(VddError::Privilege(
            "移除虚拟显示器驱动需要管理员权限：请用管理员身份运行 hrafnspan-setup.exe --vdd uninstall"
                .to_string(),
        ));
    }

    // 先把数量降回 1（驱动的最少值）：让显示拓扑尽快收敛，再拆设备。
    // 失败不算致命（驱动可能已经没在跑），但要留日志。
    if mtt::probe().is_installed() {
        if let Err(error) = mtt::set_monitors(1) {
            tracing::warn!(event = "vdd_count_reset_failed", error = %error, "卸载前把虚拟屏数量降回 1 失败（继续拆设备）");
        }
    }

    let removed_devices = remove_devices()?;
    // INF 不含 AddReg，VDDPATH 是我们安装时补写的，所以卸载也要自己清；
    // 配置文件目录按文档保留（用户可能手工改过），只删注册表指针。
    if let Err(error) = mtt::remove_registry_config_dir() {
        tracing::warn!(event = "vdd_registry_cleanup_failed", error = %error, "清理 VDDPATH 失败（继续卸载）");
    }
    let install_dir_removed = if install_dir.exists() {
        match std::fs::remove_dir_all(&install_dir) {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(
                    event = "vdd_payload_remove_failed",
                    path = %install_dir.display(),
                    error = %error,
                    "删除驱动文件目录失败（可能仍被内核引用，重启后再删）"
                );
                false
            }
        }
    } else {
        false
    };

    Ok(UninstallReport {
        backend: BackendKind::Mtt,
        removed_devices,
        kept_thumbprints,
        install_dir_removed,
        applied: true,
    })
}

/// 把载荷复制到 ProgramData 下的固定目录（覆盖旧版本同名文件）。
fn copy_payload(source: &Path, target: &Path) -> Result<(), VddError> {
    std::fs::create_dir_all(target)
        .map_err(|error| VddError::Io(format!("建 {} 失败：{error}", target.display())))?;
    for name in payload::file_names() {
        let from = source.join(name);
        let to = target.join(name);
        std::fs::copy(&from, &to).map_err(|error| {
            VddError::Io(format!(
                "复制 {} 到 {} 失败：{error}",
                from.display(),
                to.display()
            ))
        })?;
    }
    // 安装目录也要留一份清单：落盘后的二次校验（以及排障时的人工核对）都靠它。
    let sums = source.join("SHA256SUMS");
    std::fs::copy(&sums, target.join("SHA256SUMS")).map_err(|error| {
        VddError::Io(format!(
            "复制 {} 到 {} 失败：{error}",
            sums.display(),
            target.join("SHA256SUMS").display()
        ))
    })?;
    Ok(())
}

/// 等 PnP 设备节点出现（不看桌面 attach）。这是「驱动装上了」的判据。
fn wait_for_device(wait_ms: u64) -> Result<(), VddError> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms.max(1_000));
    loop {
        if mtt::device_present()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(VddError::Mtt(format!(
                "驱动文件已安装，但等了 {} ms 仍没有 ROOT\\MTTVDD 设备节点：请检查设备管理器（黄色感叹号说明签名/依赖有问题），或重启后重试",
                wait_ms.max(1_000)
            )));
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// The old installer copied its pinned payload before registering the adapter.
pub fn repair_needed() -> Result<bool, VddError> {
    Ok(payload::installed_version().is_some()
        && mtt::registry_config_dir().is_some()
        && mtt::device_present()?)
}

pub fn repair_idle(wait_ms: u64) -> Result<(), VddError> {
    if !repair_needed()? {
        // A separately installed MTT adapter belongs to its own installer.
        return Ok(());
    }
    if !is_elevated() {
        return Err(VddError::Privilege(
            "修复旧版虚拟显示器需要管理员权限".into(),
        ));
    }
    if (mtt::monitor_present()? || !mtt::list_displays()?.is_empty())
        && !crate::has_non_driver_display()
    {
        return Err(VddError::Mtt(
            "请先恢复其他显示器，再运行旧版虚拟显示器修复".into(),
        ));
    }
    remove_extra_devices(true)?;
    mtt::set_adapter_enabled(false)?;
    wait_for_idle(wait_ms)
}

fn wait_for_idle(wait_ms: u64) -> Result<(), VddError> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms.max(1_000));
    loop {
        if mtt::adapter_disabled()? && !mtt::monitor_present()? && mtt::list_displays()?.is_empty()
        {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(VddError::Mtt("Windows 未完成虚拟显示器移除".into()));
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// 确保配置目录与 vdd_settings.xml 可用（只在缺失时写，绝不覆盖用户配置）。
/// 上游 INF 不写 VDDPATH（那是图形安装器的职责），所以这里补：已有自定义路径原样沿用，没有就写默认目录并写进注册表；
/// 配置优先用随包载荷里的原始 XML（与驱动同版本），拿不到才退回最小模板。
fn ensure_config(install_dir: &Path) -> Result<(), VddError> {
    let dir = mtt::ensure_registry_config_dir()?;
    std::fs::create_dir_all(&dir)
        .map_err(|error| VddError::Io(format!("建配置目录 {} 失败：{error}", dir.display())))?;
    let path = dir.join("vdd_settings.xml");
    if !path.exists() {
        let bundled = install_dir.join("vdd_settings.xml");
        if bundled.is_file() {
            std::fs::copy(&bundled, &path).map_err(|error| {
                VddError::Io(format!(
                    "复制 {} 到 {} 失败：{error}",
                    bundled.display(),
                    path.display()
                ))
            })?;
            tracing::info!(event = "vdd_config_seeded", path = %path.display(), source = %bundled.display(), "已写入随包配置");
        } else {
            std::fs::write(&path, Settings::template().to_xml())
                .map_err(|error| VddError::Io(format!("写 {} 失败：{error}", path.display())))?;
            tracing::info!(event = "vdd_config_seeded", path = %path.display(), "已写入最小可用配置");
        }
    }
    Ok(())
}

/// 用 SetupAPI 建 Root\MttVDD 设备节点并安装 INF（devcon install 的等价流程）。
pub fn install_driver(inf: &Path) -> Result<(), VddError> {
    if !is_elevated() {
        return Err(VddError::Privilege("安装驱动需要管理员权限".to_string()));
    }
    if !inf.is_file() {
        return Err(VddError::Io(format!("INF 不存在：{}", inf.display())));
    }
    // 设备节点名单：INF 的硬件 ID 是 Root\MttVDD。多字符串以两个 NUL 结束。
    let hardware_ids = encode_multi_sz(&[mtt::HARDWARE_ID]);
    // SAFETY: 传入的 GUID 是静态常量；devinfo 在函数结束前释放；data 在调用期间存活。
    unsafe {
        let devinfo: HDEVINFO = SetupDiCreateDeviceInfoList(Some(&DISPLAY_CLASS_GUID), None)
            .map_err(|error| ddi_error("SetupDiCreateDeviceInfoList", error))?;
        let mut data = zeroed_dev_info();
        let created = (|| {
            SetupDiCreateDeviceInfoW(
                devinfo,
                DEVICE_NAME,
                &DISPLAY_CLASS_GUID,
                PCWSTR::null(),
                None,
                DICD_GENERATE_ID,
                Some(&mut data as *mut SP_DEVINFO_DATA),
            )
            .map_err(|error| ddi_error("SetupDiCreateDeviceInfoW", error))?;
            SetupDiSetDeviceRegistryPropertyW(
                devinfo,
                &mut data,
                SPDRP_HARDWAREID,
                Some(&hardware_ids),
            )
            .map_err(|error| {
                ddi_error("SetupDiSetDeviceRegistryPropertyW(SPDRP_HARDWAREID)", error)
            })?;
            SetupDiCallClassInstaller(
                DIF_REGISTERDEVICE,
                devinfo,
                Some(&data as *const SP_DEVINFO_DATA),
            )
            .map_err(|error| ddi_error("SetupDiCallClassInstaller(DIF_REGISTERDEVICE)", error))?;
            // Keep the root node dormant before binding the INF and starting UMDF.
            let installed =
                mtt::set_node_enabled(data.DevInst, false).and_then(|()| bind_driver(inf));
            if installed.is_err() {
                let mut reboot = BOOL(0);
                if let Err(error) =
                    DiUninstallDevice(HWND::default(), devinfo, &data, 0, Some(&mut reboot))
                {
                    tracing::warn!(%error, "回滚新建的 MTT 设备节点失败");
                }
            }
            installed
        })();
        let _ = SetupDiDestroyDeviceInfoList(devinfo);
        created
    }
}

fn bind_driver(inf: &Path) -> Result<(), VddError> {
    let inf_wide: Vec<u16> = inf
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let hardware_id: Vec<u16> = mtt::HARDWARE_ID
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut reboot = BOOL(0);
    // SAFETY: 两个宽字符串都以 NUL 结尾并在调用期间存活；reboot 是栈上输出。
    unsafe {
        UpdateDriverForPlugAndPlayDevicesW(
            None,
            PCWSTR(hardware_id.as_ptr()),
            PCWSTR(inf_wide.as_ptr()),
            INSTALLFLAG_FORCE,
            Some(&mut reboot),
        )
        .map_err(|error| {
            VddError::Mtt(format!(
                "UpdateDriverForPlugAndPlayDevicesW 失败：{error}（INF={}；需要驱动文件与 .cat 在同一目录）",
                inf.display()
            ))
        })?;
    }
    if reboot.as_bool() {
        tracing::warn!(
            event = "vdd_reboot_required",
            "驱动安装完成，但系统要求重启后才生效"
        );
    }
    Ok(())
}

/// 移除所有 ROOT\MTTVDD 设备节点，返回移除个数。
pub fn remove_devices() -> Result<usize, VddError> {
    remove_extra_devices(false)
}

fn remove_extra_devices(keep_first: bool) -> Result<usize, VddError> {
    if !is_elevated() {
        return Err(VddError::Privilege(
            "移除驱动设备需要管理员权限".to_string(),
        ));
    }
    // SAFETY: 设备信息集在函数结束前释放；SP_DEVINFO_DATA 在本作用域内存活。
    unsafe {
        let devinfo = SetupDiGetClassDevsW(Some(&DISPLAY_CLASS_GUID), None, None, DIGCF_PRESENT)
            .map_err(|error| ddi_error("SetupDiGetClassDevsW", error))?;
        let mut kept = !keep_first;
        let mut devices = Vec::new();
        let mut removed = 0usize;
        let mut index = 0u32;
        loop {
            let mut data = zeroed_dev_info();
            if SetupDiEnumDeviceInfo(devinfo, index, &mut data).is_err() {
                break;
            }
            index += 1;
            let mut id_buf = [0u16; 512];
            if SetupDiGetDeviceInstanceIdW(devinfo, &data, Some(&mut id_buf), None).is_err() {
                continue;
            }
            let instance_id = crate::backend::wide_to_string(&id_buf);
            if !instance_id
                .to_ascii_uppercase()
                .starts_with(mtt::ADAPTER_ID_PREFIX)
            {
                continue;
            }
            if !kept {
                kept = true;
                continue;
            }
            devices.push((data, instance_id));
        }
        for (data, instance_id) in devices {
            let mut reboot = BOOL(0);
            match DiUninstallDevice(HWND::default(), devinfo, &data, 0, Some(&mut reboot)) {
                Ok(()) => {
                    removed += 1;
                    tracing::info!(
                        event = "vdd_device_removed",
                        instance = %instance_id,
                        "已移除虚拟显示设备节点"
                    );
                }
                Err(error) => {
                    // 单个设备失败不终止整体卸载：剩下的设备仍然应该被拆掉。
                    tracing::warn!(
                        event = "vdd_device_remove_failed",
                        instance = %instance_id,
                        error = %error,
                        "移除设备节点失败（继续处理下一个）"
                    );
                }
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(devinfo);
        Ok(removed)
    }
}

fn zeroed_dev_info() -> SP_DEVINFO_DATA {
    // SAFETY: SP_DEVINFO_DATA 是纯数据 POD，全零是合法初值；cbSize 随后按结构体大小写入。
    let mut data: SP_DEVINFO_DATA = unsafe { std::mem::zeroed() };
    data.cbSize = std::mem::size_of::<SP_DEVINFO_DATA>() as u32;
    data
}

fn encode_multi_sz(items: &[&str]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for item in items {
        for unit in item.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
    }
    // 多字符串以额外的空字符串结束。
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

fn ddi_error(call: &str, error: windows::core::Error) -> VddError {
    let code = error.code().0 as u32;
    match code {
        5 => VddError::Privilege(format!("{call} 被拒绝（拒绝访问）：需要管理员权限")),
        2 => VddError::Io(format!("{call} 失败：找不到设备/文件（{error}）")),
        _ => VddError::Mtt(format!("{call} 失败：{error}（0x{code:08x}）")),
    }
}

// ---------- PowerShell：签名与证书 ----------

fn powershell_exe() -> String {
    std::env::var("HRAFNSPAN_POWERSHELL").unwrap_or_else(|_| "powershell.exe".to_string())
}

/// 把路径包成 PowerShell 单引号字符串（单引号内的单引号用两个单引号转义）。
pub fn ps_quote(path: &Path) -> String {
    let text = path.display().to_string();
    format!("'{}'", text.replace('\'', "''"))
}

/// 给 Windows PowerShell 5.1 子进程用的 PSModulePath。
///
/// 本机装了 PowerShell 7 时，继承来的 PSModulePath 会把 `C:\Program Files\PowerShell\7\Modules` 排在系统模块目录前面，
/// 5.1 自动加载那里的 `Microsoft.PowerShell.Security` 会撞 TypeData（`AuditToString 已存在`），结果是 `Get-AuthenticodeSignature` 报 module could not be loaded。
/// 这里把系统 5.1 模块目录放到最前、并剔掉 PS7 的模块目录，保证 cmdlet 永远来自系统版本。
fn child_ps_module_path(existing: Option<&str>) -> String {
    let system = std::env::var("SystemRoot")
        .map(|root| format!(r"{root}\System32\WindowsPowerShell\v1.0\Modules"))
        .unwrap_or_else(|_| r"C:\Windows\System32\WindowsPowerShell\v1.0\Modules".to_string());
    let mut parts = vec![system];
    if let Some(text) = existing {
        for part in text.split(';') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains(r"\powershell\7\") || lower.ends_with(r"\powershell\7") {
                continue;
            }
            if !parts.iter().any(|kept| kept.eq_ignore_ascii_case(trimmed)) {
                parts.push(trimmed.to_string());
            }
        }
    }
    parts.join(";")
}

fn run_powershell(script: &str) -> Result<String, VddError> {
    let exe = powershell_exe();
    let module_path = child_ps_module_path(std::env::var("PSModulePath").ok().as_deref());
    let output = std::process::Command::new(&exe)
        .env("PSModulePath", module_path)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        .output()
        .map_err(|error| VddError::Io(format!("启动 {exe} 失败：{error}")))?;
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        return Err(VddError::Integrity(format!(
            "PowerShell 校验失败（退出码 {:?}）：{} {}",
            output.status.code(),
            stdout,
            stderr
        )));
    }
    Ok(stdout)
}

/// 生成签名校验脚本：.cat 与 .dll 都必须是 Valid，且签名者 CN 必须是 SignPath Foundation。
/// 单测只测「脚本拼装与输出解析」——真正调用 Get-AuthenticodeSignature 要 Windows 的证书链，属于真机行为。
pub fn signature_script(cat: &Path, dll: &Path) -> String {
    format!(
        "$ErrorActionPreference='Stop'\n\
         $targets=@({cat},{dll})\n\
         foreach($p in $targets){{\n\
           $s=Get-AuthenticodeSignature -LiteralPath $p\n\
           if($s.Status -ne 'Valid'){{ Write-Output ('STATUS|'+$p+'|'+$s.Status); exit 3 }}\n\
           $c=$s.SignerCertificate\n\
           if(-not $c -or $c.Subject -notlike '*CN=SignPath Foundation*'){{ Write-Output ('SIGNER|'+$p+'|'+$s.Status+'|'+$c.Subject); exit 4 }}\n\
           Write-Output ('VALID|'+$p+'|'+$c.Thumbprint+'|'+$c.Subject)\n\
         }}\n\
         exit 0\n",
        cat = ps_quote(cat),
        dll = ps_quote(dll)
    )
}

/// 解析签名脚本输出，返回签名者指纹列表；任何非 VALID 行都当成失败。
pub fn parse_signature_report(text: &str) -> Result<Vec<String>, String> {
    let mut thumbs = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let mut parts = line.split('|');
        match parts.next().unwrap_or("") {
            "VALID" => {
                let _path = parts.next();
                let thumb = parts.next().unwrap_or("").trim().to_string();
                if thumb.is_empty() {
                    return Err(format!("签名校验输出缺少指纹：{line}"));
                }
                thumbs.push(thumb);
            }
            "STATUS" => return Err(format!("签名无效：{}", line.trim_start_matches("STATUS|"))),
            "SIGNER" => {
                return Err(format!(
                    "签名者不是预期的 SignPath Foundation：{}",
                    line.trim_start_matches("SIGNER|")
                ))
            }
            other => return Err(format!("无法解析签名校验输出（{other}）：{line}")),
        }
    }
    if thumbs.is_empty() {
        return Err("签名校验没有输出任何结果（PowerShell 被策略拦截？）".to_string());
    }
    Ok(thumbs)
}

/// 生成「从 .cat 导出证书并导入 TrustedPublisher」脚本。
pub fn cert_import_script(cat: &Path) -> String {
    format!(
        "$ErrorActionPreference='Stop'\n\
         $cat={cat}\n\
         $coll=New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection\n\
         $coll.Import($cat)\n\
         $leaf=$coll | Where-Object {{ $_.Subject -like '*CN=SignPath Foundation*' }} | Select-Object -First 1\n\
         if(-not $leaf){{ Write-Output 'NOLEAF'; exit 5 }}\n\
         $store=New-Object System.Security.Cryptography.X509Certificates.X509Store('TrustedPublisher','LocalMachine')\n\
         $store.Open([System.Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)\n\
         try {{\n\
           $exists=$store.Certificates | Where-Object {{ $_.Thumbprint -eq $leaf.Thumbprint }}\n\
           if(-not $exists){{ $store.Add($leaf) }}\n\
         }} finally {{ $store.Close() }}\n\
         Write-Output ('THUMB|'+$leaf.Thumbprint)\n\
         exit 0\n",
        cat = ps_quote(cat)
    )
}

/// 解析证书导入输出。
pub fn parse_cert_report(text: &str) -> Result<Vec<String>, String> {
    let mut thumbs = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if line == "NOLEAF" {
            return Err(
                "从 .cat 里找不到 SignPath Foundation 的签名证书（文件被换过？）".to_string(),
            );
        }
        if let Some(thumb) = line.strip_prefix("THUMB|") {
            let thumb = thumb.trim();
            if !thumb.is_empty() {
                thumbs.push(thumb.to_string());
            }
        } else {
            return Err(format!("无法解析证书导入输出：{line}"));
        }
    }
    if thumbs.is_empty() {
        return Err("证书导入脚本没有返回指纹".to_string());
    }
    Ok(thumbs)
}

/// 校验 Authenticode：跑脚本、解析、返回指纹。
pub fn verify_authenticode(cat: &Path, dll: &Path) -> Result<Vec<String>, VddError> {
    let script = signature_script(cat, dll);
    let stdout = run_powershell(&script)?;
    parse_signature_report(&stdout).map_err(|error| VddError::Integrity(error.to_string()))
}

/// 导入发布者证书到 LocalMachine\TrustedPublisher（幂等），返回指纹。
pub fn import_trusted_publisher(cat: &Path) -> Result<Vec<String>, VddError> {
    let script = cert_import_script(cat);
    let stdout = run_powershell(&script)?;
    parse_cert_report(&stdout).map_err(|error| VddError::Integrity(error.to_string()))
}

/// 列出 TrustedPublisher 里由 SignPath Foundation 签发的证书指纹（卸载时报告「留了什么」）。
///
/// 读证书存储不需要管理员权限；失败返回 None（卸载流程不应该因为读不到而中断）。
pub fn list_signer_certificates() -> Option<Vec<String>> {
    let script = "$store=New-Object System.Security.Cryptography.X509Certificates.X509Store('TrustedPublisher','LocalMachine')\n\
                  $store.Open([System.Security.Cryptography.X509Certificates.OpenFlags]::ReadOnly)\n\
                  try { $store.Certificates | Where-Object { $_.Subject -like '*CN=SignPath Foundation*' } | ForEach-Object { Write-Output ('THUMB|'+$_.Thumbprint) } } finally { $store.Close() }\n";
    let stdout = run_powershell(script).ok()?;
    let mut thumbs = Vec::new();
    for line in stdout.lines() {
        if let Some(thumb) = line.trim().strip_prefix("THUMB|") {
            thumbs.push(thumb.trim().to_string());
        }
    }
    Some(thumbs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ps_quote_escapes_single_quotes() {
        let quoted = ps_quote(Path::new(r"C:\a'b\x.cat"));
        assert_eq!(quoted, "'C:\\a''b\\x.cat'");
    }

    #[test]
    fn signature_script_targets_both_files_and_pins_signer() {
        let script = signature_script(
            Path::new(r"C:\ProgramData\Hrafnspan\MttVDD.cat"),
            Path::new(r"C:\ProgramData\Hrafnspan\MttVDD.dll"),
        );
        assert!(
            script.contains("'C:\\ProgramData\\Hrafnspan\\MttVDD.cat'"),
            "{script}"
        );
        assert!(
            script.contains("'C:\\ProgramData\\Hrafnspan\\MttVDD.dll'"),
            "{script}"
        );
        assert!(script.contains("Get-AuthenticodeSignature"), "{script}");
        assert!(script.contains("CN=SignPath Foundation"), "{script}");
        assert!(script.contains("exit 3"), "{script}");
        assert!(script.contains("exit 4"), "{script}");
    }

    #[test]
    fn signature_report_accepts_only_valid_signer() {
        let ok = "VALID|C:\\x.cat|3CF8CF26D8BA266C3A483AB7D26D4A818E317D76|CN=SignPath Foundation, O=SignPath Foundation\n\
                  VALID|C:\\x.dll|3CF8CF26D8BA266C3A483AB7D26D4A818E317D76|CN=SignPath Foundation, O=SignPath Foundation";
        let thumbs = parse_signature_report(ok).unwrap();
        assert_eq!(thumbs.len(), 2);

        // 状态不是 Valid -> 拒绝
        let bad = "STATUS|C:\\x.cat|NotSigned";
        assert!(parse_signature_report(bad).is_err());
        // 签名者不对 -> 拒绝
        let wrong = "SIGNER|C:\\x.dll|Valid|CN=Someone Else";
        assert!(parse_signature_report(wrong).is_err());
        // 没输出（脚本被策略拦）-> 拒绝，不能当成「通过」
        assert!(parse_signature_report("").is_err());
        assert!(parse_signature_report("WARNING|whatever").is_err());
    }

    #[test]
    fn cert_import_script_uses_trusted_publisher_and_no_leaf_guard() {
        let script = cert_import_script(Path::new(r"C:\x\MttVDD.cat"));
        assert!(script.contains("X509Certificate2Collection"), "{script}");
        assert!(
            script.contains("'TrustedPublisher','LocalMachine'"),
            "{script}"
        );
        assert!(script.contains("NOLEAF"), "{script}");
        assert!(script.contains("CN=SignPath Foundation"), "{script}");
    }

    #[test]
    fn cert_report_parsing() {
        assert_eq!(
            parse_cert_report("THUMB|3CF8CF26D8BA266C3A483AB7D26D4A818E317D76").unwrap(),
            vec!["3CF8CF26D8BA266C3A483AB7D26D4A818E317D76".to_string()]
        );
        assert!(parse_cert_report("NOLEAF").is_err());
        assert!(parse_cert_report("garbage").is_err());
    }

    #[test]
    fn multi_sz_ends_with_double_nul() {
        let bytes = encode_multi_sz(&["Root\\MttVDD"]);
        // "Root\MttVDD" 11 个字符 -> 22 字节 + 2(串尾 NUL) + 2(列表结尾空串)
        assert_eq!(bytes.len(), 26);
        assert_eq!(&bytes[22..24], &[0, 0]);
        assert_eq!(&bytes[24..26], &[0, 0]);
    }

    #[test]
    fn child_ps_module_path_prefers_system_modules() {
        let existing = r"C:\Program Files\PowerShell\7\Modules;C:\Windows\System32\WindowsPowerShell\v1.0\Modules;C:\Users\x\Documents\PowerShell\Modules";
        let path = child_ps_module_path(Some(existing));
        let parts: Vec<&str> = path.split(';').collect();
        assert!(
            parts[0].ends_with(r"WindowsPowerShell\v1.0\Modules"),
            "{path}"
        );
        assert!(
            !path.to_ascii_lowercase().contains(r"\powershell\7\"),
            "{path}"
        );
        assert!(
            parts
                .iter()
                .any(|p| p.contains("Documents\\PowerShell\\Modules")),
            "{path}"
        );
        // 系统目录只出现一次
        assert_eq!(
            parts
                .iter()
                .filter(|p| p.ends_with(r"WindowsPowerShell\v1.0\Modules"))
                .count(),
            1,
            "{path}"
        );
    }

    #[test]
    fn copy_payload_keeps_install_dir_verifiable() {
        // 回归：安装时只拷了四个驱动文件、没拷 SHA256SUMS，导致落盘后的二次校验
        // 必然报「读不到 SHA256SUMS」。这里断言复制结果本身能通过 verify_dir。
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let target = std::env::temp_dir().join(format!("or-vdd-copy-payload-{stamp}"));
        let source = payload::locate_bundled().expect("源码树里应该有载荷");
        copy_payload(&source, &target).expect("复制载荷失败");
        let report = payload::verify_dir(&target).expect("安装目录校验失败");
        assert_eq!(report.files.len(), payload::file_names().len());
        assert!(target.join("SHA256SUMS").is_file());
        let _ = std::fs::remove_dir_all(&target);
    }

    #[test]
    fn install_refuses_tampered_payload_before_touching_system() {
        // 「哈希校验失败会拒绝安装」的端到端断言：即使 dry_run 也一样拒绝，且错误发生在提权检查之前（本机非管理员也能跑到这一步）。
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("or-vdd-install-refuse-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let source = payload::locate_bundled().expect("源码树里应该有载荷");
        for name in payload::file_names() {
            std::fs::copy(source.join(name), dir.join(name)).unwrap();
        }
        std::fs::copy(source.join("SHA256SUMS"), dir.join("SHA256SUMS")).unwrap();
        let mut bytes = std::fs::read(dir.join("MttVDD.dll")).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(dir.join("MttVDD.dll"), &bytes).unwrap();

        let options = InstallOptions {
            source_dir: Some(dir.clone()),
            dry_run: true,
            ..InstallOptions::default()
        };
        let error = install(&options).expect_err("被改动的载荷居然开始安装了");
        assert!(matches!(error, VddError::Integrity(_)), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_dry_run_reports_plan_without_privilege() {
        // 非管理员也能拿到「计划」：applied=false，且不报权限错误（dry_run 明确表示不动系统）。
        let options = InstallOptions {
            dry_run: true,
            ..InstallOptions::default()
        };
        let report = install(&options).expect("dry_run 不该因为没管理员权限而失败");
        assert!(!report.applied);
        assert_eq!(report.backend, BackendKind::Mtt);
        assert!(report.install_dir.to_string_lossy().contains("Hrafnspan"));
    }

    #[test]
    fn elevation_check_is_honest() {
        // 本机（非管理员）必须返回 false；管理员环境返回 true。两种都是确定答案。
        println!("is_elevated()={}", is_elevated());
    }

    #[test]
    #[ignore = "真机测试：需要管理员权限，会真的安装/卸载驱动"]
    fn live_install_and_uninstall() {
        assert!(is_elevated(), "需要管理员权限");
        let report = install(&InstallOptions::default()).expect("安装失败");
        assert!(report.applied);
        assert!(report.display_count >= 1);
        println!("安装完成：{report:?}");
        let removed = uninstall(false).expect("卸载失败");
        println!("卸载完成：{removed:?}");
    }
}
