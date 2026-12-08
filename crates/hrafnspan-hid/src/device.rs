//! HID 设备层：键位映射 + 报文编码 + 两条设备流的写入。
//!
//! 报文格式（依据 VIIPER 0.9.0 `device/keyboard/inputstate.go`）：
//! 键盘是变长帧 `[Modifiers u8][KeyCount u8][KeyCount 个 HID Usage ID]`，下行是 1 字节 LED 状态（只读不用）；
//! 鼠标是固定 9 字节 LE `[Buttons u8][dx i16][dy i16][wheel i16][pan i16]`，位移与滚轮每报文消费一次，按键位保持。
//!
//! 按"变化"发包：键盘帧是**绝对状态**而非事件，重复发同一帧只会在 USB 总线上多一份中断传输；
//! 远程会话里 KeyDown 会被按住自动重复，不去重等于每秒几十次无用报文。

use std::fmt::Debug;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use crate::HidError;

/// 设备流的最小契约：能写报文、能读 LED、能设读超时。
///
/// 用 trait 收进命名管道与 TCP 两种流：键鼠设备只关心"写一帧"和"读一个字节"，生产路径传
/// [`crate::ApiStream`]，单测传进程内 socket 对。约束含 `Send`：supervisor 会把设备交给监视线程。
pub trait DeviceStream: Read + Write + Debug + Send {
    /// 设置读超时，`None` 表示阻塞读：读 LED 字节是**可选**操作（对方不发就永远没有数据），
    /// 没有超时会把调用方挂死。
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()>;
}

impl DeviceStream for TcpStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        TcpStream::set_read_timeout(self, timeout)
    }
}

impl DeviceStream for crate::api::ApiStream {
    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> std::io::Result<()> {
        crate::api::ApiStream::set_read_timeout(self, timeout)
    }
}

/// HID Usage ID（Keyboard/Keypad page, 0x07）；`#[repr(u8)]` + 显式判别值，数值就是报文里的字节。
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HidKey {
    A = 0x04,
    B = 0x05,
    C = 0x06,
    D = 0x07,
    E = 0x08,
    F = 0x09,
    G = 0x0A,
    H = 0x0B,
    I = 0x0C,
    J = 0x0D,
    K = 0x0E,
    L = 0x0F,
    M = 0x10,
    N = 0x11,
    O = 0x12,
    P = 0x13,
    Q = 0x14,
    R = 0x15,
    S = 0x16,
    T = 0x17,
    U = 0x18,
    V = 0x19,
    W = 0x1A,
    X = 0x1B,
    Y = 0x1C,
    Z = 0x1D,
    N1 = 0x1E,
    N2 = 0x1F,
    N3 = 0x20,
    N4 = 0x21,
    N5 = 0x22,
    N6 = 0x23,
    N7 = 0x24,
    N8 = 0x25,
    N9 = 0x26,
    N0 = 0x27,
    Enter = 0x28,
    Escape = 0x29,
    Backspace = 0x2A,
    Tab = 0x2B,
    Space = 0x2C,
    Minus = 0x2D,
    Equal = 0x2E,
    LeftBracket = 0x2F,
    RightBracket = 0x30,
    Backslash = 0x31,
    Semicolon = 0x33,
    Quote = 0x34,
    Grave = 0x35,
    Comma = 0x36,
    Period = 0x37,
    Slash = 0x38,
    CapsLock = 0x39,
    F1 = 0x3A,
    F2 = 0x3B,
    F3 = 0x3C,
    F4 = 0x3D,
    F5 = 0x3E,
    F6 = 0x3F,
    F7 = 0x40,
    F8 = 0x41,
    F9 = 0x42,
    F10 = 0x43,
    F11 = 0x44,
    F12 = 0x45,
    PrintScreen = 0x46,
    ScrollLock = 0x47,
    Pause = 0x48,
    Insert = 0x49,
    Home = 0x4A,
    PageUp = 0x4B,
    Delete = 0x4C,
    End = 0x4D,
    PageDown = 0x4E,
    Right = 0x4F,
    Left = 0x50,
    Down = 0x51,
    Up = 0x52,
    NumLock = 0x53,
    /// 菜单键（应用键），Usage 0x65。
    Application = 0x65,
    LeftCtrl = 0xE0,
    LeftShift = 0xE1,
    LeftAlt = 0xE2,
    LeftGui = 0xE3,
    RightCtrl = 0xE4,
    RightShift = 0xE5,
    RightAlt = 0xE6,
    RightGui = 0xE7,
}

