//! 虚拟显示器适配层（MTT 后端）。
//!
//! 不自己实现 IDD 驱动，而是复用已签名的第三方间接显示驱动 MTT（VirtualDrivers/Virtual-Display-Driver，pin 26.12.3）：
//! 随包分发、有安装权、有哈希与签名校验，配置走 VDDPATH\vdd_settings.xml + 命名管道命令，虚拟屏是常驻的（count 最少 1）。
//!
//! 只做四件事：探测（注册表 VDDPATH / 控制管道 / 设备节点）、控制（改数量与模式表后让驱动重载）、
//! 等待枚举（等 Windows 真把显示器挂到桌面再返回 \\.\\DISPLAYn）、安装（哈希/签名校验、证书导入、SetupAPI 装/卸，需要管理员）。
//!
//! 控制接口来自驱动作者公开的源码而非微软文档，驱动升级可能改，所以失败路径必须能降级：
//! 探测不到报 NotInstalled，权限/版本不对报具体原因，绝不静默假装成功。
#![cfg(windows)]

// 后端抽象与 MTT 实现。sha256 / settings / payload / provision 是 MTT 的支撑层：
// 自己实现 SHA-256 与最小 XML DOM 是为了不引入新依赖（见各文件头部）。
pub mod backend;
pub mod mtt;
pub mod payload;
pub mod provision;
pub mod settings;
mod sha256;

pub use backend::{
    backend, detect, BackendKind, DisplayInfo, InstallOptions, InstallReport, ModeSpec, ProbeState,
    UninstallReport, VddBackend,
};
pub use mtt::{MttSession, MttState};

use windows::Win32::Graphics::Gdi::{
    EnumDisplayDevicesW, DISPLAY_DEVICEW, DISPLAY_DEVICE_ATTACHED_TO_DESKTOP,
    DISPLAY_DEVICE_DISCONNECT,
};

#[derive(Debug, thiserror::Error)]
pub enum VddError {
    #[error("没有检测到虚拟显示器驱动：请先安装外部 IDD 驱动（{0}）")]
    NotInstalled(&'static str),
    #[error("模式字符串无法解析：{0}（要形如 1920x1080 或 1920x1080@60）")]
    BadMode(String),
    #[error("MTT 虚拟显示器：{0}")]
    Mtt(String),
    #[error("文件/目录操作失败：{0}")]
    Io(String),
    #[error("完整性校验失败：{0}")]
    Integrity(String),
    #[error("需要管理员权限：{0}")]
    Privilege(String),
    #[error("MTT 虚拟显示器探测失败：{0}")]
    MttProbe(String),
    #[error("该后端不支持此操作：{0}")]
    Unsupported(String),
}

/// 探测结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Availability {
    /// 驱动就绪；version 是随包载荷版本折成的紧凑编码（拿不到就是 None）。
    Ready { version: Option<u32> },
    /// 驱动没装（或装坏了）。
    NotInstalled,
    /// 驱动在但用不了：管道不通、设备没枚举出来、配置目录缺失等。
    DriverError { reason: String },
}

impl Availability {
    pub fn is_ready(&self) -> bool {
        matches!(self, Availability::Ready { .. })
    }
}

/// 探测「现在能不能用虚拟显示器」。
/// 判据全部来自 MTT 自己（注册表 + PING/PONG + 设备枚举）；装了但管道坏了时报 DriverError 并把原因带出来，比笼统的 NotInstalled 有用。
pub fn availability() -> Availability {
    match mtt::probe() {
        MttState::Installed { version, .. } => Availability::Ready {
            version: version.as_deref().and_then(parse_driver_version),
        },
        MttState::NotInstalled => Availability::NotInstalled,
        MttState::DriverError(reason) => Availability::DriverError { reason },
    }
}

/// 把 "26.12.3" 折成 261203，好塞进 Availability::Ready 的 u32 字段（agent 只拿它打日志）。
///
/// 这只是显示用的紧凑编码，不参与任何比较；解析不了就返回 None，绝不瞎猜。
fn parse_driver_version(text: &str) -> Option<u32> {
    let mut parts = text.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u32>().ok()?;
    Some(major * 10_000 + minor * 100 + patch)
}

