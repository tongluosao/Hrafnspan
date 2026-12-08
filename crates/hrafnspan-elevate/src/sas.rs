//! Ctrl+Alt+Del（SAS）：安全桌面上把用户带到登录/锁定界面的唯一动作。
//! SendSAS(FALSE) 返回 void，只能按策略判断：SoftwareSASGeneration（HKLM\\...\\Policies\\System）0=都不行、1=服务、2=应用、3=两者。
//! 需要时临时改策略并用 Drop 守卫恢复，进程半路崩溃也不会把机器留在可发 SAS 的状态。

use anyhow::{anyhow, Result};
use windows::core::{s, HSTRING, PCWSTR};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SAM_FLAGS,
};

/// 系统自带的 SAS 生成 DLL。
pub const SAS_DLL: &str = "sas.dll";
/// 策略键（HKLM 下）。
pub const POLICY_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
/// 策略值名。
pub const POLICY_VALUE: &str = "SoftwareSASGeneration";

/// 发送 Ctrl+Alt+Del。
pub fn send() -> Result<()> {
    // 读不到策略（键不存在）时按「需要抬升」处理：默认值多数机器上是 0。
    // 助手令牌来自 winlogon、不是 SCM 服务进程，只设 Services 位（1）时 SendSAS 返回成功却没有动作，必须同时允许 Applications 位（2）。
    let policy = policy_value().unwrap_or(None);
    if !needs_raise(policy) {
        return send_via_dll();
    }
    eprintln!(
        "[elevate] SoftwareSASGeneration={policy:?}（助手不是 SCM 服务，需要 Applications 位），临时抬到 3 后恢复"
    );
    let guard = SasPolicyGuard::raise()?;
    let called = send_via_dll();
    let restored = guard.restore_now();
    match (called, restored) {
        (Ok(()), Ok(())) => Ok(()),
        // 调用失败优先报调用失败；恢复失败也要报，因为那会让策略停在脏状态。
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(e),
    }
}

/// 只调 sas.dll，不碰策略（单测与排障用）。
pub fn send_via_dll() -> Result<()> {
    // SAFETY: 只加载系统 DLL、取导出地址；SendSAS 的真实签名是 void SendSAS(BOOL)。
    unsafe {
        let module = LoadLibraryW(&HSTRING::from(SAS_DLL))
            .map_err(|e| anyhow!("LoadLibraryW({SAS_DLL}) 失败：{e}"))?;
        let proc = GetProcAddress(module, s!("SendSAS"))
            .ok_or_else(|| anyhow!("{SAS_DLL} 里没有 SendSAS 导出"))?;
        // 函数指针签名从 void() 转成 void(i32)：GetProcAddress 只给一个地址，
        // 参数由调用方按目标函数声明传，这是 Win32 动态加载的既定用法。
        let send_sas: unsafe extern "system" fn(i32) = std::mem::transmute(proc);
        // FALSE = 由应用程序（而不是"用户按了键"）发起。
        send_sas(0);
    }
    Ok(())
}

/// 读当前策略值；键或值不存在返回 Ok(None)。
pub fn policy_value() -> Result<Option<u32>> {
    let key = match open_key(KEY_QUERY_VALUE) {
        Ok(key) => key,
        // 键不存在 = 从没配过，等价于"默认值"。
        Err(OpenError::Missing) => return Ok(None),
        Err(OpenError::Win32(code)) => {
            return Err(anyhow!(
                "RegOpenKeyExW(HKLM\\{POLICY_KEY}) 失败：{}",
                code.0
            ))
        }
    };
    let value = read_value(key);
    // SAFETY: key 由 RegOpenKeyExW 打开，用完关。
    unsafe {
        let _ = RegCloseKey(key);
    }
    value
}

/// 策略值是否不允许当前助手发 SAS：1=服务、2=应用、3=两者；助手令牌来自 winlogon，只给 1 时 SendSAS 静默无效，所以只要不是 3 就抬到 3。
fn needs_raise(policy: Option<u32>) -> bool {
    !matches!(policy, Some(v) if v & 3 == 3)
}

/// 恢复动作：原来有值就写回，原来没有就删掉（不能凭空造一个 0 出来，
/// 那会把"从没配过"变成"显式禁用"，语义变了）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Restore {
    Delete,
    Set(u32),
}

fn restore_action(original: Option<u32>) -> Restore {
    match original {
        Some(v) => Restore::Set(v),
        None => Restore::Delete,
    }
}

enum OpenError {
    Missing,
    Win32(WIN32_ERROR),
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn open_key(access: REG_SAM_FLAGS) -> std::result::Result<HKEY, OpenError> {
    let sub = wide(POLICY_KEY);
    let mut key = HKEY::default();
    // SAFETY: 出参是本函数栈上变量；子键名以 NUL 结尾。
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub.as_ptr()),
            None,
            access,
            &mut key,
        )
    };
    if rc == ERROR_SUCCESS {
        Ok(key)
    } else if rc == ERROR_FILE_NOT_FOUND {
        Err(OpenError::Missing)
    } else {
        Err(OpenError::Win32(rc))
    }
}

fn read_value(key: HKEY) -> Result<Option<u32>> {
    let name = wide(POLICY_VALUE);
    let mut kind = REG_DWORD;
    let mut data = [0u8; 4];
    let mut len = data.len() as u32;
    // SAFETY: data/len/kind 都是本函数栈上的可写变量。
    let rc = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut kind),
            Some(data.as_mut_ptr()),
            Some(&mut len),
        )
    };
    if rc == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if rc != ERROR_SUCCESS {
        return Err(anyhow!("RegQueryValueExW({POLICY_VALUE}) 失败：{}", rc.0));
    }
    if kind != REG_DWORD || len != 4 {
        // 值类型被改成字符串之类的情况：不猜，报出来让人看。
        return Err(anyhow!(
            "{POLICY_VALUE} 不是 REG_DWORD：type={:?} len={len}",
            kind
        ));
    }
    Ok(Some(u32::from_le_bytes(data)))
}

