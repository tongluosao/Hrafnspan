// 真机冒烟（命名管道版）：起真实的 patched VIIPER，全程走 Windows 命名管道。
//
// 这不是单测（需要外部 viiper.exe，也不该在 CI 上跑），而是「协议实现到底对不对」的证据：单测里的假服务器
// 只能证明我们按文档拼了字节，这个例子证明真实服务端认这些字节，且控制面与设备流都跑在命名管道上、没有 TCP API 端口。
//
// 用法：
// 1. 先构建 fork：powershell -File third_party/hid/viiper-pipe/build.ps1 -OutDir <构建输出目录>
// 2. 跑：
//    set VIIPER_EXE=<构建输出目录>\viiper.exe
//    cargo run -p hrafnspan-hid --example smoke_viiper_pipe
//
// 自动挂载默认关闭（--api.auto-attach-local-client=false）：没装 usbip-win2 的 UDE 驱动时开着它会让 bus/add 返回 409；
// 关掉之后设备仍会建在总线上，足以验证 API 与设备流。「能不能被 Raw Input 看见」是另一条验收（examples/smoke_raw_input.rs）。
//
// 装了驱动的机器上要验「设备真的挂进 USB 栈」，设 VIIPER_AUTO_ATTACH=1 再跑：
//   没装驱动 -> bus/add 409（这条路径本身就是「驱动缺失」的证据）
//   装了驱动 -> bus/add 成功，设备出现在设备树的 USB 节点下
//
// 输出是一行 JSON（方便机器校验）+ 人类可读的 [ok] 行。

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hrafnspan_hid::api::ViiperApi;
use hrafnspan_hid::device::{KeyboardDevice, MouseDevice};
use hrafnspan_hid::pipe::normalize_name;
use hrafnspan_hid::proc::{default_pipe_name, reserve_loopback_port};
use hrafnspan_hid::HidKey;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::var("VIIPER_EXE").map_err(|_| "缺少环境变量 VIIPER_EXE")?;

    // 管道名带 pid + 随机后缀：同一台机器上并发跑两次也不会互相连到对方的管道。
    let pipe_path = normalize_name(&default_pipe_name());
    let usb_port = reserve_loopback_port(0)?;
    println!("viiper = {exe}");
    println!("api    = {pipe_path}（命名管道，无 TCP 端口）");
    println!("usbip  = 127.0.0.1:{usb_port}（驱动只认 TCP，必须保留）");

    // 生产路径（proc::build_server_args）默认开着 auto-attach；冒烟默认关掉，
    // 由环境变量显式打开，这样"409 的成因"能被复现和验证。
    let auto_attach = matches!(
        std::env::var("VIIPER_AUTO_ATTACH").as_deref(),
        Ok("1") | Ok("true") | Ok("TRUE")
    );
    println!("attach = {}", if auto_attach { "auto" } else { "off" });

    let log_path = std::env::temp_dir().join("hrafnspan-hid-smoke-viiper-pipe.log");
    let log = std::fs::File::create(&log_path)?;

    let mut child = Command::new(&exe)
        .args([
            "server",
            "--usb.addr",
            &format!("127.0.0.1:{usb_port}"),
            "--api.pipe",
            &pipe_path,
            // 显式给值：kong 的 bool 标志支持 --flag=false，比"省略即 true"更难误读。
            &format!("--api.auto-attach-local-client={auto_attach}"),
            "--update-notify=none",
            "--no-tray",
        ])
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log))
        .spawn()?;
    let pid = child.id();
    println!("[ok] 已启动 viiper.exe pid={pid}");

    let api = ViiperApi::new_pipe(&pipe_path, Duration::from_millis(1500));
    let deadline = Instant::now() + Duration::from_secs(10);
    let ping = loop {
        match api.ping() {
            Ok(p) => break p,
            Err(e) => {
                if Instant::now() >= deadline {
                    let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
                    let _ = child.kill();
                    return Err(format!("等待命名管道就绪超时：{e}；日志：{tail}").into());
                }
                // 管道还没建出来时 CreateFileW 会一直失败，PipeStream::connect 内部
                // 已经按超时轮询，这里再退一步重试是为了覆盖"进程刚起"的窗口。
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    println!(
        "[ok] ping -> server={} version={}",
        ping.server, ping.version
    );

    let bus = api.bus_create()?;
    println!("[ok] bus/create -> busId={bus}");

    let kb = api.bus_add(bus, "keyboard")?;
    println!(
        "[ok] bus/{bus}/add keyboard -> devId={} vid={} pid={} type={}",
        kb.dev_id, kb.vid, kb.pid, kb.kind
    );
    let mouse = api.bus_add(bus, "mouse")?;
    println!(
        "[ok] bus/{bus}/add mouse -> devId={} vid={} pid={} type={}",
        mouse.dev_id, mouse.vid, mouse.pid, mouse.kind
    );

    // 设备流：add 之后 5 秒内必须连上，否则服务端会删设备。
    // 这里**不做 try_clone**：管道句柄不可复制，设备流交给 KeyboardDevice 独占，
    // 读 LED 也走它（KeyboardDevice::read_led）。
    let kb_stream = api.open_device_stream(bus, &kb.dev_id)?;
    println!("[ok] keyboard device stream 已建立（命名管道）");
    let mut keyboard = KeyboardDevice::new(kb_stream);
    keyboard.key(HidKey::A, true)?;
    std::thread::sleep(Duration::from_millis(50));
    let led = keyboard
        .read_led(Duration::from_millis(400))
        .unwrap_or(None);
    keyboard.key(HidKey::A, false)?;
    println!("[ok] 键盘帧 A down/up 已写入；LED 字节 = {led:?}");

    let mouse_stream = api.open_device_stream(bus, &mouse.dev_id)?;
    let mut pointer = MouseDevice::new(mouse_stream);
    pointer.move_relative(10, -10)?;
    pointer.set_button(0, true)?;
    pointer.set_button(0, false)?;
    pointer.scroll(120, 0)?;
    println!("[ok] 鼠标报文（移动/左键/滚轮）已写入");

    api.bus_remove_device(bus, &kb.dev_id)?;
    api.bus_remove_device(bus, &mouse.dev_id)?;
    api.bus_remove(bus)?;
    println!("[ok] bus/{bus}/remove <devId> x2 + bus/remove {bus}");

    let _ = child.kill();
    let _ = child.wait();

    let summary = serde_json::json!({
        "transport": "named_pipe",
        "pipe": pipe_path,
        "usbip_addr": format!("127.0.0.1:{usb_port}"),
        "pid": pid,
        "server": ping.server,
        "version": ping.version,
        "bus_id": bus,
        "keyboard": { "dev_id": kb.dev_id, "vid": kb.vid, "pid": kb.pid },
        "mouse": { "dev_id": mouse.dev_id, "vid": mouse.vid, "pid": mouse.pid },
        "led_byte": led,
        "log": log_path.display().to_string(),
    });
    println!("[json] {summary}");
    println!("[done] 全部通过；VIIPER 日志：{}", log_path.display());
    Ok(())
}
