//! 控制命名管道：agent ↔ SYSTEM 助手之间的输入、SAS、统计与停止信号。
//! 线上格式（len = 1 + 载荷长度，小端）：
//! ```text
//!     +--------+--------+-------------------+
//!     | len u32| kind u8| postcard 载荷     |
//!     +--------+--------+-------------------+
//! ```
//! 读 4 字节即可知道整帧长度；单帧上限 64 KiB，超过即断开，不分配可拖死 SYSTEM 助手的缓冲。
//! 安全：管道 ACL 只给 SYSTEM 与当前交互用户（与共享内存同一套 SDDL）；对端身份取内核记录（GetNamedPipeClientProcessId
//! + QueryFullProcessImageNameW）交给 verify 回调，Hello 里自称的 PID 只作交叉校验。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_PIPE_CONNECTED, GENERIC_READ, GENERIC_WRITE,
    HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, PeekNamedPipe,
    PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES,
    PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};

/// 单帧上限（含 kind 字节）。
pub const MAX_FRAME: usize = 64 * 1024;
/// 管道名称前缀。
pub const PIPE_PREFIX: &str = r"\\.\pipe\Hrafnspan.SecureCtl";

/// 服务端校验回调：对端 pid + 映像路径，返回是否放行（别名只为可读性，调用方直接写闭包）。
pub type VerifyFn = Arc<dyn Fn(u32, &str) -> bool + Send + Sync>;

/// 请求类消息的 kind。
pub const KIND_HELLO: u8 = 1;
pub const KIND_INPUT: u8 = 2;
pub const KIND_SAS: u8 = 3;
pub const KIND_STOP: u8 = 4;
pub const KIND_BYE: u8 = 5;
/// 应答类消息的 kind（与请求的编号错开，便于日志里一眼区分方向）。
pub const KIND_HELLO_ACK: u8 = 11;
pub const KIND_ACK: u8 = 12;
pub const KIND_SAS_RESULT: u8 = 13;
pub const KIND_STATS: u8 = 14;
pub const KIND_BYE_REPLY: u8 = 15;

/// 管道名：\\.\pipe\Hrafnspan.SecureCtl.<session>.<nonce>；与共享内存同一套 nonce，每个 episode 一个新名字。
pub fn pipe_name(session: u32, nonce: u64) -> String {
    format!("{PIPE_PREFIX}.{session}.{nonce:x}")
}

/// 一条输入事件：管道协议是本地提权边界两侧的私有约定，不绑会进化的网络协议，只保留串流需要的字段。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Input {
    /// 绝对坐标（画面像素，左上角原点）。
    MoveAbs { x: i32, y: i32 },
    /// 相对移动（游戏/无光标场景）。
    MoveRel { dx: i32, dy: i32 },
    /// button: 0=左 1=右 2=中。
    Button { button: u8, down: bool },
    /// 滚轮：正=向上，单位是 WHEEL_DELTA 的倍数（120）。
    Wheel { delta: i32 },
    /// 键盘：vk 是 Windows 虚拟键码。
    Key { vk: u16, down: bool },
    /// 一段文本（逐 UTF-16 码点走 KEYEVENTF_UNICODE）。
    Text(String),
    /// Physical keyboard event, preserving extended/scancode semantics.
    KeyScan {
        vk: u16,
        scan: u16,
        extended: bool,
        down: bool,
    },
}

/// agent → 助手。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Msg {
    /// 握手：自称 PID 与 exe 路径（服务端会用内核记录的信息再次校验）。
    Hello { client_pid: u32, client_exe: String },
    /// 一批输入（按 seq 回 Ack；助手保证按序注入）。
    Input { seq: u32, items: Vec<Input> },
    /// 发送 Ctrl+Alt+Del。
    Sas {},
    /// 请求助手退出（安全桌面还可能在，但本 episode 结束）。
    Stop {},
    /// 礼貌关闭（助手回 Bye 后断开）。
    Bye {},
}

/// 助手 → agent。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    /// 握手应答：告诉 agent 共享内存的会话/nonce、画面尺寸、是否在安全桌面上。
    HelloAck {
        session: u32,
        nonce: u64,
        width: u32,
        height: u32,
        secure: bool,
    },
    /// 某个 seq 的输入已注入。
    Ack { seq: u32 },
    /// SAS 结果。失败原因写在这里（不记录按键内容）。
    Sas { ok: bool, error: Option<String> },
    /// 每秒一次的心跳统计。
    Stats {
        fps: u16,
        avg_capture_us: u32,
        dropped: u32,
    },
    /// 助手即将退出。
    Bye {},
}

