//! 安装器的可测部分：目录布局、绿包复制、卸载项与开始菜单快捷方式。
//!
//! 用户级安装（%LOCALAPPDATA%\Programs）而非 Program Files：后者需要管理员，整个安装会变成 UAC 弹窗 +
//! 一堆权限分支；被控端主体（面板 + agent）本就以用户身份运行。服务注册是唯一的提权动作，做成可选项。
//!
//! 所有路径都可用环境变量覆盖（HRAFNSPAN_INSTALL_DIR、HRAFNSPAN_UNINSTALL_KEY、HRAFNSPAN_SHORTCUT_PATH），
//! 验证脚本才能在一轮里跑完整安装/卸载而不碰真实系统。

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// 安装布局：装到哪、卸载项写到哪个键、开始菜单快捷方式放哪。
#[derive(Debug, Clone)]
pub struct Layout {
    pub install_dir: PathBuf,
    pub uninstall_key: String,
    pub shortcut: PathBuf,
}

const DEFAULT_UNINSTALL_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Hrafnspan";

fn env_path(name: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(name)?;
    if raw.is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn local_app_data() -> PathBuf {
    env_path("LOCALAPPDATA").unwrap_or_else(|| PathBuf::from("."))
}

impl Layout {
    /// 从环境变量与默认值推布局。`explicit_dir` 是命令行 `--dir`。
    pub fn resolve(explicit_dir: Option<PathBuf>) -> Self {
        let install_dir = explicit_dir
            .or_else(|| env_path("HRAFNSPAN_INSTALL_DIR"))
            .unwrap_or_else(|| local_app_data().join("Programs").join("Hrafnspan"));
        let uninstall_key = std::env::var("HRAFNSPAN_UNINSTALL_KEY")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_UNINSTALL_KEY.to_string());
        let shortcut = env_path("HRAFNSPAN_SHORTCUT_PATH").unwrap_or_else(|| {
            let appdata = env_path("APPDATA").unwrap_or_else(|| PathBuf::from("."));
            appdata
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs")
                .join("Hrafnspan.lnk")
        });
        Self {
            install_dir,
            uninstall_key,
            shortcut,
        }
    }

    /// 开始菜单/任务栏入口：只有一个，必须是外壳。
    /// 被控端面板已并入外壳的本机被控页，再给它建快捷方式就等于让用户先选「今天是哪一边」。
    pub fn shell_exe(&self) -> PathBuf {
        self.install_dir.join("hrafnspan-shell.exe")
    }

    pub fn agent_exe(&self) -> PathBuf {
        self.install_dir.join("hrafnspan-agent.exe")
    }

    pub fn service_exe(&self) -> PathBuf {
        self.install_dir.join("hrafnspan-service.exe")
    }

    pub fn uninstall_exe(&self) -> PathBuf {
        self.install_dir.join("hrafnspan-setup.exe")
    }

    /// 是否已安装。判据是"入口在不在"：用户判断装没装看的是开始菜单里有没有那个程序，
    /// 而卸载项（setup.exe）是卸载的唯一入口，两者任一存在就算装过。
    pub fn installed(&self) -> bool {
        self.uninstall_exe().exists() || self.shell_exe().exists()
    }
}

/// 复制结果：文件数与字节数（进度日志与断言都用得上）。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CopyReport {
    pub files: u64,
    pub bytes: u64,
}

/// 递归复制整个绿包目录。
/// 刻意不做增量/跳过：复用旧文件会造成版本混装，而混装表现为几天后某个功能诡异失效。
pub fn copy_payload(src: &Path, dst: &Path) -> Result<CopyReport> {
    if !src.is_dir() {
        anyhow::bail!("安装源不是目录：{}", src.display());
    }
    std::fs::create_dir_all(dst).with_context(|| format!("无法创建安装目录 {}", dst.display()))?;
    let mut report = CopyReport::default();
    let mut stack = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((from_dir, to_dir)) = stack.pop() {
        for entry in std::fs::read_dir(&from_dir)
            .with_context(|| format!("无法读取 {}", from_dir.display()))?
        {
            let entry = entry?;
            let from = entry.path();
            let to = to_dir.join(entry.file_name());
            let meta = entry.metadata()?;
            if meta.is_dir() {
                std::fs::create_dir_all(&to)?;
                stack.push((from, to));
            } else if meta.is_file() {
                std::fs::copy(&from, &to)
                    .with_context(|| format!("无法复制 {}", from.display()))?;
                report.files += 1;
                report.bytes += meta.len();
            }
            // 符号链接/设备文件一律跳过：绿包不该有，出现就是包坏了，不适合"尽量装"。
        }
    }
    Ok(report)
}

