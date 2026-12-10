//! 安全桌面上的输入注入：直接用 hrafnspan-input 调好的 WindowsInjector，这里只负责动作序列与坐标解析。

use std::time::Duration;

use anyhow::{anyhow, Result};
use hrafnspan_proto::InputEvent;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE,
    MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS,
    VIRTUAL_KEY,
};

use crate::ctl::Input;

/// 点一下左键。返回实际生效的注入后端名（日志里要写，验收时据此判断环境）。
/// 三段之间留间隔：按下与抬起贴太紧时有的版本会把两次输入合成一次（表现为「点了没反应」）。
pub fn click(x: i32, y: i32) -> Result<String> {
    let mut injector = hrafnspan_input::create().map_err(|e| anyhow!("创建注入器失败：{e}"))?;
    let backend = injector.name().to_string();
    injector
        .inject(&InputEvent::MouseMove { x, y })
        .map_err(|e| anyhow!("注入 MouseMove({x},{y}) 失败：{e}"))?;
    std::thread::sleep(Duration::from_millis(80));
    injector
        .inject(&InputEvent::MouseButtonDown { button: 0, x, y })
        .map_err(|e| anyhow!("注入 MouseButtonDown({x},{y}) 失败：{e}"))?;
    std::thread::sleep(Duration::from_millis(60));
    injector
        .inject(&InputEvent::MouseButtonUp { button: 0, x, y })
        .map_err(|e| anyhow!("注入 MouseButtonUp({x},{y}) 失败：{e}"))?;
    Ok(backend)
}

/// 一次按键：虚拟键码 + 是否配合 Alt 作为修饰键。
/// 必须保留按键这条路：UAC 按钮位置随尺寸/DPI/语言变化，猜坐标点「否」偏一点就是提权；Esc 等价于「否」，位置无关。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyPress {
    pub vk: u16,
    pub alt: bool,
}

/// 修饰键 Alt（VK_MENU）。
const VK_MENU: u16 = 0x12;

/// 解析按键规格：`esc`、`enter`、`tab`、`space`、`n`、`y`、`alt-n`、`f4`，
/// 也接受裸十六进制/十进制虚拟键码（`0x4e`、`78`）。
pub fn parse_key(spec: &str) -> Result<KeyPress> {
    let mut rest = spec.trim();
    let mut alt = false;
    // 只认一个前缀：`alt-n`；写成 `n-alt` 属于笔误，直接报错比默默忽略好。
    if let Some(tail) = rest.strip_prefix("alt-") {
        alt = true;
        rest = tail;
    } else if rest.ends_with("-alt") {
        return Err(anyhow!("按键规格应写成 \"alt-n\"，不要写 {spec:?}"));
    }
    let lower = rest.to_ascii_lowercase();
    let vk = match lower.as_str() {
        "esc" | "escape" => 0x1B,
        "enter" | "return" => 0x0D,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        _ => {
            if let Some(n) = lower.strip_prefix("f").and_then(|d| d.parse::<u16>().ok()) {
                if (1..=24).contains(&n) {
                    0x70 + n - 1
                } else {
                    return Err(anyhow!("功能键只有 f1..f24，收到 {spec:?}"));
                }
            } else if lower.len() == 1 && lower.as_bytes()[0].is_ascii_alphanumeric() {
                // 字母数字的虚拟键码就是它的大写 ASCII。
                lower.to_ascii_uppercase().as_bytes()[0] as u16
            } else if let Some(hex) = lower.strip_prefix("0x") {
                u16::from_str_radix(hex, 16)
                    .map_err(|e| anyhow!("虚拟键码 {spec:?} 不是合法十六进制：{e}"))?
            } else {
                lower
                    .parse::<u16>()
                    .map_err(|_| anyhow!("不认识按键 {spec:?}（可用 esc/n/y/f4/alt-n/0x4e）"))?
            }
        }
    };
    Ok(KeyPress { vk, alt })
}

