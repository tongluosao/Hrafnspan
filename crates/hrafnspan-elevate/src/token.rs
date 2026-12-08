//! SYSTEM 令牌的取得与「在指定桌面上起进程」。
//! 必须拿 winlogon.exe 的 SYSTEM 令牌（WTSQueryUserToken 给的是用户令牌，打不开 Winlogon 桌面），
//! 并用 STARTUPINFOW.lpDesktop 直接把子进程生在目标桌面上，避免起来后 SetThreadDesktop 回 ERROR_BUSY(170)。

use std::path::Path;

use anyhow::{anyhow, Result};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL, WAIT_OBJECT_0};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{
    DuplicateTokenEx, GetTokenInformation, LookupAccountNameW, SecurityImpersonation, TokenPrimary,
    TokenUser, PSID, SID_NAME_USE, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
    TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::{
    ProcessIdToSessionId, WTSDomainName, WTSFreeMemory, WTSGetActiveConsoleSessionId,
    WTSQuerySessionInformationW, WTSUserName, WTS_INFO_CLASS,
};
use windows::Win32::System::Threading::{
    CreateProcessAsUserW, GetExitCodeProcess, OpenProcess, OpenProcessToken, TerminateProcess,
    WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
};

use crate::privs;

/// 令牌来源：会话里唯一一个 SYSTEM 身份的交互式进程。
pub const WINLOGON_EXE: &str = "winlogon.exe";

/// 安全桌面所在的窗口站/桌面对。子进程的 lpDesktop 必须是它。
pub const WINLOGON_DESKTOP: &str = r"winsta0\Winlogon";

/// 当前活动控制台会话号；没有控制台时返回 None（无头/断连现场）。
pub fn console_session() -> Option<u32> {
    // SAFETY: 无参数、无出参的纯查询。
    let id = unsafe { WTSGetActiveConsoleSessionId() };
    (id != 0xFFFF_FFFF).then_some(id)
}

pub fn session_of(pid: u32) -> Option<u32> {
    let mut id = 0u32;
    // SAFETY: id 是本函数栈上的可写出参。
    unsafe { ProcessIdToSessionId(pid, &mut id) }.ok()?;
    Some(id)
}

/// 在某个会话里找指定映像名的进程（用 ToolHelp 快照，服务里没有 COM）。
/// `Ok(None)` 表示确实没有该进程，读不到会话号（Medium IL 下查系统进程会被拒）返回 `Err`——两者必须分开报。
pub fn process_in_session(exe: &str, session: u32) -> Result<Option<u32>> {
    // SAFETY: 快照句柄在函数结束前关闭；PROCESSENTRY32W 的 dwSize 必须由调用方填对。
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).map_err(|e| {
            let code = win32_err(&e);
            anyhow!("CreateToolhelp32Snapshot 失败：{e}（{code}）")
        })?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        let mut elsewhere: Vec<u32> = Vec::new();
        let mut unreadable: Option<(u32, windows::core::Error)> = None;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let name = String::from_utf16_lossy(
                    &entry.szExeFile[..entry
                        .szExeFile
                        .iter()
                        .position(|c| *c == 0)
                        .unwrap_or(entry.szExeFile.len())],
                );
                if name.eq_ignore_ascii_case(exe) {
                    match session_of_checked(entry.th32ProcessID) {
                        Ok(s) if s == session => {
                            found = Some(entry.th32ProcessID);
                            break;
                        }
                        Ok(other) => elsewhere.push(other),
                        Err(e) => unreadable = Some((entry.th32ProcessID, e)),
                    }
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        if found.is_some() {
            return Ok(found);
        }
        if let Some((pid, e)) = unreadable {
            // 把「权限不足」和「进程不存在」分开报：前者要人去提权，后者要人去查会话。
            let code = win32_err(&e);
            return Err(anyhow!(
                "找到 {exe}（pid {pid}）但读不到它的会话号：{e}（{code}）；这是权限不足（ProcessIdToSessionId 需要 PROCESS_QUERY_INFORMATION），不是进程不存在，服务以 LocalSystem 运行时会正常"
            ));
        }
        if !elsewhere.is_empty() {
            return Err(anyhow!(
                "{exe} 只出现在会话 {elsewhere:?}，而要找的是会话 {session}"
            ));
        }
        Ok(None)
    }
}

