//! 上次成功的公网 IPv6 + /64 前缀缓存：接口标识通常稳定，可先用「缓存前缀 + 接口标识」生成候选，失败再回退连接码。
//!
//! 边界：只缓存一个地址（前缀换了就覆盖）；link-local（fe80::/10）永不入候选；ULA（fc00::/7）需调用方显式 allow_ula。

use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// 缓存文件格式版本。字段变化时递增，旧文件按「坏文件」处理。
pub const CACHE_VERSION: u8 = 1;
/// 缓存文件固定按 /64 拆前缀；这是家宽/移动网络最常见的委派粒度。
pub const CACHE_PREFIX_LEN: u8 = 8 * 8;
/// 缓存文件名。
pub const CACHE_FILE: &str = "ipv6-cache.json";

/// 一条缓存记录：完整地址、前缀长度、接口名、写入时间。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ipv6CacheEntry {
    pub version: u8,
    pub global: Ipv6Addr,
    pub prefix_len: u8,
    pub interface: String,
    pub updated_unix: u64,
}

impl Ipv6CacheEntry {
    /// 用完整地址造一条记录；前缀长度固定 /64。
    pub fn new(global: Ipv6Addr, interface: impl Into<String>) -> Self {
        Self {
            version: CACHE_VERSION,
            global,
            prefix_len: CACHE_PREFIX_LEN,
            interface: interface.into(),
            updated_unix: now_unix(),
        }
    }

    /// /64 前缀（低 64 位清零）。
    pub fn prefix(&self) -> Ipv6Addr {
        let s = self.global.segments();
        Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0)
    }

    /// 接口标识（低 64 位）。
    pub fn interface_id(&self) -> u64 {
        let s = self.global.segments();
        (u64::from(s[4]) << 48)
            | (u64::from(s[5]) << 32)
            | (u64::from(s[6]) << 16)
            | u64::from(s[7])
    }

    /// 换一个 /64 前缀，保留本机接口标识。
    pub fn with_prefix(&self, prefix: Ipv6Addr) -> Ipv6Addr {
        let p = prefix.segments();
        let i = self.global.segments();
        Ipv6Addr::new(p[0], p[1], p[2], p[3], i[4], i[5], i[6], i[7])
    }

    /// 生成候选地址。
    pub fn candidate(&self, port: u16) -> SocketAddr {
        SocketAddr::V6(SocketAddrV6::new(self.global, port, 0, 0))
    }

    /// 这个地址能不能作为公网直连候选。
    pub fn is_usable(&self, allow_ula: bool) -> bool {
        usable_ipv6(self.global, allow_ula)
    }
}

/// 一个目录里的 IPv6 缓存。
#[derive(Debug, Clone)]
pub struct Ipv6CandidateCache {
    dir: PathBuf,
}

impl Ipv6CandidateCache {
    /// 指定目录（通常是 %LOCALAPPDATA%\Hrafnspan）。
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// 默认数据目录：优先 HRAFNSPAN_DATA_DIR（测试/脚本隔离），否则
    /// %LOCALAPPDATA%\Hrafnspan。两者都没有时返回 None。
    pub fn default_dir() -> Option<PathBuf> {
        if let Some(dir) = std::env::var_os("HRAFNSPAN_DATA_DIR") {
            return Some(PathBuf::from(dir));
        }
        std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("Hrafnspan"))
    }

    /// 用默认目录建缓存；没有默认目录时返回 None。
    pub fn open_default() -> Option<Self> {
        Self::default_dir().map(Self::new)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join(CACHE_FILE)
    }

    /// 读取缓存。文件不存在返回 Ok(None)；坏文件/版本不符返回 Err。
    pub fn load(&self) -> io::Result<Option<Ipv6CacheEntry>> {
        let text = match std::fs::read_to_string(self.path()) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let entry: Ipv6CacheEntry = serde_json::from_str(&text)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if entry.version != CACHE_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPv6 缓存版本不支持: {}", entry.version),
            ));
        }
        if entry.prefix_len != CACHE_PREFIX_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPv6 缓存前缀长度不支持: {}", entry.prefix_len),
            ));
        }
        Ok(Some(entry))
    }

    /// 记住一次成功使用的地址。link-local / 回环 / 组播拒绝写入。
    pub fn remember(&self, global: Ipv6Addr, interface: &str) -> io::Result<()> {
        if !rememberable_ipv6(global) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "只有单播、非 link-local 的 IPv6 地址可以缓存",
            ));
        }
        self.save(&Ipv6CacheEntry::new(global, interface))
    }

    /// 原子写入：先写临时文件，再替换正式文件。Unix 下权限 0600。
    pub fn save(&self, entry: &Ipv6CacheEntry) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let text = serde_json::to_vec_pretty(entry)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let tmp = self.dir.join(format!("{CACHE_FILE}.tmp"));
        write_private(&tmp, &text)?;
        let path = self.path();
        if path.exists() {
            // Windows 的 rename 不覆盖已有文件；先删再改名。中间失败最多丢一次缓存，
            // 不影响连接（调用方会回退连接码）。
            let _ = std::fs::remove_file(&path);
        }
        std::fs::rename(&tmp, path)
    }

    /// 生成候选；坏文件当作没有缓存（记录 debug 日志）。
    ///
    /// 这里故意返回空而不是 Result：启动路径不该因为一个可再生的缓存文件失败。
    pub fn candidates(&self, port: u16, allow_ula: bool) -> Vec<SocketAddr> {
        match self.load() {
            Ok(Some(entry)) if entry.is_usable(allow_ula) => {
                // 接口还在时用「当前 /64 前缀 + 缓存接口标识」重建，能跟上
                // 家宽/移动网络重拨后的前缀变化；接口名对不上再退回完整缓存地址。
                let ip = candidate_ip(&entry, allow_ula);
                if usable_ipv6(ip, allow_ula) {
                    vec![SocketAddr::V6(SocketAddrV6::new(ip, port, 0, 0))]
                } else {
                    Vec::new()
                }
            }
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::debug!(error = %e, path = %self.path().display(), "IPv6 缓存不可用，忽略");
                Vec::new()
            }
        }
    }
}

