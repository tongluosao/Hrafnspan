//! 虚拟显示器后端抽象。
//!
//! MTT（VirtualDrivers/Virtual-Display-Driver，IddCx 驱动）的控制面是「注册表配置目录 + vdd_settings.xml + 命名管道命令」，
//! 屏是常驻的：驱动按配置里的 count 挂 N 块屏（最少 1 块），没有「移除某一块」的命令。
//! 所以抽象层只管共同的部分（探测/安装/数量/模式表/重载/列出显示器），生命周期语义由 VddSession 解释。

use std::path::PathBuf;

use windows::core::PCWSTR;
use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, EnumDisplaySettingsW, DEVMODEW, DISPLAY_DEVICEW,
    DISPLAY_DEVICE_ATTACHED_TO_DESKTOP, ENUM_CURRENT_SETTINGS,
};

use crate::mtt;
use crate::VddError;

/// 一条显示模式（分辨率 + 刷新率）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ModeSpec {
    pub width: u32,
    pub height: u32,
    /// 0 表示「调用方不关心刷新率」（写进 MTT 配置时按 60 处理）。
    pub refresh: u32,
}

impl std::fmt::Display for ModeSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.refresh == 0 {
            write!(f, "{}x{}", self.width, self.height)
        } else {
            write!(f, "{}x{}@{}", self.width, self.height, self.refresh)
        }
    }
}

impl ModeSpec {
    pub fn new(width: u32, height: u32, refresh: u32) -> Self {
        Self {
            width,
            height,
            refresh,
        }
    }
}

/// 后端种类。当前只有随包的 MTT 一个实现（别的 IDD 驱动不在支持范围内）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    Mtt,
}

impl BackendKind {
    pub fn name(&self) -> &'static str {
        match self {
            BackendKind::Mtt => "MTT VDD (VirtualDrivers/Virtual-Display-Driver IddCx)",
        }
    }

    pub fn short(&self) -> &'static str {
        match self {
            BackendKind::Mtt => "mtt",
        }
    }
}

impl std::fmt::Display for BackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.short())
    }
}

/// 探测结论（trait 的统一形状；各后端把自家细节折进 version 字符串）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeState {
    Ready { version: Option<String> },
    NotInstalled,
    DriverError(String),
}

impl ProbeState {
    pub fn is_ready(&self) -> bool {
        matches!(self, ProbeState::Ready { .. })
    }
}

/// 一块虚拟显示器。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayInfo {
    pub backend: BackendKind,
    /// 适配器设备实例 ID（MTT 是 ROOT\MTTVDD\0000）：判断「是不是我们的驱动」只能靠它，
    /// 描述字符串来自 EDID，可能是「Generic PnP Monitor」，不可靠。
    pub adapter_id: String,
    /// 桌面设备名（\\.\DISPLAYn），设分辨率、DXGI 输出都用它。
    pub device_name: String,
    /// 显示器描述（EDID 里的名字或适配器名字），只用于人看。
    pub description: String,
    /// 当前模式（拿不到就是 None）。
    pub mode: Option<ModeSpec>,
}

/// 安装选项。
#[derive(Debug, Clone)]
pub struct InstallOptions {
    /// 载荷来源目录；None 表示自动探测（见 payload::locate_bundled）。
    pub source_dir: Option<PathBuf>,
    /// 是否校验 Authenticode 签名（默认 true；测试/离线场景可关，但会写进日志）。
    pub verify_signature: bool,
    /// 装完等设备枚举的上限毫秒数。
    pub wait_ms: u64,
    /// 只打印计划，不动系统（需要管理员的那一步会明确报告）。
    pub dry_run: bool,
}

impl Default for InstallOptions {
    fn default() -> Self {
        Self {
            source_dir: None,
            verify_signature: true,
            wait_ms: 10_000,
            dry_run: false,
        }
    }
}

/// 安装结论。字段都是人要看的事实，不含「大概装好了」这种模糊状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallReport {
    pub backend: BackendKind,
    /// 驱动文件落地目录。
    pub install_dir: PathBuf,
    /// 配置目录（MTT 是注册表 VDDPATH 指向的目录）。
    pub config_dir: Option<PathBuf>,
    /// 导入 TrustedPublisher 的证书指纹（卸载不删证书，留着供人工清理）。
    pub thumbprints: Vec<String>,
    /// 装好后立刻枚举到的虚拟屏数量。
    pub display_count: usize,
    /// 是否真的改动了系统（dry_run 时为 false）。
    pub applied: bool,
}

/// 卸载结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UninstallReport {
    pub backend: BackendKind,
    /// 移除的设备节点数量。
    pub removed_devices: usize,
    /// 仍然留在证书存储里的指纹（我们故意不删：同一个签名者的其他驱动可能还在用）。
    pub kept_thumbprints: Vec<String>,
    /// 驱动文件目录是否已删除。
    pub install_dir_removed: bool,
    /// 是否真的改动了系统（dry_run 时为 false）。
    pub applied: bool,
}

