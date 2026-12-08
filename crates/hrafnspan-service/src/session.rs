//! 会话枚举与「在用户会话里拉起 helper」。
//!
//! 服务在 Session 0，采集与注入必须在 Session 1，因此走 WTSQueryUserToken + DuplicateTokenEx + CreateProcessAsUserW。

/// 一个 Windows 会话。State 直接映射 WTS_CONNECTSTATE_CLASS，不做二次解释。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: u32,
    pub name: String,
    pub state: SessionState,
}

impl SessionInfo {
    /// 是否值得为它拉起 helper：只有 Active（有人在用）才有桌面可采。
    pub fn wants_helper(&self) -> bool {
        matches!(self.state, SessionState::Active)
    }
}

/// Metadata for a session picker. Missing permissions/data stay unknown rather
/// than being interpreted as an unlocked desktop or an anonymous user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDetails {
    pub session: SessionInfo,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub locked: Option<bool>,
    pub owner: Option<String>,
    pub logon_time: Option<u64>,
}

pub fn list_session_details() -> Result<Vec<SessionDetails>, SessionError> {
    Ok(list_sessions()?
        .into_iter()
        .map(|session| {
            let (username, domain, locked, logon_time) = session_metadata(session.id);
            let owner = if username.is_some() {
                session_owner(session.id)
            } else {
                None
            };
            SessionDetails {
                session,
                username,
                domain,
                locked,
                owner,
                logon_time,
            }
        })
        .collect())
}

#[cfg(not(windows))]
fn session_metadata(_: u32) -> (Option<String>, Option<String>, Option<bool>, Option<u64>) {
    (None, None, None, None)
}

#[cfg(not(windows))]
fn session_owner(_: u32) -> Option<String> {
    None
}

#[cfg(windows)]
fn session_owner(id: u32) -> Option<String> {
    session_user_sid(id).or_else(|| {
        if current_session_id().ok() == Some(id) {
            current_user_sid()
        } else {
            None
        }
    })
}

#[cfg(windows)]
fn session_metadata(id: u32) -> (Option<String>, Option<String>, Option<bool>, Option<u64>) {
    use windows::core::PWSTR;
    use windows::Win32::System::RemoteDesktop::{
        WTSDomainName, WTSFreeMemory, WTSQuerySessionInformationW, WTSSessionInfoEx, WTSUserName,
        WTSINFOEXW, WTS_INFO_CLASS,
    };
    struct Buffer(PWSTR, u32);
    impl Drop for Buffer {
        fn drop(&mut self) {
            // SAFETY: allocated by WTSQuerySessionInformationW and freed once.
            unsafe { WTSFreeMemory(self.0 .0.cast()) };
        }
    }
    fn query(id: u32, class: WTS_INFO_CLASS) -> Option<Buffer> {
        let mut pointer = PWSTR::null();
        let mut bytes = 0;
        // SAFETY: local server and valid output slots; Buffer owns the result.
        unsafe { WTSQuerySessionInformationW(None, id, class, &mut pointer, &mut bytes) }.ok()?;
        if pointer.is_null() {
            return None;
        }
        Some(Buffer(pointer, bytes))
    }
    fn text(id: u32, class: WTS_INFO_CLASS) -> Option<String> {
        let buffer = query(id, class)?;
        if buffer.1 == 0 || buffer.1 > 8192 || buffer.1 % 2 != 0 {
            return None;
        }
        // SAFETY: API supplies the complete bounded UTF-16 allocation.
        let words = unsafe { std::slice::from_raw_parts(buffer.0 .0, buffer.1 as usize / 2) };
        let end = words.iter().position(|&c| c == 0).unwrap_or(words.len());
        let value = String::from_utf16_lossy(&words[..end]).trim().to_owned();
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    }
    let (locked, logon_time) = query(id, WTSSessionInfoEx)
        .and_then(|buffer| {
            if (buffer.1 as usize) < std::mem::size_of::<WTSINFOEXW>() {
                return None;
            }
            // SAFETY: Windows returns an aligned WTSINFOEXW for this information class.
            let info = unsafe { &*buffer.0 .0.cast::<WTSINFOEXW>() };
            if info.Level != 1 {
                return None;
            }
            let info = unsafe { info.Data.WTSInfoExLevel1 };
            if info.SessionId != id {
                return None;
            }
            let locked = match info.SessionFlags {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            };
            let logon_time = u64::try_from(info.LogonTime).ok().filter(|&time| time != 0);
            Some((locked, logon_time))
        })
        .unwrap_or((None, None));
    let username = text(id, WTSUserName);
    let locked = if username.is_some() { locked } else { None };
    let logon_time = if username.is_some() { logon_time } else { None };
    (username, text(id, WTSDomainName), locked, logon_time)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Active,
    Connected,
    ConnectQuery,
    Shadow,
    Disconnected,
    Idle,
    Listen,
    Reset,
    Down,
    Init,
    /// 未来 Windows 新增的状态：保留原值，不猜语义。
    Other(u32),
}

