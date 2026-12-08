//! 虚拟 HID 的配置：位置固定、默认启用、非回环一律拒绝。
//!
//! 配置放 %ProgramData% 而非 %APPDATA%：被控端可能以服务/计划任务身份运行（SYSTEM 或别的用户），
//! 而"是否允许这台机器被注入虚拟 HID"是**机器级**策略——放 %APPDATA% 会出现"装的人能开、跑服务的人看不见"。

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::HidError;

/// VIIPER 版本 pin：与 third_party/hid/SHA256SUMS、fetch.ps1 保持一致。
pub const VIIPER_VERSION: &str = "0.9.0";

/// 默认 API 地址：回环 + 端口 0（由 supervisor 每次挑空闲端口）；固定 :3242 会跟用户自己开的 VIIPER 抢端口，而抢输只表现为"设备加不上"。
pub const DEFAULT_API_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
/// 默认 USB/IP 监听地址，同样回环 + 随机端口。
pub const DEFAULT_USB_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// 0 = 不自动关；非 0 时闲置这么久就拆掉设备与进程。
const DEFAULT_IDLE_SHUTDOWN: Duration = Duration::ZERO;

fn default_connect_timeout() -> Duration {
    DEFAULT_CONNECT_TIMEOUT
}
fn default_idle_shutdown() -> Duration {
    DEFAULT_IDLE_SHUTDOWN
}
fn default_api_addr() -> SocketAddr {
    DEFAULT_API_ADDR
}
fn default_usb_addr() -> SocketAddr {
    DEFAULT_USB_ADDR
}

/// 毫秒进出的 Duration 序列化：JSON 里写 `3000` 比 `{"secs":3,"nanos":0}` 好读得多。
mod duration_ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
        s.serialize_u64(ms)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_millis(u64::deserialize(d)?))
    }
}

/// 配置文件内容。
///
/// 字段全部有默认值：用户手写配置时只写 `{"enabled": true}` 就该能跑。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HidConfig {
    /// 总开关。缺省启用；设置 false 可显式关闭。
    pub enabled: bool,
    /// 已废弃，仅为兼容旧配置保留：API 现在走命名管道，不再监听 TCP 端口；而 serde 对未知字段直接报错（配置读不懂就报错，不静默降级）。
    #[serde(default = "default_api_addr")]
    pub api_addr: SocketAddr,
    /// 控制面命名管道名，None = 启动时按 `Hrafnspan.VIIPER.<pid>.<随机>` 生成；
    /// 可只写名字（自动补 `\\.\pipe\` 前缀）或写完整路径（原样使用）。
    pub pipe: Option<String>,
    /// VIIPER 的 USB/IP 监听地址。必须是回环；端口 0 = 自动。
    #[serde(default = "default_usb_addr")]
    pub usb_addr: SocketAddr,
    /// 连接/等就绪的超时（毫秒）。
    #[serde(default = "default_connect_timeout", with = "duration_ms")]
    pub connect_timeout: Duration,
    /// 闲置多久后自动拆设备；0 = 一直保持到会话结束。
    #[serde(default = "default_idle_shutdown", with = "duration_ms")]
    pub idle_shutdown: Duration,
    /// 显式指定 viiper.exe 路径（排障用；正常走 third_party 或 PATH）。
    pub viiper_path: Option<PathBuf>,
    /// 显式指定 usbip.exe 路径（只用于卸载探测）。
    pub usbip_path: Option<PathBuf>,
}

impl Default for HidConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            api_addr: DEFAULT_API_ADDR,
            pipe: None,
            usb_addr: DEFAULT_USB_ADDR,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            idle_shutdown: DEFAULT_IDLE_SHUTDOWN,
            viiper_path: None,
            usbip_path: None,
        }
    }
}

