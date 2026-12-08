//! 安装级稳定标识（install id）：必须跨会话稳定，否则中继无法把同一设备的两条连接配到一起。
//! 位置：Windows `%APPDATA%\<app>\install-id`（缺失时退回 LOCALAPPDATA）；其他平台 `$XDG_CONFIG_HOME/<app>/install-id`，再退回 `$HOME/.config`；移动端由调用方传 App 私有目录路径。
//! 写入用「临时文件 + rename」：进程中途被杀只留下空文件，下次按非法内容重新生成，不会把空串当成本标识。

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

/// id 长度（十六进制字符数）。16 位足够避免同机/同安装的偶然相同，又不至于撑长日志。
const ID_HEX_LEN: usize = 16;

/// 进程内缓存：同一路径在进程生命周期内恒定；写盘失败（只读目录、被安全软件锁住）时也要保证这一点。
fn cache() -> &'static Mutex<HashMap<PathBuf, String>> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 平台默认的应用数据目录；安装标识取 APPDATA（跟随用户漫游，换机/重装后仍是同一安装），日志、审计与安装包用 LOCALAPPDATA。
pub fn app_data_dir(app: &str) -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))
        .or_else(|| {
            std::env::var_os("HOME").map(|home| {
                let mut path = PathBuf::from(home);
                path.push(".config");
                path.into_os_string()
            })
        })
        .or_else(|| std::env::var_os("LOCALAPPDATA"));
    base.map(|base| PathBuf::from(base).join(app))
}

/// 读或创建默认位置的安装标识；拿不到可写目录时返回 None（调用方退回进程级稳定值）。
pub fn load_or_create_install_id(app: &str) -> Option<String> {
    let path = app_data_dir(app)?.join("install-id");
    load_or_create_install_id_at(&path)
}

/// 读或创建指定路径的标识，返回值一定非空：文件缺失或损坏就生成并尽力写回，写回失败仍返回内存值并在本进程内缓存。
pub fn load_or_create_install_id_at(path: &Path) -> Option<String> {
    let mut guard = cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(id) = guard.get(path) {
        return Some(id.clone());
    }
    let id = match read_install_id(path) {
        Some(id) => id,
        None => {
            let id = generate_id();
            if let Err(e) = write_atomically(path, &id) {
                tracing::warn!(
                    path = %path.display(),
                    error = %e,
                    "安装标识写盘失败，本进程内仍沿用这个值"
                );
            }
            id
        }
    };
    guard.insert(path.to_path_buf(), id.clone());
    Some(id)
}

/// 读一个已存在的标识；不存在、读失败或格式非法都返回 None。
fn read_install_id(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    if is_valid_id(text) {
        Some(text.to_string())
    } else {
        tracing::warn!(
            path = %path.display(),
            len = text.len(),
            "安装标识内容非法，重新生成"
        );
        None
    }
}

/// 合法标识：16 位小写十六进制。
fn is_valid_id(text: &str) -> bool {
    text.len() == ID_HEX_LEN
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 临时文件 + rename：不留半个文件。
fn write_atomically(path: &Path, id: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    {
        let mut file = std::fs::File::create(&tmp)?;
        file.write_all(id.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// 生成 16 位十六进制标识：非密码学随机（值不是秘密），但种子来自系统随机源并掺入时间与进程信息，避免不同安装撞车。
fn generate_id() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    hasher.write_u128(now.as_nanos());
    hasher.write_u32(std::process::id());
    hasher.write(hostname().as_bytes());
    format!("{:016x}", hasher.finish())
}

/// 本机主机名（Windows 读 COMPUTERNAME，其他平台读 HOSTNAME）；拿不到时返回 "unknown-host"，只用于 generate_id() 的哈希输入，显示请用 [`hostname_or`]。
pub fn hostname() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "unknown-host".to_string())
}

/// 显示用的本机名：读不到主机名或只读到占位值时返回 `fallback`（握手的 `HelloAck.device_name` 走这条路）。
pub fn hostname_or(fallback: &str) -> String {
    let host = hostname();
    let host = host.trim();
    if host.is_empty() || host == "unknown-host" {
        fallback.to_string()
    } else {
        host.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hrafnspan-install-{}-{}", std::process::id(), name));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir.join("install-id")
    }

    #[test]
    fn id_is_stable_across_calls_and_survives_reread() {
        let path = temp_path("stable");
        let first = load_or_create_install_id_at(&path).expect("必须拿到标识");
        assert!(is_valid_id(&first), "标识必须是 16 位十六进制: {first}");
        // 第二次调用（缓存命中）与清掉缓存后重新读盘，都必须一模一样。
        assert_eq!(load_or_create_install_id_at(&path).unwrap(), first);
        cache().lock().unwrap().remove(&path);
        assert_eq!(load_or_create_install_id_at(&path).unwrap(), first);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn corrupt_file_is_regenerated_and_then_stable() {
        let path = temp_path("corrupt");
        std::fs::write(&path, b"not-an-id").expect("写入非法内容");
        let first = load_or_create_install_id_at(&path).expect("必须重新生成");
        assert!(is_valid_id(&first), "重新生成的标识要合法: {first}");
        assert_ne!(first, "not-an-id");
        cache().lock().unwrap().remove(&path);
        assert_eq!(
            load_or_create_install_id_at(&path).unwrap(),
            first,
            "重生成的值必须落盘，下次读到的还是它"
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unwritable_location_still_yields_one_stable_value_per_process() {
        // 父路径是个普通文件 → create_dir_all 必然失败。这时仍要求「同一进程内一致」。
        let root = temp_path("unwritable");
        let blocker = root.parent().unwrap().join("blocker");
        std::fs::write(&blocker, b"x").expect("占位文件");
        let path = blocker.join("install-id");
        let first = load_or_create_install_id_at(&path).expect("写失败也要给值");
        assert_eq!(load_or_create_install_id_at(&path).unwrap(), first);
        let _ = std::fs::remove_dir_all(root.parent().unwrap());
    }

    #[test]
    fn app_data_dir_follows_app_name() {
        let Some(dir) = app_data_dir("Hrafnspan") else {
            return;
        };
        assert!(dir.ends_with("Hrafnspan"), "目录要以应用名结尾: {dir:?}");
    }
}
