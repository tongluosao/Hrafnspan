//! MTT 虚拟显示器后端（Microsoft/MikeTheTech Virtual Display Driver，pin 26.12.3）。
//!
//! 控制面不是 IOCTL 而是三条腿，缺一不可：
//!
//! 1. 注册表：HKLM\SOFTWARE\MikeTheTech\VirtualDisplayDriver 的 REG_SZ 值 VDDPATH 指向配置目录，
//!    配置文件是 VDDPATH\vdd_settings.xml；路径必须读注册表，用户可以在安装时换目录。
//! 2. 命名管道：\\.\pipe\MTTVirtualDisplayPipe，PIPE_TYPE_MESSAGE，服务端 ACL 是 D:(A;;GA;;;WD)（普通用户可读写），
//!    命令是 UTF-16LE 文本；**每条命令一个连接**——驱动 HandleClient 只 ReadFile 一次就 DisconnectNamedPipe。
//! 3. 设备节点：Root\MttVDD 的适配器实例，桌面上表现为若干 \\.\DISPLAYn；识别它只能靠 DeviceID 前缀 ROOT\MTTVDD。
//!
//! 两个驱动事实（来自 Driver.cpp 源码）直接决定了 API 形状：
//!
//! - count = 0 不会关掉虚拟屏（if (monitorcount == 0) monitorcount = 1），所以会话结束后由宿主在恢复原屏后通过 PnP 停用临时适配器。
//! - global 里每个 g_refresh_rate 会与 resolutions 里每个 (width,height) 交叉生成模式；只改 resolutions 不清 global，模式表里会多出用户没要求的组合。

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows::core::{w, GUID, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Disable_DevNode, CM_Enable_DevNode, CM_Get_DevNode_Status, CM_Get_Device_IDW, CM_Get_Parent,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW, CM_DISABLE_PERSIST,
    CM_PROB_DISABLED, CONFIGRET, CR_SUCCESS, DIGCF_PRESENT, SP_DEVINFO_DATA,
};
use windows::Win32::Devices::Display::{SetDisplayConfig, SDC_APPLY, SDC_TOPOLOGY_EXTEND};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_IO_PENDING, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS, GENERIC_READ, GENERIC_WRITE,
    HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_MODE,
    OPEN_EXISTING,
};
use windows::Win32::System::Pipes::{
    SetNamedPipeHandleState, WaitNamedPipeW, PIPE_READMODE_MESSAGE,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegGetValueW, RegSetValueExW,
    HKEY, HKEY_LOCAL_MACHINE, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::System::Threading::CreateEventW;
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResultEx, OVERLAPPED};

use crate::backend::{
    enumerate_adapters, BackendKind, DisplayInfo, InstallOptions, InstallReport, ModeSpec,
    ProbeState, UninstallReport, VddBackend,
};
use crate::provision;
use crate::settings::{Settings, MAX_MONITORS, MIN_MONITORS};
use crate::VddError;

/// 注册表里的配置根键（INF 安装时写入 VDDPATH）。
const REG_KEY: PCWSTR = w!(r"SOFTWARE\MikeTheTech\VirtualDisplayDriver");
/// 指向配置目录的 REG_SZ 值名。
const REG_VALUE_VDDPATH: PCWSTR = w!("VDDPATH");
/// 控制管道名字（驱动自己创建，消息模式）。
const PIPE_NAME: PCWSTR = w!(r"\\.\pipe\MTTVirtualDisplayPipe");
/// 单条管道命令的最长等待。驱动是 UMDF，正常毫秒级；卡住就必须放弃，
/// 否则调用方（被控端启动路径）会卡在一条可能永远不回的 ReadFile 上。
pub const PIPE_TIMEOUT_MS: u32 = 3000;
/// 注册表缺失 VDDPATH 时使用的默认配置目录（与上游安装器的默认值一致）。
pub const DEFAULT_CONFIG_DIR: &str = r"C:\VirtualDisplayDriver";
/// 适配器设备实例 ID 前缀。这是唯一可靠的「这块屏是不是 MTT 的」判据。
pub const ADAPTER_ID_PREFIX: &str = r"ROOT\MTTVDD";
/// 显示设备类 GUID（与 INF 的 ClassGUID 相同）。
const DISPLAY_CLASS_GUID: GUID = GUID::from_u128(0x4d36e968_e325_11ce_bfc1_08002be10318);
const MONITOR_CLASS_GUID: GUID = GUID::from_u128(0x4d36e96e_e325_11ce_bfc1_08002be10318);
/// INF 里的硬件 ID（安装/卸载都要它）。
pub const HARDWARE_ID: &str = r"Root\MttVDD";
/// 驱动重载配置的命令。
const CMD_RELOAD: &str = "RELOAD_DRIVER";
/// 探测命令（驱动回 "PONG"）。
const CMD_PING: &str = "PING";

/// 探测结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MttState {
    /// 注册表/管道/设备都在。version 是随包载荷版本（拿不到就是 None）。
    Installed {
        version: Option<String>,
        config_dir: PathBuf,
    },
    NotInstalled,
    DriverError(String),
}

impl MttState {
    pub fn is_installed(&self) -> bool {
        matches!(self, MttState::Installed { .. })
    }
}

