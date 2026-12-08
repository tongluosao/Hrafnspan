//! 调试用：连安全桌面控制管道，按一次键（按下+抬起）。
//! 用法：send_key <session> <nonce-hex> <vk-decimal>

use std::time::Duration;

use hrafnspan_elevate::ctl::{CtlClient, Input, Msg, Reply};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 4 {
        anyhow::bail!("用法：send_key <session> <nonce-hex> <vk-decimal>");
    }
    let session: u32 = args[1].parse()?;
    let nonce = u64::from_str_radix(args[2].trim_start_matches("0x"), 16)?;
    let vk: u16 = args[3].parse()?;

    let ctl = CtlClient::connect(session, nonce, Duration::from_millis(3000))?;
    ctl.handshake(
        &std::env::current_exe()?.display().to_string(),
        Duration::from_millis(3000),
    )?;
    ctl.send(&Msg::Input {
        seq: 1,
        items: vec![
            Input::Key { vk, down: true },
            Input::Key { vk, down: false },
        ],
    })?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        match ctl.recv(Duration::from_millis(500))? {
            Some(Reply::Ack { seq }) => {
                println!("ack seq={seq}");
                return Ok(());
            }
            Some(other) => println!("skip: {other:?}"),
            None => {}
        }
    }
    anyhow::bail!("5 秒内没收到 Ack");
}