impl Msg {
    pub fn kind(&self) -> u8 {
        match self {
            Msg::Hello { .. } => KIND_HELLO,
            Msg::Input { .. } => KIND_INPUT,
            Msg::Sas {} => KIND_SAS,
            Msg::Stop {} => KIND_STOP,
            Msg::Bye {} => KIND_BYE,
        }
    }

    /// 编成完整帧（含长度前缀）。
    pub fn encode(&self) -> Result<Vec<u8>> {
        let payload = postcard::to_allocvec(self)
            .map_err(|e| anyhow!("postcard 编码 Msg(kind={}) 失败：{e}", self.kind()))?;
        encode_frame(self.kind(), &payload)
    }

    pub fn decode(kind: u8, payload: &[u8]) -> Result<Self> {
        match kind {
            KIND_HELLO | KIND_INPUT | KIND_SAS | KIND_STOP | KIND_BYE => {
                postcard::from_bytes(payload).map_err(|e| {
                    anyhow!(
                        "postcard 解码 Msg(kind={kind}) 失败：{e}（载荷 {} 字节）",
                        payload.len()
                    )
                })
            }
            other => Err(anyhow!("未知的请求类型 kind={other}")),
        }
    }
}

impl Reply {
    pub fn kind(&self) -> u8 {
        match self {
            Reply::HelloAck { .. } => KIND_HELLO_ACK,
            Reply::Ack { .. } => KIND_ACK,
            Reply::Sas { .. } => KIND_SAS_RESULT,
            Reply::Stats { .. } => KIND_STATS,
            Reply::Bye {} => KIND_BYE_REPLY,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let payload = postcard::to_allocvec(self)
            .map_err(|e| anyhow!("postcard 编码 Reply(kind={}) 失败：{e}", self.kind()))?;
        encode_frame(self.kind(), &payload)
    }

    pub fn decode(kind: u8, payload: &[u8]) -> Result<Self> {
        match kind {
            KIND_HELLO_ACK | KIND_ACK | KIND_SAS_RESULT | KIND_STATS | KIND_BYE_REPLY => {
                postcard::from_bytes(payload).map_err(|e| {
                    anyhow!(
                        "postcard 解码 Reply(kind={kind}) 失败：{e}（载荷 {} 字节）",
                        payload.len()
                    )
                })
            }
            other => Err(anyhow!("未知的应答类型 kind={other}")),
        }
    }
}

/// 纯函数：把 kind + 载荷编成一帧（长度前缀 = 1 + 载荷长度）。
pub fn encode_frame(kind: u8, payload: &[u8]) -> Result<Vec<u8>> {
    let total = 1usize
        .checked_add(payload.len())
        .ok_or_else(|| anyhow!("载荷长度溢出"))?;
    if total > MAX_FRAME {
        return Err(anyhow!("帧过大：{total} > 上限 {MAX_FRAME} 字节"));
    }
    let mut out = Vec::with_capacity(4 + total);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(payload);
    Ok(out)
}

/// 纯函数：解一帧。buf 必须正好是一帧（4 字节长度 + 1 字节 kind + 载荷）——多读或少读都属于帧边界错位。
pub fn decode_frame(buf: &[u8]) -> Result<(u8, Vec<u8>)> {
    if buf.len() < 4 {
        return Err(anyhow!("帧头不足 4 字节（收到 {}）", buf.len()));
    }
    let total = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
    if total == 0 {
        return Err(anyhow!("帧长度 0 非法"));
    }
    if total > MAX_FRAME {
        return Err(anyhow!("帧长度 {total} 超过上限 {MAX_FRAME}"));
    }
    if buf.len() != 4 + total {
        return Err(anyhow!(
            "帧长度字段说 {total} 字节，实际给了 {} 字节",
            buf.len() - 4
        ));
    }
    Ok((buf[4], buf[5..].to_vec()))
}
// ===== Windows 句柄与帧 I/O =====

/// 把 win32 错误码从 HRESULT 里剥出来：windows-rs 把 BOOL 型 API 的失败包成 HRESULT_FROM_WIN32(0x8007xxxx)，直接比 ERROR_* 永远不等。
fn win32_code(e: &windows::core::Error) -> u32 {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 {
        hr & 0xFFFF
    } else {
        hr
    }
}

fn is_code(e: &windows::core::Error, code: u32) -> bool {
    win32_code(e) == code
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 一个已建立的管道连接。Drop 关句柄。
/// 读写走 PeekNamedPipe 轮询 + 5ms 睡眠：同步模式的 ReadFile 会无限阻塞，助手主循环还要每 1s 发 Stats。
struct Pipe {
    handle: HANDLE,
}

// SAFETY: Pipe 独占一个 HANDLE，Drop 里只关一次；句柄本身没有线程亲和性，
// 放进接受线程/调用线程都安全。不加这一条，CtlConn 就送不进 mpsc 通道。
unsafe impl Send for Pipe {}

impl Pipe {
    fn new(handle: HANDLE) -> Result<Self> {
        if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
            return Err(anyhow!("管道句柄无效"));
        }
        Ok(Self { handle })
    }

    /// 以客户端身份打开一个已有的管道实例。
    fn open(name: &str) -> Result<Self> {
        let name_w = wide(name);
        // SAFETY: name_w 以 NUL 结尾且活到调用结束；无模板句柄、无安全属性。
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name_w.as_ptr()),
                GENERIC_READ.0 | GENERIC_WRITE.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        };
        match handle {
            Ok(h) => Self::new(h),
            Err(e) => Err(anyhow!("打开管道 {name} 失败（{}）：{e}", win32_code(&e))),
        }
    }

    /// 管道里现在有多少字节可读。
    fn available(&self) -> Result<u32> {
        let mut avail = 0u32;
        // SAFETY: 只查字节数不取数据；avail 是本函数栈上的出参。
        unsafe { PeekNamedPipe(self.handle, None, 0, None, Some(&mut avail), None) }
            .map_err(|e| anyhow!("PeekNamedPipe 失败（{}）：{e}", win32_code(&e)))?;
        Ok(avail)
    }

    /// 在 deadline 前读满 buf。
    /// Ok(false) 只表示一个字节都没等到；读到一部分却超时属于帧边界错位，必须报错。
    fn read_exact_by(&self, buf: &mut [u8], deadline: Instant) -> Result<bool> {
        let mut got = 0usize;
        while got < buf.len() {
            let avail = self.available()?;
            if avail == 0 {
                if Instant::now() >= deadline {
                    if got == 0 {
                        return Ok(false);
                    }
                    return Err(anyhow!("读超时：只读到 {got}/{} 字节", buf.len()));
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let want = (avail as usize).min(buf.len() - got);
            let mut read = 0u32;
            // SAFETY: 切片长度即本次可写长度；read 是本函数栈上的出参。
            unsafe {
                ReadFile(
                    self.handle,
                    Some(&mut buf[got..got + want]),
                    Some(&mut read),
                    None,
                )
            }
            .map_err(|e| anyhow!("ReadFile 失败（{}）：{e}", win32_code(&e)))?;
            if read == 0 {
                return Err(anyhow!("对端已关闭（读到 0 字节）"));
            }
            got += read as usize;
        }
        Ok(true)
    }

    /// 读一整帧。Ok(None) 表示超时（一个字节都没来）。
    fn read_frame(&self, timeout: Duration) -> Result<Option<(u8, Vec<u8>)>> {
        let deadline = Instant::now() + timeout;
        let mut head = [0u8; 4];
        if !self.read_exact_by(&mut head, deadline)? {
            return Ok(None);
        }
        let total = u32::from_le_bytes(head) as usize;
        if total == 0 || total > MAX_FRAME {
            return Err(anyhow!("帧长度 {total} 非法（上限 {MAX_FRAME}）"));
        }
        let mut body = vec![0u8; total];
        if !self.read_exact_by(&mut body, deadline)? {
            return Err(anyhow!("帧体读超时（期望 {total} 字节）"));
        }
        let mut frame = Vec::with_capacity(4 + total);
        frame.extend_from_slice(&head);
        frame.extend_from_slice(&body);
        decode_frame(&frame).map(Some)
    }

    fn write_all(&self, buf: &[u8]) -> Result<()> {
        let mut off = 0usize;
        while off < buf.len() {
            let mut written = 0u32;
            // SAFETY: 切片长度即写入长度；written 是本函数栈上的出参。
            unsafe { WriteFile(self.handle, Some(&buf[off..]), Some(&mut written), None) }
                .map_err(|e| anyhow!("WriteFile 失败（{}）：{e}", win32_code(&e)))?;
            if written == 0 {
                return Err(anyhow!("对端已关闭（写入 0 字节）"));
            }
            off += written as usize;
        }
        Ok(())
    }
}

impl Drop for Pipe {
    fn drop(&mut self) {
        // SAFETY: 句柄由本结构体独占，只关一次。
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 把 SDDL 变成 SECURITY_ATTRIBUTES；返回的 psd 由调用方 LocalFree。
fn security_attributes(sddl: &str) -> Result<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    use windows::core::HSTRING;
    let wide = HSTRING::from(sddl);
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: 出参是本函数栈上变量；psd 由 LocalAlloc 分配，调用方用完 LocalFree。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &wide,
            SDDL_REVISION_1,
            &mut psd,
            None,
        )
        .map_err(|e| {
            anyhow!("ConvertStringSecurityDescriptorToSecurityDescriptorW 失败：{e}（SDDL={sddl}）")
        })?;
    }
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: psd.0,
        bInheritHandle: false.into(),
    };
    Ok((sa, psd))
}

