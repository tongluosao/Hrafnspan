//! Windows 命名管道传输层：VIIPER 的 IPC 通道（控制命令 + HID 设备流）。
//!
//! VIIPER 的全部 API 连接（一条命令一条连接 + bus/{id}/{dev} 长连设备流）都从同一个监听器接入，
//! 把它换成命名管道后控制面与输入流同时变成 IPC，本机不再出现任何 API TCP 端口。
//!
//! 超时用 FILE_FLAG_OVERLAPPED + 手工 OVERLAPPED/事件实现（SetCommTimeouts 对管道无效）：
//! ReadFile/WriteFile 返回 ERROR_IO_PENDING 后 WaitForSingleObject(event, timeout)，超时则
//! CancelIoEx + GetOverlappedResult(bWait = TRUE) 把本次 I/O 收干净，保证返回后内核不再碰缓冲区。
//!
//! 线程安全：句柄可跨线程移动（PipeStream 实现 Send），但 Read/Write 都是 &mut self，
//! 同一时刻只有一个线程读写同一个流，因此复用同一个事件对象是安全的。

use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING, ERROR_PIPE_BUSY,
    ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE,
    OPEN_EXISTING,
};
use windows::Win32::System::Pipes::WaitNamedPipeW;
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};

/// WaitForSingleObject 的「无限等待」。windows-rs 没在 Foundation 里导出它。
const INFINITE: u32 = 0xFFFF_FFFF;

/// 管道路径前缀：VIIPER 侧用 \\.\pipe\<name> 的形式（winio.ListenPipe 要求）。
pub const PIPE_PREFIX: &str = r"\\.\pipe\";

/// 把裸名字（Hrafnspan.VIIPER.1.abcd1234）补全成完整管道路径；已是 \\.\pipe\... 或 \\?\pipe\... 的原样返回。
pub fn normalize_name(name: &str) -> String {
    if name.starts_with(r"\\.\pipe\") || name.starts_with(r"\\?\pipe\") {
        return name.to_string();
    }
    format!("{PIPE_PREFIX}{name}")
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn millis(d: Option<Duration>) -> u32 {
    match d {
        None => INFINITE,
        Some(d) => d.as_millis().min(u128::from(u32::MAX - 1)) as u32,
    }
}

/// 把 windows-rs 的 HRESULT 还原成 Win32 错误码（0x80070000 | code）：不还原时 ERROR_IO_PENDING
/// 是 0x800700E5 而非 997，直接比 997 永远不等，异步 I/O 排队会被当成失败。
fn win32_code(err: &windows::core::Error) -> u32 {
    let h = err.code().0 as u32;
    if h & 0xFFFF_0000 == 0x8007_0000 {
        h & 0xFFFF
    } else {
        h
    }
}

fn map_io_error(what: &str, err: &windows::core::Error) -> io::Error {
    let code = win32_code(err);
    if code == ERROR_BROKEN_PIPE.0 || code == ERROR_PIPE_NOT_CONNECTED.0 {
        // 对端关闭/断开：Read 侧表现为 EOF，Write 侧表现为 BrokenPipe。
        return io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("{what}命名管道失败：{err}"),
        );
    }
    io::Error::other(format!("{what}命名管道失败：{err}"))
}

/// 一条已连接的 Windows 命名管道（双向、字节模式）。
pub struct PipeStream {
    handle: HANDLE,
    /// 完整管道路径，只用于日志/错误信息。
    name: String,
    /// 每次 overlapped I/O 复用的手动重置事件。
    event: HANDLE,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
}

// SAFETY: 内核句柄是进程级对象；这里只有一个所有者（Drop 里各关一次），且读写都被
// &mut self 串行化。不实现 Sync：并发读同一管道没有意义。
unsafe impl Send for PipeStream {}

impl std::fmt::Debug for PipeStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PipeStream")
            .field("name", &self.name)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .finish()
    }
}