impl HidKey {
    /// 报文里的 Usage ID。
    pub fn usage(self) -> u8 {
        self as u8
    }

    /// 如果是修饰键，返回它在 Modifiers 字节里的位。
    ///
    /// VIIPER 的键盘帧把修饰键**单独**放一个字节，键列表里不该再出现 0xE0..0xE7。
    pub fn modifier_bit(self) -> Option<u8> {
        Some(match self {
            HidKey::LeftCtrl => 0x01,
            HidKey::LeftShift => 0x02,
            HidKey::LeftAlt => 0x04,
            HidKey::LeftGui => 0x08,
            HidKey::RightCtrl => 0x10,
            HidKey::RightShift => 0x20,
            HidKey::RightAlt => 0x40,
            HidKey::RightGui => 0x80,
            _ => return None,
        })
    }

    /// Windows 虚拟键码。回退到 SendInput 时需要它。
    pub fn vk(self) -> Option<u16> {
        VK_TABLE.iter().find(|(_, k)| *k == self).map(|(vk, _)| *vk)
    }
}

/// Windows 虚拟键码 ↔ HID Usage 对照表：只收录远程会话里真会出现的键（字母数字、导航簇、F1–F12、
/// 修饰键、主键区符号）；小键盘与媒体键依赖 NumLock 或属 Consumer page，不收录。
pub const VK_TABLE: &[(u16, HidKey)] = &[
    (0x41, HidKey::A),
    (0x42, HidKey::B),
    (0x43, HidKey::C),
    (0x44, HidKey::D),
    (0x45, HidKey::E),
    (0x46, HidKey::F),
    (0x47, HidKey::G),
    (0x48, HidKey::H),
    (0x49, HidKey::I),
    (0x4A, HidKey::J),
    (0x4B, HidKey::K),
    (0x4C, HidKey::L),
    (0x4D, HidKey::M),
    (0x4E, HidKey::N),
    (0x4F, HidKey::O),
    (0x50, HidKey::P),
    (0x51, HidKey::Q),
    (0x52, HidKey::R),
    (0x53, HidKey::S),
    (0x54, HidKey::T),
    (0x55, HidKey::U),
    (0x56, HidKey::V),
    (0x57, HidKey::W),
    (0x58, HidKey::X),
    (0x59, HidKey::Y),
    (0x5A, HidKey::Z),
    (0x30, HidKey::N0),
    (0x31, HidKey::N1),
    (0x32, HidKey::N2),
    (0x33, HidKey::N3),
    (0x34, HidKey::N4),
    (0x35, HidKey::N5),
    (0x36, HidKey::N6),
    (0x37, HidKey::N7),
    (0x38, HidKey::N8),
    (0x39, HidKey::N9),
    (0x08, HidKey::Backspace),
    (0x09, HidKey::Tab),
    (0x0D, HidKey::Enter),
    (0x1B, HidKey::Escape),
    (0x20, HidKey::Space),
    (0x14, HidKey::CapsLock),
    (0x25, HidKey::Left),
    (0x26, HidKey::Up),
    (0x27, HidKey::Right),
    (0x28, HidKey::Down),
    (0x2D, HidKey::Insert),
    (0x24, HidKey::Home),
    (0x21, HidKey::PageUp),
    (0x2E, HidKey::Delete),
    (0x23, HidKey::End),
    (0x22, HidKey::PageDown),
    (0x2C, HidKey::PrintScreen),
    (0x91, HidKey::ScrollLock),
    (0x13, HidKey::Pause),
    (0x90, HidKey::NumLock),
    (0x70, HidKey::F1),
    (0x71, HidKey::F2),
    (0x72, HidKey::F3),
    (0x73, HidKey::F4),
    (0x74, HidKey::F5),
    (0x75, HidKey::F6),
    (0x76, HidKey::F7),
    (0x77, HidKey::F8),
    (0x78, HidKey::F9),
    (0x79, HidKey::F10),
    (0x7A, HidKey::F11),
    (0x7B, HidKey::F12),
    (0xBA, HidKey::Semicolon),
    (0xBB, HidKey::Equal),
    (0xBC, HidKey::Comma),
    (0xBD, HidKey::Minus),
    (0xBE, HidKey::Period),
    (0xBF, HidKey::Slash),
    (0xC0, HidKey::Grave),
    (0xDB, HidKey::LeftBracket),
    (0xDC, HidKey::Backslash),
    (0xDD, HidKey::RightBracket),
    (0xDE, HidKey::Quote),
    (0xA0, HidKey::LeftShift),
    (0xA1, HidKey::RightShift),
    (0xA2, HidKey::LeftCtrl),
    (0xA3, HidKey::RightCtrl),
    (0xA4, HidKey::LeftAlt),
    (0xA5, HidKey::RightAlt),
    (0x5B, HidKey::LeftGui),
    (0x5C, HidKey::RightGui),
    (0x5D, HidKey::Application),
];

