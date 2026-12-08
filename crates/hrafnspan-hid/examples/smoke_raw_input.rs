// 真机验收：虚拟 HID 的 Raw Input 可见性与 1 kHz 连续移动。
//
// 与 smoke_viiper_pipe 的分工：那个验协议（ping/bus/add/设备流）且默认不开 auto-attach；
// 本例子走生产路径（hrafnspan_hid::proc::build_server_args 起 VIIPER，auto-attach 开），让 usbip-win2 的 UDE
// 驱动真的把设备挂进本机 USB 栈，再把键鼠报文打进去。外部观察者是 Win32 Raw Input 监听程序（不在仓库里）。
//
// 用法：
//   $env:VIIPER_EXE='...\viiper.exe'
//   $env:OR_HID_MOVES='2000'          # 相对移动次数，默认 2000
//   $env:OR_HID_RATE_HZ='1000'        # 目标速率，默认 1000
//   $env:OR_HID_HOLD_SECS='8'         # 发完之后保持设备存活，默认 8 秒
//   $env:OR_HID_KEY_HOLD_MS='60'      # 键盘 A 按住时长（长按检查用），默认 60 ms
//   $env:OR_HID_SKIP_EVENTS='1'       # 只挂设备、不注入任何键鼠事件（长稳测试用）
//   cargo run -p hrafnspan-hid --example smoke_raw_input
//
// 输出：人类可读的 [ok] 行 + 一行 [json] 汇总（方便机器比对 Raw Input 侧统计）。
//
// 这里量的是控制面写入耗时（write_all 到命名管道返回），不是游戏内延迟；游戏内延迟还要加 USB 轮询、驱动、
// 窗口消息、渲染，本例子不做那个承诺。

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hrafnspan_hid::api::ViiperApi;
use hrafnspan_hid::device::{KeyboardDevice, MouseDevice};
use hrafnspan_hid::pipe::normalize_name;
use hrafnspan_hid::proc::{build_server_args, default_pipe_name, reserve_loopback_port};
use hrafnspan_hid::HidKey;

/// 兜底杀掉 VIIPER：示例里 anyhow 的 `?` 会在 bus/add 失败时提前返回，
/// 没有 guard 就会留下一个孤儿 server（真机 409 时实际发生过）。
struct ChildGuard(std::process::Child);