/// 后端统一接口。
/// 只有 MTT 一个实现：install/uninstall 都针对随包载荷（哈希与签名由我们固定）。
pub trait VddBackend {
    fn kind(&self) -> BackendKind;
    fn probe(&self) -> ProbeState;
    fn install(&self, opts: &InstallOptions) -> Result<InstallReport, VddError>;
    fn uninstall(&self, dry_run: bool) -> Result<UninstallReport, VddError>;
    /// 把常驻虚拟屏数量设成 count，返回实际生效值（MTT 最少 1）。
    fn set_monitors(&self, count: u32) -> Result<u32, VddError>;
    /// 设置可用模式表。
    fn set_modes(&self, modes: &[ModeSpec]) -> Result<(), VddError>;
    /// 让驱动重读配置（管道命令 RELOAD_DRIVER）。
    fn reload(&self) -> Result<(), VddError>;
    fn list_displays(&self) -> Result<Vec<DisplayInfo>, VddError>;
}

/// 按后端种类取一个实现。
pub fn backend(kind: BackendKind) -> Box<dyn VddBackend> {
    match kind {
        BackendKind::Mtt => Box::new(mtt::MttBackend::new()),
    }
}

/// 探测本机可用的后端。
/// 判据故意宽松（注册表 VDDPATH 存在就算装了）：「装了但设备起不来」恰恰是最需要看到诊断信息的状态，具体原因由 probe()/availability() 给出。
pub fn detect() -> Vec<BackendKind> {
    if mtt::registry_config_dir().is_some() {
        vec![BackendKind::Mtt]
    } else {
        Vec::new()
    }
}

/// 一个显示适配器（及其第一块子显示器）的原始信息。
#[derive(Clone)]
pub(crate) struct RawAdapter {
    pub device_name: String,
    pub device_id: String,
    pub description: String,
    pub mode: Option<ModeSpec>,
}

/// 枚举桌面上的显示适配器。
/// 用 EnumDisplayDevicesW 而不是 SetupAPI：这一步只要「名字 + DISPLAYn + 当前模式」，而 SetupAPI 拿到设备实例后还得再映射回桌面设备名，容易在无头会话里对不上。
/// 设备实例 ID（DISPLAY_DEVICEW::DeviceID）也从这里取，足够判断「是不是 MTT 的适配器」。
pub(crate) fn enumerate_adapters() -> Vec<RawAdapter> {
    let mut out = Vec::new();
    let mut index = 0u32;
    loop {
        let mut adapter = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: adapter 已按结构体大小初始化；调用只读地填充它。
        if !unsafe { EnumDisplayDevicesW(None, index, &mut adapter, 0) }.as_bool() {
            break;
        }
        index += 1;
        if adapter.StateFlags.0 & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 == 0 {
            continue;
        }
        let device_name = wide_to_string(&adapter.DeviceName);
        if device_name.is_empty() {
            continue;
        }
        // 子显示器：描述（EDID 名字）在这里，而「当前模式」属于适配器。
        let mut monitor = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let description = if unsafe {
            EnumDisplayDevicesW(PCWSTR(adapter.DeviceName.as_ptr()), 0, &mut monitor, 0)
        }
        .as_bool()
        {
            let text = wide_to_string(&monitor.DeviceString);
            if text.is_empty() {
                wide_to_string(&adapter.DeviceString)
            } else {
                text
            }
        } else {
            wide_to_string(&adapter.DeviceString)
        };
        out.push(RawAdapter {
            device_name: device_name.clone(),
            device_id: wide_to_string(&adapter.DeviceID),
            description,
            mode: current_mode(&device_name),
        });
    }
    out
}

/// 读适配器的当前模式。
fn current_mode(device_name: &str) -> Option<ModeSpec> {
    let wide: Vec<u16> = device_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: DEVMODEW 是纯数据 POD；清零后由 EnumDisplaySettingsW 填充。
    let mut devmode: DEVMODEW = unsafe { std::mem::zeroed() };
    devmode.dmSize = std::mem::size_of::<DEVMODEW>() as u16;
    if !unsafe { EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut devmode) }
        .as_bool()
    {
        return None;
    }
    Some(ModeSpec {
        width: devmode.dmPelsWidth,
        height: devmode.dmPelsHeight,
        refresh: devmode.dmDisplayFrequency,
    })
}

/// UTF-16 定长缓冲转字符串（遇 NUL 结束）。
pub(crate) fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_display_is_stable() {
        assert_eq!(ModeSpec::new(1920, 1080, 0).to_string(), "1920x1080");
        assert_eq!(ModeSpec::new(2560, 1440, 144).to_string(), "2560x1440@144");
    }

    #[test]
    fn detect_does_not_panic() {
        // 真机测试的「不 panic」断言：没装驱动时也必须给出确定结论（空列表），
        // 装了就把 probe 的具体结论打出来。
        let backends = detect();
        for kind in &backends {
            let probe = backend(*kind).probe();
            println!("{kind} -> {probe:?}");
        }
        // 当前只有一个后端：detect 要么返回它，要么返回空，不会有第三种形态。
        assert!(backends.len() <= 1, "{backends:?}");
    }
}