fn write_value(key: HKEY, value: u32) -> Result<()> {
    let name = wide(POLICY_VALUE);
    let bytes = value.to_le_bytes();
    // SAFETY: bytes 是栈上数组，长度 4 = REG_DWORD。
    let rc = unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_DWORD, Some(&bytes)) };
    if rc != ERROR_SUCCESS {
        return Err(anyhow!(
            "RegSetValueExW({POLICY_VALUE}={value}) 失败：{}（需要管理员或 SYSTEM）",
            rc.0
        ));
    }
    Ok(())
}

fn delete_value(key: HKEY) -> Result<()> {
    let name = wide(POLICY_VALUE);
    // SAFETY: 键已打开、值名以 NUL 结尾。
    let rc = unsafe { RegDeleteValueW(key, PCWSTR(name.as_ptr())) };
    // 已经不在了也算恢复成功：目标是"没有这个值"。
    if rc != ERROR_SUCCESS && rc != ERROR_FILE_NOT_FOUND {
        return Err(anyhow!("RegDeleteValueW({POLICY_VALUE}) 失败：{}", rc.0));
    }
    Ok(())
}

/// 临时把策略抬到 1，Drop 时（或显式 restore_now 时）恢复原值。
struct SasPolicyGuard {
    key: HKEY,
    original: Option<u32>,
    active: bool,
}

impl SasPolicyGuard {
    fn raise() -> Result<Self> {
        let key = match open_key(KEY_QUERY_VALUE | KEY_SET_VALUE) {
            Ok(key) => key,
            Err(OpenError::Missing) => {
                return Err(anyhow!(
                    "HKLM\\{POLICY_KEY} 不存在，无法临时打开 SAS 策略（需要管理员或 SYSTEM 先建键）"
                ))
            }
            Err(OpenError::Win32(code)) => {
                return Err(anyhow!(
                "RegOpenKeyExW(HKLM\\{POLICY_KEY}, KEY_SET_VALUE) 失败：{}（需要管理员或 SYSTEM）",
                code.0
            ))
            }
        };
        let original = match read_value(key) {
            Ok(v) => v,
            Err(e) => {
                // SAFETY: key 已打开。
                unsafe {
                    let _ = RegCloseKey(key);
                }
                return Err(e);
            }
        };
        if let Err(e) = write_value(key, 3) {
            // SAFETY: key 已打开。
            unsafe {
                let _ = RegCloseKey(key);
            }
            return Err(e);
        }
        Ok(Self {
            key,
            original,
            active: true,
        })
    }

    fn restore_now(mut self) -> Result<()> {
        let result = self.restore_inner();
        self.active = false;
        result
    }

    fn restore_inner(&mut self) -> Result<()> {
        match restore_action(self.original) {
            Restore::Set(v) => write_value(self.key, v),
            Restore::Delete => delete_value(self.key),
        }
    }
}

impl Drop for SasPolicyGuard {
    fn drop(&mut self) {
        if self.active {
            if let Err(e) = self.restore_inner() {
                // Drop 里不能 panic：把失败写日志，让排障时能看到策略可能没恢复。
                eprintln!("[elevate] 恢复 SoftwareSASGeneration 失败：{e:#}");
            }
        }
        // SAFETY: key 由 SasPolicyGuard 独占，只关一次。
        unsafe {
            let _ = RegCloseKey(self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_bit_decides_whether_to_raise() {
        // 只有 3（服务+应用）才不抬升；助手不是 SCM 服务，单服务位无效。
        assert!(needs_raise(None));
        assert!(needs_raise(Some(0)));
        assert!(needs_raise(Some(1)));
        assert!(needs_raise(Some(2)));
        assert!(!needs_raise(Some(3)));
    }

    #[test]
    fn restore_matches_the_original_state() {
        assert_eq!(restore_action(Some(0)), Restore::Set(0));
        assert_eq!(restore_action(Some(3)), Restore::Set(3));
        // 原来没有这个值就必须删掉，不能写 0（会改变语义）。
        assert_eq!(restore_action(None), Restore::Delete);
    }

    #[test]
    fn reads_current_policy_without_elevation() {
        match policy_value() {
            Ok(None) => {}
            Ok(Some(v)) => assert!(v <= 3, "SoftwareSASGeneration 取值应在 0..=3，实际 {v}"),
            Err(e) => panic!("读 HKLM 策略值不该失败（读权限对所有用户开放）：{e:#}"),
        }
    }

    #[test]
    fn sas_dll_exports_sendsas() {
        // 只验证导出存在，绝不调用：真调用会切到安全桌面，打断正在用机器的人。
        // SAFETY: 只加载系统 DLL 并查导出。
        unsafe {
            let module = LoadLibraryW(&HSTRING::from(SAS_DLL)).expect("sas.dll 应能加载");
            assert!(
                GetProcAddress(module, s!("SendSAS")).is_some(),
                "sas.dll 里应有 SendSAS"
            );
        }
    }

    #[test]
    #[ignore = "会真的切到安全桌面（Ctrl+Alt+Del），需要人工确认；本机非管理员也改不了 HKLM 策略"]
    fn sends_sas_on_a_real_logon() {
        send().expect("发送 SAS 失败");
    }
}
