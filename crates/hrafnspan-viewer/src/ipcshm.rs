//! 帧通道：把解码后的 BGRA 帧写进命名共享内存，外壳按序号映射读取；管道里只剩状态行这种小消息。
//!
//! 布局（全部小端）：
//!   0   magic  u32  = 0x4F52_4648 ("ORFH")
//!   4   version u32 = 1
//!   8   seq    u64   已发布帧数（0 表示还没有帧），读侧靠它判断有没有新帧
//!   16  width  u32
//!   20  height u32
//!   24  slot_bytes u32  每个槽的像素容量
//!   28  slot   u32      最近一帧所在的槽
//!   32  slots  u32      槽数
//!   36  reserved u32
//!   64  第 0 槽像素，之后每 slot_bytes 一个槽
//!
//! 写侧先写像素再写头，最后才递增 seq（Release）；读侧先读 seq（Acquire），变了才按头里的宽度/槽号拷贝。
//! 三个槽是给读侧留的追赶空间：读侧偶尔慢一帧，写侧下一帧也不会覆盖正在被读的那块。

pub const HEADER_BYTES: usize = 64;
pub const SLOTS: u32 = 3;
pub const MAGIC: u32 = 0x4F52_4648;
pub const VERSION: u32 = 1;

/// 一帧的发布结果：调用方据此决定要不要再走管道、要不要把通道信息发给外壳。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publish {
    /// 写进已有映射，帧已可读。
    Published,
    /// 刚建了新映射（首帧或分辨率变了），需要把 info() 发给外壳。
    Rebuilt,
    /// 写失败（没建起来、尺寸对不上），调用方退回管道。
    Failed,
}

/// 发给外壳的通道描述：名字 + 几何。外壳按它映射，几何变了就重新映射。
#[derive(Debug, Clone)]
pub struct ShmInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub slot_bytes: usize,
    pub slots: u32,
}