/// 管道错误。单独一个类型，是为了让上层能区分「驱动没装」和「驱动装了但管道坏了」。
#[derive(Debug, thiserror::Error)]
pub enum MttPipeError {
    #[error("虚拟显示器控制管道连不上（{0}）：驱动可能没装、没加载，或 IddCx 启动失败")]
    Connect(String),
    #[error("写管道失败：{0}")]
    Write(String),
    #[error("读管道回复失败：{0}")]
    Read(String),
    #[error("驱动对 {command} 在 {timeout_ms} ms 内没有回应")]
    Timeout { command: String, timeout_ms: u32 },
}

/// 从注册表读配置目录。没有 VDDPATH 返回 None。
/// 不做「猜默认路径」的兜底：注册表没写说明安装不完整，猜一个 C:\VirtualDisplayDriver 只会把配置写到没人读的地方。
pub fn registry_config_dir() -> Option<PathBuf> {
    let mut buf = [0u16; 1024];
    let mut size = (buf.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: 输出缓冲是本函数栈数组，长度按字节如实传入；RegGetValueW 只写到 size 以内。
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            REG_KEY,
            REG_VALUE_VDDPATH,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let text = crate::backend::wide_to_string(&buf).trim().to_string();
    if text.is_empty() {
        return None;
    }
    Some(PathBuf::from(text))
}

/// 配置目录；缺失时报明确错误（而不是返回默认值）。
pub fn config_dir() -> Result<PathBuf, VddError> {
    registry_config_dir().ok_or_else(|| {
        VddError::Mtt(
            "注册表里没有 VDDPATH（HKLM\\SOFTWARE\\MikeTheTech\\VirtualDisplayDriver）：驱动可能没装好，或安装时未写入配置目录"
                .to_string(),
        )
    })
}

/// 确保注册表里有 VDDPATH：已有自定义路径就原样返回；缺失时写入默认目录。
/// 上游 INF 只装驱动不写这个值（写它的是图形安装器），而我们走 SetupAPI 装驱动，所以必须自己补上，否则管道不会回 PONG。
pub fn ensure_registry_config_dir() -> Result<PathBuf, VddError> {
    if let Some(dir) = registry_config_dir() {
        return Ok(dir);
    }
    let dir = PathBuf::from(DEFAULT_CONFIG_DIR);
    write_registry_config_dir(&dir)?;
    Ok(dir)
}

/// 把 VDDPATH（REG_SZ）写进 HKLM。需要管理员权限。
pub fn write_registry_config_dir(dir: &Path) -> Result<(), VddError> {
    use std::os::windows::ffi::OsStrExt;

    let mut key = HKEY::default();
    // SAFETY: 键名是静态宽字符串；key 是栈上输出，成功后立刻关闭。
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            REG_KEY,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(VddError::Mtt(format!(
            "写注册表 HKLM\\SOFTWARE\\MikeTheTech\\VirtualDisplayDriver 失败（0x{:08x}）：需要管理员权限",
            status.0
        )));
    }
    let mut data: Vec<u8> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .flat_map(|unit| unit.to_le_bytes())
        .collect();
    // SAFETY: data 在调用期间存活；key 已打开。
    let status = unsafe { RegSetValueExW(key, REG_VALUE_VDDPATH, None, REG_SZ, Some(&data)) };
    // SAFETY: key 由 RegCreateKeyExW 打开，只关一次。
    unsafe {
        let _ = RegCloseKey(key);
    }
    if status != ERROR_SUCCESS {
        data.fill(0);
        return Err(VddError::Mtt(format!(
            "写注册表值 VDDPATH 失败（0x{:08x}）：需要管理员权限",
            status.0
        )));
    }
    tracing::info!(event = "vdd_registry_config_dir", path = %dir.display(), "已写入 VDDPATH");
    Ok(())
}

/// 删除 VDDPATH 与空键（卸载时调用；配置目录本身按文档保留）。
pub fn remove_registry_config_dir() -> Result<(), VddError> {
    let mut key = HKEY::default();
    // SAFETY: 只打开已有键；key 是本函数输出。
    let status = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            REG_KEY,
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
    };
    if status == ERROR_SUCCESS {
        // SAFETY: key 有效；删值和删空键失败都不影响结果。
        unsafe {
            let _ = RegDeleteValueW(key, REG_VALUE_VDDPATH);
            let _ = RegCloseKey(key);
            let _ = RegDeleteKeyW(HKEY_LOCAL_MACHINE, REG_KEY);
        }
    }
    Ok(())
}

/// 配置文件路径。
pub fn settings_path() -> Result<PathBuf, VddError> {
    Ok(config_dir()?.join("vdd_settings.xml"))
}

