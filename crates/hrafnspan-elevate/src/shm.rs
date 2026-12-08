//! 帧共享内存：SYSTEM 助手（生产）→ agent（消费）之间传整帧，不经过网络二次拷贝。
//! 布局：头部固定 128 字节小端，紧接 3 个 slot，每个 slot 前 16 字节是 seqlock 头：
//! ```text
//!     0                              128
//!     +-------------------------------+---------+---------------+---------+-----
//!     | header (128B)                 | seq(4B) | 像素 stride*h | seq(4B) | ...
//!     +-------------------------------+---------+---------------+---------+-----
//!                                     ^ slot 0                ^ slot 1
//! ```
//! 序号奇数=正在写，读完前后一致且为偶数才是完整帧——撕裂帧永不交给编码器。
//! 安全：段名在 Local 命名空间；DACL 只放 SYSTEM 与当前交互用户（Session 0 的服务要替 Session 1 的用户建段）。

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Memory::{
    CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
    FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
};

/// "ORSD"（Hrafnspan Secure Desktop），小端 u32。
pub const MAGIC: u32 = 0x4F52_5344;
pub const VERSION: u16 = 1;
/// 头部长度；slot 数据从这之后开始。
pub const HEADER_LEN: u16 = 128;
/// 三个 slot：生产者写第 n%3 个，消费者读时不会与生产者撞在同一块上。
pub const SLOT_COUNT: u16 = 3;
const MAX_REGION_LEN: usize = 64 * 1024 * 1024;
/// 每个 slot 前的 seqlock 头长度。
pub const SLOT_HEADER_LEN: usize = 16;

/// 头部字段偏移（全部小端）。
pub const OFF_MAGIC: usize = 0;
pub const OFF_VERSION: usize = 4;
pub const OFF_HEADER_LEN: usize = 6;
pub const OFF_SLOT_COUNT: usize = 8;
pub const OFF_RESERVED: usize = 10;
pub const OFF_WIDTH: usize = 12;
pub const OFF_HEIGHT: usize = 16;
pub const OFF_STRIDE: usize = 20;
pub const OFF_FRAME_ID: usize = 24;
pub const OFF_TIMESTAMP_US: usize = 32;
pub const OFF_STATE: usize = 40;
pub const OFF_ERROR_CODE: usize = 44;

/// 状态机：0=init（段建好、助手还在采第一帧）、1=live、2=stopping、3=error。
pub const STATE_INIT: u32 = 0;
pub const STATE_LIVE: u32 = 1;
pub const STATE_STOPPING: u32 = 2;
pub const STATE_ERROR: u32 = 3;

/// 错误码：连续全零帧（安全桌面不可采集）。0 表示没有错误。
pub const ERROR_BLANK_FRAMES: u32 = 1;

/// 段名：Local\Hrafnspan.SecureFrame.<session>.<nonce>（nonce 为不带前导零的小写十六进制）；
/// 格式只能在这里定义，否则两侧会各建一块名字不同、都「成功」的段。
pub fn shm_name(session: u32, nonce: u64) -> String {
    format!("Local\\Hrafnspan.SecureFrame.{session}.{nonce:x}")
}

/// 一个版本号 + 尺寸的只读快照（agent 用它在建解码器前问一次画面规格）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub slot_count: u16,
    pub state: u32,
}

impl FrameInfo {
    /// 一帧像素的字节数（不含 slot 头）。
    pub fn frame_bytes(&self) -> usize {
        self.stride as usize * self.height as usize
    }
}

/// 一帧完整画面（BGRA，自上而下，行距 stride）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub frame_id: u64,
    pub timestamp_us: u64,
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub pixels: Vec<u8>,
}

/// 段总长度：header + slot_count * (16 + stride*height)。
pub fn region_len(stride: u32, height: u32) -> usize {
    HEADER_LEN as usize
        + SLOT_COUNT as usize * (SLOT_HEADER_LEN + stride as usize * height as usize)
}

fn bounded_region_len(stride: u32, height: u32) -> Option<usize> {
    let frame = (stride as usize).checked_mul(height as usize)?;
    let len = frame
        .checked_add(SLOT_HEADER_LEN)?
        .checked_mul(SLOT_COUNT as usize)?
        .checked_add(HEADER_LEN as usize)?;
    (len <= MAX_REGION_LEN).then_some(len)
}