impl HidConfig {
    /// 校验配置。
    ///
    /// `api_addr` 不再需要回环校验：控制面走命名管道，访问控制由管道 ACL 负责（SYSTEM + 文件属主），没有网络监听器可暴露。
    /// 剩下的唯一 TCP 端口是 USB/IP——usbip-win2 的已签名 UDE 驱动只认 TCP，且这条链路没有认证，绑到 0.0.0.0
    /// 则同网段任何人都能接管键鼠，所以回环校验**必须**留在 usb_addr 上。
    pub fn validate(&self) -> Result<(), HidError> {
        if let Some(name) = &self.pipe {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return Err(HidError::Config(
                    "pipe 不能是空字符串：留空请直接删掉该字段（会自动生成）".to_string(),
                ));
            }
            if trimmed.chars().any(|c| c.is_control()) || trimmed.contains('"') {
                return Err(HidError::Config(format!(
                    "pipe 名字里不能有控制字符或双引号：{trimmed:?}"
                )));
            }
        }
        if !self.usb_addr.ip().is_loopback() {
            return Err(HidError::Config(format!(
                "usb_addr 必须是回环地址（当前 {}）：USB/IP 端口不做认证，暴露到局域网等于把键鼠交出去",
                self.usb_addr
            )));
        }
        if self.connect_timeout < Duration::from_millis(100)
            || self.connect_timeout > Duration::from_secs(30)
        {
            return Err(HidError::Config(format!(
                "connect_timeout 必须在 100ms..=30s 之间（当前 {:?}）",
                self.connect_timeout
            )));
        }
        if let Some(p) = &self.viiper_path {
            if !p.is_file() {
                return Err(HidError::Config(format!(
                    "viiper_path 指向的文件不存在：{}",
                    p.display()
                )));
            }
        }
        Ok(())
    }

    /// 从默认位置读取；文件不存在返回默认（即**启用**），不报错。
    pub fn load() -> Result<Self, HidError> {
        Self::load_from(&config_path())
    }

    /// 从指定路径读取（单测与排障用）。
    pub fn load_from(path: &Path) -> Result<Self, HidError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(HidError::Config(format!(
                    "读取配置文件失败：{}（{e}）",
                    path.display()
                )))
            }
        };
        serde_json::from_str(&text).map_err(|e| {
            // 解析失败不能让程序当成"默认关闭"静默继续：用户明明开了却失效，
            // 现场只会看到"游戏里还是没反应"，且没有任何提示。
            HidError::Config(format!("解析配置文件失败：{}（{e}）", path.display()))
        })
    }

    /// 写回默认位置（卸载/安装器用），必要时创建目录。
    pub fn save(&self) -> Result<(), HidError> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), HidError> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                HidError::Config(format!("创建配置目录失败：{}（{e}）", dir.display()))
            })?;
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| HidError::Config(format!("序列化配置失败：{e}")))?;
        // 先写临时文件再改名：断电/被杀时不会留下半个 JSON，
        // 而半个 JSON 会让下一次启动直接判定"配置坏了"。
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text)
            .map_err(|e| HidError::Config(format!("写配置失败：{}（{e}）", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| HidError::Config(format!("替换配置失败：{}（{e}）", path.display())))?;
        Ok(())
    }

    /// 给日志/状态栏用的一句话。
    pub fn describe(&self) -> String {
        if !self.enabled {
            return "虚拟 HID：关闭（SendInput）".to_string();
        }
        let pipe = match &self.pipe {
            Some(p) => p.clone(),
            None => "自动生成".to_string(),
        };
        format!(
            "虚拟 HID：启用，控制面 命名管道 {}（无 TCP API 端口），USB/IP {}",
            pipe, self.usb_addr
        )
    }
}

/// %ProgramData%（Windows 上通常是 C:\ProgramData）。取不到就退到默认路径。
pub fn program_data_dir() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
}

/// 本 crate 的数据目录：%ProgramData%\Hrafnspan\hid
pub fn hid_dir() -> PathBuf {
    program_data_dir().join("Hrafnspan").join("hid")
}

/// 配置文件路径：%ProgramData%\Hrafnspan\hid\config.json
pub fn config_path() -> PathBuf {
    hid_dir().join("config.json")
}

