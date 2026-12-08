//! 调试用：连安全桌面控制管道，发一次绝对坐标左键点击，验证输入注入。
//! 用法：send_click <session> <nonce-hex> <x> <y>

use std::time::Duration;

use hrafnspan_elevate::ctl::{CtlClient, Input, Msg, Reply};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        anyhow::bail!("用法：send_click <session> <nonce-hex> <x> <y>");
    }
    let session: u32 = args[1].parse()?;
    let nonce = u64::from_str_radix(args[2].trim_start_matches("0x"), 16)?;
    let x: i32 = args[3].parse()?;
    let y: i32 = args[4].parse()?;

    let ctl = CtlClient::connect(session, nonce, Duration::from_millis(2000))?;
    ctl.send(&Msg::Hello {
        client_pid: std::process::id(),
        client_exe: std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default(),
    })?;
    let ack = ctl.recv(Duration::from_millis(2000))?;
    println!("hello: {:?}", ack);
    if !matches!(ack, Some(Reply::HelloAck { .. })) {
        anyhow::bail!("没有收到 HelloAck");
    }
    ctl.send(&Msg::Input {
        seq: 1,
        items: vec![
            Input::MoveAbs { x, y },
            Input::Button {
                button: 0,
                down: true,
            },
            Input::Button {
                button: 0,
                down: false,
            },
        ],
    })?;
    let ack = ctl.recv(Duration::from_millis(2000))?;
    println!("click: {:?}", ack);
    if !matches!(ack, Some(Reply::Ack { seq: 1 })) {
        anyhow::bail!("没有收到点击 Ack");
    }
    Ok(())
}