/// 按映像名找一个进程（不关心会话，也不打开目标进程）：服务靠它检测安全桌面（会话 0 看不到会话 1 的输入桌面）。
pub fn process_named(exe: &str) -> Option<u32> {
    // SAFETY: 快照句柄在函数结束前关闭；PROCESSENTRY32W 的 dwSize 必须由调用方填对。
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut found = None;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let name = String::from_utf16_lossy(
                    &entry.szExeFile[..entry
                        .szExeFile
                        .iter()
                        .position(|c| *c == 0)
                        .unwrap_or(entry.szExeFile.len())],
                );
                if name.eq_ignore_ascii_case(exe) {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// `ProcessIdToSessionId` 的带错误版本（`session_of` 是它的 Option 薄封装）。
fn session_of_checked(pid: u32) -> Result<u32, windows::core::Error> {
    let mut id = 0u32;
    // SAFETY: id 是本函数栈上的可写出参。
    unsafe { ProcessIdToSessionId(pid, &mut id) }?;
    Ok(id)
}

/// 把 `windows::core::Error` 打印成 `GetLastError=0x........`，便于对日志里的码查表。
fn win32_err(e: &windows::core::Error) -> String {
    let code = e.code().0 as u32;
    format!("GetLastError=0x{code:08X}")
}

/// 取会话里 winlogon.exe 的 SYSTEM 主令牌（调用方负责 CloseHandle）。
pub fn system_token(session: u32) -> Result<HANDLE> {
    // 没有 SeDebugPrivilege 时 OpenProcess 对系统进程直接拒绝，而错误码不会说明原因，
    // 所以先显式开特权，失败就把"特权没开"这条根因报出来。
    privs::enable(privs::SE_DEBUG_NAME)?;
    let pid = process_in_session(WINLOGON_EXE, session)?
        .ok_or_else(|| anyhow!("会话 {session} 里没有 {WINLOGON_EXE}（确认这是活动控制台会话）"))?;

    // SAFETY: 所有句柄都在拿到复制品之后立即关闭；出参是本函数栈上变量。
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .map_err(|e| anyhow!("OpenProcess({WINLOGON_EXE} pid={pid}) 失败：{e}"))?;
        let mut raw = HANDLE::default();
        let opened = OpenProcessToken(
            process,
            TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_QUERY,
            &mut raw,
        );
        let _ = CloseHandle(process);
        opened.map_err(|e| anyhow!("OpenProcessToken({WINLOGON_EXE}) 失败：{e}"))?;

        let mut primary = HANDLE::default();
        let dup = DuplicateTokenEx(
            raw,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        );
        let _ = CloseHandle(raw);
        dup.map_err(|e| anyhow!("DuplicateTokenEx 失败：{e}"))?;
        Ok(primary)
    }
}

/// 会话里的登录用户 SID（字符串形式，S-1-5-..）：共享内存段与控制管道的 DACL 必须精确授予该用户，SYSTEM 自己拿不到用户身份。
pub fn session_user_sid(session: u32) -> Option<String> {
    let user = wts_string(session, WTSUserName)?;
    if user.is_empty() {
        return None;
    }
    let domain = wts_string(session, WTSDomainName).unwrap_or_default();
    let account = if domain.is_empty() {
        user
    } else {
        format!("{domain}\\{user}")
    };
    sid_of_account(&account)
}

fn wts_string(session: u32, class: WTS_INFO_CLASS) -> Option<String> {
    // SAFETY: 出参是本函数栈上变量；缓冲由 WTS 分配，必须用 WTSFreeMemory 释放。
    unsafe {
        let mut buf = PWSTR::null();
        let mut len = 0u32;
        WTSQuerySessionInformationW(None, session, class, &mut buf, &mut len).ok()?;
        if buf.is_null() {
            return None;
        }
        let text = pwstr_to_string(buf);
        WTSFreeMemory(buf.0.cast());
        Some(text.trim().to_string())
    }
}

fn sid_of_account(account: &str) -> Option<String> {
    let account_w = wide(account);
    // SAFETY: 缓冲都在本函数栈上，PSID 指向 sid 缓冲且 sid 活到转换之后。
    unsafe {
        let mut sid_len = 0u32;
        let mut domain_len = 0u32;
        let mut use_kind = SID_NAME_USE(0);
        // 第一次调用只为拿长度：官方用法就是让它以 ERROR_INSUFFICIENT_BUFFER(122)
        // 失败并写回需要的长度，所以这里不看返回值。
        let _ = LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(account_w.as_ptr()),
            None,
            &mut sid_len,
            None,
            &mut domain_len,
            &mut use_kind,
        );
        if sid_len == 0 {
            return None;
        }
        let mut sid = vec![0u8; sid_len as usize];
        let mut domain = vec![0u16; domain_len.max(1) as usize];
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(account_w.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut use_kind,
        )
        .ok()?;
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(PSID(sid.as_mut_ptr().cast()), &mut text).ok()?;
        let out = pwstr_to_string(text);
        // SAFETY: text 由 ConvertSidToStringSidW 用 LocalAlloc 分配。
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Some(out)
    }
}