impl SessionState {
    pub fn from_raw(v: u32) -> Self {
        match v {
            0 => Self::Active,
            1 => Self::Connected,
            2 => Self::ConnectQuery,
            3 => Self::Shadow,
            4 => Self::Disconnected,
            5 => Self::Idle,
            6 => Self::Listen,
            7 => Self::Reset,
            8 => Self::Down,
            9 => Self::Init,
            other => Self::Other(other),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Connected => "Connected",
            Self::ConnectQuery => "ConnectQuery",
            Self::Shadow => "Shadow",
            Self::Disconnected => "Disconnected",
            Self::Idle => "Idle",
            Self::Listen => "Listen",
            Self::Reset => "Reset",
            Self::Down => "Down",
            Self::Init => "Init",
            Self::Other(_) => "Other",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("Windows API 调用失败: {0}")]
    Windows(String),
    #[error("需要以 SYSTEM 身份运行（SE_TCB_NAME 特权缺失）")]
    Privilege,
    #[error("会话 {0} 里没有已登录用户")]
    NoUser(u32),
    #[error("启动 helper 失败: {0}")]
    Spawn(String),
}

/// 把参数拼成 Windows 命令行。含空格或引号时必须加引号，否则路径一有空格就断成两个参数。
pub fn build_command_line(exe: &str, args: &[String]) -> String {
    let mut out = quote_arg(exe);
    for a in args {
        out.push(' ');
        out.push_str(&quote_arg(a));
    }
    out
}

fn quote_arg(s: &str) -> String {
    if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c == '"') {
        return s.to_string();
    }
    let mut q = String::with_capacity(s.len() + 2);
    q.push('"');
    let mut slashes = 0;
    for c in s.chars() {
        if c == '\\' {
            slashes += 1;
            continue;
        }
        if c == '"' {
            q.extend(std::iter::repeat_n('\\', slashes * 2 + 1));
        } else {
            q.extend(std::iter::repeat_n('\\', slashes));
        }
        slashes = 0;
        q.push(c);
    }
    q.extend(std::iter::repeat_n('\\', slashes * 2));
    q.push('"');
    q
}

#[cfg(windows)]
pub fn list_sessions() -> Result<Vec<SessionInfo>, SessionError> {
    use windows::Win32::System::RemoteDesktop::{
        WTSEnumerateSessionsW, WTSFreeMemory, WTS_SESSION_INFOW,
    };

    let mut ptr: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: 按文档传 null 句柄（本机）、保留字段 0、版本 1；成功后 ptr 指向 count 个元素，
    // 必须用 WTSFreeMemory 释放，下面先拷贝出来再释放。
    unsafe { WTSEnumerateSessionsW(None, 0, 1, &mut ptr, &mut count) }
        .map_err(|e| SessionError::Windows(e.message()))?;

    let mut out = Vec::with_capacity(count as usize);
    // SAFETY: 上面校验成功后，ptr 有效且指向 count 个 WTS_SESSION_INFOW。
    unsafe {
        for i in 0..count as usize {
            let info = &*ptr.add(i);
            let name = if info.pWinStationName.is_null() {
                String::new()
            } else {
                info.pWinStationName.to_string().unwrap_or_default()
            };
            out.push(SessionInfo {
                id: info.SessionId,
                name,
                state: SessionState::from_raw(info.State.0 as u32),
            });
        }
        // SAFETY: ptr 由 WTSEnumerateSessionsW 分配，只能交给 WTSFreeMemory。
        WTSFreeMemory(ptr as *mut _);
    }
    out.sort_by_key(|s| s.id);
    Ok(out)
}

