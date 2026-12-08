//! 随包驱动载荷的钉版（pin）与完整性校验。
//!
//! third_party/vdd 下放的是已签名的二进制，安装前逐文件比对 SHA-256（值来自源码树里的 SHA256SUMS，与上游 release zip 的哈希交叉验证过），
//! 任何不一致都拒绝安装——载荷目录被半截替换、被同步工具写坏、或打包脚本漏拷时，故障停在「拒绝安装」而不是把签名不匹配的驱动塞进内核。
//!
//! 版本钉法是「目录名 + 哈希」双重固定：目录名让升级可见，哈希让升级必须显式改代码。

use std::path::{Path, PathBuf};

use crate::sha256;

/// 上游 release tag。载荷目录名与这里的版本必须一致。
pub const PIN_VERSION: &str = "26.12.3";

/// 上游 release zip 的 SHA-256（只用于文档溯源；校验以逐文件哈希为准）。
pub const PIN_ZIP_SHA256: &str = "9238068c6288e05445381e7bfb111d71e1a554d44f5f9293d5156d181c83c066";

/// 随包文件的期望哈希（与 third_party/vdd/SHA256SUMS 完全一致）。
pub const PAYLOAD_FILES: [(&str, &str); 4] = [
    (
        "MttVDD.cat",
        "ee3501e3120210e16cf198b57cac55b23f4ad41a58f597199d99c47d6a5f5ac8",
    ),
    (
        "MttVDD.dll",
        "b0e39e6ea01171f1dca7b047d09100400f40883ce6a4fe1b37eb80ac095d7828",
    ),
    (
        "MttVDD.inf",
        "2cb2bbf71a3174bc37e5e12be245eb8b767b6b3aac0ab2b36da55ccc61f943b9",
    ),
    (
        "vdd_settings.xml",
        "f2d9d56cb62ab7f406b47b0c351aebe8b22486e7567953d591f69d439e03a535",
    ),
];

/// 载荷目录里的文件名（固定顺序）。
pub fn file_names() -> [&'static str; 4] {
    [
        PAYLOAD_FILES[0].0,
        PAYLOAD_FILES[1].0,
        PAYLOAD_FILES[2].0,
        PAYLOAD_FILES[3].0,
    ]
}

/// 把 SHA256SUMS 文本解析成 (文件名, 小写哈希) 列表。
/// 接受 coreutils 的两种格式（`<hash>  <name>` 与 `<hash> *<name>`）；空行与 # 开头的注释行跳过。
/// 解析失败的行走错误路径，不静默忽略——静默忽略等于「校验清单缺了几行也照装」。
pub fn parse_sums(text: &str) -> Result<Vec<(String, String)>, String> {
    let mut out = Vec::new();
    for (index, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.splitn(2, char::is_whitespace);
        let hash = parts.next().unwrap_or("").trim().to_ascii_lowercase();
        let name = parts
            .next()
            .unwrap_or("")
            .trim_start_matches('*')
            .trim()
            .to_string();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "SHA256SUMS 第 {} 行不是合法的哈希：{raw}",
                index + 1
            ));
        }
        if name.is_empty() || name.contains("..") || name.contains(['/', '\\']) {
            return Err(format!(
                "SHA256SUMS 第 {} 行文件名不合法（只允许同目录文件名）：{raw}",
                index + 1
            ));
        }
        out.push((name, hash));
    }
    if out.is_empty() {
        return Err("SHA256SUMS 里没有任何条目".to_string());
    }
    Ok(out)
}

/// 一次校验的结论。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadReport {
    /// 校验通过的源码树/安装目录。
    pub dir: PathBuf,
    /// 通过校验的文件名（与 PAYLOAD_FILES 同序）。
    pub files: Vec<String>,
}

/// 校验一个载荷目录：清单可解析、四个文件都在、逐文件哈希一致。
/// 不接受「清单少一个文件」：少条目意味着打包脚本漏了东西，漏拷的后果会在 SetupAPI 里报错，很难查。
pub fn verify_dir(dir: &Path) -> Result<PayloadReport, crate::VddError> {
    let sums_path = dir.join("SHA256SUMS");
    let sums_text = std::fs::read_to_string(&sums_path).map_err(|error| {
        crate::VddError::Integrity(format!("读不到 {}：{error}", sums_path.display()))
    })?;
    let sums = parse_sums(&sums_text).map_err(|error| {
        crate::VddError::Integrity(format!("{} 格式错误：{error}", sums_path.display()))
    })?;

    let mut files = Vec::with_capacity(PAYLOAD_FILES.len());
    for (name, expected) in PAYLOAD_FILES {
        let listed = sums
            .iter()
            .find(|(listed, _)| listed.eq_ignore_ascii_case(name))
            .map(|(_, hash)| hash.clone())
            .ok_or_else(|| {
                crate::VddError::Integrity(format!(
                    "{} 里没有 {name} 的条目（打包漏拷？）",
                    sums_path.display()
                ))
            })?;
        if listed != *expected {
            return Err(crate::VddError::Integrity(format!(
                "SHA256SUMS 里 {name} 的哈希与代码内置值不一致：清单={listed} 内置={expected}（升级驱动时必须同时改两处）"
            )));
        }
        let path = dir.join(name);
        let actual = sha256::file_hex(&path).map_err(|error| {
            crate::VddError::Integrity(format!("读不到载荷文件 {}：{error}", path.display()))
        })?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(crate::VddError::Integrity(format!(
                "{} 哈希不匹配：实际={actual} 期望={expected}（文件被改动或损坏，拒绝安装）",
                path.display()
            )));
        }
        files.push(name.to_string());
    }
    Ok(PayloadReport {
        dir: dir.to_path_buf(),
        files,
    })
}

