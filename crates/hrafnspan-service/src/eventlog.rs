//! Windows 事件日志写入。
//!
//! 服务模式下没有控制台（SCM 启动的进程 stdout 直接被丢弃），「服务起没起来、helper 崩过几次」只能靠事件日志。
//! 不做消息表（.mc 需额外资源编译与消息 DLL），事件正文放在插入字符串里，事件查看器的「详细信息」页可见。

use std::path::Path;
use windows::core::PCWSTR;
use windows::Win32::System::EventLog::{
    DeregisterEventSource, RegisterEventSourceW, ReportEventW, EVENTLOG_ERROR_TYPE,
    EVENTLOG_INFORMATION_TYPE, EVENTLOG_WARNING_TYPE,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE, REG_DWORD,
    REG_OPTION_NON_VOLATILE, REG_SZ,
};

/// 事件源名称。安装时写进注册表，写入事件时用它打开日志句柄。
pub const SOURCE_NAME: &str = "HrafnspanService";

pub const EVENT_INSTALL: u32 = 1000;
pub const EVENT_SERVICE_STARTED: u32 = 1001;
pub const EVENT_SERVICE_STOPPED: u32 = 1002;
pub const EVENT_HELPER_SPAWNED: u32 = 1003;
pub const EVENT_HELPER_EXITED: u32 = 1004;
pub const EVENT_HELPER_GIVE_UP: u32 = 1005;
pub const EVENT_SERVICE_ERROR: u32 = 1006;

#[derive(Debug, Clone, Copy)]
pub enum Level {
    Error,
    Warning,
    Info,
}

impl Level {
    fn as_type(self) -> windows::Win32::System::EventLog::REPORT_EVENT_TYPE {
        match self {
            Level::Error => EVENTLOG_ERROR_TYPE,
            Level::Warning => EVENTLOG_WARNING_TYPE,
            Level::Info => EVENTLOG_INFORMATION_TYPE,
        }
    }
}

/// 写一条事件。失败只打 stderr 级别的 tracing 日志，绝不因为观测失败影响服务本身。
pub fn log(level: Level, event_id: u32, message: &str) {
    let source = wide(SOURCE_NAME);
    let text = wide(message);
    // SAFETY: 两个缓冲区都是本函数内的 NUL 结尾 Vec<u16>，在调用期间有效；
    // 事件日志句柄在写完立刻注销，不跨线程共享。
    let result = unsafe {
        match RegisterEventSourceW(PCWSTR::null(), PCWSTR(source.as_ptr())) {
            Ok(handle) => {
                let strings = [PCWSTR(text.as_ptr())];
                let r = ReportEventW(
                    handle,
                    level.as_type(),
                    0,
                    event_id,
                    None,
                    0,
                    Some(&strings),
                    None,
                );
                let _ = DeregisterEventSource(handle);
                r
            }
            Err(e) => Err(e),
        }
    };
    if let Err(e) = result {
        tracing::warn!(event = "eventlog_failed", event_id, error = %e, "写事件日志失败（常见原因是未注册事件源或权限不足）");
    }
}

/// 注册事件源（--install 时调用，需要管理员）。
/// 只写 EventMessageFile 与 TypesSupported：没有消息 DLL 时事件查看器显示「找不到该事件的说明」，但插入字符串仍可见。
pub fn register_source(exe: &Path) -> std::io::Result<()> {
    let sub = format!(r"SYSTEM\CurrentControlSet\Services\EventLog\Application\{SOURCE_NAME}");
    let sub_w = wide(&sub);
    let mut key = HKEY::default();
    // SAFETY: 子键名以 NUL 结尾；出参 key 是有效槽位；安全属性传 None 表示默认 DACL（管理员可写）。
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(sub_w.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut key,
            None,
        )
    };
    if rc.is_err() {
        return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
    }

    let result = (|| -> std::io::Result<()> {
        let message_file = wide_bytes(&exe.to_string_lossy());
        let name = wide("EventMessageFile");
        // SAFETY: key 由上面的 RegCreateKeyExW 打开且有效；数据是 UTF-16LE 字节串，长度按字节给。
        let rc = unsafe {
            RegSetValueExW(
                key,
                PCWSTR(name.as_ptr()),
                None,
                REG_SZ,
                Some(&message_file),
            )
        };
        if rc.is_err() {
            return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
        }
        // TypesSupported = 错误(1) | 警告(2) | 信息(4) = 7
        let types = 7u32.to_le_bytes();
        let name = wide("TypesSupported");
        // SAFETY: 同上面一次写入；REG_DWORD 固定 4 字节。
        let rc =
            unsafe { RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_DWORD, Some(&types)) };
        if rc.is_err() {
            return Err(std::io::Error::from_raw_os_error(rc.0 as i32));
        }
        Ok(())
    })();

    // SAFETY: key 是上面成功打开的句柄，只关闭一次。
    let _ = unsafe { RegCloseKey(key) };
    result
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_bytes(s: &str) -> Vec<u8> {
    s.encode_utf16()
        .chain(std::iter::once(0))
        .flat_map(|u| u.to_le_bytes())
        .collect()
}