/// 把缓存候选追加到连接计划（Route::Cached，优先级在连接码之前）。
pub fn push_cached_ipv6(
    plan: &mut crate::rendezvous::Plan,
    cache: &Ipv6CandidateCache,
    port: u16,
    allow_ula: bool,
) -> usize {
    let before = plan.hops().len();
    for addr in cache.candidates(port, allow_ula) {
        plan.push(crate::rendezvous::Route::Cached, addr.to_string());
    }
    plan.hops().len() - before
}

/// 把缓存候选插到连接码候选最前面；返回新增数量。
///
/// 连接码是兜底，但缓存来自上次成功连接，先试它通常更快；指纹校验仍在
/// 连上之后做，所以即使缓存地址过期也不会连错机器。
pub fn prepend_cached_candidates(
    candidates: &mut Vec<String>,
    cache: &Ipv6CandidateCache,
    port: u16,
    allow_ula: bool,
) -> usize {
    let mut front = Vec::new();
    for addr in cache.candidates(port, allow_ula) {
        let text = addr.to_string();
        if !candidates.contains(&text) && !front.contains(&text) {
            front.push(text);
        }
    }
    let added = front.len();
    if added > 0 {
        front.extend(std::mem::take(candidates));
        *candidates = front;
    }
    added
}

/// 连接成功后把公网 IPv6 记进默认缓存。
///
/// 失败只记 debug：缓存是可再生的优化，不该影响已经建立的会话。
pub fn remember_connected(addr: &str) {
    let Ok(sock) = addr.parse::<SocketAddr>() else {
        return;
    };
    let IpAddr::V6(ip) = sock.ip() else {
        return;
    };
    let Some(cache) = Ipv6CandidateCache::open_default() else {
        return;
    };
    let interface = hrafnspan_discovery::local_ipv6_addrs()
        .into_iter()
        .find(|a| a.addr == ip)
        .map(|a| a.interface)
        .unwrap_or_default();
    if let Err(e) = cache.remember(ip, &interface) {
        tracing::debug!(error = %e, addr = %addr, "IPv6 候选缓存写入失败");
    }
}

fn candidate_ip(entry: &Ipv6CacheEntry, allow_ula: bool) -> Ipv6Addr {
    if entry.interface.is_empty() {
        return entry.global;
    }
    for local in hrafnspan_discovery::local_ipv6_addrs() {
        if local.interface == entry.interface {
            let s = local.addr.segments();
            let ip = entry.with_prefix(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0));
            // 同一接口可能同时有全局地址和 ULA，别让 ULA 抢在全局地址前面。
            if usable_ipv6(ip, allow_ula) {
                return ip;
            }
        }
    }
    entry.global
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// fe80::/10：只在单条链路内有意义。
pub fn is_link_local(addr: Ipv6Addr) -> bool {
    let o = addr.octets();
    o[0] == 0xfe && (o[1] & 0xc0) == 0x80
}

/// fc00::/7：唯一本地地址。
pub fn is_ula(addr: Ipv6Addr) -> bool {
    (addr.octets()[0] & 0xfe) == 0xfc
}

fn rememberable_ipv6(addr: Ipv6Addr) -> bool {
    !addr.is_unspecified() && !addr.is_loopback() && !addr.is_multicast() && !is_link_local(addr)
}

fn usable_ipv6(addr: Ipv6Addr, allow_ula: bool) -> bool {
    if !rememberable_ipv6(addr) {
        return false;
    }
    allow_ula || !is_ula(addr)
}

#[cfg(unix)]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    f.write_all(data)
}