impl PipeStream {
    /// 打开 name（可带可不带 \\.\pipe\ 前缀），最多等 timeout；ERROR_FILE_NOT_FOUND 与
    /// ERROR_PIPE_BUSY 都算「稍后再试」（刚 spawn 的进程可能还没建管道，就绪探测依赖这个行为）。
    pub fn connect(name: &str, timeout: Duration) -> io::Result<Self> {
        let full = normalize_name(name);
        let wide_name = wide(&full);
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: wide_name 以 NUL 结尾且活到调用结束；其余都是值参数，
            // 没有安全属性结构，模板句柄为 None。
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(wide_name.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match opened {
                Ok(handle) => {
                    // SAFETY: 自动重置事件，无名，初始未触发；句柄由 PipeStream 关闭。
                    let event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
                        Ok(e) => e,
                        Err(e) => {
                            // SAFETY: handle 刚创建成功，只关一次。
                            unsafe {
                                let _ = CloseHandle(handle);
                            }
                            return Err(io::Error::other(format!("创建管道事件失败：{e}")));
                        }
                    };
                    return Ok(Self {
                        handle,
                        name: full,
                        event,
                        read_timeout: Some(timeout),
                        write_timeout: Some(timeout),
                    });
                }
                Err(err) => {
                    let code = win32_code(&err);
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("{} 毫秒内打不开命名管道 {full}：{err}", timeout.as_millis()),
                        ));
                    }
                    if code == ERROR_PIPE_BUSY.0 {
                        // 所有实例都在忙：等一个实例空出来（最多等到 deadline）。
                        let ms = millis(Some(remaining)).max(1);
                        // SAFETY: wide_name 以 NUL 结尾且有效；返回值是 BOOL，
                        // 失败就下一轮重试。
                        unsafe {
                            let _ = WaitNamedPipeW(PCWSTR(wide_name.as_ptr()), ms);
                        }
                    } else if code == ERROR_FILE_NOT_FOUND.0 {
                        // 服务端还没建管道：小睡后重试，别把启动窗口当成错误。
                        std::thread::sleep(remaining.min(Duration::from_millis(10)));
                    } else {
                        // 拒绝访问（ACL）等是真错误，重试没有意义。
                        return Err(io::Error::other(format!("打不开命名管道 {full}：{err}")));
                    }
                }
            }
        }
    }

    /// 完整管道路径（\\.\pipe\...）。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 设置读超时；None = 一直等（设备流用它）。
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) {
        self.read_timeout = timeout;
    }

    /// 设置写超时；None = 一直等。
    pub fn set_write_timeout(&mut self, timeout: Option<Duration>) {
        self.write_timeout = timeout;
    }

    pub fn read_timeout(&self) -> Option<Duration> {
        self.read_timeout
    }

    fn do_io(
        &self,
        is_write: bool,
        buf: &mut [u8],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        // 读方向天然是 &mut；写方向调用方只有 &[u8]，这里用裸指针统一入口，
        // 避免为了类型而做一次无意义的整块拷贝（也避免共享→可变的别名假设）。
        self.do_io_raw(is_write, buf.as_mut_ptr(), buf.len(), timeout)
    }

    fn do_io_shared(
        &self,
        is_write: bool,
        buf: &[u8],
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        self.do_io_raw(is_write, buf.as_ptr() as *mut u8, buf.len(), timeout)
    }

    fn do_io_raw(
        &self,
        is_write: bool,
        ptr: *mut u8,
        len: usize,
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        if len == 0 {
            return Ok(0);
        }
        let mut ov = OVERLAPPED {
            hEvent: self.event,
            ..Default::default()
        };
        // SAFETY: event 是本结构独占的有效句柄；重置失败说明句柄坏了，直接报错。
        unsafe {
            ResetEvent(self.event)
                .map_err(|e| io::Error::other(format!("重置管道事件失败：{e}")))?;
        }
        let mut transferred: u32 = 0;
        // SAFETY: buf 活到函数返回；ov 是栈上有效结构，其 hEvent 有效；在完成（或
        // 失败）之前我们不会返回，所以内核不会在返回后写这两个对象。
        let started = unsafe {
            if is_write {
                // SAFETY: 写方向内核只读 ptr..ptr+len；调用方保证这块内存在
                // 本次调用（含等待完成）期间有效。
                let slice = std::slice::from_raw_parts(ptr as *const u8, len);
                WriteFile(
                    self.handle,
                    Some(slice),
                    Some(&mut transferred),
                    Some(&mut ov),
                )
            } else {
                // SAFETY: 读方向内核会写 ptr..ptr+len；调用方给的是 &mut [u8]。
                let slice = std::slice::from_raw_parts_mut(ptr, len);
                ReadFile(
                    self.handle,
                    Some(slice),
                    Some(&mut transferred),
                    Some(&mut ov),
                )
            }
        };
        if let Err(err) = started {
            if win32_code(&err) != ERROR_IO_PENDING.0 {
                return Err(map_io_error(if is_write { "写" } else { "读" }, &err));
            }
            // SAFETY: ov 与 buf 在等待期间保持有效。
            let waited = unsafe { WaitForSingleObject(self.event, millis(timeout)) };
            if waited == WAIT_TIMEOUT {
                // 关键：超时后必须把这次 I/O 取消并等它真正结束，否则内核可能在
                // 我们返回之后往 buf/ov 里写——那是 use-after-free。
                // SAFETY: 参数就是本次未完成的 overlapped 请求。
                unsafe {
                    let _ = CancelIoEx(self.handle, Some(&ov));
                    let mut drained: u32 = 0;
                    let _ = GetOverlappedResult(self.handle, &ov, &mut drained, true);
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "{}命名管道超时（{} 毫秒）",
                        if is_write { "写" } else { "读" },
                        timeout.map(|d| d.as_millis()).unwrap_or(0)
                    ),
                ));
            }
            if waited != WAIT_OBJECT_0 {
                return Err(io::Error::other(format!(
                    "等待管道 I/O 完成返回 {waited:?}"
                )));
            }
            // SAFETY: 事件已触发，ov 是本次请求；bwait=false 只取结果。
            let mut got: u32 = 0;
            match unsafe { GetOverlappedResult(self.handle, &ov, &mut got, false) } {
                Ok(()) => return Ok(got as usize),
                Err(err) => {
                    if win32_code(&err) == ERROR_BROKEN_PIPE.0 && !is_write {
                        // 对端关了：读侧是 EOF（0 字节）。
                        return Ok(0);
                    }
                    return Err(map_io_error(if is_write { "写" } else { "读" }, &err));
                }
            }
        }
        Ok(transferred as usize)
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = self.read_timeout;
        self.do_io(false, buf, timeout)
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let timeout = self.write_timeout;
        self.do_io_shared(true, buf, timeout)
    }

    fn flush(&mut self) -> io::Result<()> {
        // 字节模式管道没有用户态缓冲；FlushFileBuffers 只是等对端读走。它没有
        // overlapped 版本，失败也不致命（对端可能已经关了），所以忽略错误。
        // SAFETY: handle 有效；这里有意忽略错误。
        unsafe {
            let _ = FlushFileBuffers(self.handle);
        }
        Ok(())
    }
}

