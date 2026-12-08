//! 本机信任的设备清单（TOFU：第一次连上就记住，之后按指纹核对）。
//! 单独落文件是因为它是安全边界的一部分，命令行/外壳/安卓端要共用同一套语义；存指纹（SHA-256(公钥)[..8]）而非公钥。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// 一台记得住的设备。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownDevice {
    /// 指纹的大写十六进制（16 个字符）。用字符串而不是数组：文件要能被人直接读。
    pub fingerprint: String,
    /// 用户可见的名字。第一次记住时用连接码里能拿到的信息（通常只有地址）。
    pub name: String,
    /// 最后一次连上的地址，用于「上次就是连这个」的一键重连。
    pub last_addr: String,
    /// 首次与最后见到的时间（Unix 秒）。
    pub first_seen: u64,
    pub last_seen: u64,
}

/// 查询结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustStatus {
    /// 指纹在清单里。
    Trusted,
    /// 没见过。TOFU 语义下调用方可以连，但要先把「新设备」告诉用户。
    Unknown,
}

#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error("读写设备清单失败: {0}")]
    Io(String),
    #[error("设备清单格式不对: {0}")]
    Format(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct FileFormat {
    version: u32,
    devices: Vec<KnownDevice>,
}

/// 设备清单。内存里按指纹索引，落盘时整体重写（条目是个位数量级，不值得增量写）。
#[derive(Debug)]
pub struct TrustStore {
    path: PathBuf,
    devices: Vec<KnownDevice>,
}

pub fn fingerprint_hex(fp: &[u8; 8]) -> String {
    let mut out = String::with_capacity(16);
    for byte in fp {
        out.push_str(&format!("{byte:02X}"));
    }
    out
}

impl TrustStore {
    /// 打开（不存在则视为空清单，不创建文件——没连过设备就不该有文件）。
    pub fn load(path: impl Into<PathBuf>) -> Result<Self, TrustError> {
        let path = path.into();
        let devices = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| TrustError::Io(format!("{}: {e}", path.display())))?;
            if text.trim().is_empty() {
                Vec::new()
            } else {
                let parsed: FileFormat =
                    serde_json::from_str(&text).map_err(|e| TrustError::Format(e.to_string()))?;
                parsed.devices
            }
        } else {
            Vec::new()
        };
        Ok(Self { path, devices })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn devices(&self) -> &[KnownDevice] {
        &self.devices
    }

    pub fn is_empty(&self) -> bool {
        self.devices.is_empty()
    }

    /// 这个指纹认识吗。
    pub fn check(&self, fp: &[u8; 8]) -> TrustStatus {
        let hex = fingerprint_hex(fp);
        if self.devices.iter().any(|d| d.fingerprint == hex) {
            TrustStatus::Trusted
        } else {
            TrustStatus::Unknown
        }
    }

    /// 记一台设备（已存在则更新名字/地址/最后见到的时间）。返回是否是新设备。
    pub fn remember(&mut self, fp: &[u8; 8], name: &str, addr: &str, now: u64) -> bool {
        let hex = fingerprint_hex(fp);
        if let Some(existing) = self.devices.iter_mut().find(|d| d.fingerprint == hex) {
            if !name.is_empty() {
                existing.name = name.to_string();
            }
            if !addr.is_empty() {
                existing.last_addr = addr.to_string();
            }
            existing.last_seen = now;
            false
        } else {
            self.devices.push(KnownDevice {
                fingerprint: hex,
                name: if name.is_empty() {
                    addr.to_string()
                } else {
                    name.to_string()
                },
                last_addr: addr.to_string(),
                first_seen: now,
                last_seen: now,
            });
            true
        }
    }

    /// 忘掉一台设备（用户主动「不再信任」）。返回是否真的删掉了。
    pub fn forget(&mut self, fp: &[u8; 8]) -> bool {
        let hex = fingerprint_hex(fp);
        let before = self.devices.len();
        self.devices.retain(|d| d.fingerprint != hex);
        before != self.devices.len()
    }

    /// 这个地址是否属于另一台设备（换机/被顶替时会命中）：返回命中的那台，地址没用过或是同一台时返回 None。
    pub fn previous_device_at(&self, addr: &str, fp: &[u8; 8]) -> Option<&KnownDevice> {
        if addr.is_empty() {
            return None;
        }
        let hex = fingerprint_hex(fp);
        self.devices
            .iter()
            .find(|d| d.last_addr == addr && d.fingerprint != hex)
    }

    /// 落盘。父目录不存在时自动建。
    pub fn save(&self) -> Result<(), TrustError> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| TrustError::Io(format!("{}: {e}", parent.display())))?;
            }
        }
        let text = serde_json::to_string_pretty(&FileFormat {
            version: 1,
            devices: self.devices.clone(),
        })
        .map_err(|e| TrustError::Format(e.to_string()))?;
        std::fs::write(&self.path, text)
            .map_err(|e| TrustError::Io(format!("{}: {e}", self.path.display())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_path(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hrafnspan-trust-{tag}-{}.json", std::process::id()))
    }

    #[test]
    fn remember_check_forget_roundtrip() {
        let path = tmp_path("roundtrip");
        let _ = std::fs::remove_file(&path);
        let mut store = TrustStore::load(&path).expect("打开失败");
        assert!(store.is_empty());
        let fp = [0xAB, 0x12, 0, 0, 0, 0, 0, 0];
        assert_eq!(store.check(&fp), TrustStatus::Unknown);
        assert!(store.remember(&fp, "书房的机器", "10.0.0.5:9500", 1000));
        assert_eq!(store.check(&fp), TrustStatus::Trusted);
        assert!(
            !store.remember(&fp, "改了名字", "10.0.0.6:9500", 2000),
            "第二次不是新设备"
        );
        store.save().expect("落盘失败");

        let mut reloaded = TrustStore::load(&path).expect("重开失败");
        let device = &reloaded.devices()[0];
        assert_eq!(device.name, "改了名字");
        assert_eq!(device.last_addr, "10.0.0.6:9500");
        assert_eq!(device.first_seen, 1000);
        assert_eq!(device.last_seen, 2000);
        assert_eq!(device.fingerprint, "AB12000000000000");
        assert!(reloaded.forget(&fp));
        assert!(!reloaded.forget(&fp));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn detects_device_change_at_same_address() {
        let path = tmp_path("change");
        let _ = std::fs::remove_file(&path);
        let mut store = TrustStore::load(&path).expect("打开失败");
        let old = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let new = [9u8, 9, 9, 9, 9, 9, 9, 9];
        store.remember(&old, "旧机器", "192.168.1.9:9500", 10);
        assert!(store.previous_device_at("192.168.1.9:9500", &old).is_none());
        let hit = store.previous_device_at("192.168.1.9:9500", &new);
        assert_eq!(hit.map(|d| d.name.as_str()), Some("旧机器"));
        assert!(store.previous_device_at("10.9.9.9:9500", &new).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn empty_file_is_treated_as_empty_store() {
        let path = tmp_path("empty");
        std::fs::write(&path, "  \n").expect("写失败");
        let store = TrustStore::load(&path).expect("打开失败");
        assert!(store.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn broken_file_reports_format_error() {
        let path = tmp_path("broken");
        std::fs::write(&path, "not json").expect("写失败");
        let err = TrustStore::load(&path).expect_err("坏文件必须报错");
        assert!(matches!(err, TrustError::Format(_)), "应报格式错误: {err}");
        let _ = std::fs::remove_file(&path);
    }
}