/// 虚拟键码 → HID 键位，不认识的返回 None（调用方据此回退 SendInput）；
/// `extended` 只影响扫描码不影响 Usage ID（左右 Ctrl 靠 VK 区分），故不使用。
pub fn hid_key_from_vk(vk: u16, _extended: bool) -> Option<HidKey> {
    VK_TABLE.iter().find(|(v, _)| *v == vk).map(|(_, k)| *k)
}

/// 键盘设备：持有设备流，维护"当前按下的键"以便只发变化帧。
#[derive(Debug)]
pub struct KeyboardDevice<S: DeviceStream = TcpStream> {
    stream: S,
    modifiers: u8,
    keys: Vec<u8>,
}

impl<S: DeviceStream> KeyboardDevice<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            modifiers: 0,
            keys: Vec::new(),
        }
    }

    /// 当前按下的键的 Usage ID（有序，不含修饰键）。
    pub fn pressed_usage(&self) -> &[u8] {
        &self.keys
    }

    pub fn modifiers(&self) -> u8 {
        self.modifiers
    }

    /// 把一组键设成"当前按下的全部键"，只有变化时才发帧。
    ///
    /// 返回是否真的发出了报文（去重命中返回 false）。
    pub fn press(&mut self, keys: &[HidKey]) -> Result<bool, HidError> {
        let mut modifiers = 0u8;
        let mut usages: Vec<u8> = Vec::with_capacity(keys.len());
        for key in keys {
            match key.modifier_bit() {
                Some(bit) => modifiers |= bit,
                None => usages.push(key.usage()),
            }
        }
        usages.sort_unstable();
        usages.dedup();
        self.write_frame(modifiers, usages)
    }

    /// 单键增量更新（agent 的事件是逐键的）：直接在当前状态上改一位，而不是反查成 HidKey 集合重算——
    /// 反查会丢掉"同一个 Usage 由哪只手按的"信息，也更容易写出"松 A 时 Shift 一起消失"的 bug。
    pub fn key(&mut self, pressed: HidKey, down: bool) -> Result<bool, HidError> {
        let mut modifiers = self.modifiers;
        let mut usages = self.keys.clone();
        match pressed.modifier_bit() {
            Some(bit) => {
                if down {
                    modifiers |= bit;
                } else {
                    modifiers &= !bit;
                }
            }
            None => {
                let usage = pressed.usage();
                usages.retain(|u| *u != usage);
                if down {
                    usages.push(usage);
                    usages.sort_unstable();
                }
            }
        }
        self.write_frame(modifiers, usages)
    }

    /// 只有报文内容变了才写：VIIPER 每收到一帧都会让 Windows 侧产生一次 HID 输入。
    fn write_frame(&mut self, modifiers: u8, usages: Vec<u8>) -> Result<bool, HidError> {
        if modifiers == self.modifiers && usages == self.keys {
            return Ok(false);
        }
        let frame = encode_keyboard_frame(modifiers, &usages);
        self.stream
            .write_all(&frame)
            .map_err(|e| HidError::Io(format!("写键盘报文失败：{e}")))?;
        self.modifiers = modifiers;
        self.keys = usages;
        Ok(true)
    }

    /// 放掉所有键（会话结束时必须调；否则远端会一直按着最后那个键）。
    pub fn release_all(&mut self) -> Result<bool, HidError> {
        self.press(&[])
    }

    /// 读一字节 LED 状态（大小写锁定等）；`Ok(None)` 表示超时/对端此刻没有 LED 变化——
    /// 这是正常情况，Windows 侧只在需要下发 LED 时才写这一字节。
    pub fn read_led(&mut self, timeout: Duration) -> Result<Option<u8>, HidError> {
        self.stream
            .set_read_timeout(Some(timeout))
            .map_err(|e| HidError::Io(format!("设置读超时失败：{e}")))?;
        let mut byte = [0u8; 1];
        match self.stream.read(&mut byte) {
            Ok(0) => Ok(None),
            Ok(_) => Ok(Some(byte[0])),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(e) => Err(HidError::Io(format!("读 LED 字节失败：{e}"))),
        }
    }
}