impl Drop for PipeStream {
    fn drop(&mut self) {
        // SAFETY: 两个句柄都由本结构独占，各关一次；关闭顺序无关。
        unsafe {
            let _ = CloseHandle(self.handle);
            let _ = CloseHandle(self.event);
        }
    }
}

/// 进程内命名管道服务器（**只用于单测**）：用 CreateNamedPipeW 起一条单实例管道，跑完就关。
/// 客户端（CreateFileW + overlapped 读写）的真实语义——FILE_SHARE_NONE 被拒、ERROR_PIPE_BUSY、
/// 对端关闭即 EOF——在 mock 上验证不到。
#[cfg(all(test, windows))]
pub(crate) mod testpipe {
    use std::io;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile, PIPE_ACCESS_DUPLEX};
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    /// 每次连接把收到的字节原样回显，直到对端关闭。
    pub fn spawn_echo(name: &str, connections: usize) -> std::thread::JoinHandle<()> {
        let owned = name.to_string();
        std::thread::spawn(move || {
            for _ in 0..connections {
                let wide: Vec<u16> = owned.encode_utf16().chain(Some(0)).collect();
                // SAFETY: wide 活得比调用久；句柄由本线程关闭。
                let handle = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(wide.as_ptr()),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                        1,
                        4096,
                        4096,
                        0,
                        None,
                    )
                };
                assert_ne!(
                    handle,
                    windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                    "CreateNamedPipeW 失败（{}）：{}",
                    owned,
                    io::Error::last_os_error()
                );
                // 已连接时 ConnectNamedPipe 会返回 ERROR_PIPE_CONNECTED；忽略结果，
                // 真失败会由随后的 ReadFile 暴露出来。
                // SAFETY: handle 刚创建。
                let _ = unsafe { ConnectNamedPipe(handle, None) };
                echo_once(handle);
                // SAFETY: handle 由本线程独占。
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        })
    }

    /// 读一次请求（以 NUL 结尾），回一个固定的一行 JSON：证明请求/响应语义在管道与 TCP 上完全一致。
    pub fn spawn_reply_server(
        name: &str,
        reply: &'static str,
        connections: usize,
    ) -> std::thread::JoinHandle<()> {
        let owned = name.to_string();
        std::thread::spawn(move || {
            for _ in 0..connections {
                let wide: Vec<u16> = owned.encode_utf16().chain(Some(0)).collect();
                // SAFETY: wide 活得比调用久；句柄由本线程关闭。
                let handle = unsafe {
                    CreateNamedPipeW(
                        PCWSTR(wide.as_ptr()),
                        PIPE_ACCESS_DUPLEX,
                        PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                        1,
                        4096,
                        4096,
                        0,
                        None,
                    )
                };
                assert_ne!(
                    handle,
                    windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                    "CreateNamedPipeW 失败（{}）：{}",
                    owned,
                    io::Error::last_os_error()
                );
                // SAFETY: handle 刚创建；已连接时会返回 ERROR_PIPE_CONNECTED，忽略即可。
                let _ = unsafe { ConnectNamedPipe(handle, None) };

                let mut buf = [0u8; 512];
                let mut read: u32 = 0;
                // SAFETY: handle 有效；同步读。
                let r = unsafe { ReadFile(handle, Some(&mut buf), Some(&mut read), None) };
                if r.is_ok() {
                    let mut written: u32 = 0;
                    let mut payload = reply.as_bytes().to_vec();
                    payload.push(b'\n');
                    // SAFETY: 同上，写一行 JSON。
                    let _ = unsafe { WriteFile(handle, Some(&payload), Some(&mut written), None) };
                }
                // SAFETY: handle 由本线程独占。
                unsafe {
                    let _ = CloseHandle(handle);
                }
            }
        })
    }

    fn echo_once(handle: HANDLE) {
        let mut buf = [0u8; 512];
        let mut read: u32 = 0;
        // SAFETY: handle 有效；同步读（无 OVERLAPPED）。
        let r = unsafe { ReadFile(handle, Some(&mut buf), Some(&mut read), None) };
        if r.is_err() {
            return;
        }
        let mut written: u32 = 0;
        // SAFETY: 同上，写回同样的字节。
        let _ = unsafe {
            WriteFile(
                handle,
                Some(&buf[..read as usize]),
                Some(&mut written),
                None,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_name_adds_prefix_once() {
        assert_eq!(normalize_name("foo"), r"\\.\pipe\foo");
        assert_eq!(normalize_name(r"\\.\pipe\foo"), r"\\.\pipe\foo");
        assert_eq!(normalize_name(r"\\?\pipe\foo"), r"\\?\pipe\foo");
    }

    /// 真的走一遍内核：CreateNamedPipeW 起服务器 → 客户端 connect 写 → 读回显；
    /// 覆盖 mock 覆盖不到的 FILE_SHARE_NONE、管道路径解析与 overlapped 写入后同步读取的顺序。
    #[test]
    fn roundtrip_against_in_process_pipe_server() {
        // 不手写反斜杠：交给 normalize_name，避免测试字符串本身成为易错点。
        let name = normalize_name(&format!(
            "Hrafnspan.UnitTest.echo.{}.{:08x}",
            std::process::id(),
            0x600D_F00Du32
        ));
        let server = testpipe::spawn_echo(&name, 1);
        let mut pipe = PipeStream::connect(&name, Duration::from_secs(2))
            .unwrap_or_else(|e| panic!("连接进程内管道失败：{e}"));
        pipe.set_read_timeout(Some(Duration::from_secs(2)));

        pipe.write_all(b"hello-pipe").expect("写命名管道");
        let mut back = [0u8; 10];
        pipe.read_exact(&mut back).expect("读回显");
        assert_eq!(&back, b"hello-pipe");

        drop(pipe);
        server.join().expect("服务器线程不应 panic");
    }

    #[test]
    fn missing_pipe_times_out_without_hanging() {
        // 没人监听这条管道：connect 必须在超时后返回，而不是无限等待。
        let name = format!(
            r"\\.\pipe\Hrafnspan.UnitTest.{}.{:08x}",
            std::process::id(),
            0xDEAD_BEEFu32
        );
        let started = Instant::now();
        let err = PipeStream::connect(&name, Duration::from_millis(120)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "必须按超时返回，实际 {:?}",
            started.elapsed()
        );
    }
}