/// 第 slot 个 slot 的起始偏移。
pub fn slot_offset(slot: usize, stride: u32, height: u32) -> usize {
    HEADER_LEN as usize + slot * (SLOT_HEADER_LEN + stride as usize * height as usize)
}

/// 把头部写成初始值。纯函数（只碰字节），便于单测断言字段偏移。
pub fn encode_header(width: u32, height: u32, stride: u32, slot_count: u16) -> [u8; 128] {
    let mut buf = [0u8; 128];
    buf[OFF_MAGIC..OFF_MAGIC + 4].copy_from_slice(&MAGIC.to_le_bytes());
    buf[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(&VERSION.to_le_bytes());
    buf[OFF_HEADER_LEN..OFF_HEADER_LEN + 2].copy_from_slice(&HEADER_LEN.to_le_bytes());
    buf[OFF_SLOT_COUNT..OFF_SLOT_COUNT + 2].copy_from_slice(&slot_count.to_le_bytes());
    buf[OFF_WIDTH..OFF_WIDTH + 4].copy_from_slice(&width.to_le_bytes());
    buf[OFF_HEIGHT..OFF_HEIGHT + 4].copy_from_slice(&height.to_le_bytes());
    buf[OFF_STRIDE..OFF_STRIDE + 4].copy_from_slice(&stride.to_le_bytes());
    // 其余字节（frame_id / timestamp / state / error / 保留位）保持为 0。
    buf
}

/// 校验一段头部字节是否是本版本、尺寸自洽的 ORSD 头。返回 None 表示不认识。
fn parse_header(buf: &[u8]) -> Option<(FrameInfo, u64, u64)> {
    if buf.len() < HEADER_LEN as usize {
        return None;
    }
    let magic = u32::from_le_bytes(buf[OFF_MAGIC..OFF_MAGIC + 4].try_into().ok()?);
    let version = u16::from_le_bytes(buf[OFF_VERSION..OFF_VERSION + 2].try_into().ok()?);
    let header_len = u16::from_le_bytes(buf[OFF_HEADER_LEN..OFF_HEADER_LEN + 2].try_into().ok()?);
    let slot_count = u16::from_le_bytes(buf[OFF_SLOT_COUNT..OFF_SLOT_COUNT + 2].try_into().ok()?);
    if magic != MAGIC || version != VERSION || header_len != HEADER_LEN || slot_count != SLOT_COUNT
    {
        return None;
    }
    let width = u32::from_le_bytes(buf[OFF_WIDTH..OFF_WIDTH + 4].try_into().ok()?);
    let height = u32::from_le_bytes(buf[OFF_HEIGHT..OFF_HEIGHT + 4].try_into().ok()?);
    let stride = u32::from_le_bytes(buf[OFF_STRIDE..OFF_STRIDE + 4].try_into().ok()?);
    let frame_id = u64::from_le_bytes(buf[OFF_FRAME_ID..OFF_FRAME_ID + 8].try_into().ok()?);
    let ts = u64::from_le_bytes(
        buf[OFF_TIMESTAMP_US..OFF_TIMESTAMP_US + 8]
            .try_into()
            .ok()?,
    );
    if width == 0 || height == 0 || stride < width.checked_mul(4)? || stride % 4 != 0 {
        return None;
    }
    let state = u32::from_le_bytes(buf[OFF_STATE..OFF_STATE + 4].try_into().ok()?);
    Some((
        FrameInfo {
            width,
            height,
            stride,
            slot_count,
            state,
        },
        frame_id,
        ts,
    ))
}

/// SDDL：只允许 SYSTEM 与指定用户 SID 完全访问——服务进程令牌是 SYSTEM，用默认 DACL 会拒绝用户会话里的 agent。
fn sddl_for_user(user_sid: &str) -> Result<String> {
    // SID 只由字母数字和 '-' 组成；把这些字符之外的任何东西放进去都等于
    // 允许一个畸形 SDDL 改变 DACL 语义（例如多塞一个 ACE 把权限给 Everyone）。
    if user_sid.is_empty()
        || !user_sid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(anyhow!(
            "用户 SID 非法：{user_sid:?}（只接受 S-1-5-... 形式，防止 SDDL 注入）"
        ));
    }
    Ok(format!("D:(A;;GA;;;SY)(A;;GA;;;{user_sid})"))
}

