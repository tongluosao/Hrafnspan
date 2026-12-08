//! 当前登录会话的桌面状态（是否锁屏 / 是否切到别的会话）。
//!
//! DXGI 桌面复制只能复制当前输入桌面；锁屏后输入桌面变成 Winlogon 的安全桌面，复制只返回 ACCESS_LOST，
//! 控制端看到冻结画面且与「网络卡了」无法区分，所以要明确把「锁屏」告诉控制端。

#![cfg(windows)]

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, DESKTOP_ACCESS_FLAGS,
    DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, UOI_NAME,
};

/// 会话桌面状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    /// 正常桌面，可以采集。
    Active,
    /// 锁屏或已切到别的登录会话：采集一定会失败。
    Locked(String),
    /// 查不出来（比如权限不足）：调用方应当保持上一次的判断。
    Unknown,
}

impl SessionState {
    pub fn is_locked(&self) -> bool {
        matches!(self, Self::Locked(_))
    }
}

/// 读取输入桌面的名字：Default = 正常桌面，其它（通常是 Winlogon）= 锁屏。
pub fn session_state() -> SessionState {
    // SAFETY: OpenInputDesktop 只读句柄；失败时返回 Err，不产生悬垂资源。
    // DESKTOP_ACCESS_FLAGS 是 newtype，位或要落在内部的 i32 上再包回来。
    let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_SWITCHDESKTOP.0);
    let desktop = match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) } {
        Ok(handle) => handle,
        Err(_) => return SessionState::Unknown,
    };

    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    // SAFETY: buf 是本地数组，长度按元素个数传入;needed 是本地 u32。
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    };
    // SAFETY: desktop 是上面 OpenInputDesktop 得到的句柄，这里成对关闭。
    let _ = unsafe { CloseDesktop(desktop) };

    if ok.is_err() {
        return SessionState::Unknown;
    }

    let len = (needed as usize / 2).min(buf.len());
    let name = String::from_utf16_lossy(&buf[..len]);
    let name = name.trim_end_matches(char::from(0)).to_string();
    if name.eq_ignore_ascii_case("Default") {
        SessionState::Active
    } else if name.is_empty() {
        SessionState::Unknown
    } else {
        SessionState::Locked(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_state_is_queryable() {
        // 不断言具体值：测试机可能正好锁屏。只要求能给出一个确定的答案。
        match session_state() {
            SessionState::Active => {}
            SessionState::Locked(name) => assert!(!name.is_empty()),
            SessionState::Unknown => {}
        }
    }

    #[test]
    fn locked_predicate() {
        assert!(SessionState::Locked("Winlogon".into()).is_locked());
        assert!(!SessionState::Active.is_locked());
    }
}