/// 命令编码：UTF-16LE + 结尾 NUL。
/// 单独抽出来是为了能单测（管道要真驱动才能连）。NUL 不是可选的：驱动用 std::wstring(buffer) 构造命令字符串，没有 NUL 会读越界。
fn encode_utf16le_nul(command: &str) -> Vec<u8> {
    let mut bytes: Vec<u8> = Vec::with_capacity(command.len() * 2 + 2);
    for unit in command.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

/// 连一次管道（带总超时）。
fn pipe_dial(timeout_ms: u32) -> Result<HANDLE, MttPipeError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    loop {
        // SAFETY: 管道名是静态字符串；打开的是本机命名管道，不涉及文件系统。
        let attempt = unsafe {
            CreateFileW(
                PIPE_NAME,
                (GENERIC_READ | GENERIC_WRITE).0,
                // 独占打开：驱动一侧每次只处理一条命令，多人共享句柄只会互相截断。
                FILE_SHARE_MODE(0),
                None,
                OPEN_EXISTING,
                // 异步打开：读/写都带 OVERLAPPED，超时才能真正 CancelIoEx 取消，
                // 而不是在同步 ReadFile 上无限阻塞（这是控制面保持低延迟的关键）。
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match attempt {
            Ok(handle) => {
                // 消息模式：驱动的服务端是 PIPE_TYPE_MESSAGE，按消息读才不会把后续日志
                // 和回复粘在一起。失败也不致命（字节模式同样能读 PONG），所以只忽略错误。
                let mode = PIPE_READMODE_MESSAGE;
                // SAFETY: handle 刚打开且有效；mode 是栈上输入。
                unsafe {
                    let _ = SetNamedPipeHandleState(handle, Some(&mode), None, None);
                }
                return Ok(handle);
            }
            Err(error) => {
                if Instant::now() >= deadline {
                    return Err(MttPipeError::Connect(error.to_string()));
                }
                // 驱动可能在忙（正在 reload），等一小会儿再试。WaitNamedPipeW 的语义是
                // 「等一个实例可用」，失败也无所谓——下面还有 sleep 兜底。
                // SAFETY: 静态管道名，超时值合法。
                unsafe {
                    let _ = WaitNamedPipeW(PIPE_NAME, 200);
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// 发一条命令，可选读回复。每次调用都新建连接（驱动只读一次）。
fn pipe_command(
    command: &str,
    expect_reply: bool,
    timeout_ms: u32,
) -> Result<Option<String>, MttPipeError> {
    let handle = pipe_dial(timeout_ms)?;
    let outcome = (|| {
        write_utf16(handle, command, timeout_ms)?;
        if expect_reply {
            Ok(Some(read_reply(handle, command, timeout_ms)?))
        } else {
            Ok(None)
        }
    })();
    // SAFETY: handle 由 pipe_dial 返回，本函数独占；读/写都在这里完成（超时会 CancelIoEx）。
    unsafe {
        let _ = CloseHandle(handle);
    }
    outcome
}

fn write_utf16(handle: HANDLE, command: &str, timeout_ms: u32) -> Result<(), MttPipeError> {
    let bytes = encode_utf16le_nul(command);

    // SAFETY: 事件归本函数所有，用完关闭；OVERLAPPED 与缓冲在本函数栈上，等完成后再离开。
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|error| MttPipeError::Write(format!("建写完成事件失败：{error}")))?;
    let mut overlapped = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut written = 0u32;
    // SAFETY: 句柄有效；bytes 在等待期间存活。
    let call = unsafe {
        WriteFile(
            handle,
            Some(&bytes),
            Some(&mut written),
            Some(&mut overlapped),
        )
    };
    let result = match call {
        Ok(()) => Ok(()),
        Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
            // SAFETY: overlapped 与事件都还活着。
            unsafe { GetOverlappedResultEx(handle, &overlapped, &mut written, timeout_ms, false) }
                .map_err(|error| MttPipeError::Write(format!("{error}（写了 0 字节？）")))
        }
        Err(error) => Err(MttPipeError::Write(error.to_string())),
    };
    // SAFETY: event 是本函数创建的，只关一次。
    unsafe {
        let _ = CloseHandle(event);
    }
    result
}

fn read_reply(handle: HANDLE, command: &str, timeout_ms: u32) -> Result<String, MttPipeError> {
    // 驱动 ReadFile 的上限是 128 wchar；我们读 512 字节足够容纳所有已知回复。
    let mut buf = [0u8; 512];
    // SAFETY: 事件归本函数所有；缓冲与 OVERLAPPED 在等待期间存活。
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
        .map_err(|error| MttPipeError::Read(format!("建读完成事件失败：{error}")))?;
    let mut overlapped = OVERLAPPED {
        hEvent: event,
        ..Default::default()
    };
    let mut read = 0u32;
    // SAFETY: 句柄有效，buf 长度如实传入。
    let call = unsafe {
        ReadFile(
            handle,
            Some(&mut buf),
            Some(&mut read),
            Some(&mut overlapped),
        )
    };
    let result = match call {
        Ok(()) => Ok(read),
        Err(error) if error.code() == ERROR_IO_PENDING.to_hresult() => {
            // SAFETY: overlapped 与事件都还活着。
            match unsafe {
                GetOverlappedResultEx(handle, &overlapped, &mut read, timeout_ms, false)
            } {
                Ok(()) => Ok(read),
                Err(_) => {
                    // 超时要把挂起的 I/O 取消掉，否则关闭句柄时内核还在写这个缓冲。
                    // SAFETY: overlapped 仍有效。
                    unsafe {
                        let _ = CancelIoEx(handle, Some(&overlapped));
                    }
                    Err(MttPipeError::Timeout {
                        command: command.to_string(),
                        timeout_ms,
                    })
                }
            }
        }
        Err(error) => Err(MttPipeError::Read(error.to_string())),
    };
    // SAFETY: event 是本函数创建的，只关一次。
    unsafe {
        let _ = CloseHandle(event);
    }
    let read = result?;
    Ok(decode_pipe_reply(&buf[..read as usize]))
}

/// 解码管道回复。驱动对不同的命令用了两种编码，必须按内容判断，不能统一当 UTF-16：
/// PING / GETIDDCXFEATURES 写纯 ASCII 无 NUL；GETSETTINGS 写 UTF-16LE 且带 NUL。
/// 判据：偶数长度且每个高字节都是 0 → UTF-16LE，否则按 UTF-8/ASCII 解（这样 PONG 不会被误读成乱码汉字）。
fn decode_pipe_reply(bytes: &[u8]) -> String {
    let pairs = bytes.as_chunks::<2>().0;
    let utf16 = bytes.len().is_multiple_of(2) && pairs.iter().all(|pair| pair[1] == 0);
    if utf16 {
        let units: Vec<u16> = pairs
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|unit| *unit != 0)
            .collect();
        String::from_utf16_lossy(&units).trim().to_string()
    } else {
        String::from_utf8_lossy(bytes)
            .trim_end_matches('\0')
            .trim()
            .to_string()
    }
}

/// 是否存在 ROOT\\MTTVDD 的 PnP 设备节点（不看桌面 attach）。
/// 安装成功的硬判据是「设备节点注册成功」而不是「枚举到 \\.\\DISPLAYn」：后者要等 IddCx 输出建好，受会话拓扑影响、可能晚很多。
pub fn device_present() -> Result<bool, VddError> {
    Ok(!mtt_nodes(&DISPLAY_CLASS_GUID, false)?.is_empty())
}

fn mtt_nodes(class: &GUID, match_parent: bool) -> Result<Vec<u32>, VddError> {
    // SAFETY: The device-info set is closed after enumeration; each output buffer
    // lives through the corresponding Win32 call.
    unsafe {
        let devinfo = SetupDiGetClassDevsW(Some(class), None, None, DIGCF_PRESENT)
            .map_err(|error| VddError::Mtt(format!("枚举 PnP 显示设备失败：{error}")))?;
        let result = (|| {
            let mut nodes = Vec::new();
            for index in 0.. {
                let mut data = SP_DEVINFO_DATA {
                    cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                    ..Default::default()
                };
                match SetupDiEnumDeviceInfo(devinfo, index, &mut data) {
                    Ok(()) => {}
                    Err(error) if error.code() == ERROR_NO_MORE_ITEMS.to_hresult() => {
                        break;
                    }
                    Err(error) => {
                        return Err(VddError::Mtt(format!("读取 PnP 显示设备失败：{error}")));
                    }
                }
                let mut node = data.DevInst;
                if match_parent {
                    pnp_result(
                        CM_Get_Parent(&mut node, data.DevInst, 0),
                        "读取监视器的父设备",
                    )?;
                }
                let mut id = [0u16; 200];
                pnp_result(CM_Get_Device_IDW(node, &mut id, 0), "读取显示设备实例 ID")?;
                if is_mtt_node(&crate::backend::wide_to_string(&id)) {
                    nodes.push(data.DevInst);
                }
            }
            Ok(nodes)
        })();
        let _ = SetupDiDestroyDeviceInfoList(devinfo);
        result
    }
}

fn is_mtt_node(id: &str) -> bool {
    id.rsplit_once('\\').is_some_and(|(hardware, instance)| {
        hardware.eq_ignore_ascii_case(HARDWARE_ID) && !instance.is_empty()
    })
}

fn pnp_result(result: CONFIGRET, operation: &str) -> Result<(), VddError> {
    if result == CR_SUCCESS {
        Ok(())
    } else {
        Err(VddError::Mtt(format!(
            "{operation}失败（CONFIGRET {:#x}）",
            result.0
        )))
    }
}

fn single_adapter() -> Result<Option<u32>, VddError> {
    match mtt_nodes(&DISPLAY_CLASS_GUID, false)?.as_slice() {
        [] => Ok(None),
        [node] => Ok(Some(*node)),
        _ => Err(VddError::Mtt(
            "存在多个 MTT 适配器，无法确定临时设备".into(),
        )),
    }
}

fn node_disabled(node: u32) -> Result<bool, VddError> {
    let (mut status, mut problem) = (Default::default(), Default::default());
    // SAFETY: Configuration Manager writes to the two stack outputs.
    pnp_result(
        unsafe { CM_Get_DevNode_Status(&mut status, &mut problem, node, 0) },
        "查询 MTT 设备状态",
    )?;
    Ok(problem == CM_PROB_DISABLED)
}

pub fn adapter_disabled() -> Result<bool, VddError> {
    single_adapter()?.map_or(Ok(false), node_disabled)
}

/// Includes monitors detached from the desktop and monitors using custom EDIDs.
pub fn monitor_present() -> Result<bool, VddError> {
    Ok(!mtt_nodes(&MONITOR_CLASS_GUID, true)?.is_empty())
}

/// Privileged operation limited to a unique ROOT\MTTVDD adapter.
pub fn set_adapter_enabled(enabled: bool) -> Result<(), VddError> {
    let node = single_adapter()?.ok_or(VddError::NotInstalled("没有 MTT 适配器"))?;
    set_node_enabled(node, enabled)
}

pub(crate) fn set_node_enabled(node: u32, enabled: bool) -> Result<(), VddError> {
    let currently_enabled = !node_disabled(node)?;
    if currently_enabled == enabled {
        return Ok(());
    }
    // SAFETY: node identifies the unique, present MTT adapter.
    let result = unsafe {
        if enabled {
            CM_Enable_DevNode(node, 0)
        } else {
            CM_Disable_DevNode(node, CM_DISABLE_PERSIST)
        }
    };
    pnp_result(
        result,
        if enabled {
            "启用 MTT 适配器"
        } else {
            "停用 MTT 适配器"
        },
    )
}

/// 探测：注册表 + 管道 + 设备，三者不一致时给出能直接照做的诊断。
pub fn probe() -> MttState {
    let config = registry_config_dir();
    let adapters = mtt_adapters();
    match config {
        None => {
            if adapters.is_empty() {
                MttState::NotInstalled
            } else {
                // 设备在、注册表不在：装过但安装不完整（或换了分支），我们不能瞎猜配置目录。
                MttState::DriverError(
                    "设备节点存在但注册表没有 VDDPATH：无法定位 vdd_settings.xml，请重装驱动"
                        .to_string(),
                )
            }
        }
        Some(dir) => match ping() {
            Ok(()) => MttState::Installed {
                version: crate::payload::installed_version().map(|v| v.to_string()),
                config_dir: dir,
            },
            Err(error) => {
                if adapters.is_empty() {
                    MttState::DriverError(format!(
                        "驱动已安装（VDDPATH={}）但没有枚举到 ROOT\\MTTVDD 设备，控制管道也不通：{error}",
                        dir.display()
                    ))
                } else {
                    MttState::DriverError(format!(
                        "虚拟屏在（{} 块）但控制管道不通：{error}",
                        adapters.len()
                    ))
                }
            }
        },
    }
}

/// 管道 PING/PONG。驱动回 "PONG" 才算真的可用——能连上不代表服务端处理循环活着。
pub fn ping() -> Result<(), MttPipeError> {
    match pipe_command(CMD_PING, true, PIPE_TIMEOUT_MS)? {
        Some(reply) if reply.eq_ignore_ascii_case("PONG") => Ok(()),
        Some(other) => Err(MttPipeError::Read(format!(
            "PING 的回复不是 PONG 而是「{other}」：驱动版本不匹配？"
        ))),
        None => Err(MttPipeError::Read("PING 没有回复".to_string())),
    }
}

/// 发一条不需要回复的命令。
fn send(command: &str) -> Result<(), MttPipeError> {
    pipe_command(command, false, PIPE_TIMEOUT_MS).map(|_| ())
}

/// 发一条需要回复的命令（诊断用：GETSETTINGS / GETIDDCXFEATURES）。
pub fn query(command: &str) -> Result<String, MttPipeError> {
    Ok(pipe_command(command, true, PIPE_TIMEOUT_MS)?.unwrap_or_default())
}

/// 让驱动重读配置。
pub fn reload() -> Result<(), VddError> {
    send(CMD_RELOAD).map_err(|error| VddError::Mtt(format!("发送 RELOAD_DRIVER 失败：{error}")))
}

/// 本机 MTT 适配器列表（已按 DeviceID 前缀过滤）。
///
/// 判据只有 `ROOT\MTTVDD` 前缀（见 lib.rs 的 adapter_is_mtt）：描述来自 EDID，不可靠。
fn mtt_adapters() -> Vec<crate::backend::RawAdapter> {
    enumerate_adapters()
        .into_iter()
        .filter(|adapter| crate::adapter_is_mtt(&adapter.device_id))
        .collect()
}

/// 让 Windows 把当前可用的显示输出扩成「扩展」拓扑。
/// IddCx 的虚拟监视器会出现在 PnP/WMI 里但并不自动进入桌面拓扑，要等一次 SetDisplayConfig(SDC_TOPOLOGY_EXTEND) 才拿到 DISPLAYn；
/// 只在枚举不到虚拟屏时作为 best-effort 调用，失败不致命。
pub fn extend_desktop() -> Result<(), VddError> {
    // SAFETY: 传 0 个路径/模式 + TOPOLOGY_EXTEND，让系统按当前可用输出自行扩展。
    let code = unsafe { SetDisplayConfig(None, None, SDC_APPLY | SDC_TOPOLOGY_EXTEND) };
    if code == 0 {
        Ok(())
    } else {
        Err(VddError::Mtt(format!(
            "SetDisplayConfig(SDC_TOPOLOGY_EXTEND) 返回错误码 {code}：显示拓扑没变（可能没有可用输出）"
        )))
    }
}

/// 列出 MTT 虚拟显示器（适配器实例 ID、\\.\DISPLAYn、描述、当前模式）。
pub fn list_displays() -> Result<Vec<DisplayInfo>, VddError> {
    Ok(mtt_adapters()
        .into_iter()
        .map(|adapter| DisplayInfo {
            backend: BackendKind::Mtt,
            adapter_id: adapter.device_id,
            device_name: adapter.device_name,
            description: adapter.description,
            mode: adapter.mode,
        })
        .collect())
}

/// 读配置（文件不存在时用内置模板，并在日志里说明我们为什么这么干）。
fn read_settings(path: &Path) -> Result<Settings, VddError> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let settings = Settings::parse(&text)
                .map_err(|error| VddError::Mtt(format!("解析 {} 失败：{error}", path.display())))?;
            Ok(settings)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            tracing::warn!(
                event = "vdd_settings_missing",
                path = %path.display(),
                "配置文件不存在，用内置模板重建（保留原有目录，不动其他文件）"
            );
            Ok(Settings::template())
        }
        Err(error) => Err(VddError::Io(format!("读不到 {}：{error}", path.display()))),
    }
}

/// 原子写配置：先写同目录临时文件再 rename，避免驱动在读到一半时看到截断的 XML。
fn write_settings(path: &Path, settings: &Settings) -> Result<(), VddError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            VddError::Io(format!("建配置目录 {} 失败：{error}", parent.display()))
        })?;
    }
    let temp = path.with_extension("xml.tmp");
    std::fs::write(&temp, settings.to_xml())
        .map_err(|error| VddError::Io(format!("写 {} 失败：{error}", temp.display())))?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        VddError::Io(format!(
            "把 {} 改名为 {} 失败：{error}",
            temp.display(),
            path.display()
        ))
    })
}

