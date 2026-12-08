//! Session preferences are keyed by the authenticated machine identity. They
//! never grant access: the broker still rechecks SID and logon time on each pick.
use hrafnspan_client::ClientConfig;
use hrafnspan_proto::WindowsSessionTarget;
use std::{collections::BTreeMap, path::PathBuf};
const MAX_BYTES: u64 = 128 * 1024;
const MAX_DEVICES: usize = 128;

fn path(config: &ClientConfig) -> Option<PathBuf> {
    Some(
        config
            .identity_path
            .as_ref()?
            .parent()?
            .join("windows-sessions.json"),
    )
}
fn key(id: &[u8]) -> Option<String> {
    if id.len() != 16 {
        return None;
    }
    Some(id.iter().map(|byte| format!("{byte:02x}")).collect())
}
fn read(config: &ClientConfig) -> Option<BTreeMap<String, WindowsSessionTarget>> {
    let path = path(config)?;
    if std::fs::metadata(&path).ok()?.len() > MAX_BYTES {
        return None;
    }
    let entries: BTreeMap<String, WindowsSessionTarget> =
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (entries.len() <= MAX_DEVICES
        && entries.iter().all(|(key, target)| {
            key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit()) && target.valid()
        }))
    .then_some(entries)
}
pub(super) fn load(config: &ClientConfig, id: &[u8]) -> Option<WindowsSessionTarget> {
    read(config)?.get(&key(id)?).cloned()
}
pub(super) fn save(
    config: &ClientConfig,
    id: &[u8],
    target: &WindowsSessionTarget,
) -> std::io::Result<()> {
    let Some(path) = path(config) else {
        return Ok(());
    };
    let Some(key) = key(id).filter(|_| target.valid()) else {
        return Ok(());
    };
    let mut entries = read(config).unwrap_or_default();
    if entries.len() >= MAX_DEVICES && !entries.contains_key(&key) {
        entries.pop_first();
    }
    entries.insert(key, target.clone());
    let data = serde_json::to_vec(&entries).map_err(std::io::Error::other)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(std::io::Error::other("会话偏好超出大小上限"));
    }
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, data)?;
    std::fs::rename(temporary, path)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preferences_preserve_full_logon_identity_and_do_not_cross_devices() {
        let root = std::env::temp_dir().join(format!(
            "hrafnspan-session-pref-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&root).unwrap();
        let cfg = ClientConfig {
            identity_path: Some(root.join("identity.bin")),
            ..Default::default()
        };
        let first = WindowsSessionTarget {
            id: 1,
            owner: "S-1-5-21-100".into(),
            logon_time: 134409988123456789,
        };
        save(&cfg, &[1; 16], &first).unwrap();
        assert_eq!(load(&cfg, &[1; 16]), Some(first.clone()));
        assert_eq!(load(&cfg, &[2; 16]), None);
        let later = WindowsSessionTarget {
            logon_time: first.logon_time + 1,
            ..first.clone()
        };
        save(&cfg, &[2; 16], &later).unwrap();
        save(&cfg, &[1; 16], &later).unwrap();
        assert_eq!(load(&cfg, &[1; 16]), Some(later.clone()));
        assert_eq!(load(&cfg, &[2; 16]), Some(later));
        std::fs::write(path(&cfg).unwrap(), vec![b' '; MAX_BYTES as usize + 1]).unwrap();
        assert_eq!(load(&cfg, &[1; 16]), None);
        std::fs::write(path(&cfg).unwrap(), b"{broken").unwrap();
        assert_eq!(load(&cfg, &[1; 16]), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
