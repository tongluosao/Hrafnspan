//! 桌面句柄与「当前输入桌面是谁」。
//! 安全桌面判定只看输入桌面是不是 Default；名字读不出来时返回 None，调用方按 Unknown 处理，不猜。

use anyhow::{anyhow, Result};
use windows::core::HSTRING;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW,
    OpenDesktopW, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
    DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP, HDESK, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// 采集 + 注入要的桌面权限。
pub const NEED: u32 = 0x0001 // DESKTOP_READOBJECTS
    | 0x0002 // DESKTOP_CREATEWINDOW（CreateProcessAsUser 起在桌面上的进程要它画窗口）
    | 0x0004 // DESKTOP_CREATEMENU
    | 0x0040 // DESKTOP_SWITCHDESKTOP
    | 0x0080 // DESKTOP_WRITEOBJECTS
    | 0x0100; // DESKTOP_ENUMERATE

/// 从 HDESK 读名字（UOI_NAME）。任何一步失败都返回 None。
fn name_of(desktop: HDESK) -> Option<String> {
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    // SAFETY: buf 是本函数栈上的数组，长度按字节数传入；desktop 由调用方保证有效。
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return None;
    }
    let len = (needed as usize / 2).min(buf.len());
    let name = String::from_utf16_lossy(&buf[..len]);
    Some(name.trim_end_matches(char::from(0)).to_string())
}

/// 当前输入桌面的名字：Default = 正常桌面，Winlogon = 安全桌面。
pub fn input_desktop_name() -> Option<String> {
    let access = DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS.0 | DESKTOP_SWITCHDESKTOP.0);
    // SAFETY: 只读句柄，失败返回 Err；成功时成对 CloseDesktop。
    let desktop = unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, access) }.ok()?;
    let name = name_of(desktop);
    // SAFETY: desktop 由 OpenInputDesktop 分配。
    let _ = unsafe { CloseDesktop(desktop) };
    name
}

/// 本线程所在桌面的名字。助手进程被 CreateProcessAsUser 放到 Winlogon 桌面时，
/// 这里必须读到 "Winlogon"——它是"助手真的站在安全桌面上"的第一手证据。
pub fn thread_desktop_name() -> Option<String> {
    // SAFETY: 只读查询，句柄成对关闭。
    let desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
    let name = name_of(desktop);
    // SAFETY: GetThreadDesktop 返回的句柄不需要关闭（属于线程），这里刻意不关。
    name
}

/// 当前进程所在窗口站的名字（正常交互进程是 WinSta0）。
pub fn window_station_name() -> Option<String> {
    // SAFETY: GetProcessWindowStation 返回进程自己的窗口站句柄，不需要关闭。
    let Ok(station) = (unsafe { GetProcessWindowStation() }) else {
        return None;
    };
    if station.is_invalid() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = unsafe {
        GetUserObjectInformationW(
            HANDLE(station.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut needed),
        )
    };
    if ok.is_err() {
        return None;
    }
    let len = (needed as usize / 2).min(buf.len());
    Some(
        String::from_utf16_lossy(&buf[..len])
            .trim_end_matches(char::from(0))
            .to_string(),
    )
}

/// 打开指定桌面。失败时把 GetLastError 带出来（5 = ERROR_ACCESS_DENIED，
/// 就是"用户令牌打不开 Winlogon"的那条硬证据）。
pub fn open(name: &str) -> Result<HDESK> {
    let wide = HSTRING::from(name);
    // SAFETY: wide 是本地 HSTRING，调用期间有效；句柄交给调用方关闭。
    unsafe { OpenDesktopW(&wide, DESKTOP_CONTROL_FLAGS(0), false, NEED) }.map_err(|e| {
        anyhow!(
            "OpenDesktopW(\"{name}\") 失败：{e}（GetLastError={:#x}）",
            e.code().0
        )
    })
}

/// 把当前线程换到某个桌面：必须在**创建任何窗口之前**调用，否则失败（ERROR_BUSY=170）。
pub fn set_thread(hdesk: HDESK) -> Result<()> {
    // SAFETY: hdesk 由 open() 得到且调用方保证存活。
    unsafe { SetThreadDesktop(hdesk) }.map_err(|e| anyhow!("SetThreadDesktop 失败：{e}"))
}

/// 名字是不是安全桌面（不是 Default、也不是空）。
pub fn is_secure(name: &str) -> bool {
    !name.is_empty() && !name.eq_ignore_ascii_case("Default")
}