/// 桌面上「已断开但仍挂着」的显示器：(设备名, 描述)。
/// 幽灵槽位的可见痕迹（`DISPLAY_DEVICE_DISCONNECT` + `ATTACHED_TO_DESKTOP`）：驱动认为槽位被占，桌面上却看不到它，诊断与错误文案靠它说清。
pub fn detached_displays() -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut index = 0u32;
    loop {
        let mut dev = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: dev 已按结构体大小初始化，EnumDisplayDevicesW 会填充它。
        let ok = unsafe { EnumDisplayDevicesW(None, index, &mut dev, 0) };
        if !ok.as_bool() {
            break;
        }
        index += 1;
        let flags = dev.StateFlags.0;
        let attached = flags & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 != 0;
        let disconnected = flags & DISPLAY_DEVICE_DISCONNECT.0 != 0;
        if !attached || !disconnected {
            continue;
        }
        let name = wide_to_string(&dev.DeviceName);
        let desc = wide_to_string(&dev.DeviceString);
        if !name.is_empty() {
            found.push((name, desc));
        }
    }
    found
}

/// 从固定长度的 UTF-16 缓冲里取字符串（遇到 NUL 结束）。
fn wide_to_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

/// 桌面上已挂载的显示器：(设备名, 描述)。
/// 公开给被控端：`--virtual-display auto` 要判断「有没有真正的物理屏」，只有没有时才值得加虚拟屏。
pub fn attached_displays_with_desc() -> Vec<(String, String)> {
    let mut found = Vec::new();
    let mut index = 0u32;
    loop {
        let mut dev = DISPLAY_DEVICEW {
            cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        // SAFETY: dev 已按结构体大小初始化，EnumDisplayDevicesW 会填充它。
        let ok = unsafe { EnumDisplayDevicesW(None, index, &mut dev, 0) };
        if !ok.as_bool() {
            break;
        }
        index += 1;
        if dev.StateFlags.0 & DISPLAY_DEVICE_ATTACHED_TO_DESKTOP.0 == 0 {
            continue;
        }
        let name = wide_to_string(&dev.DeviceName);
        if !name.is_empty() {
            found.push((name, wide_to_string(&dev.DeviceString)));
        }
    }
    found
}

/// 适配器实例 ID 是否属于随包的 MTT 驱动。
/// 这是唯一可靠的判据：实例 ID 前缀 `ROOT\MTTVDD`；不能用显示描述判断——描述来自 EDID，可能是「Generic PnP Monitor」或用户自定义的名字。
pub(crate) fn adapter_is_mtt(adapter_id: &str) -> bool {
    adapter_id
        .to_ascii_uppercase()
        .starts_with(mtt::ADAPTER_ID_PREFIX)
}

/// 这个桌面设备名（\\.\DISPLAYn）是不是 MTT 驱动挂出来的屏。
///
/// 按「设备名 → 适配器实例 ID」归属判断，不匹配描述字符串。
pub fn is_mtt_display(device: &str) -> bool {
    backend::enumerate_adapters().iter().any(|adapter| {
        adapter.device_name.eq_ignore_ascii_case(device) && adapter_is_mtt(&adapter.device_id)
    })
}

/// 桌面上有没有「不是本驱动产出的」显示器（真正的物理屏或别的软件装的屏）。
/// 用途只有一个：`--virtual-display auto` 的判定；有物理屏时加虚拟屏等于把用户丢到一块空屏上。判据保守：任何非 MTT 适配器上的输出都算物理屏。
pub fn has_non_driver_display() -> bool {
    any_non_driver_display(&backend::enumerate_adapters())
}

/// 判定本身拿出来单测：枚举要真机，判定不需要。
fn any_non_driver_display(adapters: &[backend::RawAdapter]) -> bool {
    adapters
        .iter()
        .any(|adapter| !adapter_is_mtt(&adapter.device_id))
}

/// 启动一个虚拟显示器会话：确保有一块虚拟屏可用。
/// MTT 的屏是常驻的（count 最少 1，驱动没有「移除某一块」的命令），所以会话不持有驱动句柄、不建保活线程，Drop 只记录「屏会留着」。
pub struct VddSession {
    index: u32,
    device_name: String,
    version: Option<u32>,
    remove_on_drop: bool,
    /// 这块屏是不是「复用桌面上已有的那块」。MTT 的屏本来就常驻，恒为 true；
    /// 字段留着是因为调用方（capture_vdd.rs）要靠它决定「要不要断言移除后消失」。
    adopted: bool,
    session: MttSession,
}

impl VddSession {
    /// 确保一块虚拟屏可用。
    /// wait_ms 是「等 Windows 把显示器挂上桌面」的上限；常驻屏一般已在桌面上，只有刚装完/刚 reload 时才需要等。
    /// remove_on_drop 是给调用方的语义开关：MTT 做不到，这里只把它记进日志，不假装清理成功。
    pub fn start(wait_ms: u64, remove_on_drop: bool) -> Result<Self, VddError> {
        let session = MttSession::start(wait_ms)?;
        tracing::info!(
            event = "vdd_mtt_attached",
            device = %session.device_name(),
            index = session.index(),
            count = session.count(),
            "MTT 虚拟屏已就绪"
        );
        Ok(Self {
            index: session.index(),
            device_name: session.device_name().to_string(),
            // MTT 没有 IOCTL 接口版本号；驱动版本在 probe()/InstallReport 里给。
            version: None,
            remove_on_drop,
            adopted: session.adopted(),
            session,
        })
    }

    pub fn index(&self) -> u32 {
        self.index
    }

    /// 本次会话是「复用桌面上已有的屏」还是「真的新建了一块」。
    /// MTT 的屏是常驻的，所以这里恒为 true。
    pub fn adopted(&self) -> bool {
        self.adopted
    }

    /// 桌面设备名（\\.\DISPLAYn），拿去设分辨率、对 DXGI 输出。
    pub fn device_name(&self) -> &str {
        &self.device_name
    }

    pub fn version(&self) -> Option<u32> {
        self.version
    }

    /// 这个会话用的是哪个后端（诊断/日志用）。
    pub fn backend(&self) -> BackendKind {
        BackendKind::Mtt
    }

    /// 重读驱动重建后的输出名（模式/拓扑变化后 DISPLAYn 会变）。
    pub fn refresh(&mut self) -> Result<(), VddError> {
        self.session.refresh()?;
        self.index = self.session.index();
        self.device_name = self.session.device_name().to_string();
        Ok(())
    }
}

impl Drop for VddSession {
    fn drop(&mut self) {
        // MTT 的屏是常驻的（count 最少 1），没有移除单块屏的命令。
        // 这里只如实记录「没做清理」，不假装移除成功；读取 session 也保证
        // MttSession 的 Drop（记一条日志）在正确时机发生。
        tracing::info!(
            event = "vdd_mtt_kept",
            remove_on_drop = self.remove_on_drop,
            device = %self.device_name,
            count = self.session.count(),
            "MTT 会话结束：常驻虚拟屏保留（驱动不支持移除单块屏）"
        );
        tracing::info!(
            event = "vdd_session_end",
            index = self.index,
            "虚拟显示器会话结束"
        );
    }
}

/// 解析 1920x1080 或 1920x1080@60。
pub fn parse_mode(text: &str) -> Result<(u32, u32, u32), VddError> {
    let bad = || VddError::BadMode(text.to_string());
    let text = text.trim();
    let (size, refresh) = match text.split_once('@') {
        Some((s, r)) => (s.trim(), r.trim().parse::<u32>().map_err(|_| bad())?),
        None => (text, 0),
    };
    let (w, h) = size.split_once('x').ok_or_else(bad)?;
    let w = w.trim().parse::<u32>().map_err(|_| bad())?;
    let h = h.trim().parse::<u32>().map_err(|_| bad())?;
    if w == 0 || h == 0 || w % 2 != 0 || h % 2 != 0 {
        return Err(bad());
    }
    Ok((w, h, refresh))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(name: &str, id: &str, desc: &str) -> backend::RawAdapter {
        backend::RawAdapter {
            device_name: name.to_string(),
            device_id: id.to_string(),
            description: desc.to_string(),
            mode: None,
        }
    }

    #[test]
    fn driver_version_is_packed_for_reporting() {
        assert_eq!(parse_driver_version("26.12.3"), Some(261_203));
        assert_eq!(parse_driver_version("26.12"), Some(261_200));
        assert_eq!(parse_driver_version("26"), Some(260_000));
        assert_eq!(parse_driver_version(""), None);
        assert_eq!(parse_driver_version("abc"), None);
    }

    #[test]
    fn backend_kind_names_are_stable() {
        // 名字会出现在日志与 setup 输出里，脚本可能 grep，别随手改。
        assert_eq!(BackendKind::Mtt.short(), "mtt");
        assert!(BackendKind::Mtt.name().contains("MTT"));
    }

    #[test]
    fn mode_parsing_accepts_common_forms() {
        assert_eq!(parse_mode("1920x1080").unwrap(), (1920, 1080, 0));
        assert_eq!(parse_mode("2560x1440@144").unwrap(), (2560, 1440, 144));
        assert_eq!(parse_mode(" 1280x720 @ 60 ").unwrap(), (1280, 720, 60));
    }

    #[test]
    fn mode_parsing_rejects_garbage() {
        assert!(parse_mode("1920").is_err());
        assert!(parse_mode("0x1080").is_err());
        assert!(parse_mode("1921x1080").is_err());
        assert!(parse_mode("1920x1080@").is_err());
    }

    #[test]
    fn mtt_adapter_detection_uses_device_id_prefix() {
        // 判据是适配器实例 ID 前缀，不是描述（EDID 描述可能是 Generic PnP Monitor）。
        assert!(adapter_is_mtt(r"ROOT\MTTVDD\0000"));
        assert!(adapter_is_mtt(r"root\mttvdd\0001"));
        // 别的软件/物理显卡的适配器实例不能被误认。
        assert!(!adapter_is_mtt(r"ROOT\DISPLAY\0003"));
        assert!(!adapter_is_mtt(r"PCI\VEN_10DE&DEV_2504"));
        assert!(!adapter_is_mtt(""));
    }

    #[test]
    fn physical_display_detection_is_conservative() {
        let mtt = adapter(r"\\.\DISPLAY24", r"ROOT\MTTVDD\0000", "Generic PnP Monitor");
        let physical = adapter(r"\\.\DISPLAY1", r"ROOT\DISPLAY\0003", "LEN9053");
        // 只有 MTT 的屏：算「没有物理屏」，auto 才应该启用虚拟显示器。
        assert!(!any_non_driver_display(std::slice::from_ref(&mtt)));
        assert!(!any_non_driver_display(&[]));
        // 只要有一块不是 MTT 适配器上的屏就当有物理屏：宁可不用虚拟屏，
        // 也不要把用户丢到空屏上。
        assert!(any_non_driver_display(&[mtt.clone(), physical.clone()]));
        assert!(any_non_driver_display(std::slice::from_ref(&physical)));
    }

    #[test]
    fn availability_is_reported_without_panicking() {
        // 真机测试：装没装都应该有确定答案，不能 panic。
        match availability() {
            Availability::Ready { version } => {
                tracing::info!(?version, "MTT 虚拟显示器就绪");
            }
            Availability::NotInstalled => {
                tracing::info!("MTT 虚拟显示器未安装（这是允许的状态）");
            }
            Availability::DriverError { reason } => {
                tracing::warn!(%reason, "MTT 虚拟显示器存在但不可用");
            }
        }
    }

    #[test]
    #[ignore = "真机测试：需要已安装 MTT 驱动，会读取常驻虚拟屏"]
    fn live_session_finds_mtt_display() {
        // 覆盖「探测 -> 建立会话 -> 拿到 \\.\DISPLAYn -> 确认它归属 MTT 适配器」这条链。
        // 单元测试再怎么对齐常量也证明不了设备枚举真的能对上桌面输出。
        match availability() {
            Availability::Ready { version } => println!("驱动就绪 version={version:?}"),
            other => panic!("需要已安装且可用的 MTT 驱动，实际 {other:?}"),
        }
        let session = VddSession::start(5000, true).expect("建立虚拟显示器会话失败");
        let name = session.device_name().to_string();
        let index = session.index();
        let adopted = session.adopted();
        println!("会话就绪：index={index} device={name} adopted={adopted}");
        assert!(!name.is_empty(), "没有拿到设备名，说明没有虚拟屏挂到桌面上");
        assert!(is_mtt_display(&name), "{name} 不在 MTT 适配器上");
        drop(session);
        // MTT 的屏是常驻的：会话结束不撤屏，断言的是「仍然挂着」而不是「已消失」。
        assert!(
            attached_displays_with_desc()
                .iter()
                .any(|(display, _)| display.eq_ignore_ascii_case(&name)),
            "常驻虚拟屏 {name} 在会话结束后不应从桌面上消失"
        );
    }
}
