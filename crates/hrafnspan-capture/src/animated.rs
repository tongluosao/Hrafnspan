//! 动画光标探测：把当前 HCURSOR 对应到磁盘上的 .ani，并取出全部帧。
//!
//! GDI 只给第 0 帧（见 [crate::ani]），要播放动画必须自己读 .ani 文件；而 GetCursorInfo 只给一个句柄，
//! 系统里的 .ani 又有一堆，所以比对指纹：拿当前光标第 0 帧的像素与本机光标方案里每个 .ani 的第 0 帧比，命中的就是源文件。
//!
//! 解析结果按 (路径, 修改时间, 长度) 缓存：方案目录里通常有几十个 .ani，全解析一次要几毫秒到几十毫秒，而光标形状切换很频繁。

#![cfg(windows)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use windows::core::PWSTR;
use windows::core::{s, w};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_EXPAND_SZ,
    REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorInfo, CURSORINFO, CURSOR_SHOWING};

use crate::ani::{parse_ani, AniFrame};

/// 单个 .ani 文件的大小上限。
///
/// 真实的动画光标几十 KB；设上限是为了不被损坏文件或恶意路径拖死（读取是一次性的）。
const MAX_ANI_BYTES: u64 = 4 * 1024 * 1024;

// windows crate 没有导出 GetCursorFrameInfo（BOOLEAN 语义的 BOOL，且带 LPTSTR），
// 所以运行时到 user32 里找（GetProcAddress 比手写 import lib 稳：不依赖链接器怎么解释
// raw-dylib，也不会因为 SDK 版本差异链接失败）。它只读光标结构，不分配内存，失败返回 0。
type FnGetCursorFrameInfo =
    unsafe extern "system" fn(isize, *const u16, u32, *mut u32, *mut u32) -> i32;

fn get_cursor_frame_info() -> Option<FnGetCursorFrameInfo> {
    static FN: OnceLock<Option<usize>> = OnceLock::new();
    let addr = FN
        .get_or_init(|| {
            // SAFETY: user32.dll 由系统加载，GetModuleHandleW 只取已有模块句柄（不增加引用计数）。
            let module = unsafe { GetModuleHandleW(w!("user32.dll")) }.ok()?;
            // SAFETY: GetProcAddress 对已有模块按名字查导出符号。
            let f = unsafe { GetProcAddress(module, s!("GetCursorFrameInfo")) }?;
            Some(f as usize)
        })
        .as_ref()
        .copied()?;
    // SAFETY: 该地址来自 user32 的导出表，签名与上面的类型一致（Win32 BOOL 是 32 位）。
    Some(unsafe { std::mem::transmute::<usize, FnGetCursorFrameInfo>(addr) })
}

/// 当前光标是不是动画光标：返回 (帧数, 每帧默认时长 jiffy)。
///
/// jiffy = 1/60 秒。返回 None 表示不是动画光标（或取不到句柄）。
pub fn animation_info() -> Option<(u32, u32)> {
    let hcursor = current_hcursor()?;
    let mut duration: u32 = 0;
    let mut frames: u32 = 0;
    // SAFETY: 句柄来自 GetCursorInfo，调用期间有效；两个 out 参数都是本栈上的 u32。
    let f = get_cursor_frame_info()?;
    // SAFETY: f 是 user32 里的真实导出，参数与本声明一致；两个 out 参数都是本栈上的 u32。
    let ok = unsafe { f(hcursor, std::ptr::null(), 0, &mut duration, &mut frames) };
    if ok == 0 || frames <= 1 {
        return None;
    }
    Some((frames, duration))
}