fn pwstr_to_string(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // SAFETY: 指针来自 Win32，保证以 NUL 结尾；只读到 NUL 为止。
    unsafe {
        while *ptr.0.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr.0, len))
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 某个进程令牌里的用户 SID：控制管道用它做准入判据，只允许本会话登录用户的进程连入（按文件名判断不行，名字能改）。
pub fn process_user_sid(pid: u32) -> Option<String> {
    // SAFETY: 两个句柄都在读完 SID 后关闭；输出缓冲按查询返回的长度分配。
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened.ok()?;
        let sid = token_user_sid(token);
        let _ = CloseHandle(token);
        sid
    }
}

fn token_user_sid(token: HANDLE) -> Option<String> {
    // SAFETY: token 由调用方保证有效；TOKEN_USER 是本函数缓冲区的首个结构，
    // 其 User.Sid 指向同一缓冲区内部，活到转换完成。
    unsafe {
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
        .ok()?;
        let user: &TOKEN_USER = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text = PWSTR::null();
        ConvertSidToStringSidW(user.User.Sid, &mut text).ok()?;
        let out = pwstr_to_string(text);
        let _ = LocalFree(Some(HLOCAL(text.0.cast())));
        Some(out)
    }
}

/// 一个已经起来的子进程。
pub struct Spawned {
    pub pid: u32,
    process: HANDLE,
}

