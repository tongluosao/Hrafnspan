//! 虚拟 HID 输入后端：把「本机注入」（SendInput）换成「虚拟 USB HID 设备」，让被控端在 Raw Input / 游戏里
//! 看到真实的键盘鼠标报文。
//!
//! 组成：VIIPER（GPL-3.0+，**独立进程**，控制面走 Windows 命名管道；USB/IP 因已签名驱动只认 TCP，
//! 仍监听 127.0.0.1 随机端口）；usbip-win2（BSD-2）已签名 UDE 驱动把虚拟设备挂到本机 USB 栈；
//! 本 crate 负责进程托管、API 客户端、报文映射、失败回退与卸载。
//!
//! 硬性约束：
//! - **默认启用**，可通过配置显式关闭；
//! - **控制面不出本机**：API 走命名管道（ACL 仅 SYSTEM + 当前用户），`api_addr` 仅为旧配置兼容保留、
//!   不参与监听；USBIP 只能走 TCP，因此 [`HidConfig::validate`] 仍拒绝非回环的 `usb_addr`；
//! - **失败回退 SendInput**：任何一步失败（找不到 exe、进程起不来、设备加不上、驱动没装）都进
//!   `Failed{reason}` 并回退，绝不吞掉用户输入；
//! - **不伪造 VID/PID**：用 VIIPER 默认的 2e8a:0010/0011（Raspberry Pi VID，一眼是虚拟设备）。
//!
//! VIIPER 必须是子进程：它是 GPL-3.0-or-later 而本仓库是 AGPL-3.0-or-later，独立进程 + 本机管道
//! 让两个程序边界清晰（链接成单一作品会失去以后闭源某个模块的余地）。

#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_debug_implementations)]

pub mod api;
pub mod config;
pub mod device;
pub mod fallback;
pub mod pipe;
pub mod proc;
pub mod supervisor;
pub mod uninstall;

pub use config::HidConfig;
pub use device::{HidKey, KeyboardDevice, MouseDevice};
pub use fallback::{
    hid_event_to_proto, proto_to_hid_event, HidSink, InputSink, RouteStatus, RoutedInput,
    SendInputSink,
};
pub use supervisor::{HidState, HidStatus, HidSupervisor};

/// 一条「能用 HID 表达」的输入事件：协议层的绝对坐标、触摸、手写笔没有对应的 HID 能力。
/// 用独立枚举把「HID 能做什么」写死在类型里，调用方拿到 [`HidError::Unsupported`] 就知道该走 SendInput。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HidInputEvent {
    /// 按键按下/抬起。修饰键（Ctrl/Shift/Alt/Win）也在 [`HidKey`] 里，
    /// 由设备层合并进报文的 Modifiers 字节。
    Key { key: HidKey, down: bool },
    /// 鼠标键按下/抬起。0=左 1=右 2=中 3=侧后 4=侧前（与 HID 报文位序一致）。
    MouseButton { button: u8, down: bool },
    /// 相对移动（像素）。HID 鼠标只有相对报文，绝对定位必须走 SendInput。
    MouseMoveRelative { dx: i32, dy: i32 },
    /// 垂直滚轮，单位是 Windows 的轮齿（±120 一格），不是 HID 报文里的格数；换算与累积在设备层做一次。
    Wheel { delta: i16 },
    /// 水平滚轮，单位同上，正 = 向右。
    Pan { delta: i16 },
}

/// 本 crate 的错误：每个变体带足够上下文，最终会写进用户可见的日志或状态栏。
#[derive(Debug, thiserror::Error)]
pub enum HidError {
    #[error("配置错误：{0}")]
    Config(String),

    #[error("找不到 VIIPER 可执行文件：{0}")]
    NotFound(String),

    #[error("启动 VIIPER 进程失败：{0}")]
    Spawn(String),

    #[error("VIIPER 在 {timeout_ms} 毫秒内没有就绪：{detail}")]
    NotReady { timeout_ms: u64, detail: String },

    #[error("VIIPER API 错误 {status}：{title}（{detail}）")]
    Api {
        status: u16,
        title: String,
        detail: String,
    },

    #[error("连接 VIIPER API 失败：{0}")]
    Connect(String),

    #[error("VIIPER 命名管道失败：{0}")]
    Pipe(String),

    #[error("VIIPER API 超时（{0} 毫秒）")]
    Timeout(u64),

    #[error("设备流 I/O 失败：{0}")]
    Io(String),

    #[error("VIIPER 协议错误：{0}")]
    Protocol(String),

    #[error("虚拟 HID 未启用")]
    Disabled,

    #[error("虚拟 HID 不可用：{0}")]
    Unavailable(String),

    #[error("输入事件无法用 HID 表达：{0}")]
    Unsupported(String),
}

impl HidError {
    /// 这条错误是否值得让调用方降级到 SendInput；实际上全部错误都值得（用户输入永远不能被丢），
    /// 保留这个方法是为了让调用点表达意图。
    pub fn should_fallback(&self) -> bool {
        true
    }

    /// 日志里用的一句话（不含 "错误：" 前缀的重排）。
    pub fn brief(&self) -> String {
        self.to_string()
    }
}

/// 键盘/鼠标的 VID 与 PID（来自 VIIPER 0.9.0 `bus/{id}/add` 的响应）：
/// keyboard → `vid=0x2e8a pid=0x0010`，mouse → `vid=0x2e8a pid=0x0011`。
/// 0x2e8a 是 Raspberry Pi 的 USB VID，VIIPER 有意用它表示"明显的虚拟设备"；值来自服务端，绝不修改或伪造。
pub const VIIPER_DEFAULT_VID: &str = "0x2e8a";
pub const VIIPER_DEFAULT_KEYBOARD_PID: &str = "0x0010";
pub const VIIPER_DEFAULT_MOUSE_PID: &str = "0x0011";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages_carry_context() {
        let e = HidError::Api {
            status: 409,
            title: "Conflict".into(),
            detail: "usbip.exe not found".into(),
        };
        let text = e.to_string();
        assert!(text.contains("409"), "{text}");
        assert!(text.contains("usbip.exe not found"), "{text}");
        assert!(e.should_fallback());
    }
}