/// 编码一帧键盘报文。
pub fn encode_keyboard_frame(modifiers: u8, usages: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(2 + usages.len());
    frame.push(modifiers);
    // 一帧最多 255 个键；正常最多 6 键无冲，这里只是防止畸形输入撑爆长度字节。
    let count = usages.len().min(u8::MAX as usize);
    frame.push(count as u8);
    frame.extend_from_slice(&usages[..count]);
    frame
}

/// 鼠标键位（bit0..bit4 = 左/右/中/侧后/侧前）。越界键返回 None。
pub fn button_bit(button: u8) -> Option<u8> {
    match button {
        0 => Some(0x01),
        1 => Some(0x02),
        2 => Some(0x04),
        3 => Some(0x08),
        4 => Some(0x10),
        _ => None,
    }
}

/// 鼠标设备：持有设备流、按键状态与"不足一格的滚轮余量"。
#[derive(Debug)]
pub struct MouseDevice<S: DeviceStream = TcpStream> {
    stream: S,
    buttons: u8,
    /// 累积的滚轮单位（协议给的是 ±120/格，报文要的是 ±1 格）。
    pending_wheel: i32,
    pending_pan: i32,
}

impl<S: DeviceStream> MouseDevice<S> {
    pub fn new(stream: S) -> Self {
        Self {
            stream,
            buttons: 0,
            pending_wheel: 0,
            pending_pan: 0,
        }
    }

    pub fn buttons(&self) -> u8 {
        self.buttons
    }

    /// 发一帧完整的鼠标报文（位移/滚轮每次消费，按键位保持）。
    pub fn report(
        &mut self,
        buttons: u8,
        dx: i32,
        dy: i32,
        wheel: i32,
        pan: i32,
    ) -> Result<(), HidError> {
        let frame = encode_mouse_report(buttons, dx, dy, wheel, pan);
        self.stream
            .write_all(&frame)
            .map_err(|e| HidError::Io(format!("写鼠标报文失败：{e}")))?;
        Ok(())
    }