#[cfg(not(windows))]
pub fn list_sessions() -> Result<Vec<SessionInfo>, SessionError> {
    Ok(Vec::new())
}
#[cfg(windows)]
pub fn current_session_id() -> Result<u32, SessionError> {
    use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;

    let mut id = 0u32;
    // SAFETY: 出参是一个可写的 u32 槽位；本进程 id 一定有效。
    unsafe { ProcessIdToSessionId(std::process::id(), &mut id) }
        .map_err(|e| SessionError::Windows(e.message()))?;
    Ok(id)
}

#[cfg(not(windows))]
pub fn current_session_id() -> Result<u32, SessionError> {
    Err(SessionError::Windows("非 Windows 平台没有会话概念".into()))
}

/// 在指定会话里以该会话用户身份拉起 helper；需要服务以 SYSTEM 运行（WTSQueryUserToken 要 SE_TCB_NAME）。
///
/// 取某个会话里登录用户的 SID 字符串（形如 `S-1-5-21-...`）：服务在 Session 0 建管道时默认安全描述符只允许
/// SYSTEM 与管理员访问，用户会话里的 helper connect 会拿到 ERROR_ACCESS_DENIED；管道 DACL 用 SDDL 表达，写的就是 SID。
#[cfg(windows)]
pub fn session_user_sid(session_id: u32) -> Option<String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;

    let mut token = HANDLE::default();
    // SAFETY: 出参是可写 HANDLE 槽位；成功后必须 CloseHandle。
    unsafe { WTSQueryUserToken(session_id, &mut token) }.ok()?;
    token_user_sid(token)
}

#[cfg(windows)]
pub fn current_user_sid() -> Option<String> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Security::TOKEN_QUERY;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token = HANDLE::default();
    // SAFETY: opens only this process's token; token_user_sid closes it.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    token_user_sid(token)
}

#[cfg(windows)]
fn token_user_sid(token: windows::Win32::Foundation::HANDLE) -> Option<String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_USER};

    // TOKEN_USER 后面跟着 SID 本体，所以缓冲区要比结构体本身大；先问长度再分配。
    let mut needed = 0u32;
    // SAFETY: 传空缓冲区只为拿长度，API 会返回 ERROR_INSUFFICIENT_BUFFER 并写 needed。
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed < std::mem::size_of::<TOKEN_USER>() as u32 || needed > 1024 * 1024 {
        let _ = unsafe { CloseHandle(token) };
        return None;
    }
    // TOKEN_USER requires pointer alignment, rather than a Vec<u8>'s alignment.
    let mut buf = vec![0usize; (needed as usize).div_ceil(std::mem::size_of::<usize>())];
    // SAFETY: buf 长度就是 API 要的字节数，needed 只作为核对出参。
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            needed,
            &mut needed,
        )
    };
    // SAFETY: token 由 WTSQueryUserToken 分配。
    let _ = unsafe { CloseHandle(token) };
    ok.ok()?;

    // SAFETY: 缓冲区由 GetTokenInformation 填成 TOKEN_USER，其 User.Sid 指向 buf 内部。
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    let mut text = PWSTR::null();
    // SAFETY: sid 有效并指向 buf 内；成功后 text 由 LocalFree 释放。
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut text) };
    if ok.is_err() {
        return None;
    }
    // SAFETY: 上面刚校验成功，text 是以 NUL 结尾的 UTF-16 串。
    let s = unsafe { text.to_string().ok() };
    // SAFETY: 同一块内存由 ConvertSidToStringSidW 分配，必须用 LocalFree 还回去。
    let _ = unsafe { LocalFree(Some(HLOCAL(text.0 as *mut core::ffi::c_void))) };
    s
}