/// 当前进程用户的安全标识符字符串（S-1-5-21-...）。
pub fn current_user_sid() -> Result<String> {
    use windows::Win32::Foundation::LocalFree;
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: 令牌句柄成对关闭；两次查询的输出缓冲都在本函数内分配/释放。
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| anyhow!("OpenProcessToken 失败：{e}"))?;
        let result = (|| -> Result<String> {
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            if needed == 0 {
                return Err(anyhow!("GetTokenInformation(TokenUser) 没给出缓冲区大小"));
            }
            let mut buf = vec![0u8; needed as usize];
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
            .map_err(|e| anyhow!("GetTokenInformation(TokenUser) 失败：{e}"))?;
            let user: &TOKEN_USER = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut raw = windows::core::PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut raw)
                .map_err(|e| anyhow!("ConvertSidToStringSidW 失败：{e}"))?;
            let text = raw.to_string().context("SID 字符串不是合法 UTF-16")?;
            let _ = LocalFree(Some(windows::Win32::Foundation::HLOCAL(raw.0.cast())));
            Ok(text)
        })();
        let _ = CloseHandle(token);
        result
    }
}

fn security_attributes(sddl: &str) -> Result<(SECURITY_ATTRIBUTES, PSECURITY_DESCRIPTOR)> {
    use windows::core::HSTRING;
    let wide = HSTRING::from(sddl);
    let mut psd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: 出参是本函数的栈上变量；psd 由 LocalAlloc 分配，调用方用完 LocalFree。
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

/// 生产端：助手创建段、写帧、写状态；Drop 时把状态置 stopping 再解除映射。
/// 状态描述「采集这一侧发生了什么」，只有生产者知道，消费者靠它区分「没新帧」与「采集挂了」。
pub struct FrameWriter {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    len: usize,
    stride: u32,
    height: u32,
    width: u32,
    /// 本地计数（映射里那份是给消费者看的，两者保持同步）。
    frame_id: u64,
}

// SAFETY: 句柄和映射视图在 Drop 里成对释放；FrameWriter 只会被一个线程使用，
// 这里放宽 Send 是为了能放进助手的主循环结构体里。
unsafe impl Send for FrameWriter {}

impl FrameWriter {
    /// 创建段。user_sid 是消费端用户的 SID 字符串。
    pub fn create(
        session: u32,
        nonce: u64,
        width: u32,
        height: u32,
        user_sid: &str,
    ) -> Result<Self> {
        let stride = width
            .checked_mul(4)
            .ok_or_else(|| anyhow!("宽度 {width} 溢出 stride 计算"))?;
        if width == 0 || height == 0 {
            return Err(anyhow!("共享内存尺寸非法：{width}x{height}"));
        }
        let len = bounded_region_len(stride, height).ok_or_else(|| {
            anyhow!("共享内存请求超过 64 MiB 上限（{width}x{height}），先缩放再建段")
        })?;
        let name = shm_name(session, nonce);
        let sddl = sddl_for_user(user_sid)?;
        let (sa, psd) = security_attributes(&sddl)?;
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();

        // SAFETY: sa 里的安全描述符在调用期间有效（psd 在本函数末尾才释放）；
        // 句柄/视图成对释放，失败路径也走同一段清理。
        let created = unsafe {
            CreateFileMappingW(
                windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                Some(&sa),
                PAGE_READWRITE,
                (len >> 32) as u32,
                (len & 0xFFFF_FFFF) as u32,
                PCWSTR(wide.as_ptr()),
            )
        };
        // SAFETY: psd 由转换函数分配，SA 已经用完。
        unsafe {
            let _ = windows::Win32::Foundation::LocalFree(Some(
                windows::Win32::Foundation::HLOCAL(psd.0),
            ));
        }
        let handle = created.with_context(|| {
            format!("CreateFileMappingW({name}) 失败（段名已被占用或 DACL 非法）")
        })?;
        let view = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len) };
        if view.Value.is_null() {
            // SAFETY: handle 是刚创建的有效句柄，只关一次。
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(anyhow!(
                "MapViewOfFile({name}, {len} 字节) 失败：{}",
                windows::core::Error::from_thread()
            ));
        }

        // SAFETY: view 覆盖 len 字节，全部由本函数独占（段刚建好）。
        unsafe {
            let base = view.Value as *mut u8;
            std::ptr::copy_nonoverlapping(
                encode_header(width, height, stride, SLOT_COUNT).as_ptr(),
                base,
                HEADER_LEN as usize,
            );
            // slot 头清零：seq=0 是"稳定"，消费者不会误读半帧。
            for slot in 0..SLOT_COUNT as usize {
                let off = slot_offset(slot, stride, height);
                std::ptr::write_bytes(
                    base.add(off),
                    0,
                    SLOT_HEADER_LEN + stride as usize * height as usize,
                );
            }
        }

        Ok(Self {
            handle,
            view,
            len,
            stride,
            height,
            width,
            frame_id: 0,
        })
    }

    fn base(&self) -> *mut u8 {
        self.view.Value as *mut u8
    }

    /// 写一帧。返回新的 frame_id（从 1 开始）。
    pub fn write(&mut self, pixels: &[u8], ts_us: u64) -> Result<u64> {
        let expected = self.stride as usize * self.height as usize;
        if pixels.len() != expected {
            return Err(anyhow!(
                "帧像素长度不符：{} != stride({})*height({}) = {expected}",
                pixels.len(),
                self.stride,
                self.height
            ));
        }
        let fid = self.frame_id + 1;
        let slot = (fid % SLOT_COUNT as u64) as usize;
        let off = slot_offset(slot, self.stride, self.height);
        // SAFETY: off 在段内、后面跟着 16 字节 slot 头 + stride*height 像素；frame_id/
        // timestamp 的头部偏移 24/32 满足 AtomicU64 的 8 字节对齐要求。
        unsafe {
            let seq = AtomicU32::from_ptr(self.base().add(off) as *mut u32);
            let cur = seq.load(Ordering::Relaxed);
            seq.store(cur.wrapping_add(1), Ordering::SeqCst);
            fence(Ordering::SeqCst);
            std::ptr::copy_nonoverlapping(
                pixels.as_ptr(),
                self.base().add(off + SLOT_HEADER_LEN),
                expected,
            );
            fence(Ordering::SeqCst);
            seq.store(cur.wrapping_add(2), Ordering::SeqCst);

            // 最后才发布 frame_id：消费者看到新 id 时，像素与序号都已经稳定。
            let header = self.base();
            AtomicU64::from_ptr(header.add(OFF_FRAME_ID) as *mut u64).store(fid, Ordering::SeqCst);
            AtomicU64::from_ptr(header.add(OFF_TIMESTAMP_US) as *mut u64)
                .store(ts_us, Ordering::SeqCst);
        }
        self.frame_id = fid;
        Ok(fid)
    }

    /// 写状态（0 init / 1 live / 2 stopping / 3 error）。error_code 只在 error 时有意义。
    pub fn set_state(&self, state: u32, error_code: u32) {
        // SAFETY: 偏移 40/44 在 128 字节头内且 4 字节对齐。
        unsafe {
            let header = self.base();
            AtomicU32::from_ptr(header.add(OFF_STATE) as *mut u32).store(state, Ordering::SeqCst);
            AtomicU32::from_ptr(header.add(OFF_ERROR_CODE) as *mut u32)
                .store(error_code, Ordering::SeqCst);
        }
    }

    /// 段总字节数（日志/诊断用）。
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 画面尺寸（服务用来写 episode.json / 日志）。
    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }
}

