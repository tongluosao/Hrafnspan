//! 卸载：停监督器 → 删配置与日志 →（可选）给出/执行驱动卸载命令。
//!
//! usbip-win2 v0.9.8.1 的卸载入口是 Windows 应用卸载器，或提权后按 README 跑 `devnode.exe remove` +
//! `pnputil /delete-driver`；`usbip.exe` 本身**没有** uninstall 子命令——所以这里探测它的 `--help`，
//! 拿不到就**明确返回"需要人工执行"并给出完整命令**，而不是假装删掉了。

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::{self, HidConfig};
use crate::HidError;

/// usbip-win2 驱动/过滤器的 INF 标识（来自其 README 的卸载章节）。
pub const USBIP_INF_MARKERS: &[&str] = &["usbip2_filter", "usbip2_ude"];
/// 设备硬件 ID（ROOT 枚举的 UDE 设备）。
pub const USBIP_HWID: &str = r"ROOT\USBIP_WIN2\UDE";

/// 驱动卸载的结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverUninstall {
    /// 没要求删驱动。
    NotRequested,
    /// 已经执行成功。
    Performed { command: String },
    /// 需要用户提权手动执行（附带可直接粘贴的命令）。
    NeedsManual {
        reason: String,
        commands: Vec<String>,
    },
    /// 机器上没找到 usbip 的安装痕迹。
    NotFound,
}

/// 卸载报告（UI/日志直接展示）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UninstallReport {
    pub supervisor_stopped: bool,
    pub removed: Vec<PathBuf>,
    pub driver: DriverUninstall,
}

impl UninstallReport {
    /// 给用户看的一段中文摘要。
    pub fn describe(&self) -> String {
        let mut lines = Vec::new();
        lines.push(format!(
            "虚拟 HID 监督器：{}",
            if self.supervisor_stopped {
                "已停止"
            } else {
                "未运行"
            }
        ));
        if self.removed.is_empty() {
            lines.push("配置文件：无（本来就没有）".to_string());
        } else {
            for p in &self.removed {
                lines.push(format!("已删除：{}", p.display()));
            }
        }
        match &self.driver {
            DriverUninstall::NotRequested => {
                lines.push("usbip-win2 驱动：保留（未要求删除）".to_string())
            }
            DriverUninstall::Performed { command } => {
                lines.push(format!("usbip-win2 驱动：已卸载（{command}）"))
            }
            DriverUninstall::NeedsManual { reason, commands } => {
                lines.push(format!("usbip-win2 驱动：需要管理员手动卸载（{reason}）"));
                for c in commands {
                    lines.push(format!("    {c}"));
                }
            }
            DriverUninstall::NotFound => {
                lines.push("usbip-win2 驱动：未检测到安装痕迹".to_string())
            }
        }
        lines.join("\n")
    }
}

/// 卸载虚拟 HID：总会停监督器（拆设备 + 杀 VIIPER）、删除 `%ProgramData%\Hrafnspan\hid` 下的配置与日志；
/// `remove_driver=true` 时再处理驱动（能拿到 CLI 就试，拿不到就给命令）。
pub fn uninstall(remove_driver: bool) -> Result<UninstallReport, HidError> {
    let supervisor_stopped = crate::supervisor::shutdown_global();

    let mut removed = Vec::new();
    let dir = config::hid_dir();
    for name in ["config.json", "viiper.log", "viiper.log.1"] {
        let path = dir.join(name);
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|e| HidError::Config(format!("删除 {} 失败：{e}", path.display())))?;
            removed.push(path);
        }
    }

    let driver = if remove_driver {
        uninstall_driver()
    } else {
        DriverUninstall::NotRequested
    };

    Ok(UninstallReport {
        supervisor_stopped,
        removed,
        driver,
    })
}