impl std::ops::Deref for ChildGuard {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// 直方图式的分位数：先排序再取第 p 分位。
fn percentile(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::var("VIIPER_EXE").map_err(|_| "缺少环境变量 VIIPER_EXE")?;
    let moves = env_u64("OR_HID_MOVES", 2000);
    let rate_hz = env_u64("OR_HID_RATE_HZ", 1000).max(1);
    let hold = Duration::from_secs(env_u64("OR_HID_HOLD_SECS", 8));
    let key_hold = Duration::from_millis(env_u64("OR_HID_KEY_HOLD_MS", 60));
    let skip_events = std::env::var("OR_HID_SKIP_EVENTS")
        .map(|v| matches!(v.as_str(), "1" | "true" | "on" | "yes"))
        .unwrap_or(false);

    let pipe = normalize_name(&default_pipe_name());
    let usb_port = reserve_loopback_port(0)?;
    let log_path = std::env::temp_dir().join("hrafnspan-hid-smoke-rawinput.log");
    let log = std::fs::File::create(&log_path)?;

    // 生产参数（含 --api.auto-attach-local-client），不手写一份会漂移的命令行。
    let args = build_server_args(&pipe, usb_port);
    let mut child = ChildGuard(
        Command::new(&exe)
            .args(&args)
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .spawn()?,
    );
    println!("viiper = {exe} pid={}", child.id());
    println!("args   = {}", args.join(" "));

    let api = ViiperApi::new_pipe(&pipe, Duration::from_secs(3));
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match api.ping() {
            Ok(p) => {
                println!("[ok] ping -> {} {}", p.server, p.version);
                break;
            }
            Err(e) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    return Err(format!("等待 VIIPER 就绪超时：{e}").into());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }

    let bus = api.bus_create()?;
    let t = Instant::now();
    let kb = api.bus_add(bus, "keyboard")?;
    let kb_attach = t.elapsed();
    println!(
        "[ok] bus/{bus}/add keyboard -> devId={} {}:{} 挂载耗时={} ms（auto-attach 真机）",
        kb.dev_id,
        kb.vid,
        kb.pid,
        kb_attach.as_millis()
    );
    let t = Instant::now();
    let mouse = api.bus_add(bus, "mouse")?;
    let mouse_attach = t.elapsed();
    println!(
        "[ok] bus/{bus}/add mouse -> devId={} {}:{} 挂载耗时={} ms",
        mouse.dev_id,
        mouse.vid,
        mouse.pid,
        mouse_attach.as_millis()
    );

    let mut keyboard = KeyboardDevice::new(api.open_device_stream(bus, &kb.dev_id)?);
    let mut pointer = MouseDevice::new(api.open_device_stream(bus, &mouse.dev_id)?);
    println!("[ok] 两条设备流已建立");

    // 给外部 Raw Input 监听器一点时间（它先启动，这里只是让日志有清晰的起点）。
    std::thread::sleep(Duration::from_millis(1200));

    // 1) 键盘可见性：按 A（HID usage 0x04 → scancode 0x1e / VK 0x41）。
    //    长稳测试只挂设备、不打事件，避免干扰正在使用这台机器的人。
    if !skip_events {
        let kb_start = Instant::now();
        keyboard.key(HidKey::A, true)?;
        std::thread::sleep(key_hold);
        keyboard.key(HidKey::A, false)?;
        println!(
            "[ok] 键盘 A down/up 已写入（{} ms 处）",
            kb_start.elapsed().as_millis()
        );

        // 2) 鼠标按键。
        pointer.set_button(0, true)?;
        std::thread::sleep(Duration::from_millis(30));
        pointer.set_button(0, false)?;
    } else {
        println!("[ok] OR_HID_SKIP_EVENTS=1：跳过键盘/按键注入");
    }

    // 移动模式：+4 x4 / -4 x4（净位移 0，单次报文位移都不为 0）。
    // Windows 会把连续小位移合并成一条 WM_INPUT，±1 相加为 0 后既看不出合并也看不出丢点；
    // ±4 对称块的绝对位移之和可对账（2000 次 × 4 = 8000）。
    let period = Duration::from_secs(1) / rate_hz as u32;
    let start = Instant::now();
    let mut latencies: Vec<u128> = Vec::with_capacity(moves as usize);
    let mut sent_abs_dx: i64 = 0;
    for i in 0..moves {
        let dx = if (i / 4) % 2 == 0 { 4 } else { -4 };
        let target = start + period * (i as u32);
        let now = Instant::now();
        if target > now {
            let wait = target - now;
            if wait > Duration::from_millis(1) {
                std::thread::sleep(wait - Duration::from_micros(900));
            } else {
                std::hint::spin_loop();
            }
        }
        let w = Instant::now();
        pointer.move_relative(dx, 0)?;
        latencies.push(w.elapsed().as_nanos());
        sent_abs_dx += dx.unsigned_abs() as i64;
    }
    let elapsed = start.elapsed();
    latencies.sort_unstable();
    let p50 = percentile(&latencies, 0.50);
    let p95 = percentile(&latencies, 0.95);
    let p99 = percentile(&latencies, 0.99);
    let max = *latencies.last().unwrap_or(&0);
    println!(
        "[ok] {moves} 次相对移动：耗时 {:.3} s，实际 {:.0} Hz，|dx| 合计 {sent_abs_dx}，写入 p50={:.0} µs p95={:.0} µs p99={:.0} µs max={:.0} µs",
        elapsed.as_secs_f64(),
        moves as f64 / elapsed.as_secs_f64(),
        p50 as f64 / 1000.0,
        p95 as f64 / 1000.0,
        p99 as f64 / 1000.0,
        max as f64 / 1000.0
    );

    // 3) 保持设备存活：外部脚本在这段时间里查设备树、等 WM_INPUT 落盘。
    println!(
        "[ok] 设备保持 {} 秒（pid={} busId={} kb={} mouse={}），外部可查设备树",
        hold.as_secs(),
        child.id(),
        bus,
        kb.dev_id,
        mouse.dev_id
    );
    std::thread::sleep(hold);

    api.bus_remove_device(bus, &kb.dev_id)?;
    api.bus_remove_device(bus, &mouse.dev_id)?;
    api.bus_remove(bus)?;
    let _ = child.kill();
    let _ = child.wait();

    let summary = serde_json::json!({
        "transport": "named_pipe",
        "pipe": pipe,
        "usbip_addr": format!("127.0.0.1:{usb_port}"),
        "attach": "auto",
        "kb_attach_ms": kb_attach.as_millis() as u64,
        "mouse_attach_ms": mouse_attach.as_millis() as u64,
        "keyboard": { "dev_id": kb.dev_id, "vid": kb.vid, "pid": kb.pid },
        "mouse": { "dev_id": mouse.dev_id, "vid": mouse.vid, "pid": mouse.pid },
        "moves_sent": moves,
        "rate_target_hz": rate_hz,
        "elapsed_ms": elapsed.as_millis() as u64,
        "achieved_hz": (moves as f64 / elapsed.as_secs_f64()).round() as u64,
        "sent_abs_dx": sent_abs_dx,
        "write_p50_us": p50 / 1000,
        "write_p95_us": p95 / 1000,
        "write_p99_us": p99 / 1000,
        "write_max_us": max / 1000,
        "viiper_log": log_path.display().to_string(),
    });
    println!("[json] {summary}");
    Ok(())
}