#[cfg(windows)]
mod imp {
    use super::{Publish, ShmInfo, HEADER_BYTES, MAGIC, SLOTS, VERSION};
    use std::sync::atomic::{fence, AtomicU64, Ordering};
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, UnmapViewOfFile, FILE_MAP_ALL_ACCESS,
        MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
    };

    pub struct FrameShm {
        handle: HANDLE,
        view: *mut u8,
        total_bytes: usize,
        slot_bytes: usize,
        width: u32,
        height: u32,
        info: ShmInfo,
    }

    // 句柄与映射指针只在本结构里用；跨线程移动是安全的（Windows 句柄本身可跨线程）。
    unsafe impl Send for FrameShm {}

    impl FrameShm {
        pub fn new() -> Self {
            Self {
                handle: HANDLE::default(),
                view: std::ptr::null_mut(),
                total_bytes: 0,
                slot_bytes: 0,
                width: 0,
                height: 0,
                info: ShmInfo {
                    name: String::new(),
                    width: 0,
                    height: 0,
                    slot_bytes: 0,
                    slots: SLOTS,
                },
            }
        }

        pub fn info(&self) -> Option<ShmInfo> {
            if self.view.is_null() {
                None
            } else {
                Some(self.info.clone())
            }
        }

        /// 发布一帧。尺寸变化会重建映射（旧名字随即失效，外壳按新名字重新映射）。
        pub fn publish(&mut self, width: u32, height: u32, bgra: &[u8]) -> Publish {
            if width == 0 || height == 0 || bgra.len() < width as usize * height as usize * 4 {
                return Publish::Failed;
            }
            let slot_bytes = width as usize * height as usize * 4;
            // 首帧与分辨率变化都要重建：槽容量只增不减，缩小分辨率没必要重建。
            let rebuilt = self.view.is_null() || slot_bytes > self.slot_bytes;
            if rebuilt && !self.build(width, height, slot_bytes) {
                return Publish::Failed;
            }
            let seq = self.seq_ptr().load(Ordering::Acquire);
            let slot = (seq % SLOTS as u64) as usize;
            let base = HEADER_BYTES + slot * self.slot_bytes;
            unsafe {
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), self.view.add(base), slot_bytes);
                // 头里的几何先写好，seq 最后动：读侧看到新 seq 时几何一定已经就位。
                let h = self.view;
                std::ptr::write(h.add(16) as *mut u32, width);
                std::ptr::write(h.add(20) as *mut u32, height);
                std::ptr::write(h.add(24) as *mut u32, self.slot_bytes as u32);
                std::ptr::write(h.add(28) as *mut u32, slot as u32);
                fence(Ordering::Release);
                self.seq_ptr().store(seq + 1, Ordering::Release);
            }
            if rebuilt {
                Publish::Rebuilt
            } else {
                Publish::Published
            }
        }

        fn seq_ptr(&self) -> &AtomicU64 {
            // SAFETY: view 由 build() 建立且至少 HEADER_BYTES 字节，偏移 8 对齐到 8。
            unsafe { &*(self.view.add(8) as *const AtomicU64) }
        }

        fn build(&mut self, width: u32, height: u32, slot_bytes: usize) -> bool {
            self.release();
            // 名字带 pid 与一个单调计数：同一进程分辨率变化时要换新名字，
            // 否则外壳可能映射到一块已经废弃的旧映射。
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let serial = COUNTER.fetch_add(1, Ordering::Relaxed);
            let name = format!("Local\\HrafnspanFrame-{}-{}", std::process::id(), serial);
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let total = HEADER_BYTES + SLOTS as usize * slot_bytes;
            let handle = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    (total >> 32) as u32,
                    (total & 0xFFFF_FFFF) as u32,
                    PCWSTR(wide.as_ptr()),
                )
            };
            let handle = match handle {
                Ok(h) if !h.is_invalid() => h,
                _ => {
                    tracing::warn!("共享内存帧通道创建失败，本帧退回管道");
                    return false;
                }
            };
            // SAFETY: handle 是刚创建的文件映射句柄，参数合法。
            let mapped = unsafe { MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, total) };
            if mapped.Value.is_null() {
                unsafe {
                    let _ = CloseHandle(handle);
                    let _ = CloseHandle(handle);
                }
                tracing::warn!("共享内存映射失败，本帧退回管道");
                return false;
            }
            self.handle = handle;
            self.view = mapped.Value as *mut u8;
            self.total_bytes = total;
            self.slot_bytes = slot_bytes;
            self.width = width;
            self.height = height;
            self.info = ShmInfo {
                name,
                width,
                height,
                slot_bytes,
                slots: SLOTS,
            };
            unsafe {
                std::ptr::write(self.view as *mut u32, MAGIC);
                std::ptr::write(self.view.add(4) as *mut u32, VERSION);
                std::ptr::write(self.view.add(8) as *mut u64, 0u64);
                std::ptr::write(self.view.add(16) as *mut u32, width);
                std::ptr::write(self.view.add(20) as *mut u32, height);
                std::ptr::write(self.view.add(24) as *mut u32, slot_bytes as u32);
                std::ptr::write(self.view.add(28) as *mut u32, 0u32);
                std::ptr::write(self.view.add(32) as *mut u32, SLOTS);
                std::ptr::write(self.view.add(36) as *mut u32, 0u32);
            }
            tracing::info!(
                event = "shm_ready",
                name = %self.info.name,
                width,
                height,
                slot_bytes,
                "共享内存帧通道已建立"
            );
            true
        }

        fn release(&mut self) {
            if !self.view.is_null() {
                unsafe {
                    let _ = UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                        Value: self.view as *mut core::ffi::c_void,
                    });
                }
                self.view = std::ptr::null_mut();
            }
            if !self.handle.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = HANDLE::default();
            }
            self.total_bytes = 0;
        }
    }

    impl Drop for FrameShm {
        fn drop(&mut self) {
            self.release();
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::{Publish, ShmInfo};

    /// 非 Windows 平台暂时只用管道：共享内存通道是给 Qt 外壳（Windows 专属）用的。
    pub struct FrameShm;

    impl FrameShm {
        pub fn new() -> Self {
            Self
        }

        pub fn info(&self) -> Option<ShmInfo> {
            None
        }

        pub fn publish(&mut self, _width: u32, _height: u32, _bgra: &[u8]) -> Publish {
            Publish::Failed
        }
    }
}

pub use imp::FrameShm;