/// 建一个管道实例（未连接状态）。
fn create_instance(name: &str, sddl: &str) -> Result<Pipe> {
    let (sa, psd) = security_attributes(sddl)?;
    let name_w = wide(name);
    // SAFETY: name_w 以 NUL 结尾并活到调用结束；sa/psd 在调用期间有效。
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(name_w.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sa as *const SECURITY_ATTRIBUTES),
        )
    };
    // 失败时先读 GetLastError 再 LocalFree：LocalFree 会覆盖 last error。
    let err = if handle == INVALID_HANDLE_VALUE || handle.is_invalid() {
        // SAFETY: 紧跟在失败的 API 之后读，不会有别的调用插入。
        Some(unsafe { GetLastError() })
    } else {
        None
    };
    // SAFETY: psd 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配。
    unsafe {
        let _ = LocalFree(Some(HLOCAL(psd.0)));
    }
    if let Some(code) = err {
        return Err(anyhow!(
            "CreateNamedPipeW({name}) 失败：GetLastError=0x{:08X}",
            code.0
        ));
    }
    Pipe::new(handle)
}

/// 服务端的管道 DACL：SYSTEM + 该会话的登录用户（解析不出用户时退到 SY/BA/IU，真正的准入判据仍是 verify 与 Hello 交叉校验）。
/// 0x12019b = 读写数据 + READ_CONTROL + SYNCHRONIZE，不含 FILE_CREATE_PIPE_INSTANCE（否则普通用户可往该名字加实例）。
fn server_sddl(session: u32) -> String {
    match crate::token::session_user_sid(session) {
        Some(sid)
            if !sid.is_empty() && sid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
        {
            format!("D:(A;;0x12019b;;;SY)(A;;0x12019b;;;{sid})")
        }
        _ => "D:(A;;0x12019b;;;SY)(A;;0x12019b;;;BA)(A;;0x12019b;;;IU)".to_string(),
    }
}