    /// 按下/抬起一个鼠标键，并立刻用当前按键状态发一帧。
    pub fn set_button(&mut self, button: u8, down: bool) -> Result<(), HidError> {
        let bit = button_bit(button).ok_or_else(|| {
            HidError::Unsupported(format!("HID 鼠标只有 5 个键，收到 button={button}"))
        })?;
        let buttons = if down {
            self.buttons | bit
        } else {
            self.buttons & !bit
        };
        self.buttons = buttons;
        self.report(buttons, 0, 0, 0, 0)
    }

    /// 相对移动（位移会被立刻消费，因此必须单独发一帧）。
    pub fn move_relative(&mut self, dx: i32, dy: i32) -> Result<(), HidError> {
        self.report(self.buttons, dx, dy, 0, 0)
    }

    /// 滚轮，单位是协议里的 ±120/格；不足一格先攒着，攒够再发——高分辨率滚轮会连续送来 30/60，
    /// 直接整除会让慢滚完全丢失。
    pub fn scroll(&mut self, wheel_delta: i16, pan_delta: i16) -> Result<(), HidError> {
        self.pending_wheel += i32::from(wheel_delta);
        self.pending_pan += i32::from(pan_delta);
        let wheel = self.pending_wheel / 120;
        let pan = self.pending_pan / 120;
        if wheel == 0 && pan == 0 {
            return Ok(());
        }
        self.pending_wheel -= wheel * 120;
        self.pending_pan -= pan * 120;
        self.report(self.buttons, 0, 0, wheel, pan)
    }
}

/// 编码 9 字节鼠标报文（小端），位移与滚轮钳到 i16：`as i16` 会把 ±40000 变成反方向的数，
/// 表现为鼠标突然往反方向窜；钳位只是慢一点，方向不会错。
pub fn encode_mouse_report(buttons: u8, dx: i32, dy: i32, wheel: i32, pan: i32) -> [u8; 9] {
    let mut out = [0u8; 9];
    out[0] = buttons & 0x1F;
    let put = |out: &mut [u8; 9], at: usize, value: i16| {
        let b = value.to_le_bytes();
        out[at] = b[0];
        out[at + 1] = b[1];
    };
    put(&mut out, 1, clamp_i16(dx));
    put(&mut out, 3, clamp_i16(dy));
    put(&mut out, 5, clamp_i16(wheel));
    put(&mut out, 7, clamp_i16(pan));
    out
}

fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream as StdTcpStream};

    /// 造一对本地 socket，返回 (设备侧, 对端读侧)。
    fn socket_pair() -> (TcpStream, StdTcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = StdTcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    fn read_exact_n(stream: &mut StdTcpStream, n: usize) -> Vec<u8> {
        let mut buf = vec![0u8; n];
        stream.read_exact(&mut buf).unwrap();
        buf
    }

    #[test]
    fn usage_ids_match_hid_spec() {
        assert_eq!(HidKey::A.usage(), 0x04);
        assert_eq!(HidKey::Z.usage(), 0x1D);
        assert_eq!(HidKey::N1.usage(), 0x1E);
        assert_eq!(HidKey::N0.usage(), 0x27);
        assert_eq!(HidKey::Enter.usage(), 0x28);
        assert_eq!(HidKey::Space.usage(), 0x2C);
        assert_eq!(HidKey::F12.usage(), 0x45);
        assert_eq!(HidKey::Up.usage(), 0x52);
        assert_eq!(HidKey::LeftCtrl.usage(), 0xE0);
        assert_eq!(HidKey::RightGui.usage(), 0xE7);
    }

    #[test]
    fn modifier_bits_match_viiper_table() {
        assert_eq!(HidKey::LeftCtrl.modifier_bit(), Some(0x01));
        assert_eq!(HidKey::LeftShift.modifier_bit(), Some(0x02));
        assert_eq!(HidKey::LeftAlt.modifier_bit(), Some(0x04));
        assert_eq!(HidKey::LeftGui.modifier_bit(), Some(0x08));
        assert_eq!(HidKey::RightCtrl.modifier_bit(), Some(0x10));
        assert_eq!(HidKey::RightShift.modifier_bit(), Some(0x20));
        assert_eq!(HidKey::RightAlt.modifier_bit(), Some(0x40));
        assert_eq!(HidKey::RightGui.modifier_bit(), Some(0x80));
        assert_eq!(HidKey::A.modifier_bit(), None);
    }

    #[test]
    fn vk_mapping_covers_navigation_and_fkeys() {
        assert_eq!(hid_key_from_vk(0x41, false), Some(HidKey::A));
        assert_eq!(hid_key_from_vk(0x25, true), Some(HidKey::Left));
        assert_eq!(hid_key_from_vk(0x22, true), Some(HidKey::PageDown));
        assert_eq!(hid_key_from_vk(0x70, false), Some(HidKey::F1));
        assert_eq!(hid_key_from_vk(0x7B, false), Some(HidKey::F12));
        assert_eq!(hid_key_from_vk(0xA2, true), Some(HidKey::LeftCtrl));
        assert_eq!(hid_key_from_vk(0x5B, true), Some(HidKey::LeftGui));
        assert_eq!(hid_key_from_vk(0x5D, true), Some(HidKey::Application));
        assert_eq!(hid_key_from_vk(0x0D, false), Some(HidKey::Enter));
        assert_eq!(hid_key_from_vk(0xBA, false), Some(HidKey::Semicolon));
        assert_eq!(hid_key_from_vk(0x0F, false), None, "未知键必须回到 None");
    }

    #[test]
    fn vk_and_usage_are_consistent_both_ways() {
        for (vk, key) in VK_TABLE {
            assert_eq!(
                hid_key_from_vk(*vk, false),
                Some(*key),
                "VK 0x{vk:02X} 反查不一致"
            );
            assert_eq!(key.vk(), Some(*vk), "{key:?} 的 VK 反查失败");
        }
    }

    #[test]
    fn keyboard_frame_encoding() {
        // LeftShift + A → Modifiers 0x02，键列表 [0x04]
        assert_eq!(encode_keyboard_frame(0x02, &[0x04]), vec![0x02, 0x01, 0x04]);
        // 无修饰键、无按键 = 全抬起
        assert_eq!(encode_keyboard_frame(0, &[]), vec![0x00, 0x00]);
        // 多键
        assert_eq!(
            encode_keyboard_frame(0x01, &[0x04, 0x05]),
            vec![0x01, 0x02, 0x04, 0x05]
        );
    }

    #[test]
    fn keyboard_press_dedupes_identical_frames() {
        let (dev_side, mut peer) = socket_pair();
        let mut kb = KeyboardDevice::new(dev_side);
        assert!(kb.press(&[HidKey::LeftShift, HidKey::A]).unwrap());
        assert_eq!(read_exact_n(&mut peer, 3), vec![0x02, 0x01, 0x04]);
        // 同一组键重复设置：不发帧
        assert!(!kb.press(&[HidKey::A, HidKey::LeftShift]).unwrap());
        // 松开 Shift：只剩 A
        assert!(kb.press(&[HidKey::A]).unwrap());
        assert_eq!(read_exact_n(&mut peer, 3), vec![0x00, 0x01, 0x04]);
        // 全抬起
        assert!(kb.press(&[]).unwrap());
        assert_eq!(read_exact_n(&mut peer, 2), vec![0x00, 0x00]);
    }

    #[test]
    fn keyboard_incremental_key_updates() {
        let (dev_side, mut peer) = socket_pair();
        let mut kb = KeyboardDevice::new(dev_side);
        kb.key(HidKey::A, true).unwrap();
        assert_eq!(read_exact_n(&mut peer, 3), vec![0x00, 0x01, 0x04]);
        kb.key(HidKey::LeftCtrl, true).unwrap();
        assert_eq!(read_exact_n(&mut peer, 3), vec![0x01, 0x01, 0x04]);
        kb.key(HidKey::A, false).unwrap();
        assert_eq!(read_exact_n(&mut peer, 2), vec![0x01, 0x00]);
        kb.key(HidKey::LeftCtrl, false).unwrap();
        assert_eq!(read_exact_n(&mut peer, 2), vec![0x00, 0x00]);
        assert!(!kb.release_all().unwrap(), "已经全抬起时不该再发帧");
    }

    #[test]
    fn keyboard_led_byte_is_ignored_by_encoder() {
        // 下行 LED 是我们读的方向，编码器不该产出 1 字节帧以外的任何形态。
        assert_eq!(encode_keyboard_frame(0, &[]).len(), 2);
    }

    #[test]
    fn mouse_report_encoding_is_little_endian() {
        let frame = encode_mouse_report(0x03, 1, -1, 1, -1);
        assert_eq!(
            frame,
            [0x03, 0x01, 0x00, 0xFF, 0xFF, 0x01, 0x00, 0xFF, 0xFF]
        );
    }

    #[test]
    fn mouse_report_clamps_instead_of_wrapping() {
        let frame = encode_mouse_report(0x01, 40_000, -40_000, 40_000, -40_000);
        assert_eq!(&frame[1..3], &[0xFF, 0x7F], "正方向应钳到 32767");
        assert_eq!(&frame[3..5], &[0x00, 0x80], "负方向应钳到 -32768");
        assert_eq!(&frame[5..7], &[0xFF, 0x7F]);
        assert_eq!(&frame[7..9], &[0x00, 0x80]);
    }

    #[test]
    fn mouse_buttons_mask_and_persist() {
        let (dev_side, mut peer) = socket_pair();
        let mut mouse = MouseDevice::new(dev_side);
        mouse.set_button(0, true).unwrap();
        assert_eq!(
            read_exact_n(&mut peer, 9),
            vec![0x01, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        // 再按右键：左键位保持
        mouse.set_button(1, true).unwrap();
        assert_eq!(
            read_exact_n(&mut peer, 9),
            vec![0x03, 0, 0, 0, 0, 0, 0, 0, 0]
        );
        // 相对移动必须带当前按键
        mouse.move_relative(5, -5).unwrap();
        assert_eq!(read_exact_n(&mut peer, 9)[0], 0x03);
        // 抬起左键：只剩右键
        mouse.set_button(0, false).unwrap();
        assert_eq!(read_exact_n(&mut peer, 9)[0], 0x02);
        // 越界键明确报错，不静默丢弃
        assert!(mouse.set_button(7, true).is_err());
    }

    #[test]
    fn mouse_scroll_accumulates_partial_notches() {
        let (dev_side, mut peer) = socket_pair();
        let mut mouse = MouseDevice::new(dev_side);
        // 30 单位不足一格：不发报文
        mouse.scroll(30, 0).unwrap();
        // 再来 90 = 120：发一格
        mouse.scroll(90, 0).unwrap();
        let frame = read_exact_n(&mut peer, 9);
        assert_eq!(&frame[5..7], &[0x01, 0x00], "一格向上");
        // 余量应为 0：再攒 120 又是一格
        mouse.scroll(120, 0).unwrap();
        let frame = read_exact_n(&mut peer, 9);
        assert_eq!(&frame[5..7], &[0x01, 0x00]);
        // 负方向
        mouse.scroll(-240, 0).unwrap();
        let frame = read_exact_n(&mut peer, 9);
        assert_eq!(&frame[5..7], &[0xFE, 0xFF], "两格向下 = -2");
    }

    #[test]
    fn button_bits_match_hid() {
        assert_eq!(button_bit(0), Some(0x01));
        assert_eq!(button_bit(2), Some(0x04));
        assert_eq!(button_bit(4), Some(0x10));
        assert_eq!(button_bit(5), None);
    }
}