fn current_hcursor() -> Option<isize> {
    let mut info = CURSORINFO {
        cbSize: std::mem::size_of::<CURSORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: cbSize 按结构体真实大小填写，函数只写该结构体。
    unsafe { GetCursorInfo(&mut info) }.ok()?;
    if info.flags.0 & CURSOR_SHOWING.0 == 0 || info.hCursor.is_invalid() {
        return None;
    }
    Some(info.hCursor.0 as isize)
}

/// 光标位图的内容指纹（只用来比较"是不是同一张图"）。
pub fn shape_fingerprint(shape: &crate::cursor::CursorShapeData) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in [shape.width, shape.height] {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    for b in [shape.hotspot_x as u32, shape.hotspot_y as u32] {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    for byte in &shape.bgra {
        h ^= u64::from(*byte);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

type Cache = Mutex<HashMap<PathBuf, (u64, u64, Vec<AniFrame>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// 解析一个 .ani（带 (mtime, len) 缓存）。
pub fn load_ani_cached(path: &Path) -> Option<Vec<AniFrame>> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_ANI_BYTES {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let len = meta.len();
    if let Ok(guard) = cache().lock() {
        if let Some((m, l, frames)) = guard.get(path) {
            if *m == mtime && *l == len {
                return Some(frames.clone());
            }
        }
    }
    let bytes = std::fs::read(path).ok()?;
    let frames = parse_ani(&bytes).ok()?;
    if let Ok(mut guard) = cache().lock() {
        if guard.len() > 64 {
            guard.clear();
        }
        guard.insert(path.to_path_buf(), (mtime, len, frames.clone()));
    }
    Some(frames)
}

/// 本机光标方案里所有 .ani 的路径。
/// 读 HKCU\Control Panel\Cursors（用户自定义方案）与 HKLM 的默认方案值；只收以 .ani 结尾的字符串值，展开 %SystemRoot% 之类的环境变量。
pub fn scheme_ani_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for root in [
        HKEY_CURRENT_USER,
        // HKEY_LOCAL_MACHINE\SOFTWARE\Microsoft\Windows\CurrentVersion\Control Panel\Cursors
        // 里的默认值有时是 .cur（非动画），照样枚举，后面解析会自己挡掉。
        windows::Win32::System::Registry::HKEY_LOCAL_MACHINE,
    ] {
        let sub = if root == HKEY_CURRENT_USER {
            windows::core::w!("Control Panel\\Cursors")
        } else {
            windows::core::w!(
                "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Control Panel\\Cursors"
            )
        };
        collect_ani_values(root, sub, &mut out, &mut seen);
    }
    out
}

fn collect_ani_values(
    root: HKEY,
    sub: windows::core::PCWSTR,
    out: &mut Vec<PathBuf>,
    seen: &mut std::collections::HashSet<String>,
) {
    let mut key = HKEY::default();
    // SAFETY: sub 是静态宽字符串；key 是栈上的 HKEY，成功后由本函数 RegCloseKey 释放。
    let rc = unsafe { RegOpenKeyExW(root, sub, Some(0), KEY_READ, &mut key) };
    if rc != ERROR_SUCCESS {
        return;
    }
    let mut index = 0u32;
    loop {
        let mut name = [0u16; 128];
        let mut name_len = name.len() as u32;
        let mut data = [0u8; 1024];
        let mut data_len = data.len() as u32;
        let mut ty_raw: u32 = 0;
        // SAFETY: 三个缓冲区都在本栈上且长度按元素个数传入。
        let rc = unsafe {
            RegEnumValueW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut name_len,
                None,
                Some(&mut ty_raw),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
        };
        if rc != ERROR_SUCCESS {
            break;
        }
        index += 1;
        let ty = REG_VALUE_TYPE(ty_raw);
        if ty != REG_SZ && ty != REG_EXPAND_SZ {
            continue;
        }
        let used = data_len as usize;
        let units: Vec<u16> = data[..used.min(data.len())]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .take_while(|u| *u != 0)
            .collect();
        let raw = String::from_utf16_lossy(&units);
        let raw = raw.trim();
        if !raw.to_ascii_lowercase().ends_with(".ani") {
            continue;
        }
        let expanded = expand_env(raw);
        if seen.insert(expanded.clone()) {
            out.push(PathBuf::from(expanded));
        }
    }
    // SAFETY: key 由 RegOpenKeyExW 成功打开。
    unsafe {
        let _ = RegCloseKey(key);
    }
}

/// 只展开 %NAME% 形式的环境变量（够用：系统光标路径只会用到 SystemRoot）。
fn expand_env(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(v) => out.push_str(&v),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
            }
        }
    }
    out.push_str(rest);
    out
}

/// 找出当前光标的动画源文件并取出全部帧。
/// 两个前置条件：GetCursorFrameInfo 说它是动画的（帧数 > 1），且能在光标方案里找到第 0 帧像素完全一致的那个 .ani；任一不满足返回 None。
pub fn current_animated_frames() -> Option<Vec<AniFrame>> {
    let (frames, _) = animation_info()?;
    let current = crate::cursor::current_cursor_shape()?;
    let loaded = match_scheme_animation(&current, &scheme_ani_paths())?;
    // 帧数与 GetCursorFrameInfo 不一致时以文件为准，但记一条日志便于排障。
    if loaded.len() as u32 != frames {
        tracing::debug!(
            file_frames = loaded.len(),
            gdi_frames = frames,
            "动画光标帧数与 GDI 报告不一致，按文件播放"
        );
    }
    Some(loaded)
}

/// 在候选 .ani 里找第 0 帧与 current 像素一致的那个，并把它的全部帧交出来。
pub fn match_scheme_animation(
    current: &crate::cursor::CursorShapeData,
    paths: &[PathBuf],
) -> Option<Vec<AniFrame>> {
    let want = shape_fingerprint(current);
    for path in paths {
        let Some(loaded) = load_ani_cached(path) else {
            continue;
        };
        if loaded.len() < 2 {
            continue;
        }
        if shape_fingerprint(&loaded[0].shape) != want {
            continue;
        }
        tracing::debug!(path = %path.display(), frames = loaded.len(), "命中动画光标源文件");
        return Some(loaded);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_environment_variables() {
        let raw = "%SystemRoot%\\Cursors\\aero_busy.ani";
        let out = expand_env(raw);
        assert!(!out.contains('%'), "应当展开环境变量: {out}");
        assert!(out.to_ascii_lowercase().ends_with("aero_busy.ani"));
    }

    #[test]
    fn fingerprint_changes_with_pixels() {
        let mut a = crate::cursor::CursorShapeData {
            width: 1,
            height: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra: vec![1, 2, 3, 255],
        };
        let h1 = shape_fingerprint(&a);
        a.bgra[0] = 9;
        assert_ne!(h1, shape_fingerprint(&a));
    }

    /// 真机诊断：解析系统目录里所有 .ani，打印帧数与尺寸。
    ///
    /// 依赖本机是否装了这些光标，所以默认不跑（--ignored --nocapture）。
    #[test]
    #[ignore]
    fn probe_system_ani_files() {
        let dir =
            PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()))
                .join("Cursors");
        let mut total = 0;
        let mut anim = 0;
        let mut entries: Vec<_> = std::fs::read_dir(&dir)
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect())
            .unwrap_or_else(|_| Vec::new());
        entries.sort();
        for path in entries {
            if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("ani"))
                != Some(true)
            {
                continue;
            }
            total += 1;
            match load_ani_cached(&path) {
                Some(frames) => {
                    anim += 1;
                    println!(
                        "{}: frames={} first={}x{} durations={:?}",
                        path.file_name().unwrap_or_default().to_string_lossy(),
                        frames.len(),
                        frames[0].shape.width,
                        frames[0].shape.height,
                        frames
                            .iter()
                            .map(|f| f.duration_ms)
                            .take(6)
                            .collect::<Vec<_>>()
                    );
                }
                None => println!(
                    "{}: 解析失败",
                    path.file_name().unwrap_or_default().to_string_lossy()
                ),
            }
        }
        println!("合计 {anim}/{total} 个 .ani 解析成功");
        assert!(total > 0, "系统目录里没有 .ani，无法验证");
    }

    /// 真机诊断：拿 aero_busy.ani 的第 0 帧当「当前光标」，验证方案枚举 + 匹配链路。
    /// 这台机器的注册表里确实有指向 aero_busy.ani 的值，能验证从注册表到解析再到比对指纹的整条路径（GetCursorFrameInfo 那一步需要光标真的在转）。
    #[test]
    #[ignore]
    fn matches_busy_cursor_from_scheme() {
        let dir =
            PathBuf::from(std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into()))
                .join("Cursors");
        let busy = dir.join("aero_busy.ani");
        let frames = load_ani_cached(&busy).expect("应当能解析 aero_busy.ani");
        let paths = scheme_ani_paths();
        println!("方案里的 .ani: {paths:?}");
        let hit = match_scheme_animation(&frames[0].shape, &paths).expect("应当命中 aero_busy");
        assert_eq!(hit.len(), frames.len());
        assert_eq!(hit[0].shape.bgra, frames[0].shape.bgra);
        // 换一张不相干的图必须匹配不上（否则任意光标都会被当成动画）。
        let mut other = frames[0].shape.clone();
        other.bgra[0] = other.bgra[0].wrapping_add(1);
        assert!(match_scheme_animation(&other, &paths).is_none());
    }

    /// 真机诊断：打印当前光标是否动画、命中哪个文件。
    #[test]
    #[ignore]
    fn probe_current_cursor_animation() {
        println!("animation_info: {:?}", animation_info());
        println!("scheme ani files: {:?}", scheme_ani_paths().len());
        match current_animated_frames() {
            Some(frames) => println!("当前光标命中动画：{} 帧", frames.len()),
            None => println!("当前光标不是动画（或未命中方案里的 .ani）"),
        }
    }
}
