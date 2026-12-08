//! 令牌特权调整。
//! 拿 winlogon.exe 的令牌之前必须先有 SeDebugPrivilege，否则 OpenProcess 对系统进程直接 ERROR_ACCESS_DENIED。

use anyhow::{anyhow, Result};
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, LUID};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

/// 打开系统进程（winlogon / consent）需要的特权。
pub const SE_DEBUG_NAME: &str = "SeDebugPrivilege";

pub fn enable(name: &str) -> Result<()> {
    // SAFETY: 只操作本进程的令牌；所有句柄成对关闭，出参都是本函数的栈上变量。
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .map_err(|e| anyhow!("OpenProcessToken 失败：{e}"))?;

        let result = (|| -> Result<()> {
            let wide = HSTRING::from(name);
            let mut luid = LUID::default();
            LookupPrivilegeValueW(PCWSTR::null(), &wide, &mut luid)
                .map_err(|e| anyhow!("LookupPrivilegeValueW({name}) 失败：{e}"))?;
            let state = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            AdjustTokenPrivileges(token, false, Some(&state as *const _), 0, None, None)
                .map_err(|e| anyhow!("AdjustTokenPrivileges({name}) 失败：{e}"))?;
            // 令牌里没有这条特权时 AdjustTokenPrivileges 依然返回 TRUE，只把 GetLastError 置成
            // ERROR_NOT_ALL_ASSIGNED(1300)——必须查这一步，否则会把「没拿到特权」当成功。
            let last = GetLastError();
            if last != ERROR_SUCCESS {
                return Err(anyhow!(
                    "AdjustTokenPrivileges({name}) 未生效：GetLastError={}（1300 表示令牌里没有这条特权）",
                    last.0
                ));
            }
            Ok(())
        })();

        let _ = CloseHandle(token);
        result
    }
}