#[cfg(windows)]
mod platform {
    use super::*;

    use windows::core::{Interface, HSTRING, PCWSTR};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, IPersistFile, CLSCTX_INPROC_SERVER,
        COINIT_APARTMENTTHREADED,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

    /// 写卸载项（设置 → 应用 里能看到、能卸载）。
    pub fn write_uninstall_entry(
        key: &str,
        install_dir: &Path,
        version: &str,
        uninstall_cmd: &str,
    ) -> Result<()> {
        use windows::core::HSTRING;
        use windows::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_WRITE,
            REG_OPTION_NON_VOLATILE, REG_SZ,
        };

        unsafe {
            let subkey = HSTRING::from(key);
            let mut hkey = HKEY::default();
            let status = RegCreateKeyExW(
                HKEY_CURRENT_USER,
                &subkey,
                None,
                None,
                REG_OPTION_NON_VOLATILE,
                KEY_WRITE,
                None,
                &mut hkey,
                None,
            );
            if status.is_err() {
                anyhow::bail!("无法创建卸载项注册表键：{}", status.0);
            }
            let result = (|| -> Result<()> {
                let values: [(&str, String); 7] = [
                    ("DisplayName", "Hrafnspan".to_string()),
                    ("DisplayVersion", version.to_string()),
                    ("Publisher", "Hrafnspan project".to_string()),
                    ("InstallLocation", install_dir.display().to_string()),
                    // 图标跟着入口走：设置 → 应用里显示的那个图标，就是用户会点开的那个程序。
                    (
                        "DisplayIcon",
                        install_dir
                            .join("hrafnspan-shell.exe")
                            .display()
                            .to_string(),
                    ),
                    (
                        "UninstallString",
                        format!(
                            "\"{}\" --uninstall",
                            install_dir.join("hrafnspan-setup.exe").display()
                        ),
                    ),
                    ("UninstallCommand", uninstall_cmd.to_string()),
                ];
                for (name, value) in values {
                    let name = HSTRING::from(name);
                    let wide: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
                    let bytes = std::slice::from_raw_parts(
                        wide.as_ptr() as *const u8,
                        wide.len() * std::mem::size_of::<u16>(),
                    );
                    let status = RegSetValueExW(hkey, &name, None, REG_SZ, Some(bytes));
                    if status.is_err() {
                        anyhow::bail!("写入卸载项 {} 失败：{}", name, status.0);
                    }
                }
                Ok(())
            })();
            let _ = RegCloseKey(hkey);
            result
        }
    }

    pub fn remove_uninstall_entry(key: &str) -> Result<()> {
        use windows::Win32::System::Registry::{RegDeleteKeyW, HKEY_CURRENT_USER};
        unsafe {
            // 整个键是我们建的，直接删键最简单；不存在就当已经干净。
            let subkey = HSTRING::from(key);
            let status = RegDeleteKeyW(HKEY_CURRENT_USER, &subkey);
            // 键不存在（2 = ERROR_FILE_NOT_FOUND）不算失败：卸载要能重复执行。
            if status.is_err() && status.0 != 2 {
                anyhow::bail!("无法删除卸载项：错误码 {}", status.0);
            }
            Ok(())
        }
    }

    pub fn create_shortcut(lnk: &Path, target: &Path, args: &str) -> Result<()> {
        unsafe {
            // 安装器是控制台程序，COM 未初始化；这个调用失败一般意味着已经初始化过，忽略即可。
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)
                .context("无法创建 ShellLink COM 对象")?;
            let target_wide = HSTRING::from(target.as_os_str());
            shell_link.SetPath(&target_wide)?;
            if !args.is_empty() {
                shell_link.SetArguments(&HSTRING::from(args))?;
            }
            if let Some(dir) = target.parent() {
                shell_link.SetWorkingDirectory(&HSTRING::from(dir.as_os_str()))?;
            }
            // 描述写产品名而不是"被控端"：同一个程序既能控别人也能被控，
            // 写成被控端会让用户以为装了两个东西里的某一个。
            shell_link.SetDescription(&HSTRING::from("Hrafnspan"))?;
            let persist: IPersistFile = shell_link.cast()?;
            let lnk_wide = HSTRING::from(lnk.as_os_str());
            persist.Save(&lnk_wide, true)?;
            let _ = CoUninitialize;
            Ok(())
        }
    }

    /// 服务是否已注册。卸载前先问一句，省得把"没装过服务"当成失败报给用户。
    pub fn service_installed(name: &str) -> bool {
        use windows::core::HSTRING;
        use windows::Win32::System::Services::{
            CloseServiceHandle, OpenSCManagerW, OpenServiceW, SC_MANAGER_CONNECT,
            SERVICE_QUERY_STATUS,
        };
        unsafe {
            let Ok(scm) = OpenSCManagerW(None, None, SC_MANAGER_CONNECT) else {
                return false;
            };
            let name_w = HSTRING::from(name);
            let service = OpenServiceW(scm, &name_w, SERVICE_QUERY_STATUS);
            let _ = CloseServiceHandle(scm);
            match service {
                Ok(handle) => {
                    let _ = CloseServiceHandle(handle);
                    true
                }
                Err(_) => false,
            }
        }
    }

    pub fn remove_shortcut(lnk: &Path) -> Result<()> {
        match std::fs::remove_file(lnk) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("无法删除快捷方式 {}", lnk.display())),
        }
    }

    // 让编译器确认 PCWSTR 之类的类型确实被用到（保留给后续版本的自定义展示）。
    #[allow(dead_code)]
    fn _unused(_: PCWSTR) {}
}

