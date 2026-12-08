//! 真机联调测试：唯一一条会真的起 viiper.exe 的测试，默认 #[ignore]。
//!
//! 手动跑：
//!   set VIIPER_EXE=<构建输出目录>\viiper.exe
//!   cargo test -p hrafnspan-hid --test live_viiper_pipe -- --ignored --nocapture
//!
//! 默认不跑：需要外部二进制、几十毫秒的进程启动窗口，而且会真的建虚拟设备，CI 上只会带来时灵时不灵的红灯；
//! 真实链路由发布前的人工冒烟（examples/smoke_viiper_pipe）覆盖。

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use hrafnspan_hid::api::ViiperApi;
use hrafnspan_hid::device::KeyboardDevice;
use hrafnspan_hid::pipe::normalize_name;
use hrafnspan_hid::proc::{default_pipe_name, reserve_loopback_port};
use hrafnspan_hid::HidKey;

/// 子进程看守：测试失败（panic）时也必须把 viiper 杀掉，
/// 否则一个残留进程会占着管道名和 USB/IP 端口，下一次跑就"莫名其妙连不上"。
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "需要 VIIPER_EXE 指向 viiper.exe（见文件头）"]
fn live_viiper_pipe_roundtrip() {
    let exe = std::env::var("VIIPER_EXE").expect("必须设置 VIIPER_EXE");
    let pipe = normalize_name(&default_pipe_name());
    let usb_port = reserve_loopback_port(0).expect("挑一个空闲 USB/IP 端口");

    let log_path = std::env::temp_dir().join(format!(
        "hrafnspan-hid-live-pipe-{}.log",
        std::process::id()
    ));
    let log = std::fs::File::create(&log_path).expect("创建日志");

    let child = Command::new(&exe)
        .args([
            "server",
            "--usb.addr",
            &format!("127.0.0.1:{usb_port}"),
            "--api.pipe",
            &pipe,
            // 冒烟机通常没装 UDE 驱动：开着 auto-attach 会让 bus/add 返回 409。
            "--api.auto-attach-local-client=false",
            "--update-notify=none",
            "--no-tray",
        ])
        .stdout(Stdio::from(log.try_clone().expect("复制日志句柄")))
        .stderr(Stdio::from(log))
        .spawn()
        .expect("启动 viiper.exe");
    let _guard = Guard(child);

    let api = ViiperApi::new_pipe(&pipe, Duration::from_millis(1500));
    let deadline = Instant::now() + Duration::from_secs(10);
    let ping = loop {
        match api.ping() {
            Ok(p) => break p,
            Err(e) => {
                if Instant::now() >= deadline {
                    let tail = std::fs::read_to_string(&log_path).unwrap_or_default();
                    panic!("命名管道 {pipe} 10 秒内没就绪：{e}\n日志：{tail}");
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    };
    assert_eq!(ping.server, "VIIPER");

    let bus = api.bus_create().expect("bus/create");
    let kb = api.bus_add(bus, "keyboard").expect("bus/add keyboard");
    let mouse = api.bus_add(bus, "mouse").expect("bus/add mouse");

    let kb_stream = api
        .open_device_stream(bus, &kb.dev_id)
        .expect("打开键盘设备流（命名管道）");
    let mut keyboard = KeyboardDevice::new(kb_stream);
    assert!(keyboard.key(HidKey::A, true).expect("按下 A"));
    assert!(keyboard.key(HidKey::A, false).expect("松开 A"));

    let mouse_stream = api
        .open_device_stream(bus, &mouse.dev_id)
        .expect("打开鼠标设备流（命名管道）");
    drop(mouse_stream);

    api.bus_remove_device(bus, &kb.dev_id).expect("移除键盘");
    api.bus_remove_device(bus, &mouse.dev_id).expect("移除鼠标");
    api.bus_remove(bus).expect("移除总线");
}
/// 生产路径（proc.rs + supervisor.rs）也走一遍：这才是 agent 真正调用的代码。
/// 区别：上面手搓命令行，这里由 ViiperProcess::spawn 自己拼参数（--api.pipe ...）、自己等就绪；参数拼错或
/// wait_ready 还在等 TCP 端口都会让这条失败。
#[test]
#[ignore = "需要 VIIPER_EXE；且要求目标机装了 usbip-win2 驱动（否则 bus/add 409）"]
fn live_supervisor_uses_named_pipe() {
    let exe = match std::env::var("VIIPER_EXE") {
        Ok(v) => v,
        Err(_) => return,
    };
    use hrafnspan_hid::supervisor::HidSupervisor;
    use hrafnspan_hid::{HidConfig, HidState};

    let cfg = HidConfig {
        enabled: true,
        viiper_path: Some(std::path::PathBuf::from(exe)),
        ..Default::default()
    };
    let sup = HidSupervisor::start(cfg);
    match sup.state() {
        HidState::Ready { api_port, .. } => {
            assert_eq!(api_port, 0, "管道模式下不应有 TCP API 端口");
            let status = sup.status();
            assert!(status.ready);
            assert_eq!(status.api_port, Some(0));
            assert!(
                status.describe().contains("命名管道"),
                "{}",
                status.describe()
            );
        }
        // 没装 usbip-win2 的机器上 bus/add 会 409（auto-attach 找不到 usbip.exe）。
        // 这不代表管道失败：走到这一步说明 ping / bus/create / bus/add 已经全通过命名管道打到了服务端
        // （日志见 C:\ProgramData\Hrafnspan\hid\viiper.log）。故把「环境缺驱动」与「管道故障」分开：前者跳过断言，后者 panic。
        HidState::Failed { reason } if reason.contains("usbip") || reason.contains("USB 栈") => {
            eprintln!("[skip] 本机没有 usbip-win2 驱动，管道链路已走通到 bus/add：{reason}");
        }
        other => panic!(
            "supervisor 未能就绪：{other:?}（原因：{:?}）",
            sup.status().reason
        ),
    }
    sup.shutdown();
}
