//! Machine-broker identities must never inherit a broadly readable directory.
//! Create the directory with its DACL atomically; refuse pre-existing insecure
//! data rather than "securing" an identity that may already have been disclosed.
use anyhow::{Context, Result};
use std::{os::windows::fs::MetadataExt, path::Path};
use windows::{
    core::{PCWSTR, PWSTR},
    Win32::{
        Foundation::{LocalFree, ERROR_ALREADY_EXISTS, HLOCAL},
        Security::{
            Authorization::{
                ConvertSecurityDescriptorToStringSecurityDescriptorW,
                ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
            },
            GetFileSecurityW, DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
            PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        },
        Storage::FileSystem::CreateDirectoryW,
    },
};

struct Descriptor(PSECURITY_DESCRIPTOR);
impl Drop for Descriptor {
    fn drop(&mut self) {
        unsafe {
            let _ = LocalFree(Some(HLOCAL(self.0 .0)));
        }
    }
}

fn wide(value: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    value.encode_wide().chain(Some(0)).collect()
}

fn descriptor(path: &Path) -> Result<String> {
    let path = wide(path.as_os_str());
    let mut needed = 0;
    let info = DACL_SECURITY_INFORMATION | OWNER_SECURITY_INFORMATION;
    // SAFETY: a null initial buffer requests its size. The aligned allocation
    // below stays alive until the descriptor has been converted to owned text.
    unsafe {
        let _ = GetFileSecurityW(PCWSTR(path.as_ptr()), info.0, None, 0, &mut needed);
    }
    anyhow::ensure!(needed > 0 && needed <= 1024 * 1024, "无法读取设备数据权限");
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    let sd = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
    unsafe {
        GetFileSecurityW(PCWSTR(path.as_ptr()), info.0, Some(sd), needed, &mut needed).ok()?;
    }
    let mut output = PWSTR::null();
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            info,
            &mut output,
            None,
        )?;
    }
    // The API returns a NUL-terminated, LocalAlloc-owned string.
    let text = unsafe { output.to_string() };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(output.0.cast())));
    }
    Ok(text?)
}

pub(crate) fn same_sid(left: &str, right: &str) -> bool {
    use windows::Win32::Security::{Authorization::ConvertStringSidToSidW, EqualSid, PSID};
    let mut sids = [PSID::default(); 2];
    let mut valid = true;
    for (text, sid) in [left, right].into_iter().zip(sids.iter_mut()) {
        let text = wide(std::ffi::OsStr::new(text));
        // SAFETY: each converted SID is LocalAlloc-owned and freed below.
        if unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), sid) }.is_err() {
            valid = false;
            break;
        }
    }
    let equal = valid && unsafe { EqualSid(sids[0], sids[1]) }.is_ok();
    for sid in sids {
        if !sid.0.is_null() {
            let _ = unsafe { LocalFree(Some(HLOCAL(sid.0))) };
        }
    }
    equal
}

fn private_descriptor(text: &str, owner: &str, root: bool) -> bool {
    let Some((owner_part, acl)) = text.split_once("D:") else {
        return false;
    };
    let allowed = |sid: &str| same_sid(sid, "SY") || same_sid(sid, "BA") || same_sid(sid, owner);
    let Some(owner_sid) = owner_part.strip_prefix("O:") else {
        return false;
    };
    if !allowed(owner_sid) || (root && !acl.starts_with('P')) {
        return false;
    }
    let mut count = 0;
    for ace in acl.split('(').skip(1) {
        let Some(ace) = ace.strip_suffix(')') else {
            return false;
        };
        let fields: Vec<_> = ace.split(';').collect();
        if fields.len() != 6
            || fields[0] != "A"
            || fields[2] != "FA"
            || !fields[3].is_empty()
            || !fields[4].is_empty()
            || !allowed(fields[5])
        {
            return false;
        }
        count += 1;
    }
    count > 0
}

fn verify_tree(path: &Path, owner: &str, root: bool, remaining: &mut usize) -> Result<()> {
    anyhow::ensure!(*remaining > 0, "设备数据目录项目过多");
    *remaining -= 1;
    let metadata = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        metadata.file_attributes() & 0x400 == 0,
        "设备数据目录不能包含重解析点"
    );
    anyhow::ensure!(
        private_descriptor(&descriptor(path)?, owner, root),
        "设备数据权限过宽或所有者不符：{}",
        path.display()
    );
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            verify_tree(&entry?.path(), owner, false, remaining)?;
        }
    }
    Ok(())
}

pub(crate) fn prepare(path: &Path) -> Result<()> {
    anyhow::ensure!(path.is_absolute(), "设备数据目录必须是绝对路径");
    let owner = crate::session::current_user_sid().context("无法确认设备数据所有者")?;
    let extra = if owner == "S-1-5-18" {
        String::new()
    } else {
        format!("(A;OICI;FA;;;{owner})")
    };
    let sddl = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA){extra}");
    let sddl = wide(std::ffi::OsStr::new(&sddl));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )?;
    }
    let sd = Descriptor(sd);
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0 .0,
        bInheritHandle: false.into(),
    };
    let target = wide(path.as_os_str());
    // SAFETY: target and attrs live throughout the synchronous creation call.
    if let Err(error) = unsafe { CreateDirectoryW(PCWSTR(target.as_ptr()), Some(&attrs)) } {
        if error.code() != windows::core::HRESULT::from_win32(ERROR_ALREADY_EXISTS.0) {
            return Err(error.into());
        }
    }
    verify_tree(path, &owner, true, &mut 8192)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn descriptor_rejects_other_users_broad_access_and_missing_protection() {
        let owner = "S-1-5-21-100";
        assert!(private_descriptor(
            "O:S-1-5-21-100D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;S-1-5-21-100)",
            owner,
            true
        ));
        assert!(!private_descriptor("O:BUD:P(A;OICI;FA;;;SY)", owner, true));
        assert!(!private_descriptor("O:SYD:P(A;OICI;FA;;;AU)", owner, true));
        assert!(!private_descriptor("O:SYD:(A;;FA;;;SY)", owner, true));
        assert!(!private_descriptor("O:SYD:PNO_ACCESS_CONTROL", owner, true));
    }
    #[test]
    fn sddl_aliases_match_numeric_sids_without_allowing_other_trustees() {
        assert!(same_sid("SY", "S-1-5-18"));
        assert!(same_sid("BA", "S-1-5-32-544"));
        assert!(!same_sid("AU", "S-1-5-18"));
        assert!(!same_sid("invalid", "invalid"));
        let owner = "S-1-5-18";
        assert!(private_descriptor("O:SYD:P(A;OICI;FA;;;SY)", owner, true));
        assert!(!private_descriptor("O:SYD:P(A;OICI;FA;;;AU)", owner, true));
        assert!(!private_descriptor("O:SYD:P(A;OICI;FA;;;WD)", owner, true));
    }

    #[test]
    fn creation_is_private_children_inherit_and_existing_broad_directory_is_rejected() {
        let parent = std::env::temp_dir().join(format!(
            "hrafnspan-private-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&parent).unwrap();
        let private = parent.join("private");
        prepare(&private).unwrap();
        std::fs::create_dir(private.join("trusted")).unwrap();
        std::fs::write(private.join("trusted/identity.bin"), [1; 32]).unwrap();
        prepare(&private).unwrap();
        let broad = parent.join("broad");
        std::fs::create_dir(&broad).unwrap();
        assert!(
            prepare(&broad).is_err(),
            "pre-existing inherited ACL must be refused, not silently tightened"
        );
        std::fs::remove_dir_all(parent).unwrap();
    }
}