#[cfg(not(windows))]
mod platform {
    use super::*;

    pub fn write_uninstall_entry(
        _key: &str,
        _install_dir: &Path,
        _version: &str,
        _uninstall_cmd: &str,
    ) -> Result<()> {
        Ok(())
    }
    pub fn remove_uninstall_entry(_key: &str) -> Result<()> {
        Ok(())
    }
    pub fn create_shortcut(_lnk: &Path, _target: &Path, _args: &str) -> Result<()> {
        Ok(())
    }
    pub fn remove_shortcut(_lnk: &Path) -> Result<()> {
        Ok(())
    }
    pub fn service_installed(_name: &str) -> bool {
        false
    }
}

pub use platform::{
    create_shortcut, remove_shortcut, remove_uninstall_entry, service_installed,
    write_uninstall_entry,
};

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hrafnspan-setup-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn copy_payload_copies_nested_tree() {
        let src = temp_dir("src");
        let dst = temp_dir("dst");
        std::fs::create_dir_all(src.join("plugins/sub")).unwrap();
        std::fs::write(src.join("a.exe"), b"aaa").unwrap();
        std::fs::write(src.join("plugins/b.dll"), b"bbbb").unwrap();
        std::fs::write(src.join("plugins/sub/c.txt"), b"c").unwrap();
        let report = copy_payload(&src, &dst).unwrap();
        assert_eq!(report.files, 3);
        assert_eq!(report.bytes, 3 + 4 + 1);
        assert_eq!(std::fs::read(dst.join("plugins/sub/c.txt")).unwrap(), b"c");
        let _ = std::fs::remove_dir_all(&src);
        let _ = std::fs::remove_dir_all(&dst);
    }

    #[test]
    fn copy_payload_rejects_missing_source() {
        let src = temp_dir("missing");
        let dst = temp_dir("dst2");
        assert!(copy_payload(&src, &dst).is_err());
    }

    #[test]
    fn layout_prefers_explicit_dir() {
        let layout = Layout::resolve(Some(PathBuf::from("D:/tmp/hrafnspan-test")));
        assert!(layout.install_dir.ends_with("hrafnspan-test"));
        // 单应用：唯一入口是外壳；被控端面板不再有快捷方式（退役成外壳里的一页）。
        assert!(layout.shell_exe().ends_with("hrafnspan-shell.exe"));
        // 卸载项必须落在当前用户下，不能是全机器键（用户级安装不能反写 HKLM）。
        assert!(layout.uninstall_key.contains("Uninstall"));
    }
}