/// 载荷来源目录的候选顺序：HRAFNSPAN_VDD_PAYLOAD（测试与排障用）→ 可执行文件旁边的 third_party\vdd（安装后的真实布局）
/// → 源码树里的 third_party/vdd（开发期直接 cargo run 时）→ 编译期绝对路径（只在源码树里跑得通，作为最后的开发兜底）。
/// 返回第一个存在的目录；都不存在返回 None，由调用方给出「载荷缺失」的明确错误。
pub fn locate_bundled() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("HRAFNSPAN_VDD_PAYLOAD") {
        let dir = PathBuf::from(dir);
        if dir.is_dir() {
            return Some(dir);
        }
    }
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(parent) = exe.parent() {
            candidates.push(parent.join("third_party").join("vdd"));
        }
    }
    candidates.push(
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../third_party/vdd")
            .to_path_buf(),
    );
    // 统一成规范路径：开发期兜底路径里带 "../.."，原样打印在 --vdd status 里像故障。
    candidates
        .into_iter()
        .find(|dir| dir.is_dir())
        .map(|dir| dir.canonicalize().unwrap_or(dir))
}

/// 载荷在系统里的落地目录：%ProgramData%\Hrafnspan\third_party\vdd\<版本>。
/// 放 ProgramData 而不是安装目录：驱动安装、证书导入都是机器范围的动作，卸载用户级安装时不会误删还在被内核引用的 INF/DLL。
pub fn install_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("HRAFNSPAN_VDD_INSTALL_DIR") {
        return PathBuf::from(dir);
    }
    let program_data = std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
    program_data
        .join("Hrafnspan")
        .join("third_party")
        .join("vdd")
        .join(PIN_VERSION)
}

/// 如果机器上已经落地过载荷，返回它的版本（用于 probe 报告驱动版本）。
pub fn installed_version() -> Option<&'static str> {
    if install_dir().join("MttVDD.inf").is_file() {
        Some(PIN_VERSION)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_payload_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../third_party/vdd")
            .to_path_buf()
    }

    #[test]
    fn parses_coreutils_sum_formats() {
        let text = "# 注释\n\
            AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA  a.bin\n\
            bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb *b.bin\n\
            \n";
        let sums = parse_sums(text).unwrap();
        assert_eq!(sums.len(), 2);
        assert_eq!(sums[0].0, "a.bin");
        assert_eq!(sums[1].0, "b.bin");
        assert_eq!(sums[1].1, "b".repeat(64));
    }

    #[test]
    fn rejects_bad_sum_lines() {
        // 短哈希、非十六进制、路径穿越、空清单都必须报错：
        // 这些行如果被静默跳过，就等于把「校验清单坏了」当成「校验通过」。
        assert!(parse_sums("abc  a.bin\n").is_err());
        assert!(parse_sums(&format!("{}  ../evil.bin\n", "a".repeat(64))).is_err());
        assert!(parse_sums(&format!("{}  C:\\x.bin\n", "a".repeat(64))).is_err());
        assert!(parse_sums(&format!("{}  \n", "a".repeat(64))).is_err());
        assert!(parse_sums("").is_err());
        assert!(parse_sums(&format!("{}  a.bin\n", "z".repeat(64))).is_err());
    }

    #[test]
    fn real_bundled_payload_verifies() {
        // 这条测试的意义：源码树里的 SHA256SUMS 与四个二进制必须现在就是一致的。
        // 任何一次「顺手改改 inf」「换了个 dll」都会在这里失败。
        let report = verify_dir(&repo_payload_dir()).expect("随包载荷校验失败");
        assert_eq!(report.files, file_names().to_vec());
    }

    #[test]
    fn tampered_payload_is_rejected() {
        // 复制一份真载荷、改一个字节，校验必须失败且错误里带文件名。
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("or-vdd-tamper-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let source = repo_payload_dir();
        for name in file_names() {
            std::fs::copy(source.join(name), dir.join(name)).unwrap();
        }
        std::fs::copy(source.join("SHA256SUMS"), dir.join("SHA256SUMS")).unwrap();
        let mut bytes = std::fs::read(dir.join("MttVDD.inf")).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        std::fs::write(dir.join("MttVDD.inf"), &bytes).unwrap();

        let error = verify_dir(&dir).expect_err("被改动的载荷居然通过了校验");
        let text = error.to_string();
        assert!(text.contains("MttVDD.inf"), "{text}");
        assert!(text.contains("哈希不匹配"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_is_rejected() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("or-vdd-missing-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let source = repo_payload_dir();
        std::fs::copy(source.join("SHA256SUMS"), dir.join("SHA256SUMS")).unwrap();
        let error = verify_dir(&dir).expect_err("文件缺失居然通过了校验");
        assert!(error.to_string().contains("MttVDD.cat"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sums_entry_must_match_builtin_pin() {
        // 清单自己内部自洽但和代码内置 pin 不一致时也要拒绝：
        // 这防的是「有人改了 SHA256SUMS 和文件，却没改代码里的 pin」。
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("or-vdd-pin-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let source = repo_payload_dir();
        for name in file_names() {
            std::fs::copy(source.join(name), dir.join(name)).unwrap();
        }
        let text = std::fs::read_to_string(source.join("SHA256SUMS"))
            .unwrap()
            .replace(PAYLOAD_FILES[2].1, &"0".repeat(64));
        std::fs::write(dir.join("SHA256SUMS"), text).unwrap();
        let error = verify_dir(&dir).expect_err("清单与内置 pin 不一致居然通过了");
        assert!(error.to_string().contains("内置"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