#[cfg(not(unix))]
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    std::fs::write(path, data)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-ipv6-cache-{tag}-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn remember_then_load_roundtrip() {
        let dir = temp_dir("roundtrip");
        let cache = Ipv6CandidateCache::new(&dir);
        let addr = Ipv6Addr::from_str("2001:db8:1:2:aaaa:bbbb:cccc:dddd").unwrap();
        cache.remember(addr, "以太网").unwrap();

        let entry = cache.load().unwrap().expect("缓存应存在");
        assert_eq!(entry.global, addr);
        assert_eq!(entry.prefix_len, 64);
        assert_eq!(entry.interface, "以太网");
        assert_eq!(
            entry.prefix(),
            Ipv6Addr::from_str("2001:db8:1:2::").unwrap()
        );
        assert_eq!(
            entry.candidate(9700),
            SocketAddr::from_str("[2001:db8:1:2:aaaa:bbbb:cccc:dddd]:9700").unwrap()
        );
        assert_eq!(cache.candidates(9700, false).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefix_replacement_keeps_interface_id() {
        let entry = Ipv6CacheEntry::new(
            Ipv6Addr::from_str("2001:db8:1:2:aaaa:bbbb:cccc:dddd").unwrap(),
            "wlan0",
        );
        let new_prefix = Ipv6Addr::from_str("2001:db8:9:9::").unwrap();
        assert_eq!(
            entry.with_prefix(new_prefix),
            Ipv6Addr::from_str("2001:db8:9:9:aaaa:bbbb:cccc:dddd").unwrap()
        );
        assert_eq!(entry.interface_id(), 0xaaaa_bbbb_cccc_dddd);
    }

    #[test]
    fn bad_file_is_ignored_for_candidates() {
        let dir = temp_dir("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let cache = Ipv6CandidateCache::new(&dir);
        std::fs::write(cache.path(), b"{not-json").unwrap();
        assert!(cache.load().is_err());
        assert!(cache.candidates(9500, false).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn link_local_is_never_a_candidate_and_ula_is_opt_in() {
        let dir = temp_dir("filter");
        std::fs::create_dir_all(&dir).unwrap();
        let cache = Ipv6CandidateCache::new(&dir);

        let link_local = Ipv6CacheEntry::new(Ipv6Addr::from_str("fe80::1:2:3:4").unwrap(), "eth0");
        std::fs::write(cache.path(), serde_json::to_vec(&link_local).unwrap()).unwrap();
        assert!(cache.candidates(9500, true).is_empty());

        let ula = Ipv6CacheEntry::new(Ipv6Addr::from_str("fd12:3456:789a:1::5").unwrap(), "eth0");
        std::fs::write(cache.path(), serde_json::to_vec(&ula).unwrap()).unwrap();
        assert!(cache.candidates(9500, false).is_empty());
        assert_eq!(cache.candidates(9500, true).len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remember_rejects_link_local() {
        let dir = temp_dir("reject");
        let cache = Ipv6CandidateCache::new(&dir);
        let err = cache
            .remember(Ipv6Addr::from_str("fe80::1").unwrap(), "eth0")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_candidate_is_prepended_into_plan() {
        let dir = temp_dir("plan");
        let cache = Ipv6CandidateCache::new(&dir);
        cache
            .remember(
                Ipv6Addr::from_str("2001:db8:1:2:aaaa:bbbb:cccc:dddd").unwrap(),
                "eth0",
            )
            .unwrap();
        let mut plan = crate::rendezvous::Plan::new();
        plan.push(crate::rendezvous::Route::LinkCode, "OR1-TEST");
        let added = push_cached_ipv6(&mut plan, &cache, 9700, false);
        assert_eq!(added, 1);
        // 优先级在 finish() 时生效：缓存路线要排在连接码之前。
        let plan = plan.finish();
        assert_eq!(plan.hops()[0].route, crate::rendezvous::Route::Cached);
        assert_eq!(
            plan.hops()[0].target,
            "[2001:db8:1:2:aaaa:bbbb:cccc:dddd]:9700"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_candidates_are_prepended_without_duplicates() {
        let dir = temp_dir("prepend");
        let cache = Ipv6CandidateCache::new(&dir);
        cache
            .remember(
                Ipv6Addr::from_str("2001:db8:1:2:aaaa:bbbb:cccc:dddd").unwrap(),
                "eth0",
            )
            .unwrap();
        let mut candidates = vec![
            "[2001:db8:1:2:aaaa:bbbb:cccc:dddd]:9700".to_string(),
            "192.168.1.5:9700".to_string(),
        ];
        let added = prepend_cached_candidates(&mut candidates, &cache, 9700, false);
        assert_eq!(added, 0, "已存在的候选不应重复");
        assert_eq!(candidates.len(), 2);

        let mut candidates = vec!["192.168.1.5:9700".to_string()];
        let added = prepend_cached_candidates(&mut candidates, &cache, 9700, false);
        assert_eq!(added, 1);
        assert_eq!(candidates[0], "[2001:db8:1:2:aaaa:bbbb:cccc:dddd]:9700");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cache_file_is_private_on_unix() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode");
        let cache = Ipv6CandidateCache::new(&dir);
        cache
            .remember(Ipv6Addr::from_str("2001:db8::1").unwrap(), "eth0")
            .unwrap();
        let mode = std::fs::metadata(cache.path())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