// ===== 服务端 =====

/// 一个通过校验的连接。
pub struct CtlConn {
    pipe: Pipe,
    peer_pid: u32,
    peer_exe: String,
}

impl CtlConn {
    /// 对端 pid（内核记录，不是 Hello 里自称的）。
    pub fn peer_pid(&self) -> u32 {
        self.peer_pid
    }

    /// 对端映像全路径（内核记录）。
    pub fn peer_exe(&self) -> &str {
        &self.peer_exe
    }

    /// 收一条请求。Ok(None) 表示超时。
    pub fn recv(&self, timeout: Duration) -> Result<Option<Msg>> {
        match self.pipe.read_frame(timeout)? {
            Some((kind, payload)) => Msg::decode(kind, &payload).map(Some),
            None => Ok(None),
        }
    }

    /// 发一条应答。
    pub fn send(&self, reply: &Reply) -> Result<()> {
        let frame = reply.encode()?;
        self.pipe.write_all(&frame)
    }
}

/// 控制管道服务端：后台线程循环 accept，调用方只面对 accept_with_timeout。
pub struct CtlServer {
    name: String,
    listening: Arc<AtomicBool>,
    rx: Receiver<CtlConn>,
    handle: Option<JoinHandle<()>>,
}

impl CtlServer {
    /// 建服务端；verify 入参是内核记录的客户端 pid 与映像全路径，返回 false 立即断开。
    pub fn create<F>(session: u32, nonce: u64, verify: F) -> Result<Self>
    where
        F: Fn(u32, &str) -> bool + Send + Sync + 'static,
    {
        let name = pipe_name(session, nonce);
        let sddl = server_sddl(session);
        // 先把第一个实例建出来：create 返回之后客户端应当能立刻连上，
        // 否则 agent 侧要么重试要么报"管道不存在"，多一层时序不确定性。
        let first = create_instance(&name, &sddl)?;
        let listening = Arc::new(AtomicBool::new(true));
        let (tx, rx) = mpsc::channel::<CtlConn>();
        let verify: VerifyFn = Arc::new(verify);
        let thread = {
            let name = name.clone();
            let sddl = sddl.clone();
            let listening = listening.clone();
            std::thread::Builder::new()
                .name(format!("ctl-accept-{session}-{nonce:x}"))
                .spawn(move || accept_loop(first, name, sddl, listening, verify, tx))
                .map_err(|e| anyhow!("起控制管道接受线程失败：{e}"))?
        };
        Ok(Self {
            name,
            listening,
            rx,
            handle: Some(thread),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// 等一个通过校验的连接；超时返回 None。
    pub fn accept_with_timeout(&self, timeout: Duration) -> Option<CtlConn> {
        self.rx.recv_timeout(timeout).ok()
    }

    /// 停止接受，并唤醒阻塞在 ConnectNamedPipe 里的线程。
    pub fn stop(&mut self) {
        self.listening.store(false, Ordering::SeqCst);
        // 唤醒手法：以客户端身份连一次，ConnectNamedPipe 就会返回。连不上说明线程
        // 还没走到 ConnectNamedPipe（或已有客户端占着实例），重试到 deadline。
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut woken = false;
        while Instant::now() < deadline {
            if Pipe::open(&self.name).is_ok() {
                woken = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if let Some(handle) = self.handle.take() {
            if woken {
                let _ = handle.join();
            }
            // 没唤醒成功就不 join：宁可留一个马上退出的线程，也不在 Drop 里永久阻塞。
        }
    }
}

impl Drop for CtlServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn accept_loop(
    first: Pipe,
    name: String,
    sddl: String,
    listening: Arc<AtomicBool>,
    verify: VerifyFn,
    tx: Sender<CtlConn>,
) {
    let mut next = Some(first);
    while listening.load(Ordering::SeqCst) {
        let pipe = match next.take() {
            Some(pipe) => pipe,
            None => match create_instance(&name, &sddl) {
                Ok(pipe) => pipe,
                Err(e) => {
                    eprintln!("[elevate] 建控制管道实例失败：{e:#}");
                    std::thread::sleep(Duration::from_millis(200));
                    continue;
                }
            },
        };
        // SAFETY: 同步（非 OVERLAPPED）模式下 lpoverlapped 必须是 NULL。
        let connected = unsafe { ConnectNamedPipe(pipe.handle, None) };
        if let Err(e) = connected {
            if is_code(&e, ERROR_PIPE_CONNECTED.0) {
                // 客户端在 ConnectNamedPipe 之前就连上了：正常路径，不算错误。
            } else if !listening.load(Ordering::SeqCst) {
                break;
            } else {
                eprintln!("[elevate] ConnectNamedPipe 失败（{}）：{e}", win32_code(&e));
                continue;
            }
        }
        if !listening.load(Ordering::SeqCst) {
            break;
        }
        match authenticate(pipe, verify.as_ref()) {
            Ok(conn) => {
                if tx.send(conn).is_err() {
                    // 调用方已经丢掉接收端，没有继续接受的意义。
                    break;
                }
            }
            Err(e) => eprintln!("[elevate] 拒绝控制管道连接：{e:#}"),
        }
    }
}

/// 用内核记录的信息校验对端，再读 Hello：先拿内核事实（pid / 映像路径）→ 读自称的 Hello → 跑 verify，不一致直接断。
fn authenticate(pipe: Pipe, verify: &(dyn Fn(u32, &str) -> bool + Send + Sync)) -> Result<CtlConn> {
    let mut pid = 0u32;
    // SAFETY: pid 是本函数栈上的出参。
    unsafe { GetNamedPipeClientProcessId(pipe.handle, &mut pid) }.map_err(|e| {
        anyhow!(
            "GetNamedPipeClientProcessId 失败（{}）：{e}",
            win32_code(&e)
        )
    })?;
    if pid == 0 {
        return Err(anyhow!("内核记录的客户端 pid 为 0，拒绝"));
    }
    let exe = process_image_path(pid)?;
    let (kind, payload) = pipe
        .read_frame(Duration::from_secs(5))?
        .ok_or_else(|| anyhow!("客户端 pid={pid} 在 5 秒内没有发 Hello"))?;
    let msg = Msg::decode(kind, &payload)?;
    let Msg::Hello {
        client_pid,
        client_exe,
    } = msg
    else {
        return Err(anyhow!("第一帧不是 Hello（kind={kind}），拒绝"));
    };
    if client_pid != pid {
        return Err(anyhow!(
            "Hello 自称 pid={client_pid}，内核记录 pid={pid}，拒绝"
        ));
    }
    if !client_exe.eq_ignore_ascii_case(&exe) {
        return Err(anyhow!(
            "Hello 自称 exe={client_exe}，内核记录 exe={exe}，拒绝"
        ));
    }
    if !verify(pid, &exe) {
        return Err(anyhow!("verify 拒绝 pid={pid} exe={exe}"));
    }
    Ok(CtlConn {
        pipe,
        peer_pid: pid,
        peer_exe: exe,
    })
}

fn process_image_path(pid: u32) -> Result<String> {
    // SAFETY: 句柄用完即关；buf 是本函数栈上的缓冲，长度按 NT 路径上限给。
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .map_err(|e| anyhow!("OpenProcess(pid={pid}) 失败（{}）：{e}", win32_code(&e)))?;
        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        result.map_err(|e| {
            anyhow!(
                "QueryFullProcessImageNameW(pid={pid}) 失败（{}）：{e}",
                win32_code(&e)
            )
        })?;
        Ok(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

// ===== 客户端 =====

/// agent 侧的控制管道客户端。
pub struct CtlClient {
    pipe: Pipe,
}

impl CtlClient {
    /// 在超时内连上（管道实例可能还没建好，按 50ms 重试）。
    pub fn connect(session: u32, nonce: u64, timeout: Duration) -> Result<Self> {
        let name = pipe_name(session, nonce);
        let deadline = Instant::now() + timeout;
        let mut last;
        loop {
            match Pipe::open(&name) {
                Ok(pipe) => return Ok(Self { pipe }),
                Err(e) => last = format!("{e:#}"),
            }
            if Instant::now() >= deadline {
                return Err(anyhow!("{timeout:?} 内没连上控制管道 {name}：{last}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn send(&self, msg: &Msg) -> Result<()> {
        let frame = msg.encode()?;
        self.pipe.write_all(&frame)
    }

    pub fn recv(&self, timeout: Duration) -> Result<Option<Reply>> {
        match self.pipe.read_frame(timeout)? {
            Some((kind, payload)) => Reply::decode(kind, &payload).map(Some),
            None => Ok(None),
        }
    }

    /// 发 Hello 并等 HelloAck。客户端最常用的一步，单独给个便捷方法，
    /// 免得每个调用点都把"发完等应答再判类型"抄一遍。
    pub fn handshake(&self, client_exe: &str, timeout: Duration) -> Result<Reply> {
        self.send(&Msg::Hello {
            client_pid: std::process::id(),
            client_exe: client_exe.to_string(),
        })?;
        match self.recv(timeout)? {
            Some(reply @ Reply::HelloAck { .. }) => Ok(reply),
            Some(other) => Err(anyhow!("握手期望 HelloAck，收到 {other:?}")),
            None => Err(anyhow!("握手超时：{timeout:?} 内没有 HelloAck")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    /// 每个测试用自己的 nonce，避免并行测试抢同一个管道名。
    static NEXT_NONCE: AtomicU64 = AtomicU64::new(1);
    fn nonce() -> u64 {
        NEXT_NONCE.fetch_add(1, Ordering::SeqCst)
    }

    fn self_exe() -> String {
        std::env::current_exe()
            .expect("当前进程路径可读")
            .display()
            .to_string()
    }

    #[test]
    fn pipe_name_is_per_episode() {
        assert_eq!(pipe_name(1, 0xAB), r"\\.\pipe\Hrafnspan.SecureCtl.1.ab");
        assert_ne!(pipe_name(1, 1), pipe_name(1, 2));
        assert_ne!(pipe_name(2, 1), pipe_name(1, 1));
    }

    #[test]
    fn frame_roundtrip() {
        let frame = encode_frame(KIND_SAS, b"abc").unwrap();
        assert_eq!(&frame[..4], &4u32.to_le_bytes());
        assert_eq!(frame[4], KIND_SAS);
        assert_eq!(decode_frame(&frame).unwrap(), (KIND_SAS, b"abc".to_vec()));
    }

    #[test]
    fn frame_rejects_bad_input() {
        assert!(decode_frame(&[]).is_err());
        assert!(decode_frame(&[1, 0, 0]).is_err());
        // 长度字段为 0。
        assert!(decode_frame(&0u32.to_le_bytes()).is_err());
        // 长度字段超上限。
        assert!(decode_frame(&((MAX_FRAME as u32) + 1).to_le_bytes()).is_err());
        // 长度字段说 6，实际只给 5。
        let mut short = encode_frame(KIND_INPUT, b"hello").unwrap();
        short.pop();
        assert!(decode_frame(&short).is_err());
        // 载荷 1 字节就顶到上限。
        assert!(encode_frame(KIND_INPUT, &vec![0u8; MAX_FRAME]).is_err());
        assert!(encode_frame(KIND_INPUT, &vec![0u8; MAX_FRAME - 1]).is_ok());
    }

    #[test]
    fn msg_and_reply_roundtrip() {
        let msgs = vec![
            Msg::Hello {
                client_pid: 42,
                client_exe: r"C:\x\agent.exe".to_string(),
            },
            Msg::Input {
                seq: 7,
                items: vec![
                    Input::MoveAbs { x: 1, y: 2 },
                    Input::MoveRel { dx: -3, dy: 4 },
                    Input::Button {
                        button: 0,
                        down: true,
                    },
                    Input::Wheel { delta: -120 },
                    Input::Key {
                        vk: 0x0D,
                        down: false,
                    },
                    Input::Text("密码".to_string()),
                ],
            },
            Msg::Sas {},
            Msg::Stop {},
            Msg::Bye {},
        ];
        for msg in msgs {
            let frame = msg.encode().unwrap();
            let (kind, payload) = decode_frame(&frame).unwrap();
            assert_eq!(kind, msg.kind());
            assert_eq!(Msg::decode(kind, &payload).unwrap(), msg);
        }
        let replies = vec![
            Reply::HelloAck {
                session: 1,
                nonce: 0xAB,
                width: 1920,
                height: 1200,
                secure: true,
            },
            Reply::Ack { seq: 3 },
            Reply::Sas {
                ok: false,
                error: Some("没有权限".to_string()),
            },
            Reply::Stats {
                fps: 20,
                avg_capture_us: 1234,
                dropped: 0,
            },
            Reply::Bye {},
        ];
        for reply in replies {
            let frame = reply.encode().unwrap();
            let (kind, payload) = decode_frame(&frame).unwrap();
            assert_eq!(kind, reply.kind());
            assert_eq!(Reply::decode(kind, &payload).unwrap(), reply);
        }
    }

    #[test]
    fn rejects_unknown_kind() {
        assert!(Msg::decode(99, b"").is_err());
        assert!(Reply::decode(1, b"").is_err());
        // 请求与应答的编号互不重叠，防止方向搞混后"能解出东西"。
        assert!(Reply::decode(KIND_INPUT, b"").is_err());
    }

    #[test]
    fn sddl_is_accepted_by_the_system() {
        let sddl = server_sddl(1);
        assert!(sddl.contains("SY"));
        let (sa, psd) = security_attributes(&sddl).expect("SDDL 必须能被系统解析");
        assert!(!psd.0.is_null());
        assert_eq!(
            sa.nLength,
            std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32
        );
        // SAFETY: psd 由 ConvertStringSecurityDescriptorToSecurityDescriptorW 分配。
        unsafe {
            let _ = LocalFree(Some(HLOCAL(psd.0)));
        }
    }

    #[test]
    fn pipe_roundtrip_hello_input_ack_stop() {
        let n = nonce();
        let me = std::process::id();
        let exe = self_exe();
        let accepted_exe = exe.clone();
        let server = CtlServer::create(1, n, move |pid, path| {
            pid == me && path.eq_ignore_ascii_case(&accepted_exe)
        })
        .expect("服务端创建失败");

        let client = std::thread::spawn(move || -> Result<()> {
            let client = CtlClient::connect(1, n, Duration::from_secs(2))?;
            let reply = client.handshake(&exe, Duration::from_secs(3))?;
            assert!(
                matches!(
                    reply,
                    Reply::HelloAck {
                        session: 1,
                        secure: true,
                        ..
                    }
                ),
                "握手应答不对：{reply:?}"
            );
            client.send(&Msg::Input {
                seq: 1,
                items: vec![Input::MoveAbs { x: 10, y: 20 }],
            })?;
            assert_eq!(
                client.recv(Duration::from_secs(3))?,
                Some(Reply::Ack { seq: 1 })
            );
            client.send(&Msg::Stop {})?;
            assert_eq!(client.recv(Duration::from_secs(3))?, Some(Reply::Bye {}));
            Ok(())
        });

        let conn = server
            .accept_with_timeout(Duration::from_secs(3))
            .expect("应该收到一个连接");
        assert_eq!(conn.peer_pid(), me);
        assert!(conn.peer_exe().eq_ignore_ascii_case(&self_exe()));
        conn.send(&Reply::HelloAck {
            session: 1,
            nonce: n,
            width: 1920,
            height: 1200,
            secure: true,
        })
        .unwrap();
        match conn
            .recv(Duration::from_secs(3))
            .unwrap()
            .expect("应有 Input")
        {
            Msg::Input { seq, items } => {
                assert_eq!(seq, 1);
                assert_eq!(items, vec![Input::MoveAbs { x: 10, y: 20 }]);
            }
            other => panic!("期望 Input，收到 {other:?}"),
        }
        conn.send(&Reply::Ack { seq: 1 }).unwrap();
        match conn
            .recv(Duration::from_secs(3))
            .unwrap()
            .expect("应有 Stop")
        {
            Msg::Stop {} => {}
            other => panic!("期望 Stop，收到 {other:?}"),
        }
        conn.send(&Reply::Bye {}).unwrap();
        client
            .join()
            .expect("客户端线程 panic")
            .expect("客户端逻辑失败");
        drop(conn);
    }

    #[test]
    fn verify_rejection_disconnects() {
        let n = nonce();
        let server = CtlServer::create(1, n, |_, _| false).expect("服务端创建失败");
        // 没有客户端时 accept 必须按超时返回 None，而不是一直等着。
        assert!(server
            .accept_with_timeout(Duration::from_millis(120))
            .is_none());
        let exe = self_exe();
        let client = std::thread::spawn(move || -> Result<()> {
            let client = CtlClient::connect(1, n, Duration::from_secs(2))?;
            // 自称信息必须与内核记录一致，否则会被更早的交叉校验挡掉；
            // 这里用真实 exe，专门测 verify 拒绝这一条。
            client.send(&Msg::Hello {
                client_pid: std::process::id(),
                client_exe: exe,
            })?;
            match client.recv(Duration::from_millis(800)) {
                Ok(None) | Err(_) => Ok(()),
                Ok(Some(other)) => Err(anyhow!("verify 拒绝后不该收到应答：{other:?}")),
            }
        });
        assert!(
            server
                .accept_with_timeout(Duration::from_millis(900))
                .is_none(),
            "verify 返回 false 时不该把连接交给业务层"
        );
        client
            .join()
            .expect("客户端线程 panic")
            .expect("客户端逻辑失败");
    }

    #[test]
    fn hello_spoofing_is_rejected() {
        let n = nonce();
        let server = CtlServer::create(1, n, |_, _| true).expect("服务端创建失败");
        let client = std::thread::spawn(move || -> Result<()> {
            let client = CtlClient::connect(1, n, Duration::from_secs(2))?;
            // 自称 pid 撒谎：服务端必须以内核记录为准并断开。
            client.send(&Msg::Hello {
                client_pid: std::process::id().wrapping_add(1),
                client_exe: String::new(),
            })?;
            match client.recv(Duration::from_millis(800)) {
                Ok(None) | Err(_) => Ok(()),
                Ok(Some(other)) => Err(anyhow!("撒谎的 Hello 不该被接受：{other:?}")),
            }
        });
        assert!(server
            .accept_with_timeout(Duration::from_millis(900))
            .is_none());
        client
            .join()
            .expect("客户端线程 panic")
            .expect("客户端逻辑失败");
    }
}
