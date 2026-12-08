//! 调试用：连安全桌面控制管道，发一次 Ctrl+Alt+Del（SAS）。
//! 用法：send_sas <session> <nonce-hex>

use std::time::Duration;

use hrafnspan_elevate::ctl::{CtlClient, Msg, Reply};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        anyhow::bail!("用法：send_sas <session> <nonce-hex>");
    }
    let session: u32 = args[1].parse()?;
    let nonce = u64::from_str_radix(args[2].trim_start_matches("0x"), 16)?;

    let ctl = CtlClient::connect(session, nonce, Duration::from_millis(3000))?;
    let hello = ctl.handshake(
        &std::env::current_exe()?.display().to_string(),
        Duration::from_millis(3000),
    )?;
    println!("hello: {hello:?}");
    ctl.send(&Msg::Sas {})?;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    while std::time::Instant::now() < deadline {
        match ctl.recv(Duration::from_millis(500))? {
            Some(Reply::Sas { ok, error }) => {
                println!("sas: ok={ok} error={error:?}");
                return if ok {
                    Ok(())
                } else {
                    anyhow::bail!("SAS 失败：{error:?}")
                };
            }
            Some(other) => println!("skip: {other:?}"),
            None => {}
        }
    }
    anyhow::bail!("8 秒内没收到 Sas 结果");
}