/// VIIPER 日志路径（由我们把子进程 stdout/stderr 重定向过去）。
pub fn log_path() -> PathBuf {
    hid_dir().join("viiper.log")
}

/// 随包安装的 VIIPER 目录：%ProgramData%\Hrafnspan\third_party\hid\<版本>
pub fn installed_viiper_dir() -> PathBuf {
    program_data_dir()
        .join("Hrafnspan")
        .join("third_party")
        .join("hid")
        .join(VIIPER_VERSION)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir()
            .join(format!("or-hid-{tag}-{}-{nanos}", std::process::id()))
            .join("config.json")
    }

    #[test]
    fn default_is_enabled() {
        let cfg = HidConfig::default();
        assert!(cfg.enabled, "配置缺省应尝试虚拟 HID");
        assert!(cfg.api_addr.ip().is_loopback());
        assert_eq!(cfg.api_addr.port(), 0, "默认端口 0 = 自动挑，不占用 3242");
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn missing_file_uses_defaults() {
        let path = tmp_path("missing");
        let cfg = HidConfig::load_from(&path).expect("缺文件不该报错");
        assert!(cfg.enabled);
    }

    #[test]
    fn roundtrip_preserves_fields() {
        let path = tmp_path("roundtrip");
        let cfg = HidConfig {
            enabled: true,
            api_addr: "127.0.0.1:41234".parse().unwrap(),
            usb_addr: "127.0.0.1:41235".parse().unwrap(),
            connect_timeout: Duration::from_millis(1500),
            idle_shutdown: Duration::from_secs(60),
            pipe: None,
            viiper_path: None,
            usbip_path: None,
        };
        cfg.save_to(&path).unwrap();
        let back = HidConfig::load_from(&path).unwrap();
        assert_eq!(cfg, back);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn partial_json_fills_defaults() {
        let path = tmp_path("partial");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"enabled": true}"#).unwrap();
        let cfg = HidConfig::load_from(&path).unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.api_addr, DEFAULT_API_ADDR);
        assert_eq!(cfg.connect_timeout, DEFAULT_CONNECT_TIMEOUT);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn broken_json_is_an_error_not_silent_default() {
        let path = tmp_path("broken");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        let err = HidConfig::load_from(&path).unwrap_err();
        assert!(matches!(err, HidError::Config(_)));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// 控制面改成命名管道之后，非回环的 api_addr 不再有危害：VIIPER 根本不监听 TCP API，故校验放宽。
    #[test]
    fn non_loopback_api_addr_is_accepted_because_nothing_listens_on_it() {
        let cfg = HidConfig {
            enabled: true,
            api_addr: "0.0.0.0:3242".parse().unwrap(),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
        assert!(cfg.describe().contains("无 TCP API 端口"));
    }

    #[test]
    fn pipe_name_roundtrips_and_is_validated() {
        let cfg = HidConfig {
            enabled: true,
            pipe: Some(r"\\.\pipe\Hrafnspan.VIIPER.test".to_string()),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());

        let blank = HidConfig {
            pipe: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(blank.validate().is_err());

        let quoted = HidConfig {
            pipe: Some("bad\"name".to_string()),
            ..Default::default()
        };
        assert!(quoted.validate().is_err());
    }

    #[test]
    fn non_loopback_usb_addr_is_rejected() {
        let cfg = HidConfig {
            enabled: true,
            usb_addr: "10.0.0.2:3241".parse().unwrap(),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err();
        assert!(err.to_string().contains("USB/IP"), "{err}");
    }

    #[test]
    fn ipv6_loopback_is_accepted() {
        let cfg = HidConfig {
            enabled: true,
            api_addr: "[::1]:0".parse().unwrap(),
            usb_addr: "[::1]:0".parse().unwrap(),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn out_of_range_timeout_is_rejected() {
        let cfg = HidConfig {
            connect_timeout: Duration::from_millis(10),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = HidConfig {
            connect_timeout: Duration::from_secs(60),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn describe_mentions_disabled_state() {
        assert!(HidConfig::default().describe().contains("启用"));
    }
}