/// 把常驻虚拟屏数量设成 count，等 Windows 枚举到位，返回实际生效值。
/// 顺序很关键：先写 XML 再发命令——驱动收到 SETDISPLAYCOUNT 会自己 reload 并读磁盘上的配置；反过来会按旧数量重建一次再改一次，屏幕闪两轮。
pub fn set_monitors(count: u32) -> Result<u32, VddError> {
    let path = settings_path()?;
    let mut settings = read_settings(&path)?;
    let effective = settings.set_monitor_count(count);
    if effective != count {
        tracing::warn!(
            event = "vdd_count_clamped",
            requested = count,
            effective,
            min = MIN_MONITORS,
            max = MAX_MONITORS,
            "请求的虚拟屏数量超出范围，已钳位（驱动 count=0 会被强制成 1，最少 1 块）"
        );
    }
    write_settings(&path, &settings)?;
    send(&format!("SETDISPLAYCOUNT {effective}")).map_err(|error| {
        VddError::Mtt(format!(
            "发送 SETDISPLAYCOUNT {effective} 失败（配置文件已写好，驱动会在下次重载时生效）：{error}"
        ))
    })?;
    wait_for_displays(effective as usize, 5_000)?;
    Ok(effective)
}

/// 设置模式表（显式覆盖）。
/// 同时清空 global 刷新率：驱动会把每个 g_refresh_rate 与每个 (width,height) 交叉生成，不清就会多出调用方没要求的组合。
pub fn set_modes(modes: &[ModeSpec]) -> Result<(), VddError> {
    if modes.is_empty() {
        return Err(VddError::BadMode(
            "模式表为空：至少要给 1 条模式，否则驱动会生成一块无模式的屏".to_string(),
        ));
    }
    let normalized: Vec<ModeSpec> = modes
        .iter()
        .map(|mode| ModeSpec {
            // refresh=0 是调用方的「不关心刷新率」写法；MTT 必须有具体刷新率，取 60。
            refresh: if mode.refresh == 0 { 60 } else { mode.refresh },
            ..*mode
        })
        .collect();
    let path = settings_path()?;
    let mut settings = read_settings(&path)?;
    settings.set_resolutions(&normalized);
    settings.set_global_refresh_rates(&[]);
    write_settings(&path, &settings)?;
    reload()?;
    tracing::info!(
        event = "vdd_modes_written",
        count = normalized.len(),
        path = %path.display(),
        "已写入模式表并重载驱动"
    );
    Ok(())
}