/// 找 usbip 的命令行工具（配置 → PATH）。
fn find_usbip(cfg: &HidConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.usbip_path {
        if p.is_file() {
            return Some(p.clone());
        }
    }
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in ["usbip.exe", "USBip.exe"] {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// 机器上是否装过 usbip-win2：扫 `%WINDIR%\INF\oem*.inf` 找 INF 标识；
/// 非管理员通常读不到 INF 目录，这时返回 `None`（未知），不要把"读不到"当成"没装"。
pub fn driver_present() -> Option<bool> {
    let windir = std::env::var_os("WINDIR").map(PathBuf::from)?;
    let inf = windir.join("INF");
    let entries = std::fs::read_dir(&inf).ok()?;
    let mut readable = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        let is_oem = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.starts_with("oem") && n.ends_with(".inf"))
            .unwrap_or(false);
        if !is_oem {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        readable += 1;
        if USBIP_INF_MARKERS.iter().any(|m| text.contains(m)) {
            return Some(true);
        }
    }
    if readable == 0 {
        None
    } else {
        Some(false)
    }
}

/// 判断 usbip 的 `--help` 里有没有可用的卸载子命令。
///
/// 纯函数：单测直接喂两段帮助文本，不需要真的装驱动。
pub fn plan_driver_uninstall(help: &str, exe: &str, present: Option<bool>) -> DriverUninstall {
    let lower = help.to_lowercase();
    if lower.contains("uninstall") {
        return DriverUninstall::Performed {
            // 只"计划"，真正执行在 uninstall_driver 里；这里返回命令文本。
            command: format!("{exe} uninstall"),
        };
    }
    if present == Some(false) {
        return DriverUninstall::NotFound;
    }
    let mut commands = vec![
        format!("\"{exe}\" --help   # 先看这个版本支持哪些子命令"),
        format!(
            "pnputil /remove-device /deviceid {USBIP_HWID} /subtree   # Windows 11 21H2+"
        ),
        format!(
            "for /f %P in ('findstr /M /L /Q \"{} {} \" %WINDIR%\\INF\\oem*.inf') do pnputil /delete-driver %~nxP /uninstall",
            USBIP_INF_MARKERS[0], USBIP_INF_MARKERS[1]
        ),
    ];
    if present == Some(true) {
        commands.insert(
            0,
            "Windows 设置 → 应用 → 已安装的应用 → USB/IP → 卸载".to_string(),
        );
    }
    DriverUninstall::NeedsManual {
        reason: "usbip-win2 没有提供无交互的卸载子命令，且卸载驱动需要管理员权限".to_string(),
        commands,
    }
}

fn uninstall_driver() -> DriverUninstall {
    let cfg = HidConfig::load().unwrap_or_default();
    let Some(exe) = find_usbip(&cfg) else {
        // 找不到 usbip.exe：有可能是只装了驱动、或 PATH 里没有。
        return match driver_present() {
            Some(false) => DriverUninstall::NotFound,
            _ => plan_driver_uninstall("", "usbip.exe", None),
        };
    };
    let exe_text = exe.display().to_string();
    let help = Command::new(&exe)
        .arg("--help")
        .output()
        .map(|out| {
            let mut text = String::from_utf8_lossy(&out.stdout).to_string();
            text.push_str(&String::from_utf8_lossy(&out.stderr));
            text
        })
        .unwrap_or_default();

    match plan_driver_uninstall(&help, &exe_text, driver_present()) {
        DriverUninstall::Performed { command } => {
            // 这里真的试一次：非管理员必然失败，失败也要把"要做什么"讲清楚。
            match Command::new(&exe).arg("uninstall").output() {
                Ok(out) if out.status.success() => DriverUninstall::Performed { command },
                Ok(out) => {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    DriverUninstall::NeedsManual {
                        reason: format!(
                            "{command} 执行失败（{:?}）：{}；大概率需要管理员权限",
                            out.status.code(),
                            if stderr.is_empty() {
                                "无错误输出"
                            } else {
                                stderr.as_str()
                            }
                        ),
                        commands: vec![format!("(管理员) {command}")],
                    }
                }
                Err(e) => DriverUninstall::NeedsManual {
                    reason: format!("无法执行 {command}：{e}"),
                    commands: vec![format!("(管理员) {command}")],
                },
            }
        }
        other => other,
    }
}

/// 删除整个数据目录（配置 + 日志）。给安装器/彻底重置用。
pub fn purge_data_dir() -> Result<bool, HidError> {
    let dir = config::hid_dir();
    if !dir.exists() {
        return Ok(false);
    }
    std::fs::remove_dir_all(&dir)
        .map_err(|e| HidError::Config(format!("删除 {} 失败：{e}", dir.display())))?;
    Ok(true)
}

/// 判断某个路径是否在我们的数据目录里（防止误删）。
pub fn is_managed_path(path: &Path) -> bool {
    let dir = config::hid_dir();
    path.starts_with(&dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_without_uninstall_subcommand_needs_manual_steps() {
        let help = "Usage: usbip.exe <list|attach|detach|port>\n  attach  Attach a remote device";
        let plan = plan_driver_uninstall(help, "usbip.exe", Some(true));
        match plan {
            DriverUninstall::NeedsManual { commands, .. } => {
                assert!(
                    commands.iter().any(|c| c.contains("Windows 设置")),
                    "{commands:?}"
                );
                assert!(
                    commands.iter().any(|c| c.contains("pnputil")),
                    "{commands:?}"
                );
                assert!(
                    commands.iter().any(|c| c.contains("usbip2_ude")),
                    "必须给出可核对 INF 的命令：{commands:?}"
                );
            }
            other => panic!("期望 NeedsManual，实际 {other:?}"),
        }
    }

    #[test]
    fn help_with_uninstall_subcommand_is_detected() {
        let plan = plan_driver_uninstall("commands: install uninstall", "usbip.exe", Some(true));
        assert_eq!(
            plan,
            DriverUninstall::Performed {
                command: "usbip.exe uninstall".into()
            }
        );
    }

    #[test]
    fn absent_driver_is_reported_as_not_found() {
        let plan = plan_driver_uninstall("attach detach list", "usbip.exe", Some(false));
        assert_eq!(plan, DriverUninstall::NotFound);
    }

    #[test]
    fn unknown_driver_state_still_prints_commands() {
        let plan = plan_driver_uninstall("", "usbip.exe", None);
        assert!(matches!(plan, DriverUninstall::NeedsManual { .. }));
    }

    #[test]
    fn report_describes_manual_steps() {
        let report = UninstallReport {
            supervisor_stopped: true,
            removed: vec![PathBuf::from(r"C:\ProgramData\Hrafnspan\hid\config.json")],
            driver: DriverUninstall::NeedsManual {
                reason: "需要管理员".into(),
                commands: vec!["pnputil /delete-driver oem42.inf /uninstall".into()],
            },
        };
        let text = report.describe();
        assert!(text.contains("已停止"), "{text}");
        assert!(text.contains("config.json"), "{text}");
        assert!(text.contains("pnputil"), "{text}");
    }

    #[test]
    fn uninstall_without_driver_only_touches_config() {
        let report = uninstall(false).expect("卸载配置不该失败");
        assert_eq!(report.driver, DriverUninstall::NotRequested);
        // 不应该删掉随包的 third_party 目录：那是安装器的事。
        assert!(config::installed_viiper_dir().starts_with(config::program_data_dir()));
    }

    #[test]
    fn managed_path_check_keeps_us_inside_data_dir() {
        assert!(is_managed_path(&config::config_path()));
        assert!(!is_managed_path(Path::new(
            r"C:\Windows\System32\drivers\etc\hosts"
        )));
    }
}