#[cfg(windows)]
pub fn spawn_helper(session_id: u32, exe: &str, args: &[String]) -> Result<u32, SessionError> {
    use windows::core::{PCWSTR, PWSTR};
    use windows::Win32::Foundation::{CloseHandle, ERROR_PRIVILEGE_NOT_HELD, HANDLE};
    use windows::Win32::Security::{
        DuplicateTokenEx, SecurityImpersonation, TokenPrimary, TOKEN_ALL_ACCESS,
    };
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
    use windows::Win32::System::Threading::{
        CreateProcessAsUserW, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, PROCESS_INFORMATION,
        STARTUPINFOW,
    };

    if exe.contains('\0') || args.iter().any(|arg| arg.contains('\0')) {
        return Err(SessionError::Spawn("进程参数包含无效字符".into()));
    }
    // 1) 拿用户在会话里的令牌。
    let mut user_token = HANDLE::default();
    // SAFETY: 出参是一个可写的 HANDLE 槽位；成功后必须 CloseHandle。
    match unsafe { WTSQueryUserToken(session_id, &mut user_token) } {
        Ok(()) => {}
        Err(e) => {
            return Err(if e.code() == ERROR_PRIVILEGE_NOT_HELD.to_hresult() {
                SessionError::Privilege
            } else {
                SessionError::NoUser(session_id)
            });
        }
    }

    // 2) 复制成主令牌：CreateProcessAsUser 要 primary token，而 WTSQueryUserToken 给的是 impersonation。
    let mut primary = HANDLE::default();
    // SAFETY: user_token 有效；DuplicateTokenEx 写 primary；属性表传 None 表示默认 DACL。
    let dup = unsafe {
        DuplicateTokenEx(
            user_token,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
    };
    // SAFETY: user_token 由 WTSQueryUserToken 分配，使命结束就地关闭。
    let _ = unsafe { CloseHandle(user_token) };
    dup.map_err(|e| SessionError::Windows(e.message()))?;

    // 3) 拼命令行：CreateProcessAsUserW 允许原地改写这块内存，所以必须是可写的 Vec<u16>。
    let mut cmdline: Vec<u16> = build_command_line(exe, args)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    // 就地初始化而不是 default 之后再赋值：clippy 的 field_reassign_with_default 会拦后者，
    // STARTUPINFOW 里只有 cb 需要填（其余全零是文档要求的初始状态）。
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    // 4) 用**用户**的环境块，而不是继承服务的：服务的 LOCALAPPDATA 指向 systemprofile，helper 在用户会话里
    //    拿它找数据目录会连 identity.bin 都写不进去（拒绝访问）。CreateEnvironmentBlock 按令牌用户生成 HOME/LOCALAPPDATA/TEMP。
    let mut env_block = core::ptr::null_mut();
    // SAFETY: primary 是有效主令牌；出参是一个可写的指针槽位。失败时退化为继承环境。
    let env_ok = unsafe { CreateEnvironmentBlock(&mut env_block, Some(primary), false) }.is_ok();
    if !env_ok {
        env_block = core::ptr::null_mut();
    }

    // SAFETY: cmdline 可写且以 NUL 结尾；si.cb 已填；pi 是有效出参。
    let created = unsafe {
        CreateProcessAsUserW(
            Some(primary),
            None,
            Some(PWSTR(cmdline.as_mut_ptr())),
            None,
            None,
            false,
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
    // SAFETY: primary 是本函数复制出来的令牌，用完关闭。
    let _ = unsafe { CloseHandle(primary) };
    // 环境块已经复制进新进程，立刻还掉；失败路径上也要还，所以放在这里而不是 Ok 之前。
    if !env_block.is_null() {
        // SAFETY: env_block 由 CreateEnvironmentBlock 分配。
        let _ = unsafe { DestroyEnvironmentBlock(env_block) };
    }
    created.map_err(|e| SessionError::Windows(e.message()))?;

    let pid = pi.dwProcessId;
    // SAFETY: 两个句柄都属于刚创建的进程；服务不需要它们（helper 由管道判活）。
    let _ = unsafe { CloseHandle(pi.hThread) };
    let _ = unsafe { CloseHandle(pi.hProcess) };
    Ok(pid)
}

#[cfg(not(windows))]
pub fn spawn_helper(session_id: u32, _exe: &str, _args: &[String]) -> Result<u32, SessionError> {
    let _ = session_id;
    Err(SessionError::Windows("仅 Windows 支持".to_string()))
}

/// helper 是否还活着：只拿得到 pid（CreateProcessAsUser 返回的句柄已关），故用 OpenProcess + 退出码判断；
/// PID 复用在 250 ms 轮询窗口里概率可忽略，误判后果只是多一次重启。
#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: 只查询退出码；进程可能已退出，OpenProcess 失败即按「不在了」处理。
    let Ok(handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }) else {
        return false;
    };
    let mut code = 0u32;
    // SAFETY: handle 有效；code 是有效的 u32 出参。
    let queried = unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok();
    // SAFETY: handle 由 OpenProcess 打开，使命结束就地关闭一次。
    let _ = unsafe { CloseHandle(handle) };
    queried && code == STILL_ACTIVE.0 as u32
}

/// 非 Windows 平台没有 SCM，这里只保证库能编译。
#[cfg(not(windows))]
pub fn process_alive(_pid: u32) -> bool {
    false
}

/// 诊断用：在当前会话里直接起 helper，不需要 SYSTEM——真实部署必须走 CreateProcessAsUserW 进用户会话，
/// 但守护循环（拉起 → 崩了退避重启 → 放弃）用普通 Command 就能在没有服务的开发机上验证。
#[cfg(windows)]
pub fn spawn_helper_plain(exe: &str, args: &[String]) -> Result<u32, SessionError> {
    // 子进程的 stdio 一律丢弃：诊断模式下它是坏掉的程序，输出只会污染服务控制台；
    // 真正需要日志时 helper 自己会写文件（helper 模式默认落 %LOCALAPPDATA%/Hrafnspan/logs）。
    let child = std::process::Command::new(exe)
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| SessionError::Windows(format!("启动 {exe} 失败: {e}")))?;
    Ok(child.id())
}