/// 按一次键。返回实际生效的注入后端名（与 click 一致，验收要看这个）。
pub fn key(press: &KeyPress) -> Result<String> {
    let mut injector = hrafnspan_input::create().map_err(|e| anyhow!("创建注入器失败：{e}"))?;
    let backend = injector.name().to_string();
    let key_event = |vk: u16, down: bool| {
        if down {
            InputEvent::KeyDown {
                vk,
                scan: 0,
                extended: false,
            }
        } else {
            InputEvent::KeyUp {
                vk,
                scan: 0,
                extended: false,
            }
        }
    };
    if press.alt {
        injector
            .inject(&key_event(VK_MENU, true))
            .map_err(|e| anyhow!("注入 Alt 按下失败：{e}"))?;
        std::thread::sleep(Duration::from_millis(60));
    }
    injector
        .inject(&key_event(press.vk, true))
        .map_err(|e| anyhow!("注入按下 vk=0x{:02X} 失败：{e}", press.vk))?;
    std::thread::sleep(Duration::from_millis(80));
    injector
        .inject(&key_event(press.vk, false))
        .map_err(|e| anyhow!("注入抬起 vk=0x{:02X} 失败：{e}", press.vk))?;
    if press.alt {
        std::thread::sleep(Duration::from_millis(40));
        injector
            .inject(&key_event(VK_MENU, false))
            .map_err(|e| anyhow!("注入 Alt 抬起失败：{e}"))?;
    }
    Ok(backend)
}

/// 解析 "x,y"。命令行与脚本都传这个格式，解析失败直接报错而不是默默点 (0,0)。
pub fn parse_xy(text: &str) -> Result<(i32, i32)> {
    let (xs, ys) = text
        .split_once(',')
        .ok_or_else(|| anyhow!("坐标格式应为 \"x,y\"，收到 {text:?}"))?;
    let x = xs
        .trim()
        .parse::<i32>()
        .map_err(|e| anyhow!("x 不是整数：{e}"))?;
    let y = ys
        .trim()
        .parse::<i32>()
        .map_err(|e| anyhow!("y 不是整数：{e}"))?;
    Ok((x, y))
}

// ===== 串流期输入：直接 SendInput =====
// 不能再走 hrafnspan-input：那边的 WindowsInjector 构造时会做强制探针（挪 1px 再挪回），
// 在安全桌面上会真的移动 UAC 对话框下的光标；这里每条事件都精确落在算好的坐标上，失败即报错。

/// 屏幕像素 → MOUSEEVENTF_ABSOLUTE 的 0..65535 坐标。
/// 不用 MOUSEEVENTF_VIRTUALDESK：安全桌面是单屏，加了之后归一化范围变成整个虚拟桌面，算错一屏就点偏。
pub fn normalize(pos: i32, extent: u32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let max = extent as i64 - 1;
    let p = (pos as i64).clamp(0, max);
    // 四舍五入而不是截断：截断会让坐标系统性偏左偏上，UAC 对话框那种小按钮会点空。
    ((p * 65535 + max / 2) / max) as i32
}

fn mouse_input(dx: i32, dy: i32, data: u32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, scan: u16, up: bool, unicode: bool) -> INPUT {
    let mut flags = if unicode {
        KEYEVENTF_UNICODE
    } else {
        KEYBD_EVENT_FLAGS(0)
    };
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    if inputs.is_empty() {
        return Ok(());
    }
    // SAFETY: 只读切片 + 结构体字节数；SendInput 不保留指针。
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        // 部分/全部被拦：最常见原因是焦点已经不在安全桌面（UAC 框关了），
        // 这时不该重试，直接报上去让上层结束 episode。
        return Err(anyhow!(
            "SendInput 只注入了 {sent}/{} 个事件（焦点还在安全桌面上吗？）",
            inputs.len()
        ));
    }
    Ok(())
}