/// 确保模式表里有 (width, height, refresh)：缺了就追加一条并重载驱动。
///
/// 追加而不是覆盖：现有模式是用户配置的一部分（可能手工编辑过，也可能来自 INF），按需补一条不能把别人的列表清掉。
/// refresh = 0 表示「不关心刷新率」，写入时取 60（驱动没有「任意刷新率」这种模式，见 settings.rs 的交叉展开规则）。
/// 返回 true 表示这次真的改了配置并让驱动重载——重载会重建输出，调用方需要重新枚举设备名。
pub fn ensure_mode(width: u32, height: u32, refresh: u32) -> Result<bool, VddError> {
    if width == 0 || height == 0 {
        return Err(VddError::BadMode(format!(
            "{width}x{height} 不是合法的分辨率"
        )));
    }
    let wanted = ModeSpec::new(width, height, if refresh == 0 { 60 } else { refresh });
    let path = settings_path()?;
    let mut settings = read_settings(&path)?;
    // 用 expanded_modes 判断：模式也可能由 <global> 刷新率交叉生成，那种情况不用写文件。
    if settings.expanded_modes().contains(&wanted) {
        return Ok(false);
    }
    let Some(modes) = merge_mode(&settings.resolutions(), wanted) else {
        return Ok(false);
    };
    settings.set_resolutions(&modes);
    write_settings(&path, &settings)?;
    reload()?;
    tracing::info!(
        event = "vdd_mode_added",
        width = wanted.width,
        height = wanted.height,
        refresh = wanted.refresh,
        path = %path.display(),
        "模式表里没有请求的模式，已追加并重载驱动"
    );
    Ok(true)
}