impl Spawned {
    /// 等它退出，返回退出码；超时返回 None（进程还活着，句柄由 Drop 关）。
    pub fn wait(&self, timeout_ms: u32) -> Option<u32> {
        // SAFETY: process 是本结构体持有的有效句柄。
        if unsafe { WaitForSingleObject(self.process, timeout_ms) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut code = 0u32;
        // SAFETY: 同上；code 是本函数栈上的出参。
        unsafe { GetExitCodeProcess(self.process, &mut code) }.ok()?;
        Some(code)
    }
}

impl Spawned {
    /// 强杀。只在 Draining 超时时用：本进程自己起的助手，杀它不会影响别人。
    pub fn kill(&self) -> Result<()> {
        // SAFETY: process 是本结构体持有的有效进程句柄。
        unsafe { TerminateProcess(self.process, 1) }
            .map_err(|e| anyhow!("TerminateProcess(pid={}) 失败：{e}", self.pid))
    }
}

impl Drop for Spawned {
    fn drop(&mut self) {
        // SAFETY: 句柄属于本结构体，只关一次。
        unsafe {
            let _ = CloseHandle(self.process);
        }
    }
}

/// 用给定令牌在指定桌面上起一个进程。
pub fn spawn_on_desktop(
    token: HANDLE,
    exe: &Path,
    args: &[String],
    desktop: &str,
) -> Result<Spawned> {
    let command = build_command_line(&exe.display().to_string(), args);
    let mut cmdline: Vec<u16> = command.encode_utf16().chain(std::iter::once(0)).collect();
    let mut desktop_w: Vec<u16> = desktop.encode_utf16().chain(std::iter::once(0)).collect();

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    // 用令牌自己的环境块（SYSTEM 的环境），而不是继承服务的：服务在 Session 0，
    // 它的 TEMP/PATH 与目标会话不同，子进程拿着错的环境会在半路失败。
    let mut env_block = std::ptr::null_mut();
    // SAFETY: token 有效；失败就退化为继承环境（不致命）。
    let env_ok = unsafe { CreateEnvironmentBlock(&mut env_block, Some(token), false) }.is_ok();
    if !env_ok {
        env_block = std::ptr::null_mut();
    }

    // SAFETY: cmdline/desktop_w 都是可写的、以 NUL 结尾的本地缓冲，且活到调用结束；
    // si.cb 已填；pi 是有效出参。CreateProcessAsUserW 允许就地改写 cmdline。
    let created = unsafe {
        CreateProcessAsUserW(
            Some(token),
            PCWSTR::null(),
            Some(PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            false,
            // CREATE_NO_WINDOW：助手是控制台程序，若让它自己建控制台窗口，那个黑窗会**画在
            // 安全桌面上**（盖住 UAC 对话框），既污染采集到的 PNG，也会挡住注入坐标。
            CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
            if env_block.is_null() {
                None
            } else {
                Some(env_block.cast_const())
            },
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    };

    if !env_block.is_null() {
        // SAFETY: env_block 由 CreateEnvironmentBlock 分配。
        unsafe {
            let _ = DestroyEnvironmentBlock(env_block);
        }
    }
    created.map_err(|e| anyhow!("CreateProcessAsUserW 失败：{e}（desktop={desktop}）"))?;

    // SAFETY: 线程句柄用不上，立刻关；进程句柄交给 Spawned。
    unsafe {
        let _ = CloseHandle(pi.hThread);
    }
    Ok(Spawned {
        pid: pi.dwProcessId,
        process: pi.hProcess,
    })
}

/// 把参数拼成 Windows 命令行（含空格/引号时加引号）；引号双写、只在需要时加，否则带空格的安装路径会把参数切断。
pub fn build_command_line(exe: &str, args: &[String]) -> String {
    let mut out = quote_arg(exe);
    for a in args {
        out.push(' ');
        out.push_str(&quote_arg(a));
    }
    out
}

fn quote_arg(s: &str) -> String {
    if !s.is_empty() && !s.contains(' ') && !s.contains('"') {
        return s.to_string();
    }
    let mut q = String::with_capacity(s.len() + 2);
    q.push('"');
    for c in s.chars() {
        if c == '"' {
            q.push('"');
        }
        q.push(c);
    }
    q.push('"');
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_named_finds_self_and_ignores_unknown() {
        let exe = std::env::current_exe().expect("当前进程路径可读");
        let name = exe
            .file_name()
            .expect("有文件名")
            .to_string_lossy()
            .to_string();
        assert_eq!(process_named(&name), Some(std::process::id()));
        assert!(process_named("definitely-not-a-real-process-xyz.exe").is_none());
    }

    #[test]
    fn command_line_quotes_only_when_needed() {
        let line = build_command_line(
            r"C:\Program Files\Hrafnspan\hrafnspan-elevate.exe",
            &["capture".to_string(), r"--png".to_string()],
        );
        assert_eq!(
            line,
            r#""C:\Program Files\Hrafnspan\hrafnspan-elevate.exe" capture --png"#
        );
    }

    #[test]
    fn desktop_string_is_the_secure_one() {
        // 写错窗口站名不会报错，只会让子进程静默落在 Default 桌面上——
        // 表现是"助手起来了但采到的是普通桌面"，所以这条要钉死。
        assert_eq!(WINLOGON_DESKTOP, r"winsta0\Winlogon");
    }

    #[test]
    fn console_user_sid_matches_process_user() {
        // 先确认测试进程本身就在控制台会话里：远程/CI 会话下"控制台用户"与
        // 本进程用户不是同一个，环境差异会被误读成回归，所以这里直接跳过。
        let Some(session) = console_session() else {
            return;
        };
        if session_of(std::process::id()) != Some(session) {
            return;
        }
        let Some(sid) = session_user_sid(session) else {
            eprintln!("WTS 查不到会话 {session} 的登录用户，跳过");
            return;
        };
        assert_eq!(
            Some(sid),
            crate::shm::current_user_sid().ok(),
            "WTS 查到的会话用户 SID 应与本进程令牌里的用户 SID 一致"
        );
    }

    #[test]
    fn secure_desktop_predicate() {
        assert!(!crate::desk::is_secure("Default"));
        assert!(crate::desk::is_secure("Winlogon"));
        assert!(!crate::desk::is_secure(""));
    }
}