#[cfg(not(windows))]
pub fn spawn_helper_plain(_exe: &str, _args: &[String]) -> Result<u32, SessionError> {
    Err(SessionError::Windows("仅 Windows 支持".to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_only_when_needed() {
        let line = build_command_line(
            r"C:\Program Files\Hrafnspan\agent.exe",
            &[
                "--helper".to_string(),
                r"\\.\pipe\hrafnspan.ctl.1".to_string(),
            ],
        );
        assert_eq!(
            line,
            r#""C:\Program Files\Hrafnspan\agent.exe" --helper \\.\pipe\hrafnspan.ctl.1"#,
        );
    }

    #[test]
    fn command_line_escapes_embedded_quotes() {
        let line = build_command_line("a.exe", &[r#"he said "hi""#.to_string()]);
        assert_eq!(line, r#"a.exe "he said \"hi\"""#);
    }

    #[cfg(windows)]
    #[test]
    fn windows_parses_helper_arguments_without_losing_quotes_tabs_or_trailing_slashes() {
        use windows::core::PCWSTR;
        use windows::Win32::{
            Foundation::{LocalFree, HLOCAL},
            UI::Shell::CommandLineToArgvW,
        };
        let exe = r"C:\Program Files\Hrafnspan\agent.exe";
        let args = vec![
            String::new(),
            "one\ttwo".into(),
            r#"a\"quoted"#.into(),
            r"C:\directory with spaces\".into(),
            r#"{"path":"C:\\中文目录\\"}"#.into(),
        ];
        let encoded: Vec<u16> = build_command_line(exe, &args)
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut count = 0;
        // SAFETY: encoded is NUL-terminated; the returned allocation is released once below.
        let parsed = unsafe { CommandLineToArgvW(PCWSTR(encoded.as_ptr()), &mut count) };
        assert!(!parsed.is_null());
        let actual: Vec<String> = unsafe { std::slice::from_raw_parts(parsed, count as usize) }
            .iter()
            .map(|arg| unsafe { arg.to_string().unwrap() })
            .collect();
        let _ = unsafe { LocalFree(Some(HLOCAL(parsed.cast()))) };
        assert_eq!(
            actual,
            std::iter::once(exe.to_string())
                .chain(args)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn only_active_sessions_want_a_helper() {
        let mk = |state| SessionInfo {
            id: 1,
            name: "Console".into(),
            state,
        };
        assert!(mk(SessionState::Active).wants_helper());
        assert!(!mk(SessionState::Connected).wants_helper());
        assert!(!mk(SessionState::Disconnected).wants_helper());
        assert!(!mk(SessionState::Listen).wants_helper());
    }

    #[test]
    fn states_map_from_raw_and_keep_unknown_values() {
        assert_eq!(SessionState::from_raw(0), SessionState::Active);
        assert_eq!(SessionState::from_raw(4), SessionState::Disconnected);
        assert_eq!(SessionState::from_raw(9), SessionState::Init);
        assert_eq!(SessionState::from_raw(42), SessionState::Other(42));
        assert_eq!(SessionState::from_raw(42).as_str(), "Other");
    }

    #[test]
    fn empty_argument_is_quoted() {
        assert_eq!(build_command_line("a.exe", &[String::new()]), r#"a.exe """#);
    }
}