impl Drop for FrameWriter {
    fn drop(&mut self) {
        // 先告知消费者"我要走了"，再解除映射——顺序反了的话，消费者会一直
        // 看到 live 状态却再也等不到新帧。
        self.set_state(STATE_STOPPING, 0);
        // SAFETY: 句柄与视图都是本结构体独占，且只释放一次。
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 消费端：只读映射。next 轮询 frame_id + seqlock，永远不返回撕裂帧。
pub struct FrameReader {
    handle: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    info: FrameInfo,
    last_frame_id: u64,
}

// SAFETY: 理由同 FrameWriter：资源在 Drop 里释放，使用方是单线程消费循环。
unsafe impl Send for FrameReader {}

impl FrameReader {
    /// 打开已存在的段。段不在/头不合法都返回 Err（调用方按"助手还没就绪"处理）。
    pub fn open(session: u32, nonce: u64) -> Result<Self> {
        let name = shm_name(session, nonce);
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: 只读打开，句柄/视图成对释放。
        unsafe {
            let handle = OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide.as_ptr()))
                .with_context(|| {
                    format!("OpenFileMappingW({name}) 失败（助手还没建段，或 DACL 不允许本进程）")
                })?;
            let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, HEADER_LEN as usize);
            if view.Value.is_null() {
                let _ = CloseHandle(handle);
                return Err(anyhow!(
                    "MapViewOfFile({name}) 失败：{}",
                    windows::core::Error::from_thread()
                ));
            }
            let header = std::slice::from_raw_parts(view.Value as *const u8, HEADER_LEN as usize);
            let parsed = parse_header(header);
            let _ = UnmapViewOfFile(view);
            let Some((info, _, _)) = parsed else {
                let _ = CloseHandle(handle);
                return Err(anyhow!(
                    "{name} 的头部不是 ORSD v{VERSION}（magic/version/尺寸不匹配）"
                ));
            };
            let Some(len) = bounded_region_len(info.stride, info.height) else {
                let _ = CloseHandle(handle);
                return Err(anyhow!("安全桌面共享段头部声明的尺寸超过上限"));
            };
            let view = MapViewOfFile(handle, FILE_MAP_READ, 0, 0, len);
            if view.Value.is_null() {
                let error = windows::core::Error::from_thread();
                let _ = CloseHandle(handle);
                return Err(anyhow!("安全桌面共享段小于头部声明：{error}"));
            }
            Ok(Self {
                handle,
                view,
                info,
                last_frame_id: 0,
            })
        }
    }

    fn base(&self) -> *const u8 {
        self.view.Value as *const u8
    }

    /// 当前头部信息（state 实时读，其它字段在 open 时固化）。
    pub fn info(&self) -> FrameInfo {
        // SAFETY: 头 128 字节在映射内；state 偏移 40 对齐。
        let state = unsafe {
            AtomicU32::from_ptr(self.base().add(OFF_STATE) as *mut u32).load(Ordering::SeqCst)
        };
        FrameInfo { state, ..self.info }
    }

    /// 等下一帧（最多 timeout）。没有新帧返回 None（不是错误：
    /// 安全桌面静止时生产者会跳过重复帧）。
    pub fn next(&mut self, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: 偏移 24 在头部内且 8 字节对齐。
            let fid = unsafe {
                AtomicU64::from_ptr(self.base().add(OFF_FRAME_ID) as *mut u64)
                    .load(Ordering::SeqCst)
            };
            if fid != 0 && fid != self.last_frame_id {
                if let Some(frame) = self.read_frame(fid) {
                    self.last_frame_id = frame.frame_id;
                    return Some(frame);
                }
                // 三次都撕裂：说明生产者正好在猛写（画面在动）。这次先不推进
                // last_frame_id，下一轮再试同一帧或更新的帧。
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn read_frame(&self, fid: u64) -> Option<Frame> {
        let slot = (fid % SLOT_COUNT as u64) as usize;
        let off = slot_offset(slot, self.info.stride, self.info.height);
        let bytes = self.info.frame_bytes();
        let ts = unsafe {
            AtomicU64::from_ptr(self.base().add(OFF_TIMESTAMP_US) as *mut u64)
                .load(Ordering::SeqCst)
        };
        // SAFETY: 槽与像素都在映射内。seq 的原子读 + 拷贝后的二次校验即 seqlock 协议；
        // 像素是跨进程共享的普通内存，拷贝期间可能与生产者并发写，必须靠序号判断本次拷贝是否可用。
        let read = |_attempt: usize| -> (u32, u32, Vec<u8>) {
            unsafe {
                let seq =
                    AtomicU32::from_ptr(self.base().add(off) as *mut u32).load(Ordering::SeqCst);
                if seq % 2 != 0 {
                    return (seq, seq, Vec::new());
                }
                let mut pixels: Vec<u8> = Vec::with_capacity(bytes);
                std::ptr::copy_nonoverlapping(
                    self.base().add(off + SLOT_HEADER_LEN),
                    pixels.as_mut_ptr(),
                    bytes,
                );
                pixels.set_len(bytes);
                fence(Ordering::SeqCst);
                let after =
                    AtomicU32::from_ptr(self.base().add(off) as *mut u32).load(Ordering::SeqCst);
                (seq, after, pixels)
            }
        };
        // 最多 3 次：安全桌面 20fps 下写一帧约几毫秒，三次还撞不上稳定窗口
        // 就说明这一帧不值得等——下一轮直接用更新的 frame_id。
        let pixels = pick_stable(3, read)?;
        Some(Frame {
            frame_id: fid,
            timestamp_us: ts,
            width: self.info.width,
            height: self.info.height,
            stride: self.info.stride,
            pixels,
        })
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        // SAFETY: 成对释放，只释放一次。
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 纯逻辑：最多 attempts 次里取一个「读前读后序号一致、且是偶数」的结果（抽出以便单测注入模拟读函数）。
fn pick_stable<V>(attempts: usize, mut attempt: impl FnMut(usize) -> (u32, u32, V)) -> Option<V> {
    for i in 0..attempts {
        let (before, after, value) = attempt(i);
        if before & 1 == 0 && before == after {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shm_name_is_stable_lowercase_hex() {
        assert_eq!(
            shm_name(1, 0xDEAD_BEEF),
            "Local\\Hrafnspan.SecureFrame.1.deadbeef"
        );
        // 不带前导零：agent 与助手必须能各自从 episode.json 的 hex 解析出同一个 u64。
        assert_eq!(shm_name(2, 7), "Local\\Hrafnspan.SecureFrame.2.7");
        assert_eq!(u64::from_str_radix("deadbeef", 16).unwrap(), 0xDEAD_BEEF);
    }

    #[test]
    fn header_layout_is_exactly_128_bytes() {
        assert_eq!(HEADER_LEN as usize, 128);
        assert_eq!(encode_header(1920, 1200, 7680, SLOT_COUNT).len(), 128);
        let h = encode_header(1920, 1200, 7680, SLOT_COUNT);
        assert_eq!(&h[0..4], &MAGIC.to_le_bytes());
        assert_eq!(&h[4..6], &1u16.to_le_bytes());
        assert_eq!(&h[6..8], &128u16.to_le_bytes());
        assert_eq!(&h[8..10], &3u16.to_le_bytes());
        assert_eq!(&h[12..16], &1920u32.to_le_bytes());
        assert_eq!(&h[16..20], &1200u32.to_le_bytes());
        assert_eq!(&h[20..24], &7680u32.to_le_bytes());
        // 48..128 必须是 0：预留给以后的字段，消费者校验 magic 而不是猜长度。
        assert!(h[48..].iter().all(|b| *b == 0));
    }

    #[test]
    fn slot_offsets_follow_header_and_stride() {
        let (w, h) = (64u32, 32u32);
        let stride = w * 4;
        let slot_bytes = SLOT_HEADER_LEN + stride as usize * h as usize;
        assert_eq!(slot_offset(0, stride, h), 128);
        assert_eq!(slot_offset(1, stride, h), 128 + slot_bytes);
        assert_eq!(slot_offset(2, stride, h), 128 + 2 * slot_bytes);
        assert_eq!(region_len(stride, h), 128 + 3 * slot_bytes);
        // 最后一个 slot 的像素末端正好等于段长度。
        assert_eq!(
            slot_offset(2, stride, h) + slot_bytes,
            region_len(stride, h)
        );
    }

    #[test]
    fn pick_stable_retries_torn_reads() {
        // 第 1 次：序号奇数（写入中）→ 丢；第 2 次：拷贝期间序号变了 → 丢；
        // 第 3 次：前后一致 → 采用。
        let mut calls = 0;
        let got = pick_stable(3, |_| {
            calls += 1;
            match calls {
                1 => (1, 2, vec![1u8]),
                2 => (4, 6, vec![2u8]),
                _ => (6, 6, vec![3u8]),
            }
        });
        assert_eq!(got, Some(vec![3u8]));
        assert_eq!(calls, 3);
    }

    #[test]
    fn pick_stable_gives_up_after_attempts() {
        let mut calls = 0;
        let got: Option<Vec<u8>> = pick_stable(3, |_| {
            calls += 1;
            (1, 2, Vec::new())
        });
        assert!(got.is_none());
        assert_eq!(calls, 3, "必须严格按 attempt 上限放弃，不能无限重试");
    }

    #[test]
    fn parse_header_rejects_bad_magic_and_version() {
        let h = encode_header(64, 32, 256, SLOT_COUNT);
        assert!(parse_header(&h).is_some());
        let mut bad = h;
        bad[0] = 0;
        assert!(parse_header(&bad).is_none());
        let mut old = h;
        old[4] = 2;
        assert!(parse_header(&old).is_none());
        assert!(parse_header(&h[..100]).is_none(), "截断的头必须拒绝");
    }

    #[test]
    fn sddl_grants_system_and_user_only() {
        let sddl = sddl_for_user("S-1-5-21-1-2-3-1001").unwrap();
        assert_eq!(sddl, "D:(A;;GA;;;SY)(A;;GA;;;S-1-5-21-1-2-3-1001)");
        assert!(sddl_for_user("").is_err());
        // 不允许注入额外的 ACE。
        assert!(sddl_for_user("S-1-5-21-1-2-3-1001)(A;;GA;;;WD").is_err());
    }

    #[test]
    fn current_user_sid_is_a_sid() {
        let sid = current_user_sid().expect("取当前用户 SID 失败");
        assert!(sid.starts_with("S-1-"), "SID 形状不对：{sid}");
    }

    /// 真跑：同进程建段 → 写两帧 → 读回像素逐字节一致，frame_id 递增。
    #[test]
    fn write_read_roundtrip_in_process() {
        let sid = current_user_sid().unwrap();
        let nonce = 0x1234_5678_9abc_def0;
        let (w, h) = (32u32, 16u32);
        let mut writer = FrameWriter::create(1, nonce, w, h, &sid).unwrap();
        let mut frame = vec![0u8; (w * 4 * h) as usize];
        for (i, b) in frame.iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let id1 = writer.write(&frame, 111).unwrap();
        assert_eq!(id1, 1);
        writer.set_state(STATE_LIVE, 0);

        let mut reader = FrameReader::open(1, nonce).unwrap();
        let info = reader.info();
        assert_eq!((info.width, info.height, info.stride), (w, h, w * 4));
        assert_eq!(info.slot_count, 3);
        assert_eq!(info.state, STATE_LIVE);

        let got = reader
            .next(Duration::from_millis(500))
            .expect("应读到第一帧");
        assert_eq!(got.frame_id, 1);
        assert_eq!(got.timestamp_us, 111);
        assert_eq!(got.pixels, frame, "像素必须逐字节一致");

        // 第二帧走另一个 slot；同一个 reader 只返回更新的帧。
        frame[0] = 0xAA;
        let id2 = writer.write(&frame, 222).unwrap();
        assert_eq!(id2, 2);
        let got2 = reader
            .next(Duration::from_millis(500))
            .expect("应读到第二帧");
        assert_eq!(got2.frame_id, 2);
        assert_eq!(got2.pixels[0], 0xAA);

        // 没有新帧时 next 必须超时返回 None，而不是重复给同一帧。
        assert!(reader.next(Duration::from_millis(50)).is_none());
    }

    #[test]
    fn write_rejects_wrong_length() {
        let sid = current_user_sid().unwrap();
        let mut writer = FrameWriter::create(1, 99, 8, 8, &sid).unwrap();
        let err = writer.write(&[0u8; 10], 0).unwrap_err();
        assert!(err.to_string().contains("帧像素长度不符"));
    }
}