/// 把一条模式并进现有模式表（纯函数，可单测）。已有同一条时返回 None。
pub(crate) fn merge_mode(existing: &[ModeSpec], wanted: ModeSpec) -> Option<Vec<ModeSpec>> {
    if existing.contains(&wanted) {
        return None;
    }
    let mut modes = existing.to_vec();
    modes.push(wanted);
    Some(modes)
}

/// 轮询等待显示器数量到位。
fn wait_for_displays(expected: usize, timeout_ms: u64) -> Result<(), VddError> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let count = mtt_adapters().len();
        if count == expected {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(VddError::Mtt(format!(
                "等了 {timeout_ms} ms，虚拟屏数量仍是 {count} 而不是 {expected}：驱动可能没重载成功（看事件查看器里 IddCx 的错误），或显示适配器被禁用"
            )));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// 一个 MTT 虚拟屏会话。
/// MTT 的屏是常驻的（count 最少 1），没有「移除某一块」的命令，也不吃保活 ping：所以不建保活线程、Drop 也不移除屏，
/// remove_on_drop 在 MTT 上没有可对应的动作，Drop 只打一条日志说明屏会留着。这是驱动能力边界，不是我们没实现。
pub struct MttSession {
    device_name: String,
    adopted: bool,
    index: u32,
    config_dir: PathBuf,
    /// 配置里的常驻数量（仅用于日志与诊断）。
    count: u32,
}

impl MttSession {
    /// 确保有一块可用的 MTT 虚拟屏并返回它。
    ///
    /// wait_ms 用来等驱动把屏枚举出来；正常几十毫秒，驱动刚装完/刚 reload 时可能要几秒。
    pub fn start(wait_ms: u64) -> Result<Self, VddError> {
        let state = probe();
        let config_dir = match state {
            MttState::Installed { config_dir, .. } => config_dir,
            MttState::NotInstalled => {
                return Err(VddError::NotInstalled(
                    "MTT 虚拟显示器驱动未安装（用 hrafnspan-setup --vdd install 安装）",
                ))
            }
            MttState::DriverError(reason) => return Err(VddError::MttProbe(reason)),
        };

        // A restored layout can leave the MTT monitor present in PnP but detached
        // from the desktop. Try attaching it before reloading the driver.
        let mut displays = list_displays()?;
        if displays.is_empty() {
            match extend_desktop() {
                Ok(()) => {
                    let deadline = Instant::now() + Duration::from_millis(750);
                    loop {
                        displays = list_displays()?;
                        if !displays.is_empty() || Instant::now() >= deadline {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
                Err(error) => tracing::warn!(%error, "按需挂载虚拟屏时扩展桌面失败"),
            }
        }
        if displays.is_empty() {
            tracing::warn!(
                event = "vdd_mtt_no_display",
                "驱动在但没有枚举到虚拟屏，按配置数量重载一次"
            );
            let path = config_dir.join("vdd_settings.xml");
            let count = read_settings(&path)?.monitor_count();
            let _ = set_monitors(count);
            let deadline = Instant::now() + Duration::from_millis(wait_ms.max(1_000));
            loop {
                displays = list_displays()?;
                if !displays.is_empty() || Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        let first = displays.into_iter().next().ok_or_else(|| {
            VddError::Mtt(format!(
                "MTT 驱动已安装，但等了 {} ms 仍没有虚拟屏挂到桌面：检查设备管理器里 MttVDD 是否黄色感叹号",
                wait_ms.max(1_000)
            ))
        })?;
        let count = read_settings(&config_dir.join("vdd_settings.xml"))
            .map(|settings| settings.monitor_count())
            .unwrap_or(1);
        // 索引只在这块屏的枚举位置上有意义：MTT 没有驱动侧槽位号。
        let index = first
            .device_name
            .trim_start_matches(r"\\.\DISPLAY")
            .parse::<u32>()
            .unwrap_or(0);
        Ok(Self {
            device_name: first.device_name,
            adopted: true,
            index,
            config_dir,
            count,
        })
    }

    /// 重新读桌面上的 MTT 屏。
    /// 驱动在模式/拓扑变化后会重建输出，"\\.\\DISPLAYn" 的编号可能整个换掉，切模式后必须刷新，否则拿旧名字做 CCD 独占会找不到路径。
    pub fn refresh(&mut self) -> Result<(), VddError> {
        let displays = list_displays()?;
        let first = displays
            .first()
            .ok_or_else(|| VddError::Mtt("刷新时桌面已经没有 MTT 虚拟屏".to_string()))?;
        self.device_name = first.device_name.clone();
        self.index = first
            .device_name
            .trim_start_matches(r"\\.\DISPLAY")
            .parse::<u32>()
            .unwrap_or(0);
        Ok(())
    }

    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn adopted(&self) -> bool {
        self.adopted
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn config_dir(&self) -> &Path {
        &self.config_dir
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

impl Drop for MttSession {
    fn drop(&mut self) {
        // 驱动没有「移除单块屏」的命令，count 最少 1：这里只记录事实，不做假的清理。
        tracing::info!(
            event = "vdd_mtt_session_end",
            device = %self.device_name,
            count = self.count,
            "MTT 会话结束：虚拟屏是常驻的（count 最少 1），不做移除"
        );
    }
}

/// trait 包装：把模块级函数接进后端抽象。
pub struct MttBackend;

impl MttBackend {
    pub fn new() -> Self {
        Self
    }
}

impl Default for MttBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl VddBackend for MttBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Mtt
    }

    fn probe(&self) -> ProbeState {
        match probe() {
            MttState::Installed { version, .. } => ProbeState::Ready { version },
            MttState::NotInstalled => ProbeState::NotInstalled,
            MttState::DriverError(reason) => ProbeState::DriverError(reason),
        }
    }

    fn install(&self, opts: &InstallOptions) -> Result<InstallReport, VddError> {
        provision::install(opts)
    }

    fn uninstall(&self, dry_run: bool) -> Result<UninstallReport, VddError> {
        provision::uninstall(dry_run)
    }

    fn set_monitors(&self, count: u32) -> Result<u32, VddError> {
        set_monitors(count)
    }

    fn set_modes(&self, modes: &[ModeSpec]) -> Result<(), VddError> {
        set_modes(modes)
    }

    fn reload(&self) -> Result<(), VddError> {
        reload()
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, VddError> {
        list_displays()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_reports_without_panicking() {
        // 真机断言：装没装都要有确定结论，不能 panic。
        match probe() {
            MttState::Installed {
                version,
                config_dir,
            } => {
                println!(
                    "MTT 就绪 version={version:?} config={}",
                    config_dir.display()
                );
            }
            MttState::NotInstalled => println!("MTT 未安装（本机正常状态）"),
            MttState::DriverError(reason) => println!("MTT 异常：{reason}"),
        }
    }

    #[test]
    fn adapter_prefix_matches_hardware_id() {
        // 前缀必须与 INF 里的硬件 ID 同源（ROOT\MTTVDD 是设备实例 ID 前缀，
        // Root\MttVDD 是 INF 硬件 ID，两者只差大小写与层级），比较一律大小写不敏感。
        assert_eq!(ADAPTER_ID_PREFIX.to_ascii_uppercase(), "ROOT\\MTTVDD");
        assert_eq!(HARDWARE_ID.to_ascii_uppercase(), "ROOT\\MTTVDD");
    }

    #[test]
    fn ping_failure_is_reported_with_context() {
        // 没装驱动时管道连不上：错误必须点名管道，而不是笼统的「失败」。
        if probe().is_installed() {
            println!("本机装了 MTT，跳过连不上管道的断言（真机用例见 ignored 测试）");
            return;
        }
        let error = ping().expect_err("没装驱动时 PING 不该成功");
        let text = error.to_string();
        assert!(
            text.contains("管道") || text.contains("PING"),
            "错误缺少上下文：{text}"
        );
    }

    #[test]
    fn pipe_command_encoding_is_utf16le_with_nul() {
        // 编码规则独立成纯函数测（管道本身要真驱动，单测里不能连）。
        let bytes = encode_utf16le_nul("SETDISPLAYCOUNT 2");
        // 17 个字符（15 字母 + 空格 + 数字）-> 34 字节 + 2 字节 NUL
        assert_eq!(bytes.len(), 36);
        assert_eq!(&bytes[0..2], &('S' as u16).to_le_bytes());
        assert_eq!(&bytes[34..36], &[0, 0]);
        assert_eq!(
            encode_utf16le_nul("PING"),
            vec![b'P', 0, b'I', 0, b'N', 0, b'G', 0, 0, 0]
        );
    }

    #[test]
    fn ping_reply_is_ascii_not_utf16() {
        // Driver.cpp 的 SendToPipe("PONG") 只写 4 个 ASCII 字节。
        assert_eq!(decode_pipe_reply(b"PONG"), "PONG");
    }

    #[test]
    fn getsettings_reply_is_utf16le() {
        // GETSETTINGS 走 WriteFile(... (len + 1) * sizeof(wchar_t))，是 UTF-16LE 带 NUL。
        let mut bytes = Vec::new();
        for unit in "SETTINGS DEBUG=false LOG=false\0".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(decode_pipe_reply(&bytes), "SETTINGS DEBUG=false LOG=false");
    }

    #[test]
    fn settings_path_follows_registry() {
        // 有 VDDPATH 时路径必须完全跟着注册表走，不能拼默认目录。
        if let Some(dir) = registry_config_dir() {
            assert_eq!(settings_path().unwrap(), dir.join("vdd_settings.xml"));
        }
    }

    #[test]
    fn merge_mode_appends_only_missing_entries() {
        let existing = [ModeSpec::new(1920, 1080, 60)];
        // 已有同一条：不写文件。
        assert_eq!(merge_mode(&existing, ModeSpec::new(1920, 1080, 60)), None);
        let merged =
            merge_mode(&existing, ModeSpec::new(2560, 1440, 60)).expect("缺的模式要能补进去");
        assert_eq!(
            merged,
            vec![ModeSpec::new(1920, 1080, 60), ModeSpec::new(2560, 1440, 60)]
        );
        // 同宽高、不同刷新率是不同模式：不能因为宽高相同就当已有。
        assert!(merge_mode(&existing, ModeSpec::new(1920, 1080, 120)).is_some());
    }

    #[test]
    #[ignore = "真机测试：需要已安装 MTT 驱动，会临时改配置数量并恢复"]
    fn live_set_monitors_and_restore() {
        let state = probe();
        assert!(state.is_installed(), "需要已安装 MTT 驱动，实际 {state:?}");
        let path = settings_path().unwrap();
        let original = Settings::parse(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let before = original.monitor_count();
        let effective = set_monitors(2).expect("设置数量失败");
        assert_eq!(effective, 2);
        assert_eq!(list_displays().unwrap().len(), 2);
        set_monitors(before).expect("恢复数量失败");
        assert_eq!(
            Settings::parse(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .monitor_count(),
            before
        );
    }

    #[test]
    #[ignore = "真机测试：需要已安装 MTT 驱动，会临时设置模式表（配置有备份）"]
    fn live_set_modes() {
        assert!(probe().is_installed(), "需要已安装 MTT 驱动");
        set_modes(&[ModeSpec::new(1920, 1080, 60), ModeSpec::new(1280, 720, 60)])
            .expect("写模式表失败");
    }
}