/// 按顺序注入一批输入。width/height 是当前采集到的画面尺寸。
pub fn play(items: &[Input], width: u32, height: u32) -> Result<()> {
    for item in items {
        match item {
            Input::KeyScan {
                vk,
                scan,
                extended,
                down,
            } => {
                let event = if *down {
                    hrafnspan_proto::InputEvent::KeyDown {
                        vk: *vk,
                        scan: *scan,
                        extended: *extended,
                    }
                } else {
                    hrafnspan_proto::InputEvent::KeyUp {
                        vk: *vk,
                        scan: *scan,
                        extended: *extended,
                    }
                };
                hrafnspan_input::create()?.inject(&event)?;
            }
            Input::MoveAbs { x, y } => {
                let flags = MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE;
                send(&[mouse_input(
                    normalize(*x, width),
                    normalize(*y, height),
                    0,
                    flags,
                )])?;
            }
            Input::MoveRel { dx, dy } => send(&[mouse_input(*dx, *dy, 0, MOUSEEVENTF_MOVE)])?,
            Input::Button { button, down } => {
                let flag = match (button, down) {
                    (0, true) => MOUSEEVENTF_LEFTDOWN,
                    (0, false) => MOUSEEVENTF_LEFTUP,
                    (1, true) => MOUSEEVENTF_RIGHTDOWN,
                    (1, false) => MOUSEEVENTF_RIGHTUP,
                    (2, true) => MOUSEEVENTF_MIDDLEDOWN,
                    (2, false) => MOUSEEVENTF_MIDDLEUP,
                    (other, _) => return Err(anyhow!("不认识的鼠标键 {other}（只有 0/1/2）")),
                };
                send(&[mouse_input(0, 0, 0, flag)])?;
            }
            Input::Wheel { delta } => {
                send(&[mouse_input(0, 0, *delta as u32, MOUSEEVENTF_WHEEL)])?;
            }
            Input::Key { vk, down } => send(&[key_input(*vk, 0, !*down, false)])?,
            Input::Text(text) => {
                // 逐 UTF-16 码点走 KEYEVENTF_UNICODE：不查键盘布局，中英文/符号
                // 都能原样打进去（安全桌面上的密码框就吃这个）。
                let mut batch = Vec::with_capacity(text.encode_utf16().count() * 2);
                for unit in text.encode_utf16() {
                    batch.push(key_input(0, unit, false, true));
                    batch.push(key_input(0, unit, true, true));
                }
                send(&batch)?;
            }
        }
        // SendInput preserves ordering; per-event sleeps accumulate pointer latency.
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_covers_screen_edges() {
        assert_eq!(normalize(0, 1920), 0);
        assert_eq!(normalize(1919, 1920), 65535);
        // 越界坐标钳到边界，而不是回绕（回绕会把右下角的按钮点成左上角）。
        assert_eq!(normalize(-5, 1920), 0);
        assert_eq!(normalize(5000, 1920), 65535);
        // 退化屏幕尺寸不能除零。
        assert_eq!(normalize(0, 0), 0);
        assert_eq!(normalize(5, 1), 0);
        // 1920 像素取 0..1919 映射，中心像素 960 对应 32785（65535*960/1919），
        // 与 32767 差 18 是离散化本身，不是算错；这里只要求落在中心附近。
        let mid = normalize(960, 1920);
        assert!(
            (32760..=32800).contains(&mid),
            "中心像素应落在 32768 附近，实际 {mid}"
        );
        let mid_y = normalize(600, 1200);
        assert!(
            (32760..=32800).contains(&mid_y),
            "纵向中心也应落在附近，实际 {mid_y}"
        );
        // 单调性：右边的像素不能映射到更小的值（否则点击顺序会反直觉）。
        assert!(normalize(1000, 1920) < normalize(1001, 1920));
    }

    #[test]
    fn input_struct_has_the_win32_size() {
        // SendInput 的 cbsize 必须是 INPUT 的确切大小；这条钉住"结构体别变胖"。
        let expected = if cfg!(target_pointer_width = "64") {
            40
        } else {
            28
        };
        assert_eq!(std::mem::size_of::<INPUT>(), expected);
    }

    #[test]
    fn parses_key_specs() {
        assert_eq!(
            parse_key("esc").unwrap(),
            KeyPress {
                vk: 0x1B,
                alt: false
            }
        );
        assert_eq!(
            parse_key("alt-n").unwrap(),
            KeyPress {
                vk: 0x4E,
                alt: true
            }
        );
        assert_eq!(
            parse_key("Y").unwrap(),
            KeyPress {
                vk: 0x59,
                alt: false
            }
        );
        assert_eq!(
            parse_key("f4").unwrap(),
            KeyPress {
                vk: 0x73,
                alt: false
            }
        );
        assert_eq!(
            parse_key("0x4e").unwrap(),
            KeyPress {
                vk: 0x4E,
                alt: false
            }
        );
    }

    #[test]
    fn rejects_bad_key_specs() {
        assert!(parse_key("n-alt").is_err());
        assert!(parse_key("f0").is_err());
        assert!(parse_key("nonsense-key").is_err());
    }

    #[test]
    fn parses_coordinates() {
        assert_eq!(parse_xy("332,412").unwrap(), (332, 412));
        assert_eq!(parse_xy(" 10 , -5 ").unwrap(), (10, -5));
    }

    #[test]
    fn rejects_malformed_coordinates() {
        assert!(parse_xy("332").is_err());
        assert!(parse_xy("a,b").is_err());
    }
}
