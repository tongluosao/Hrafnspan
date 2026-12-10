//! 被控端：接受一个控制端连接 → 采集屏幕 → 编码 → 分片发送；同时接收输入事件并注入。
//! 采集/编码同步阻塞，跑独立 OS 线程；与 tokio 侧用容量 2 的有界队列连接，满则丢帧（保最新画面）。

mod account;
mod auth;
// 按需虚拟显示器（T2）：控制端要一个本机没有的分辨率时才加一块虚拟屏。
mod capture_vdd;
mod offline;
// 虚拟 USB HID 输入：VIIPER 独立进程 + usbip-win2 的 UDE 驱动；默认关闭，失败回退 SendInput。
mod hid_input;
// 直连端口的防火墙自检：缺规则时把「为什么连不上」写进 stderr，外壳据此提示。
mod firewall_hint;
// 安全桌面（UAC/登录界面）采集的只读接线：真正的采集在 LocalSystem 服务里。
mod secure_helper;
mod secure_stream;
// --upnp（UPnP / NAT-PMP 端口映射）：只在直连监听模式下启用。
mod direct_upnp;
mod network_settings;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Parser;
use tracing::{debug, info, warn};

use hrafnspan_capture::{Capture, CaptureError, FrameData};
use hrafnspan_codec::{create_encoder_selected, EncoderConfig, EncoderSelection, VideoEncoder};
use hrafnspan_common::{init_logging, install_panic_hook, SessionClock};
use hrafnspan_files::{FileReceiver, FileSender};
use hrafnspan_proto::{
    ClipboardFiles, ClipboardImage, ClipboardUpdate, CodecId, DisplayModeEntry, DisplayModeResult,
    DisplayModes, EncoderStats, FileAccept, FileChunk, FileFinish, FileResult, FileStart,
    FileStartTree, FileVerify, FileWritten, FrameHeader, HelloAck, Kicked, Message, Notice,
    NoticeCode, NoticeLevel, OutputModes, PullPlan as PullPlanMsg, StartStream, StatsReport,
    CAP_AUDIO, CAP_BITRATE_CONTROL, CAP_CLIPBOARD, CAP_CLIPBOARD_FILES, CAP_CLIPBOARD_IMAGE,
    CAP_CODEC_HEVC, CAP_CRASH_REPORT, CAP_CURSOR_ANIM, CAP_CURSOR_SHAPE, CAP_DISPLAY_MODE,
    CAP_DISPLAY_MODES, CAP_ENCODER_STATS, CAP_FEC_CONTROL, CAP_FILE_TRANSFER, CAP_FILE_TREE,
    CAP_FILE_WRITTEN, CAP_FPS_CONTROL, CAP_INPUT_TEXT, CAP_KEYFRAME_REQUEST, CAP_KICK, CAP_NO_AUTH,
    CAP_OUTPUT_LIST, CAP_OUTPUT_SELECT, CAP_PEN, CAP_PULL, CAP_RELATIVE_MOUSE, CAP_RETRANSMIT,
    CAP_SESSION_NOTICE, CAP_TOUCH, CAP_VOICE, DEFAULT_FRAGMENT_SIZE, MAX_BITRATE_KBPS,
    MAX_DISPLAY_MODES_PER_OUTPUT, MAX_FILE_SIZE, MAX_PULL_FILES, MAX_RETRANSMIT_IDS,
    MIN_BITRATE_KBPS,
};
use hrafnspan_tls::{Accepted, TlsIdentity};
use hrafnspan_transport::{BoxedStream, Connection, Listener};

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-agent", about = "Hrafnspan 被控端")]
struct Args {
    #[arg(long, hide = true)]
    display_watchdog: Option<u32>,
    #[arg(long, hide = true)]
    display_journal: Option<PathBuf>,
    /// 监听地址。
    #[arg(long, default_value = "127.0.0.1:9500")]
    listen: String,

    /// 捕获后端：Windows 默认 dxgi，synthetic 用于显式测试。
    #[arg(long, default_value = if cfg!(windows) { "dxgi" } else { "synthetic" })]
    capture: String,

    /// 显示器序号（dxgi 后端使用；先用 --list-outputs 看有哪些）。
    ///
    /// 不指定时用 0；启用虚拟显示器且没指定时，自动选刚添加的那块虚拟屏。
    #[arg(long)]
    output: Option<usize>,

    /// 打印可用显示器列表后退出（不监听端口，锁屏下也能跑）。
    #[arg(long, default_value_t = false)]
    list_outputs: bool,

    /// 组件自检：按精确模式切到独占输出，结束后完整还原拓扑。
    #[arg(long, hide = true)]
    display_roundtrip: Option<String>,
    #[arg(long, hide = true, requires = "display_roundtrip")]
    display_roundtrip_fallback: bool,
    #[arg(long, hide = true)]
    display_cleanup_mtt: bool,

    /// 合成源宽度（synthetic 后端使用）。
    #[arg(long, default_value_t = 1280)]
    width: u32,

    /// 合成源高度。
    #[arg(long, default_value_t = 720)]
    height: u32,

    /// 只服务一个连接后退出：on / off（默认）。
    /// 默认 off：控制端断开后用户还要能立刻重连，只有一次性用途（脚本、演示）才用 on。
    #[arg(long, default_value = "off")]
    single_session: String,

    /// 输入注入模式：real（默认）、dry-run（只记录不注入）、off（完全不碰输入栈）。
    /// 默认 real：能连上的控制端本就被授权控制本机；演示/自测可显式传 --input off 或 dry-run。
    #[arg(long, default_value = "real")]
    input: String,

    /// 虚拟 USB HID 输入：auto（默认，跟随 config.json；文件不存在即关闭）/ on / off。
    /// 默认 auto：HID 需要装好 usbip-win2 的 UDE 驱动，没装时强行 on 只会每会话失败一次。
    #[arg(long, default_value = "auto")]
    hid_input: String,

    /// 熄屏自救时的「1 像素输入唤醒」：auto（默认，全屏 D3D 游戏里自动跳过）/ on / off。
    /// 全屏独占游戏里注入鼠标移动会切走焦点甚至被反作弊判成可疑输入，auto 时放弃黑屏自救。
    #[arg(long, default_value = "auto")]
    wake_input: String,

    /// 安全桌面（UAC / 登录界面）串流：on（默认）/ off。
    /// off 给企业策略用：锁屏与 UAC 只发一条静态提示；便携模式（没装服务）即使 on 也没有画面。
    #[arg(long, default_value = "on")]
    secure_desktop: String,

    /// 关闭鉴权（仅开发/自测）。生产环境必须保持默认的鉴权开启。
    #[arg(long, default_value_t = false)]
    no_auth: bool,

    /// 要求每次连接都带配对码：已授权的控制端不再免码，也不会记住新设备。
    #[arg(long, default_value_t = false)]
    pair_each_time: bool,

    /// 列出已授权的控制端（不启动服务，打印完就退出）。
    #[arg(long, default_value_t = false)]
    list_trusted: bool,

    /// 撤销授权：32 位十六进制 client id，或 all（不启动服务，删除完就退出）。
    #[arg(long)]
    forget_trusted: Option<String>,

    /// 指定配对码（8 位数字）。不指定时自动生成并打印在日志里。
    #[arg(long)]
    pair_code: Option<String>,

    /// Write a signed offline UDP offer (requires --transport quic and --stun).
    #[arg(long, requires_all = ["offline_return", "stun"])]
    offline_offer: Option<PathBuf>,
    /// Read the controller's signed return code from this file.
    #[arg(long, requires = "offline_offer")]
    offline_return: Option<PathBuf>,
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u64).range(30..=600))]
    offline_timeout_secs: u64,

    /// 身份与授权列表所在目录。
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// 剪贴板文本同步：on（默认）/ off。只有控制端也声明该能力时才真正启用。
    #[arg(long, default_value = "on")]
    clipboard: String,

    /// 诊断：连上约 1.2 秒后主动推一次这段剪贴板文本（不读系统剪贴板）。
    /// 用来验证控制端 --accept-clipboard 的收侧策略，绕开「内容没变就不发」的同步状态。
    #[arg(long)]
    simulate_clipboard_text: Option<String>,

    /// 传输加密：auto（默认，按首字节识别 TLS/明文）、on（强制 TLS）、off（明文）。
    /// QUIC 模式下该开关被忽略（QUIC 必然加密）。
    #[arg(long, default_value = "auto")]
    tls: String,

    /// 数据面传输：auto（默认，同时监听 TCP/QUIC）/ tcp / quic。
    #[arg(long, default_value = "auto")]
    transport: String,

    /// QUIC 拥塞控制算法：bbr（默认，抗随机丢包）/ cubic / reno。
    /// 只在 --transport quic 下有效；TCP 的拥塞控制由内核决定，这里管不到。
    #[arg(long, default_value = "bbr")]
    cc: String,

    /// 接收控制端发来的文件：on（默认）/ off。
    #[arg(long, default_value = "on")]
    file_transfer: String,

    /// 是否把本地落盘的崩溃报告推给控制端：on（默认）/ off。
    ///
    /// 报告里有路径与栈帧，属于诊断数据；关掉就只是留在本机。
    #[arg(long, default_value = "on")]
    crash_report: String,

    /// 单次连接最多推几份崩溃报告（默认 5，避免一次连上把旧报告全灌过去）。
    #[arg(long, default_value_t = 5)]
    max_crash_reports: usize,

    /// 是否保留发送历史并接受按帧号补发：on（默认）/ off（关掉后只能靠关键帧自愈，诊断用）。
    #[arg(long, default_value = "on")]
    retransmit: String,
    /// 诊断用：每收到一个文件块就睡这么多毫秒，把传输拖慢到可以中途掐断连接。
    #[arg(long, default_value_t = 0)]
    file_chunk_delay_ms: u64,

    /// 文件落盘目录（默认 <data-dir>/recv）。
    #[arg(long)]
    recv_dir: Option<PathBuf>,

    /// 是否在局域网广播自己（让控制端「扫描」得到）：on（默认）/ off。
    ///
    /// 广播只带设备名与端口，不带任何身份信息；关掉不影响手动填地址连接。
    #[arg(long, default_value = "on")]
    discover: String,

    /// 广播里显示的名字（默认取 COMPUTERNAME）。
    #[arg(long)]
    discover_name: Option<String>,

    /// mDNS 补充发现：on / off（默认 off）。
    /// 企业 AP 与热点常掐掉广播互访但放行组播；家庭网段用广播就够，多开一个组播监听只多一条防火墙提示。
    #[arg(long, default_value = "off")]
    mdns: String,

    /// 启动后打印一个连接码：on / off（默认）。
    /// 连接码是配对模式的手工会合点，抄到控制端即可连；中继模式没有监听端口，不打印。有效期 60 秒。
    #[arg(long, default_value = "off")]
    link_code: String,

    /// 连接码里额外带上 127.0.0.1：on / off（默认）。
    /// 只在本机调试或 adb reverse 时用；默认关，开启后回环排在候选末尾，不挤掉真实网卡地址。
    #[arg(long, default_value = "off")]
    link_code_loopback: String,

    /// 账号模式：信令服务器地址（比如 https://signal.example.com）。四项都给才启用。
    /// 启用后登录账号、把本机公钥注册成设备、连信令长连接等会话；数据面仍是下面的监听端口。
    #[arg(long)]
    account_base: Option<String>,

    /// 账号模式：登录邮箱。
    #[arg(long)]
    account_email: Option<String>,

    /// 账号模式：登录密码。密码与 TOTP 永远不会出现在日志里。
    #[arg(long)]
    account_password: Option<String>,

    /// 已登录的桌面外壳会话文件。敏感字段留在当前用户目录。
    #[arg(long)]
    account_session_file: Option<PathBuf>,

    /// 账号模式：账号开启了两步验证时，填当前的 6 位验证码（30 秒一换）。
    #[arg(long)]
    account_totp: Option<String>,

    /// 账号模式：注册到账号下的设备名（默认取 COMPUTERNAME）。
    #[arg(long)]
    device_name: Option<String>,

    /// 无账号会合：presence 服务端地址（比如 http://127.0.0.1:8787）。留空或 off = 关闭（默认）。
    /// 开启后每 60 秒用设备长期私钥签名上报「本机直连地址 + 已信任控制端 id 列表」；地址非法只告警。
    #[arg(long)]
    presence: Option<String>,

    /// 把直连监听端口映射到公网（UPnP IGD / NAT-PMP）：on / off（默认 off）。
    /// 只在直连监听且非回环时生效；成功后把 external_ip:external_port 交给 presence 上报，失败只告警。
    #[arg(long, default_value = "off")]
    upnp: String,

    /// 连上后把该文件推给控制端（对方需 --recv-dir）。可重复给出多个。
    ///
    /// 与 --send-dir 的区别：文件在**被控端**这台机器上，方向是反的。
    #[arg(long)]
    send_file: Vec<PathBuf>,

    /// 被控端主动把整个目录（递归）推给控制端，子目录会在对方还原。
    #[arg(long)]
    send_dir: Vec<PathBuf>,

    /// 允许控制端点名拉取本机文件（默认 off）。
    /// 比「把文件推过去」权限更强：对端可主动读本机任意普通文件，打开时建议同时开启鉴权。
    #[arg(long, default_value = "off")]
    allow_pull: String,

    /// QUIC datagram 上的前向纠错：on（默认）/ off。
    /// 开：开局每 8 片补 1 个异或校验片（+12.5% 带宽），强度随后由控制端按实测丢包率调；关：靠补发兜底。
    #[arg(long, default_value = "on")]
    fec: String,

    /// 发送侧整形（pacing）：on（默认）/ off。
    /// 开：一帧的 datagram 按目标码率的 1.5 倍摊到时间轴上发，压掉关键帧的微突发；关：交给 QUIC 拥塞控制。
    #[arg(long, default_value = "on")]
    pacing: String,

    /// 采集与编码两级流水：on（默认）/ off。
    /// on：CPU 帧进入 1 槽最新帧队列，采集与编码重叠；共享 D3D11 设备的 GPU 帧始终在编码线程采集，避免驱动互锁。
    #[arg(long, default_value = "on")]
    pipeline: String,

    /// 人为丢帧：每 N+1 帧丢弃 1 帧，用来验证关键帧请求的自愈路径。
    /// 仅用于测试与演示，正常使用请保持 0（不丢帧）。
    #[arg(long, default_value_t = 0)]
    simulate_frame_loss: u32,

    /// 合成源在第 N 帧之后切换分辨率（配合 --resize-to）。
    /// 真实场景对应显示器改分辨率/插拔屏幕：同一个采集源开始给出不同尺寸的帧。
    #[arg(long, default_value_t = 0)]
    resize_after: u32,

    /// 切换后的分辨率，形如 640x360。只有 --resize-after > 0 时生效。
    #[arg(long)]
    resize_to: Option<String>,

    /// 静止画面跳过编码：on（默认）/ off。
    /// 判据是整帧字节比较（不是采样），宁可多花内存带宽也不想漏掉真实变化。
    #[arg(long, default_value = "on")]
    static_skip: String,

    /// 合成源产出完全相同的帧（配合 --static-skip 验证静止画面路径）。
    /// 仅用于测试：真实桌面停止变化时本来就是逐字节相同的。
    #[arg(long, default_value = "off")]
    static_pattern: String,

    /// 诊断用：每帧编码后再额外睡这么多微秒，模拟编码端追不上帧率。
    /// 用来验证控制端的「编码耗时过高就降码率」决策。
    #[arg(long, default_value_t = 0)]
    fake_encode_us: u64,

    /// 诊断用：开流这么多秒之后停止取帧，模拟「显示器被关掉 / 采集卡不输出」（0 = 关闭）。
    /// 停滞通告与停顿期反复唤醒显示器只能靠它做确定性验证。
    #[arg(long, default_value_t = 0)]
    stall_after_secs: u64,

    /// Optional encoder-overload downsampling. Off preserves the selected display resolution.
    /// Explicit display changes disable downsampling for the remainder of the connection.
    #[arg(long, default_value = "off")]
    auto_scale: String,

    /// 是否把光标位置与形状发给控制端：on（默认）/ off。
    /// DXGI 帧里不含光标，控制端不补这一步就看不到指针。
    #[arg(long, default_value = "on")]
    cursor: String,

    /// 诊断用：不读真实光标，改发合成光标（off / still / move）。
    /// still 固定发 (100, 80) 的白色方块，move 沿圆周运动，用来验证位置更新与形状下发链路。
    #[arg(long, default_value = "off")]
    cursor_test: String,

    /// 本机控制管道名（不带 \\.\pipe\ 前缀）。给被控端面板用：
    /// 面板通过它要求"断开当前连接"，不必杀掉整个进程（杀进程会丢审计、丢 .part）。
    #[arg(long)]
    control_pipe: Option<String>,

    /// 诊断用：会话开始 N 秒后假装锁屏 3 秒，验证「远端已锁屏」这条通告。
    #[arg(long)]
    simulate_lock: Option<u64>,

    /// 运行期间是否阻止显示器休眠：on（默认）/ off。
    /// 显示器一睡着桌面复制就持续 ACCESS_LOST，而远端无人能点亮它；代价是本机不再自动熄屏。
    #[arg(long, default_value = "on")]
    keep_awake: String,

    /// 是否允许控制端改本机显示器模式（分辨率/刷新率）：off（默认）/ on。
    /// 改的是物理屏幕而不是这条会话，无人值守机器上很难补救；开启后进程退出会自动恢复原模式。
    #[arg(long, default_value = "off")]
    display_mode: String,

    /// 虚拟显示器：off（默认）；auto/on 允许“跟随本机”按需使用已安装的驱动。
    /// 不自研驱动：复用外部已签名的间接显示驱动；退出后恢复原屏并移除临时虚拟屏。
    #[arg(long, default_value = "off")]
    virtual_display: String,

    // Retain the argument for older launchers. Follow-controller supplies the mode.
    #[arg(long, hide = true, default_value = "1920x1080@60")]
    virtual_display_mode: String,

    // Accept old launch commands; virtual displays now always use an exclusive layout.
    #[arg(long = "virtual-display-exclusive", hide = true, default_value = "on")]
    _legacy_virtual_display_exclusive: String,

    /// 编码后端：auto（默认，按 nvenc→mft→软件 顺序回退）/ nvenc / mft / software。
    /// 显式指定 nvenc 或 mft 时不会静默回退，否则排查时容易「以为是 GPU，其实在烧 CPU」。
    #[arg(long, default_value = "auto")]
    encoder: String,

    /// 指定用哪块显卡做硬件编码：auto（默认）或 DXGI 适配器序号 0、1、2…
    /// auto 按 LUID 找在 CUDA 里有对应设备的 NVIDIA 卡；显式指定后失败直接报错，不悄悄回退到别的卡或 CPU。
    #[arg(long, default_value = "auto")]
    encoder_adapter: String,

    /// BGRA→NV12 色彩转换放显卡还是 CPU：on（默认）/ off。
    /// 只在 NVENC 的 D3D11 纹理路线上生效；显卡换算建不起来时自动退回 CPU 并记 nvenc_gpu_convert_unavailable。
    #[arg(long, default_value = "on")]
    gpu_convert: String,
    /// 让同一块显卡上的 DXGI 和 NVENC 直接交换 GPU 纹理（on/off）。
    #[arg(long, default_value = "on")]
    dxgi_gpu: String,

    /// 「上传 + 色彩转换」与 NVENC 编码是否重叠：on / off（默认）。
    /// on 时两张 NV12 纹理轮转，代价是输出晚一帧；只在 NVENC 的 D3D11 显卡换算路线上生效。
    #[arg(long, default_value = "off")]
    encode_overlap: String,

    /// 通过中继连出（形如 relay.example.com:9802），而不是监听本地端口。
    /// 适合被控端在 NAT 后面、没有公网可达地址的情况；中继只搬字节，加密仍由两端自己做。
    #[arg(long)]
    relay: Option<String>,

    /// 中继房间名（两端必须一致）。只有 --relay 时生效。
    #[arg(long)]
    room: Option<String>,

    /// 中继房间名由本机设备公钥派生：HMAC-SHA256(pubkey, "ORP1-RELAY-ROOM")[..32]。
    /// 与 --room 互斥；控制端需用同一派生规则（账号回退会自动派生）。
    #[arg(long, requires = "relay", conflicts_with = "room")]
    room_from_device: bool,

    /// 中继 token（与中继服务、控制端共享）。也可用 HRAFNSPAN_RELAY_TOKEN。
    /// 配置后 hello 会带 HMAC 证明，不再明文发送 token；最短 16 个字符。
    #[arg(long, requires = "relay")]
    relay_token: Option<String>,

    /// STUN 服务器地址（host:port），给打洞用；不填就不打洞，全程走中继。
    /// 打洞成功后媒体改走 QUIC 直连，中继只承担候选交换；STUN 不可达时退回本地地址当候选。
    #[arg(long)]
    stun: Option<String>,

    /// 第二个 STUN 服务器（host:port）。用同一个套接字问两次，
    /// 两次报出的映射端口不同就说明是对称型 NAT，打洞时启用端口预测。
    /// 不填则按友好 NAT 处理。只有 --stun 生效时才用。
    #[arg(long)]
    stun_alt: Option<String>,

    /// 手填的额外出口 IP（逗号分隔，只写 IP，不要端口），和自动候选一起报给控制端。
    /// 端口按 STUN 观测到的同族映射补齐；每条可标 NAT 类型（`203.0.113.7#nat4`）；只有 --stun 时生效。
    #[arg(long)]
    punch_extra: Option<String>,

    /// 打洞只走物理网卡（绕开 TUN / 代理虚拟网卡），只在 --stun 时有意义。
    /// 网卡默认自动挑（WLAN 优先），可用 HRAFNSPAN_PHYSICAL_IFACE=<网卡名或 IPv4> 强制指定。
    #[arg(long)]
    physical_only: bool,

    /// 音频来源：loopback（系统声音回环，默认）/ tone（440 Hz 合成音，用于自动化验证）/ off。
    ///
    /// 回环采集不可用时只告警并继续推视频：远程控制的可用性不该被一块声卡拖垮。
    #[arg(long, default_value = "loopback")]
    audio: String,

    /// Opus 音频码率（kbps）。96 对立体声音乐够用，语音场景可降到 48。
    #[arg(long, default_value_t = 96)]
    audio_kbps: u32,

    /// 视频码率硬上限（kbps），0 = 不限。控制端请求更高时按这个值下发。
    /// 控制端滑块只是请求：高于上限的一律夹到这条线，并回执一条通告让对端看到实际生效值。
    #[arg(long, default_value_t = 0)]
    max_kbps: u32,

    /// 语音活动检测（DTX）：on（默认，静音时几乎不占带宽）/ off（静音也照常编码）。
    /// 关掉用于对端要连续波形做音量表，或排查「安静时像掉线」（有些工具会把 DTX 帧当空包跳过）。
    #[arg(long, default_value = "on")]
    audio_dtx: String,

    /// 是否接收控制端的上行语音：on（默认）/ off。
    ///
    /// 关掉就不声明 CAP_VOICE，控制端不会打开麦克风，也不会浪费带宽。
    #[arg(long, default_value = "on")]
    voice_play: String,

    /// 把收到的语音写成 WAV（走文件而不是声卡，给自动化验证用）。
    #[arg(long)]
    voice_dump: Option<PathBuf>,

    /// 以服务 helper 模式运行：连命名管道、等服务下发监听地址。on / off（默认）。
    ///
    /// 只有被服务（Session 0）拉起时才该打开：它会覆盖 --listen，并接受服务下发的停止指令。
    #[arg(long, default_value = "off")]
    helper: String,

    /// Receive transient, TLS-bound authorizations from the verified service pipe.
    #[arg(long, hide = true)]
    broker_channel: bool,

    /// helper 模式连接的命名管道名（服务端用 pipe_name(会话号) 生成）。
    #[arg(long)]
    pipe: Option<String>,
}

/// 数据面传输方式（被控端本地定义，避免为一个小枚举引入控制端依赖）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Transport {
    Tcp,
    Quic,
}

impl Transport {
    fn parse(s: &str) -> Result<Self> {
        match s {
            "auto" | "tcp" | "tls" => Ok(Self::Tcp),
            "quic" | "udp" => Ok(Self::Quic),
            other => anyhow::bail!("--transport 只接受 tcp / quic，收到: {other}"),
        }
    }
}

type AcceptedConnection = (
    Connection<BoxedStream>,
    std::net::SocketAddr,
    Option<hrafnspan_quic::quinn::Connection>,
    bool,
    bool,
);

/// 直连、QUIC 和中继共用后续的握手、鉴权与推流。
enum Acceptor {
    Tcp {
        listener: Listener,
        quic: Option<hrafnspan_quic::quinn::Endpoint>,
        tls: Option<Arc<rustls::ServerConfig>>,
        require_tls: bool,
    },
    Quic {
        endpoint: hrafnspan_quic::quinn::Endpoint,
    },
    /// 主动连出到中继，由中继把对端接进来。
    Relay {
        addr: String,
        room: String,
        /// 中继 token；None 走旧的 v1 hello。
        relay_token: Option<String>,
        tls: Option<Arc<rustls::ServerConfig>>,
        require_tls: bool,
        /// TLS 身份：打洞成功后要用它在同一个 UDP 套接字上起 QUIC 端点。
        identity: Option<Arc<TlsIdentity>>,
        /// 打洞配置。None = 全程走中继。
        punch: Option<hrafnspan_relay::PunchConfig>,
        /// 打通后起 QUIC 端点用的拥塞控制算法（放进枚举里传，避免 accept() 再多一个参数）。
        cc: hrafnspan_quic::Congestion,
    },
}

/// 二期打洞参数。dev 必须是安装级稳定值：两条会话若拿到不同 dev，「中继把自己和自己配到一起」的检查会失效。
/// 这里读/写 %APPDATA%\Hrafnspan\install-id，并缓存一份（accept 循环不该每次重连都读盘）。
fn sym_punch_options() -> hrafnspan_relay::SymPunchOptions {
    static OPTS: std::sync::OnceLock<hrafnspan_relay::SymPunchOptions> = std::sync::OnceLock::new();
    OPTS.get_or_init(|| hrafnspan_relay::SymPunchOptions {
        dev: hrafnspan_common::load_or_create_install_id("Hrafnspan"),
        ..Default::default()
    })
    .clone()
}

/// 在已建立的 TCP 连接上做服务端 TLS（或按配置直接用明文）。
/// 直连与中继共用：中继只搬字节，握手对面仍是真正的控制端，指纹固定的语义一致。
async fn wrap_tls(
    tcp: tokio::net::TcpStream,
    tls: Option<Arc<rustls::ServerConfig>>,
    require_tls: bool,
    detect_wait: Duration,
) -> Result<(Connection<BoxedStream>, bool)> {
    // 第二个返回值是"这次连接真的加密了吗"：审计要写实际用的传输，而不是配置意图
    // （--tls auto 时同一个被控端既可能被 TLS 客户端连，也可能被明文客户端连）。
    match tls {
        Some(cfg) => {
            match hrafnspan_tls::accept_auto_with_timeout(tcp, cfg, require_tls, detect_wait).await
            {
                Ok(Accepted::Tls(stream)) => {
                    let binding = hrafnspan_tls::server_channel_binding(&stream)?;
                    info!("控制端已连接（TLS）");
                    Ok((
                        Connection::from_stream(Box::new(stream) as BoxedStream)
                            .with_channel_binding(binding),
                        true,
                    ))
                }
                Ok(Accepted::Plain(stream)) => {
                    warn!("控制端使用明文连接（建议改用 TLS）");
                    Ok((
                        Connection::from_stream(Box::new(stream) as BoxedStream),
                        false,
                    ))
                }
                Err(e) => anyhow::bail!("TLS 握手失败: {e}"),
            }
        }
        None => Ok((Connection::from_stream(Box::new(tcp) as BoxedStream), false)),
    }
}

/// 握手阶段的对端放弃：只结束这一条连接，回到 accept 循环。
/// main 返回 Err 等于进程退出，而握手窗口里的失败几乎都是单个对端行为（扫描、取消、崩溃）；event/stage 固定便于 grep。
fn handshake_abandoned(
    peer: std::net::SocketAddr,
    stage: &'static str,
    reason: impl std::fmt::Display,
) {
    warn!(
        event = "handshake_abandoned",
        %peer,
        stage,
        reason = %reason,
        "对端在握手阶段放弃，只结束本次连接（被控端继续等待下一个控制端）"
    );
}

struct IncomingController {
    connection: AcceptedConnection,
    hello: hrafnspan_proto::Hello,
    hello_received_at: Instant,
}

async fn authenticate_controller(
    mut connection: AcceptedConnection,
    auth: &auth::AuthContext,
    guard: &mut auth::PairingGuard,
    offline_controller: Option<&[u8; 32]>,
) -> Option<IncomingController> {
    let (conn, peer, _, _, via_relay) = &mut connection;
    let peer = *peer;
    let via_relay = *via_relay;
    let hello = match tokio::time::timeout(HANDSHAKE_HELLO_TIMEOUT, conn.recv()).await {
        Ok(Ok(m)) => m,
        Ok(Err(e)) => {
            handshake_abandoned(peer, "hello", e);
            return None;
        }
        Err(_) => {
            handshake_timeout(peer, "hello", HANDSHAKE_HELLO_TIMEOUT);
            return None;
        }
    };
    let Message::Hello(hello) = hello else {
        handshake_abandoned(peer, "hello", "首包不是 Hello");
        return None;
    };
    if offline_controller.is_some_and(|expected| hello.client_pubkey.as_slice() != expected) {
        warn!(
            event = "offline_identity_mismatch",
            "控制端身份与已确认回传码不一致"
        );
        let _ = conn.send(&Message::Bye).await;
        return None;
    }
    info!(version = hello.protocol_version, client = %hello.client_name, "收到 Hello");
    let hello_received_at = Instant::now();

    // ---- 鉴权 ----
    if auth.enabled() {
        if let Some(wait) = guard.wait_for(&format!("ip:{}", peer.ip())) {
            warn!(%peer, wait_ms = wait.as_millis(), "失败次数过多，暂时拒绝该来源");
            let _ = conn
                .send(&Message::AuthResult(hrafnspan_proto::AuthResult::denied(
                    "失败次数过多，请稍后再试",
                )))
                .await;
            let _ = conn.send(&Message::Bye).await;
            return None;
        }
        if hello.protocol_version != hrafnspan_proto::PROTOCOL_VERSION {
            warn!(
                got = hello.protocol_version,
                want = hrafnspan_proto::PROTOCOL_VERSION,
                "协议版本不匹配，断开"
            );
            let _ = conn.send(&Message::Bye).await;
            return None;
        }
        // 退避的键：直连按来源 IP；走中继时所有控制端看到的来源都是中继那一个 IP，
        // 按 IP 记会让一个人的失败把所有人锁住，所以改按客户端身份，并另记一只全局桶
        // 防止有人换着身份绕开（见 auth::PairingGuard）。
        let guard_key = if via_relay {
            let id: String = hello.client_id.iter().map(|b| format!("{b:02x}")).collect();
            format!("client:{id}")
        } else {
            format!("ip:{}", peer.ip())
        };
        // 中继的全局桶在这里也查一次：单桶放行不代表全网没在被爆破。
        let relay_wait = if via_relay {
            guard.wait_for(auth::RELAY_LIMIT_KEY)
        } else {
            None
        };
        if let Some(wait) = guard.wait_for(&guard_key).or(relay_wait) {
            warn!(%peer, %guard_key, wait_ms = wait.as_millis(), "失败次数过多，暂时拒绝该来源");
            let _ = conn
                .send(&Message::AuthResult(hrafnspan_proto::AuthResult::denied(
                    "失败次数过多，请稍后再试",
                )))
                .await;
            let _ = conn.send(&Message::Bye).await;
            return None;
        }
        match auth.authenticate(conn, &hello, peer.ip()).await {
            Ok(true) => {
                guard.on_success(&guard_key);
                if via_relay {
                    guard.on_success(auth::RELAY_LIMIT_KEY);
                }
            }
            Ok(false) => {
                guard.on_failure(&guard_key);
                if via_relay {
                    guard.on_failure(auth::RELAY_LIMIT_KEY);
                }
                return None;
            }
            Err(e) => {
                guard.on_failure(&guard_key);
                if via_relay {
                    guard.on_failure(auth::RELAY_LIMIT_KEY);
                }
                warn!(error = %e, "鉴权过程出错，断开");
                return None;
            }
        }
    }
    Some(IncomingController {
        connection,
        hello,
        hello_received_at,
    })
}

async fn reject_duplicate_controller(controller: IncomingController) {
    let (conn, peer, quic, _, _) = controller.connection;
    let (_reader, mut writer) = conn.split();
    info!(event = "duplicate_controller", %peer, "拒绝同一控制端的重复连接");
    let message = Message::AuthResult(hrafnspan_proto::AuthResult::denied(
        "该设备已经连接，或原连接刚被接管",
    ));
    let _ = tokio::time::timeout(Duration::from_millis(350), async {
        writer.send(&message).await?;
        writer.flush().await
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    if let Some(connection) = quic {
        connection.close(0u32.into(), b"duplicate controller");
    }
}

struct HostConnectionState<'a> {
    auth: &'a auth::AuthContext,
    client_id: &'a [u8],
    public_key: &'a [u8],
    replaced: bool,
}

impl Drop for HostConnectionState<'_> {
    fn drop(&mut self) {
        self.auth.forget_account_peer(self.public_key);
        self.auth
            .forget_session_peer(self.client_id, self.public_key);
        if !self.replaced {
            info!(event = "host_waiting", "等待控制端连接");
        }
    }
}

/// 握手窗口的读超时（10 秒）：等 Hello 与等 StartStream 各一个上限；TLS 首字节探测另有 5 秒上限。
/// 超时按 handshake_timeout 处理：只断这一条连接，进程不退。
const HANDSHAKE_HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_START_STREAM_TIMEOUT: Duration = Duration::from_secs(10);

/// 握手窗口里对端「超时没说话」：与 handshake_abandoned 同一个 event，
/// 固定 reason="timeout"，并带上这一档的上限，排障时能一眼分清
/// 「对端跑了」和「对端赖着不走」。
fn handshake_timeout(peer: std::net::SocketAddr, stage: &'static str, limit: Duration) {
    warn!(
        event = "handshake_abandoned",
        %peer,
        stage,
        reason = "timeout",
        timeout_ms = limit.as_millis() as u64,
        "对端在握手阶段超时未说话，只结束本次连接（被控端继续等待下一个控制端）"
    );
}

impl Acceptor {
    /// 本机对外监听的端口。中继模式没有对外端口，返回 None。
    fn local_port(&self) -> Option<u16> {
        match self {
            Self::Tcp { listener, .. } => listener.local_addr().ok().map(|a| a.port()),
            Self::Quic { endpoint } => endpoint.local_addr().ok().map(|a| a.port()),
            Self::Relay { .. } => None,
        }
    }

    /// --upnp 要映射的传输层协议：TCP 监听映射 TCP，QUIC 端点映射 UDP；中继没有入站端口，返回 None。
    fn upnp_proto(&self) -> Option<hrafnspan_upnp::Proto> {
        match self {
            Self::Tcp { .. } => Some(hrafnspan_upnp::Proto::Tcp),
            Self::Quic { .. } => Some(hrafnspan_upnp::Proto::Udp),
            Self::Relay { .. } => None,
        }
    }

    /// 中继模式的 accept 失败几乎都是“等待配对超时/对端还不在”，
    /// 立刻重连会打出成百上千次握手。给一个短退避，既保持随时可被连上，
    /// 又不会把中继和本机日志刷满。
    fn retry_delay(&self) -> Duration {
        match self {
            Self::Relay { .. } => Duration::from_millis(750),
            _ => Duration::ZERO,
        }
    }
    /// 等下一个控制端，返回（控制流, 对端地址, QUIC 连接句柄）。
    async fn accept(&self) -> Result<AcceptedConnection> {
        match self {
            Self::Tcp {
                listener,
                quic,
                tls,
                require_tls,
            } => {
                if let Some(endpoint) = quic {
                    return tokio::select! {
                        result = async {
                            let (tcp, peer) = listener.accept_tcp().await.context("接受连接失败")?;
                            let (conn, encrypted) = wrap_tls(tcp, tls.clone(), *require_tls, Duration::from_secs(5)).await?;
                            Ok((conn, peer, None, encrypted, false))
                        } => result,
                        result = accept_quic(endpoint) => result,
                    };
                }
                let (tcp, peer) = listener.accept_tcp().await.context("接受连接失败")?;
                let (conn, encrypted) =
                    wrap_tls(tcp, tls.clone(), *require_tls, Duration::from_secs(5)).await?;
                Ok((conn, peer, None, encrypted, false))
            }
            Self::Relay {
                addr,
                cc,
                room,
                relay_token,
                tls,
                require_tls,
                identity,
                punch,
            } => {
                // 打洞与中继会话同时进行：两端必须同时站在打洞房间里才配得上，
                // 串行会让两端窗口错开、双双 hello_timeout；谁先成就走谁。
                let tcp = hrafnspan_relay::connect_with_token(
                    addr,
                    hrafnspan_relay::Role::Host,
                    room,
                    relay_token.as_deref().map(str::as_bytes),
                )
                .await
                .with_context(|| format!("连接中继失败: {addr}"))?;
                let peer = tcp
                    .peer_addr()
                    .unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
                info!(%peer, %room, "已连上中继，等待控制端配对");
                let mut tls_wait = Box::pin(wrap_tls(
                    tcp,
                    tls.clone(),
                    *require_tls,
                    Duration::from_secs(60),
                ));
                if let (Some(cfg), Some(id)) = (punch, identity) {
                    // 二期入口：多套接字 + 控制帧会话；对端是旧版本时它内部自动退回一期路径。
                    let opts = sym_punch_options();
                    let mut punch_wait =
                        Box::pin(cfg.attempt_sym(addr, hrafnspan_relay::Role::Host, room, &opts));
                    // 一轮打洞只有十几秒：控制端可能再过几十秒才发起，所以失败后在
                    // 等控制端的这段时间里继续重试，两边才有窗口对上。次数上限只是
                    // 防止中继异常时无限刷连接；正常会话一配上就 return 了。
                    let mut punch_rounds = 1u32;
                    loop {
                        tokio::select! {
                            result = &mut punch_wait => match result {
                                Ok(punched) => {
                                    info!(
                                        event = "punch_ok",
                                        peer = %punched.peer,
                                        "打洞成功：控制端将直连，中继仅用于引导"
                                    );
                                    let endpoint = hrafnspan_quic::server_endpoint_on_with(
                                        punched.socket,
                                        id,
                                        *cc,
                                    )
                                    .context("在打洞套接字上启动 QUIC 端点失败")?;
                                    // 打洞成功不等于能握手（对端可能临时没了），限时等待后再回退。
                                    let handshake = async {
                                        let incoming =
                                            endpoint.accept().await.context("QUIC 端点已关闭")?;
                                        let peer = incoming.remote_address();
                                        let conn = incoming.await.context("QUIC 握手失败")?;
                                        let ctrl = hrafnspan_quic::accept_control(&conn)
                                            .await
                                            .context("接受 QUIC 控制流失败")?;
                                        Ok::<_, anyhow::Error>((ctrl, peer, conn, false))
                                    };
                                    match tokio::time::timeout(
                                        Duration::from_secs(8),
                                        handshake,
                                    )
                                    .await
                                    {
                                        Ok(Ok((ctrl, peer, conn, _))) => {
                                            info!(%peer, "控制端已连接（打洞直连，QUIC）");
                                            return Ok((ctrl, peer, Some(conn), false, false));
                                        }
                                        Ok(Err(e)) => warn!(
                                            event = "punch_failed",
                                            error = %e,
                                            "打洞后握手失败，回退中继"
                                        ),
                                        Err(_) => warn!(
                                            event = "punch_failed",
                                            error = "握手超时",
                                            "打洞后 8 秒内没完成 QUIC 握手，回退中继"
                                        ),
                                    }
                                    break;
                                }
                                Err(e) => {
                                    warn!(
                                        event = "punch_failed",
                                        error = %e,
                                        rounds = punch_rounds,
                                        "本轮打洞没成，稍后再试（中继照常在等控制端）"
                                    );
                                    punch_rounds += 1;
                                    if punch_rounds > 6 {
                                        break;
                                    }
                                    tokio::time::sleep(Duration::from_secs(2)).await;
                                    punch_wait = Box::pin(cfg.attempt_sym(
                                        addr,
                                        hrafnspan_relay::Role::Host,
                                        room,
                                        &opts,
                                    ));
                                }
                            },
                            result = &mut tls_wait => {
                                let (conn, encrypted) = result?;
                                return Ok((conn, peer, None, encrypted, true));
                            }
                        }
                    }
                }
                // 连出到中继并在那里等控制端。对上层来说这和"接受了一个连接"没区别，
                // 所以后面的握手/鉴权/推流代码一行都不用改。
                let (conn, encrypted) = tls_wait.await?;
                Ok((conn, peer, None, encrypted, true))
            }
            Self::Quic { endpoint } => {
                let incoming = endpoint.accept().await.context("QUIC 端点已关闭")?;
                let peer = incoming.remote_address();
                let conn = incoming.await.context("QUIC 握手失败")?;
                let ctrl = hrafnspan_quic::accept_control(&conn)
                    .await
                    .context("接受 QUIC 控制流失败")?;
                info!(%peer, "控制端已连接（QUIC）");
                Ok((ctrl, peer, Some(conn), false, false))
            }
        }
    }
}

async fn accept_quic(endpoint: &hrafnspan_quic::quinn::Endpoint) -> Result<AcceptedConnection> {
    let incoming = endpoint.accept().await.context("QUIC endpoint closed")?;
    tokio::time::timeout(Duration::from_secs(5), async {
        let peer = incoming.remote_address();
        let conn = incoming.await.context("QUIC handshake failed")?;
        let ctrl = hrafnspan_quic::accept_control(&conn)
            .await
            .context("QUIC control stream failed")?;
        info!(%peer, "控制端已连接（QUIC）");
        Ok((ctrl, peer, Some(conn), false, false))
    })
    .await
    .context("QUIC acceptance timeout")?
}

/// 账号模式参数校验：要么 base/email/password 三项齐，要么一项都不给。
///
/// 只给一半必须直接报错：静默忽略会让用户以为启用了账号登录，实际还在走直连。
fn parse_account_args(args: &Args) -> Result<Option<account::AccountConfig>> {
    if let Some(path) = &args.account_session_file {
        let base = args
            .account_base
            .as_deref()
            .unwrap_or("")
            .trim()
            .trim_end_matches('/');
        anyhow::ensure!(
            base.starts_with("https://") || base.starts_with("http://"),
            "账号会话文件需要有效的 --account-base"
        );
        anyhow::ensure!(
            args.account_password.is_none(),
            "账号会话文件与密码参数不能同时使用"
        );
        return Ok(Some(account::AccountConfig {
            base: base.to_string(),
            email: String::new(),
            password: String::new(),
            totp: None,
            device_name: account_device_name(args),
            session_file: Some(path.clone()),
        }));
    }
    let any = args.account_base.is_some()
        || args.account_email.is_some()
        || args.account_password.is_some();
    if !any {
        if args.account_totp.is_some() || args.device_name.is_some() {
            // 单独给 --account-totp / --device-name 没有意义，但也不值得报错：
            // 多半是复制了一整行命令又删掉 base，提示一句就够。
            warn!("给了 --account-totp/--device-name 但没有 --account-base，未启用账号模式");
        }
        return Ok(None);
    }
    let (Some(base), Some(email), Some(password)) = (
        args.account_base.as_deref(),
        args.account_email.as_deref(),
        args.account_password.as_deref(),
    ) else {
        anyhow::bail!(
            "账号模式需要同时给出 --account-base / --account-email / --account-password（缺一不可）"
        );
    };
    let base = base.trim().trim_end_matches('/').to_string();
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        anyhow::bail!(
            "--account-base 要带协议头，例如 http://127.0.0.1:8799 或 https://signal.example.com，收到: {base}"
        );
    }
    let email = email.trim().to_string();
    if email.is_empty() {
        anyhow::bail!("--account-email 不能为空");
    }
    if password.is_empty() {
        anyhow::bail!("--account-password 不能为空");
    }
    let totp = args
        .account_totp
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    Ok(Some(account::AccountConfig {
        base,
        email,
        password: password.to_string(),
        totp,
        device_name: account_device_name(args),
        session_file: None,
    }))
}

fn account_device_name(args: &Args) -> String {
    args.device_name
        .clone()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "hrafnspan-agent".to_string())
        .chars()
        .take(64)
        .collect()
}

/// 账号模式启动时先登录一次，把登录结果留给账号线程复用。
/// 2FA 的 TOTP 码只能用一次：这里登录后 account::start 不能再登录。
struct AccountLogin {
    client: hrafnspan_signal::SignalClient,
}

fn login_for_account(cfg: &account::AccountConfig) -> Option<AccountLogin> {
    match cfg.login() {
        Ok(client) => Some(AccountLogin { client }),
        Err(err) => {
            warn!(
                event = "account_prelogin_failed",
                error = %err,
                "账号模式预登录失败，将由账号线程重试"
            );
            None
        }
    }
}

/// HelloAck 里给人看的设备名：账号模式的 device_name → 本机主机名 → 「这台电脑」。
/// 空串一律当作没有；不做长度截断（服务端 64 的限制在 parse_account_args 里做）。
fn hello_ack_device_name(account: Option<&account::AccountConfig>) -> String {
    account
        .map(|cfg| cfg.device_name.trim())
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| hrafnspan_common::install::hostname_or("这台电脑"))
}

/// 账号会话里报给服务端的「本机候选地址」：只放地址，密钥/配对码/身份文件一律不进去。
/// 监听在回环时必须带 127.0.0.1，因为 local_ipv4_addrs 故意跳过回环。
fn account_candidates(port: Option<u16>, listen: &str) -> Result<Vec<String>> {
    let Some(port) = port else {
        anyhow::bail!(
            "账号模式需要本机有真实的监听端口；中继模式（--relay）没有对外端口，两者不能同时用"
        );
    };
    let listen_ip = listen.parse::<std::net::SocketAddr>().ok().map(|a| a.ip());
    Ok(hrafnspan_signal::account::candidates_for(port, listen_ip))
}

/// 通过账号长连接上报给服务端的「可拨地址」：只含真实监听范围，不含回环/未指定。
fn account_report_addrs(port: Option<u16>, listen: &str) -> Vec<String> {
    let Some(port) = port else {
        return Vec::new();
    };
    let listen_ip = listen.parse::<std::net::SocketAddr>().ok().map(|a| a.ip());
    hrafnspan_signal::account::reportable_addrs(port, listen_ip)
}

/// 连接码候选：最多 MAX_ENDPOINTS 个，回环按需排在最后。
/// 回环排最后：局域网里控制端拨 127.0.0.1 只会连到自己，而 adb reverse 场景里它是唯一通路。
fn link_code_endpoints(
    addrs: Vec<std::net::Ipv4Addr>,
    port: u16,
    include_loopback: bool,
) -> Vec<hrafnspan_proto::linkcode::LinkEndpoint> {
    link_code_endpoints_with_upnp(addrs, port, include_loopback, None)
}

/// 连接码候选 + 可选的 UPnP 公网端点：内网在前、公网在后，回环永远最后。
/// 码里最多 4 个端点，有公网端点时要预留一格——take(4) 之后追加会被截断丢掉。
fn link_code_endpoints_with_upnp(
    addrs: Vec<std::net::Ipv4Addr>,
    port: u16,
    include_loopback: bool,
    upnp: Option<&direct_upnp::MappedEndpoint>,
) -> Vec<hrafnspan_proto::linkcode::LinkEndpoint> {
    use hrafnspan_proto::linkcode::LinkEndpoint;
    let limit = hrafnspan_proto::linkcode::MAX_ENDPOINTS;
    let upnp_endpoint = upnp.and_then(|mapped| match mapped.external_ip {
        std::net::IpAddr::V4(ip) => Some(LinkEndpoint::V4(ip.octets(), mapped.external_port)),
        // 本 crate 的 UPnP 只接受 IPv4 网关；IPv6 地址绝不塞进连接码。
        std::net::IpAddr::V6(_) => None,
    });
    let reserved = usize::from(include_loopback) + usize::from(upnp_endpoint.is_some());
    let lan_limit = limit.saturating_sub(reserved);
    let mut endpoints: Vec<LinkEndpoint> = addrs
        .into_iter()
        .filter(|ip| hrafnspan_punch::net::is_plausible_physical(*ip))
        .take(lan_limit)
        .map(|ip| LinkEndpoint::V4(ip.octets(), port))
        .collect();
    if let Some(endpoint) = upnp_endpoint {
        if !endpoints.contains(&endpoint) {
            endpoints.push(endpoint);
        }
    }
    if include_loopback {
        endpoints.push(LinkEndpoint::V4([127, 0, 0, 1], port));
    }
    endpoints
}

/// presence 默认上报周期（作为服务端未给 expires_at 时的回落值）；配对成功时会立即补报。
const PRESENCE_REPORT_INTERVAL: Duration = Duration::from_secs(120);
const PRESENCE_REPORT_MIN: Duration = Duration::from_secs(60);
const PRESENCE_REPORT_MAX: Duration = Duration::from_secs(600);
const PRESENCE_EMPTY_ALLOW_WAIT: Duration = Duration::from_secs(300);

/// `--presence` 的开关语义：空串与 off 都表示关闭（默认关闭）。
fn parse_presence_url(raw: Option<&str>) -> Option<String> {
    let text = raw?.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("off") {
        return None;
    }
    Some(text.trim_end_matches('/').to_string())
}

/// presence 地址只接受 http(s)：别的协议会让每条心跳都白失败一次。
fn valid_presence_url(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// presence 端点的尝试顺序：数字小的排在前面。
/// 只排序不丢地址；虚拟/链路本地地址排后面，免得控制端每次连接都先各等一次 1–3 秒 TCP 超时。
fn presence_endpoint_rank(ip: [u8; 4]) -> u8 {
    match ip {
        [127, ..] => 9,
        [192, 168, ..] => 0,
        [10, ..] => 1,
        [172, b, ..] if (16..=31).contains(&b) => 2,
        [198, 18..=19, ..] => 7,
        [169, 254, ..] => 8,
        _ => 3,
    }
}

/// presence 上报端点：与连接码共用 `link_code_endpoints` 这份地址来源，只是多带一个来源标记
/// （`lan` / `loopback`；UPnP 映射来的公网端点由 `with_upnp_endpoint` 追加，标记 `upnp`）。
/// 地址每轮现算，换网卡后下一轮心跳就能带上新地址。
fn presence_endpoints(
    port: u16,
    loopback_only: bool,
) -> Vec<hrafnspan_signal::presence::PresenceEndpoint> {
    use hrafnspan_proto::linkcode::LinkEndpoint;
    let mut endpoints = if loopback_only {
        vec![LinkEndpoint::V4([127, 0, 0, 1], port)]
    } else {
        link_code_endpoints(hrafnspan_discovery::local_ipv4_addrs(), port, false)
    };
    // 控制端照列表顺序拨，越可能是"真能连到"的排越前：装了 Hyper-V/WSL 的机器会多出
    // 198.18.0.0/15 这类虚拟网段，排在真实局域网地址前面只会多等几次 TCP 超时。
    endpoints.sort_by_key(|endpoint| match endpoint {
        LinkEndpoint::V4(ip, _) => presence_endpoint_rank(*ip),
        LinkEndpoint::V6(..) => 4,
    });
    endpoints
        .into_iter()
        .map(|endpoint| {
            let source = match endpoint {
                LinkEndpoint::V4(ip, _) if ip[0] == 127 => "loopback",
                _ => "lan",
            };
            hrafnspan_signal::presence::PresenceEndpoint::new(endpoint.to_socket_string(), source)
        })
        .collect()
}

/// 把 UPnP 映射到的公网端点并进 presence 列表：只追加，不动内网地址，没有映射就什么都不加。
/// 排最后是因为同一局域网里内网地址更快；地址已由 direct_upnp 滤掉 CGNAT/内网/文档网段。
fn with_upnp_endpoint(
    mut endpoints: Vec<hrafnspan_signal::presence::PresenceEndpoint>,
    upnp: Option<direct_upnp::MappedEndpoint>,
) -> Vec<hrafnspan_signal::presence::PresenceEndpoint> {
    if let Some(mapped) = upnp {
        endpoints.push(hrafnspan_signal::presence::PresenceEndpoint::new(
            mapped.addr,
            "upnp",
        ));
    }
    endpoints
        .into_iter()
        .filter(|item| hrafnspan_signal::presence::is_dialable_addr(&item.addr))
        .collect()
}

/// 账号模式启动时等一次 UPnP 映射快照（调用方给 5 秒），超时返回 None 按内网地址启动。
/// 账号模式的地址只在启动时一次性发给服务端，错过第一次 hello 不会再补。
async fn wait_for_upnp_snapshot(
    upnp: &direct_upnp::Shared,
    timeout: Duration,
) -> Option<direct_upnp::MappedEndpoint> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(mapped) = upnp.snapshot() {
            return Some(mapped);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// 把 UPnP 公网端点并进账号候选/上报地址：只追加，且不突破服务端上限。
/// 排最后与 presence 同一理由；列表已满时替换最后一条而不是丢掉公网端点——它正是跨网场景唯一可能通的地址。
fn with_upnp_addr(
    mut addrs: Vec<String>,
    upnp: Option<direct_upnp::MappedEndpoint>,
    limit: usize,
) -> Vec<String> {
    let Some(mapped) = upnp else {
        return addrs;
    };
    addrs.retain(|addr| addr != &mapped.addr);
    if addrs.len() >= limit {
        addrs.pop();
    }
    addrs.push(mapped.addr);
    addrs
}

/// 让 presence 客户端直接用被控端长期私钥签名，同时不把私钥从 `AuthContext` 拷出去。
struct PresenceKeyOf(Arc<auth::AuthContext>);

impl hrafnspan_signal::presence::PresenceKey for PresenceKeyOf {
    fn presence_id(&self) -> [u8; 16] {
        self.0.device_id()
    }

    fn presence_pubkey(&self) -> [u8; 32] {
        self.0.public_key()
    }

    fn sign_presence(&self, message: &[u8]) -> [u8; 64] {
        self.0.sign_presence(message)
    }
}

/// 起 presence 上报任务：启动若已有信任列表则立刻报一次，之后按服务端 TTL 自适应续期；
/// 信任列表为空时不浪费请求，配对成功（trusted/ 落盘）时立即补报一次。
fn start_presence_reporter(
    url: String,
    auth: Arc<auth::AuthContext>,
    data_dir: PathBuf,
    port: u16,
    loopback_only: bool,
    upnp: direct_upnp::Shared,
) {
    let client = Arc::new(hrafnspan_signal::presence::PresenceClient::new(&url));
    let paired = auth.pairing_notified();
    info!(
        event = "presence_start",
        url = %url,
        port,
        "presence 上报已启用（按服务端 TTL 自适应续期 + 配对成功后立即上报）"
    );
    tokio::spawn(async move {
        let mut fail_streak: u32 = 0;
        loop {
            // ureq 是阻塞客户端：扔进 blocking 池，心跳失败也不能占住数据面的 tokio 线程。
            let job_client = Arc::clone(&client);
            let job_auth = Arc::clone(&auth);
            let job_dir = data_dir.clone();
            let job_upnp = upnp.clone();
            let joined = tokio::task::spawn_blocking(move || {
                report_presence_once(
                    &job_client,
                    &job_auth,
                    &job_dir,
                    port,
                    loopback_only,
                    &job_upnp,
                )
            })
            .await;
            let wait = match joined {
                Ok(PresenceReportOutcome::SkippedEmptyAllow) => {
                    fail_streak = 0;
                    PRESENCE_EMPTY_ALLOW_WAIT
                }
                Ok(PresenceReportOutcome::Reported(ttl)) => {
                    fail_streak = 0;
                    ttl.unwrap_or(PRESENCE_REPORT_INTERVAL)
                }
                Ok(PresenceReportOutcome::Failed {
                    retry_after_secs,
                    fatal,
                }) => {
                    fail_streak = fail_streak.saturating_add(1).min(4);
                    if fatal {
                        PRESENCE_REPORT_MAX
                    } else if let Some(secs) = retry_after_secs {
                        Duration::from_secs(u64::from(secs))
                            .clamp(PRESENCE_REPORT_MIN, PRESENCE_REPORT_MAX)
                    } else {
                        let mult = 1u64 << (fail_streak - 1);
                        (PRESENCE_REPORT_MIN * mult as u32).min(PRESENCE_REPORT_MAX)
                    }
                }
                Err(err) => {
                    fail_streak = fail_streak.saturating_add(1).min(4);
                    warn!(
                        event = "presence_report",
                        ok = false,
                        reason = "join_failed",
                        error = %err,
                        "presence 上报任务异常"
                    );
                    let mult = 1u64 << (fail_streak - 1);
                    (PRESENCE_REPORT_MIN * mult as u32).min(PRESENCE_REPORT_MAX)
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = paired.notified() => {
                    fail_streak = 0;
                    info!(
                        event = "presence_report_trigger",
                        reason = "paired",
                        "已有控制端完成配对，立即补报 presence"
                    );
                }
            }
        }
    });
}

enum PresenceReportOutcome {
    SkippedEmptyAllow,
    Reported(Option<Duration>),
    Failed {
        retry_after_secs: Option<u32>,
        fatal: bool,
    },
}

fn adaptive_presence_wait(expires_at: Option<i64>) -> Option<Duration> {
    let raw = expires_at?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_millis() as i64;
    // 兼容毫秒（> 10^10）与秒两种服务端返回格式。
    let remaining_ms = if raw > 10_000_000_000 {
        raw - now_ms
    } else {
        raw * 1000 - now_ms
    };
    if remaining_ms <= 0 {
        return None;
    }
    let next = Duration::from_millis((remaining_ms as u64) * 7 / 10);
    Some(next.clamp(PRESENCE_REPORT_MIN, PRESENCE_REPORT_MAX))
}

/// 一次上报：现读 allow（trusted/ 目录）与端点，签名发出；成功失败都落一行日志。
fn report_presence_once(
    client: &hrafnspan_signal::presence::PresenceClient,
    auth_ctx: &Arc<auth::AuthContext>,
    data_dir: &Path,
    port: u16,
    loopback_only: bool,
    upnp: &direct_upnp::Shared,
) -> PresenceReportOutcome {
    // allow 每项都要带公钥：服务端只收 {id, pubkey}，pubkey 就是 trusted/ 里存的那把。
    let allow: Vec<hrafnspan_signal::presence::AllowedClient> = match auth::list_trusted(data_dir) {
        Ok(list) => list
            .into_iter()
            .map(|item| {
                hrafnspan_signal::presence::AllowedClient::from_bytes(
                    item.client_id,
                    &item.public_key,
                )
            })
            .collect(),
        Err(err) => {
            // 读不到 allow 时宁可不报：上报空列表会让服务端把这台设备的控制端全拒之门外。
            warn!(
                event = "presence_report",
                ok = false,
                reason = "trusted_unreadable",
                error = %err,
                "读取已信任控制端失败，跳过本次上报"
            );
            return PresenceReportOutcome::Failed {
                retry_after_secs: None,
                fatal: false,
            };
        }
    };
    if allow.is_empty() {
        debug!("trusted/ 为空，跳过无意义 presence 上报（配对后自动唤醒）");
        return PresenceReportOutcome::SkippedEmptyAllow;
    }
    let endpoints = with_upnp_endpoint(presence_endpoints(port, loopback_only), upnp.snapshot());
    // 一个可拨号端点都没有时不要上报：服务端收到空列表会 400 invalid_endpoints，
    // 每轮刷一条失败日志毫无信息量。只监听回环（--listen 127.0.0.1）就是这种情况。
    if endpoints.is_empty() {
        warn!(
            event = "presence_report",
            ok = false,
            reason = "no_dialable_endpoints",
            port,
            loopback_only,
            "没有可拨号端点（只监听回环？）：跳过本次上报"
        );
        return PresenceReportOutcome::Failed {
            retry_after_secs: None,
            fatal: false,
        };
    }
    let request = hrafnspan_signal::presence::ReportRequest::new(endpoints, allow);
    let count = request.endpoints.len();
    let allow_count = request.allow.len();
    let key = PresenceKeyOf(Arc::clone(auth_ctx));
    match client.report(&key, &request) {
        Ok(ack) => {
            let next_wait = adaptive_presence_wait(ack.expires_at);
            info!(
                event = "presence_report",
                ok = true,
                count,
                allow = allow_count,
                next_secs = next_wait.unwrap_or(PRESENCE_REPORT_INTERVAL).as_secs(),
                "presence 上报成功"
            );
            PresenceReportOutcome::Reported(next_wait)
        }
        Err(err) => {
            if let hrafnspan_signal::presence::PresenceError::Conflict {
                registered_fingerprint,
            } = &err
            {
                warn!(
                    event = "presence_id_conflict",
                    registered = registered_fingerprint.as_deref().unwrap_or("unknown"),
                    "该 device_id 在服务端已登记了别的公钥：换一台 presence 服务器或联系管理员"
                );
            }
            warn!(
                event = "presence_report",
                ok = false,
                reason = err.reason(),
                error = %err,
                "presence 上报失败"
            );
            let retry_after_secs = match &err {
                hrafnspan_signal::presence::PresenceError::RateLimited {
                    retry_after_seconds,
                } => *retry_after_seconds,
                _ => None,
            };
            let fatal = matches!(
                err,
                hrafnspan_signal::presence::PresenceError::Conflict { .. }
                    | hrafnspan_signal::presence::PresenceError::Unauthorized
            );
            PresenceReportOutcome::Failed {
                retry_after_secs,
                fatal,
            }
        }
    }
}

/// 解析 on/off 这类布尔开关，避免为每个开关都写一个 enum。
/// 中继 token 的统一入口：命令行优先，其次环境变量；空串视为未配置。
/// 最短 16 字符；token 只参与 HMAC 证明，不会出现在日志里。
fn resolve_relay_token(cli: Option<String>) -> Result<Option<String>> {
    let token = cli
        .or_else(|| std::env::var("HRAFNSPAN_RELAY_TOKEN").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if let Some(token) = &token {
        anyhow::ensure!(
            token.len() >= 16,
            "--relay-token / HRAFNSPAN_RELAY_TOKEN 至少 16 个字符"
        );
    }
    Ok(token)
}

fn parse_switch(name: &str, value: &str) -> Result<bool> {
    match value {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        other => anyhow::bail!("{name} 只接受 on/off，收到: {other}"),
    }
}

/// 剪贴板共享状态：轮询线程与读取任务都要拿到同一个平台实现与回声抑制状态。
struct ClipboardShared {
    cb: Box<dyn hrafnspan_clipboard::Clipboard>,
    state: hrafnspan_clipboard::SyncState,
    /// 对端是否声明了图片能力（否则只同步文本，避免发出对端不认识的消息）。
    images: bool,
    /// 对端是否声明了剪贴板文件列表能力（CF_HDROP）。
    files: bool,
}

/// 十六进制小写字符串，用于日志里展示设备/客户端 id。
fn hex_bytes(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// 把授权时间说成人话（UTC）：读不出修改时间时退回 unknown，不因为文件系统怪癖失败。
fn format_system_time(t: std::time::SystemTime) -> String {
    match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => hrafnspan_common::format_utc(d.as_secs()),
        Err(_) => "unknown".to_string(),
    }
}

/// 默认数据目录：优先用 LOCALAPPDATA，避免普通用户对 ProgramData 没有写权限。
fn default_data_dir() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => PathBuf::from(base).join("Hrafnspan"),
        None => PathBuf::from(".hrafnspan"),
    }
}

/// 输入注入模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InputMode {
    /// 完全不碰输入栈。
    Off,
    /// 走完整校验与翻译，但不提交系统事件（演练/自测用）。
    DryRun,
    /// 真实注入。只应在可信会话中开启。
    Real,
}

impl InputMode {
    fn parse(s: &str) -> Result<Self> {
        match s {
            "off" => Ok(Self::Off),
            "dry-run" | "dry_run" | "dryrun" => Ok(Self::DryRun),
            "real" => Ok(Self::Real),
            other => anyhow::bail!("未知输入模式: {other}（可选 off / dry-run / real）"),
        }
    }
}

/// 会话结束时把还按着的键与鼠标键放掉。
/// 放在被控端这一层是为了留下可断言的日志（hrafnspan-input 不依赖 tracing），用 Drop 覆盖全部退出路径：
/// 漏掉任何一条都会留一台「Ctrl 卡住」的机器。
struct ReleaseOnDrop {
    inner: Box<dyn hrafnspan_input::Injector>,
    held: hrafnspan_input::HeldInput,
}

impl ReleaseOnDrop {
    fn new(inner: Box<dyn hrafnspan_input::Injector>) -> Self {
        Self {
            inner,
            held: hrafnspan_input::HeldInput::new(),
        }
    }

    /// 内层后端名字（日志用；与 trait 的 name() 同值，这里只是为了不必导入 trait）。
    fn backend(&self) -> &'static str {
        self.inner.name()
    }

    /// 把当前还按着的输入全部收回，并留下可断言的日志。
    /// 会话结束必须显式调用：运行时丢弃任务时不保证执行析构；Drop 作异常路径兜底，forget 防重复。
    fn release_all(&mut self) {
        let events = self.held.release_events();
        if events.is_empty() {
            return;
        }
        let keys = self.held.pressed_keys();
        let buttons = self.held.pressed_buttons();
        let mut injected = 0usize;
        let mut failed = 0usize;
        for event in &events {
            match self.inner.inject(event) {
                Ok(()) => injected += 1,
                // 释放失败也要说清楚：这说明远端可能真的卡住了。
                Err(_) => failed += 1,
            }
        }
        self.held.forget();
        info!(
            event = "input_released",
            keys,
            buttons,
            injected,
            failed,
            backend = self.inner.name(),
            "会话结束，释放仍按着的输入"
        );
    }
}

impl hrafnspan_input::Injector for ReleaseOnDrop {
    fn inject(
        &mut self,
        event: &hrafnspan_proto::InputEvent,
    ) -> Result<(), hrafnspan_input::InputError> {
        let result = self.inner.inject(event);
        // 只有注入成功才记为「按着」：被环境拒掉的按键并没有真的生效。
        if result.is_ok() {
            self.held.observe(event);
        }
        result
    }

    fn inject_text(&mut self, text: &str) -> Result<(), hrafnspan_input::InputError> {
        self.inner.inject_text(text)
    }

    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn caps(&self) -> hrafnspan_input::InputCaps {
        // ReleaseOnDrop 只是收尾层，能力位必须如实透传：HelloAck 的能力位
        // 就是从这里来的，漏传会让触摸/笔一直声明不出去。
        self.inner.caps()
    }
}

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        // 兜底：正常路径已经在读取任务收尾时显式释放过（forget 之后这里什么都不做）。
        self.release_all();
    }
}

/// 采集线程产出的编码帧；需要 Clone：重传历史留一份副本，发送仍用原来那份。
#[derive(Clone)]
struct EncodedOut {
    data: Vec<u8>,
    keyframe: bool,
    recovery_keyframe: bool,
    frame_id: u32,
    capture_ts_us: u64,
    width: u16,
    height: u16,
    codec: CodecId,
}

/// 单帧发送失败。
/// 区分致命与丢帧：QUIC datagram 拥塞只丢帧，TCP 写失败意味着控制面断了。
struct AbortTask(tokio::task::JoinHandle<()>);
impl Drop for AbortTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct SendFailure {
    fatal: bool,
    message: String,
}

#[cfg(windows)]
struct HighResTimerGuard(bool);

#[cfg(windows)]
impl HighResTimerGuard {
    fn acquire() -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(uPeriod: u32) -> u32;
        }
        // SAFETY: Win32 multimedia timer API; paired with timeEndPeriod(1) in Drop.
        let ok = unsafe { timeBeginPeriod(1) } == 0;
        Self(ok)
    }
}

#[cfg(windows)]
impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            #[link(name = "winmm")]
            extern "system" {
                fn timeEndPeriod(uPeriod: u32) -> u32;
            }
            // SAFETY: Matches successful timeBeginPeriod(1) in acquire().
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

#[cfg(not(windows))]
struct HighResTimerGuard;

#[cfg(not(windows))]
impl HighResTimerGuard {
    fn acquire() -> Self {
        Self
    }
}

/// 把一帧发出去：QUIC 走 datagram，TCP 走控制面分片。
async fn send_encoded(
    quic_conn: &Option<hrafnspan_quic::quinn::Connection>,
    writer: &mut hrafnspan_transport::PriorityWriter,
    f: &EncodedOut,
    fec_group: u8,
    pacer: &mut Option<hrafnspan_quic::Pacer>,
) -> Result<(), SendFailure> {
    if let Some(qc) = quic_conn {
        let meta = hrafnspan_proto::FrameMeta::new(f.width, f.height, f.codec, f.keyframe);
        let sent = match pacer.as_mut() {
            Some(p) => {
                hrafnspan_quic::send_video_frame_paced(
                    qc,
                    f.frame_id,
                    f.capture_ts_us,
                    meta,
                    &f.data,
                    fec_group,
                    p,
                )
                .await
            }
            None => hrafnspan_quic::send_video_frame(
                qc,
                f.frame_id,
                f.capture_ts_us,
                meta,
                &f.data,
                fec_group,
            ),
        };
        sent.map(|_| ()).map_err(|e| SendFailure {
            fatal: false,
            message: e.to_string(),
        })
    } else {
        let header = FrameHeader {
            frame_id: f.frame_id,
            capture_ts_us: f.capture_ts_us,
            width: f.width,
            height: f.height,
            codec: f.codec,
            flag_bits: if f.keyframe {
                hrafnspan_proto::flags::KEYFRAME
            } else {
                0
            },
            frag_index: 0,
            frag_count: 0,
            total_len: f.data.len() as u32,
            fec_group: 0,
        };
        writer
            .send_frame(&header, &f.data, DEFAULT_FRAGMENT_SIZE)
            .await
            .map(|_| ())
            .map_err(|e| SendFailure {
                fatal: true,
                message: e.to_string(),
            })
    }
}

/// 单次重传请求里允许花在非关键帧上的字节数；关键帧不占这个预算（它是解码器重新对齐的唯一锚点）。
/// 非关键帧超预算就跳过：补一个过期的 P 帧不如把带宽留给正在编码的实时帧。
const RETRANSMIT_DELTA_BYTES: u64 = 2 * 1024 * 1024;

/// 记住刚发出的一帧，必要时把最旧的挤出去。
/// 上限同时按帧数与字节数计：H.264 一帧几 KB，未压缩 BGRA 一帧几 MB，只按帧数限会吃掉上百 MB。
fn remember_frame(
    history: &mut std::collections::VecDeque<EncodedOut>,
    bytes: &mut usize,
    f: &EncodedOut,
) {
    const HISTORY_FRAMES: usize = 48;
    const HISTORY_BYTES: usize = 8 * 1024 * 1024;
    *bytes += f.data.len();
    history.push_back(f.clone());
    while history.len() > HISTORY_FRAMES || *bytes > HISTORY_BYTES {
        match history.pop_front() {
            Some(old) => *bytes -= old.data.len(),
            None => break,
        }
    }
}

/// 音频来源。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioMode {
    Off,
    Tone,
    Loopback,
    /// 全静音：`--audio silence` 用来验证 DTX / 语音活动检测开关（不需要声卡与麦克风）。
    Silence,
}

impl AudioMode {
    fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" => Ok(Self::Off),
            "tone" | "synth" => Ok(Self::Tone),
            "loopback" | "system" | "on" => Ok(Self::Loopback),
            "silence" | "quiet" => Ok(Self::Silence),
            other => anyhow::bail!("不认识的音频来源: {other}（可选 loopback/tone/silence/off）"),
        }
    }
}

/// 一秒内的耗时样本窗口：只用来算 p50/p95。
/// 掉帧判据是尾延迟：均值会把每 10 帧一次的 40 ms 尖峰平均掉，把「编码器在喘」误判成没问题。
struct SampleWindow {
    samples: Vec<u32>,
}

impl SampleWindow {
    /// 4K@60 一秒最多 60 个样本，240 足够覆盖 4 倍余量；上限存在的意义是
    /// 防止异常路径（比如 fps 被打到 240）把内存撑爆。
    const CAP: usize = 240;

    fn new() -> Self {
        Self {
            samples: Vec::with_capacity(Self::CAP),
        }
    }

    fn push(&mut self, us: u64) {
        if self.samples.len() >= Self::CAP {
            self.samples.remove(0);
        }
        self.samples.push(us.min(u32::MAX as u64) as u32);
    }

    /// 取走本窗口的样本并算 p50/p95；没有样本时返回 (0, 0)（含义是"本秒无数据"，
    /// 与"耗时 0 微秒"由日志里同时出现的 fps=0 区分）。
    fn take(&mut self) -> (u32, u32) {
        if self.samples.is_empty() {
            return (0, 0);
        }
        self.samples.sort_unstable();
        let n = self.samples.len();
        let at = |p: f64| self.samples[(((n as f64) * p) as usize).min(n - 1)];
        let out = (at(0.50), at(0.95));
        self.samples.clear();
        out
    }
}

struct Stats {
    /// 成功取到的采集帧数（含静止画面跳过编码的那些）。
    /// 与 encoded_frames 分开：桌面不动时编码帧数为 0 是正常的，停滞告警只看这一个。
    captured_frames: AtomicU64,
    /// Successful backend polls, including a healthy static desktop returning no new frame.
    capture_polls: AtomicU64,
    encoded_frames: AtomicU64,
    dropped: AtomicU64,
    sent_frames: AtomicU64,
    sent_bytes: AtomicU64,
    capture_us_sum: AtomicU64,
    encode_us_sum: AtomicU64,
    encode_errors: AtomicU64,
    /// 因为画面没变而跳过编码的帧数。这是省下来的工作量，不是丢失。
    static_skipped: AtomicU64,
    /// 因为「未压缩流的码率上限」而主动丢掉的帧数。
    /// 与 static_skipped 分开：那个省工作量，这个兑现流量承诺（1080p 裸帧 8.3 MB）。
    rate_limited: AtomicU64,
    /// 本秒采集/编码耗时样本（算 p50/p95 用，每秒清空）。
    capture_samples: Mutex<SampleWindow>,
    encode_samples: Mutex<SampleWindow>,
    /// 本秒「上传 + 色彩转换」与「等码流」耗时样本。
    /// 拆自 enc_us：串行编码时看不出上传白加的开销，拆开才能与 enc_wait_p50 互相印证。
    convert_samples: Mutex<SampleWindow>,
    enc_wait_samples: Mutex<SampleWindow>,
    /// 最近一次采集耗时。流水线模式下内部采集线程自己量，编码线程按「每编一帧取一次」
    /// 的节奏读走——这样 cap_us 仍然是"每编码帧"的口径，不会因为采集了没编而被摊薄。
    last_capture_us: AtomicU64,
    last_input_us: AtomicU64,
    /// 流水线 1 槽队列「满则丢最旧」丢掉的帧数（累计，已计入 dropped）。
    pipeline_dropped: AtomicU64,
    /// 编码线程等新帧的累计耗时与次数：这两个数才是"采集与编码真的重叠了"的证据
    /// （串行时它恒为 0）。每秒日志里折算成 pipe_wait_us 平均。
    pipe_wait_us_sum: AtomicU64,
    pipe_wait_count: AtomicU64,
    /// 音频：包数、字节数、失败次数。与视频分开统计，便于判断卡顿出在画面还是声音。
    audio_packets: AtomicU64,
    audio_bytes: AtomicU64,
    audio_errors: AtomicU64,
    audio_dropped: AtomicU64,
    clock: SessionClock,
    started: Instant,
}

impl Stats {
    fn new() -> Self {
        Self {
            captured_frames: AtomicU64::new(0),
            capture_polls: AtomicU64::new(0),
            encoded_frames: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            sent_frames: AtomicU64::new(0),
            sent_bytes: AtomicU64::new(0),
            capture_us_sum: AtomicU64::new(0),
            encode_us_sum: AtomicU64::new(0),
            encode_errors: AtomicU64::new(0),
            static_skipped: AtomicU64::new(0),
            rate_limited: AtomicU64::new(0),
            capture_samples: Mutex::new(SampleWindow::new()),
            encode_samples: Mutex::new(SampleWindow::new()),
            convert_samples: Mutex::new(SampleWindow::new()),
            enc_wait_samples: Mutex::new(SampleWindow::new()),
            last_capture_us: AtomicU64::new(0),
            last_input_us: AtomicU64::new(0),
            pipeline_dropped: AtomicU64::new(0),
            pipe_wait_us_sum: AtomicU64::new(0),
            pipe_wait_count: AtomicU64::new(0),
            audio_packets: AtomicU64::new(0),
            audio_bytes: AtomicU64::new(0),
            audio_errors: AtomicU64::new(0),
            audio_dropped: AtomicU64::new(0),
            clock: SessionClock::new(),
            started: Instant::now(),
        }
    }

    fn report(&self) -> StatsReport {
        let n = self.encoded_frames.load(Ordering::Relaxed).max(1);
        StatsReport {
            frames_sent: self.sent_frames.load(Ordering::Relaxed),
            frames_dropped: self.dropped.load(Ordering::Relaxed),
            bytes_sent: self.sent_bytes.load(Ordering::Relaxed),
            capture_us_avg: (self.capture_us_sum.load(Ordering::Relaxed) / n) as u32,
            encode_us_avg: (self.encode_us_sum.load(Ordering::Relaxed) / n) as u32,
        }
    }

    /// 采集线程（流水线模式下是内部线程）写最近一次采集耗时。
    fn note_capture_us(&self, us: u64) {
        self.last_capture_us.store(us, Ordering::Relaxed);
    }

    fn last_capture_us(&self) -> u64 {
        self.last_capture_us.load(Ordering::Relaxed)
    }

    /// 编码线程等新帧的耗时：串行路径上这个调用永远不会发生。
    fn note_pipe_wait(&self, us: u64) {
        self.pipe_wait_us_sum.fetch_add(us, Ordering::Relaxed);
        self.pipe_wait_count.fetch_add(1, Ordering::Relaxed);
    }

    fn push_timings(&self, cap_us: u64, enc_us: u64) {
        if let Ok(mut w) = self.capture_samples.lock() {
            w.push(cap_us);
        }
        if let Ok(mut w) = self.encode_samples.lock() {
            w.push(enc_us);
        }
    }

    /// 编码器报上来的阶段耗时（上传+转换 / 等码流）。
    /// 不实现阶段拆分的后端（MFT、软编、Host/Cuda）写 0，与「耗时真的为 0」由 backend 标签区分。
    fn push_stage_timings(&self, convert_us: u64, wait_us: u64) {
        if let Ok(mut w) = self.convert_samples.lock() {
            w.push(convert_us);
        }
        if let Ok(mut w) = self.enc_wait_samples.lock() {
            w.push(wait_us);
        }
    }

    /// 取走本秒的阶段耗时分布，返回 (convert_p50, enc_wait_p50)。
    fn take_stage_percentiles(&self) -> (u32, u32) {
        let (convert_p50, _) = self
            .convert_samples
            .lock()
            .map(|mut w| w.take())
            .unwrap_or((0, 0));
        let (wait_p50, _) = self
            .enc_wait_samples
            .lock()
            .map(|mut w| w.take())
            .unwrap_or((0, 0));
        (convert_p50, wait_p50)
    }

    /// 取走本秒的耗时分布，返回 (cap_p50, cap_p95, enc_p50, enc_p95)。
    fn take_timing_percentiles(&self) -> (u32, u32, u32, u32) {
        let (cap_p50, cap_p95) = self
            .capture_samples
            .lock()
            .map(|mut w| w.take())
            .unwrap_or((0, 0));
        let (enc_p50, enc_p95) = self
            .encode_samples
            .lock()
            .map(|mut w| w.take())
            .unwrap_or((0, 0));
        (cap_p50, cap_p95, enc_p50, enc_p95)
    }

    fn mbps(&self) -> f64 {
        let secs = self.started.elapsed().as_secs_f64().max(0.1);
        self.sent_bytes.load(Ordering::Relaxed) as f64 * 8.0 / 1e6 / secs
    }
}

/// 采集不可用时的最大重试间隔。
const MAX_BACKOFF: Duration = Duration::from_secs(2);

/// 采集可用性状态机：锁屏、安全桌面、显示模式切换、显示器热插拔都会让采集接口暂时失效。
/// 这类情况不是会话终止的理由，只在状态翻转时向控制端发一次通告，避免每帧一次的错误淹没日志与控制面。
struct AvailabilityTracker {
    /// None 表示采集正常；Some(原因) 表示正在等待恢复。
    unavailable: Option<String>,
    /// 当前重试间隔，随连续失败指数退避，上限 MAX_BACKOFF。
    backoff: Duration,
}

impl AvailabilityTracker {
    fn new() -> Self {
        Self {
            unavailable: None,
            backoff: Duration::from_millis(100),
        }
    }

    /// 采集成功（无论这一拍有没有新画面）。返回需要通告的"已恢复"消息。
    fn on_ok(&mut self) -> Option<Notice> {
        self.backoff = Duration::from_millis(100);
        let reason = self.unavailable.take()?;
        Some(Notice::new(
            NoticeLevel::Info,
            NoticeCode::CaptureResumed,
            format!("采集已恢复（此前：{reason}）"),
        ))
    }

    /// 采集失败。返回（首次失败时的通告，下次重试前的等待时间）。
    fn on_err(&mut self, err: &CaptureError) -> (Option<Notice>, Duration) {
        let wait = self.backoff;
        self.backoff = (self.backoff * 2).min(MAX_BACKOFF);

        // AccessLost 覆盖锁屏、切换桌面、分辨率变化等可自愈场景，措辞要说明
        // "连接还在"，否则控制端用户会以为断线了。
        let text = if matches!(err, CaptureError::AccessLost) {
            "画面暂时不可用（锁屏、显示器休眠或正在切换显示模式），恢复后会自动继续".to_string()
        } else {
            format!("采集失败：{err}")
        };
        if self.unavailable.is_some() {
            return (None, wait);
        }
        self.unavailable = Some(err.to_string());
        (
            Some(Notice::new(
                NoticeLevel::Warn,
                NoticeCode::CaptureUnavailable,
                text,
            )),
            wait,
        )
    }
}

/// 从同步的采集线程向异步控制面发送通告。通道关闭说明会话已结束，忽略即可。
/// 音频采集 → Opus 编码 → 投递给发送主循环。
/// 与视频相反，音频包不补发也不等待：队列满就丢最旧的，晚到的 20 ms 声音只会让延迟一路累积。
fn audio_thread(
    mut src: Box<dyn hrafnspan_audio::AudioSource>,
    ctrl: tokio::sync::mpsc::Sender<Message>,
    stats: Arc<Stats>,
    bitrate_kbps: u32,
    dtx: bool,
) {
    let mut enc = match hrafnspan_audio::OpusAudioEncoder::new_with_dtx(bitrate_kbps, dtx) {
        Ok(e) => e,
        Err(e) => {
            warn!(error = %e, "音频编码器初始化失败，本次会话没有声音");
            return;
        }
    };
    let started = std::time::Instant::now();
    let mut seq: u32 = 0;
    loop {
        let chunk = match src.next_chunk(200) {
            Ok(Some(c)) => c,
            // 静音不是错误：没有声音在播时就该安静地等下一块。
            Ok(None) => continue,
            Err(e) => {
                stats.audio_errors.fetch_add(1, Ordering::Relaxed);
                warn!(error = %e, "音频采集失败，1 秒后重试（换设备/会话变化都会走到这里）");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        let data = match enc.encode(&chunk) {
            Ok(d) => d,
            Err(e) => {
                stats.audio_errors.fetch_add(1, Ordering::Relaxed);
                warn!(error = %e, "音频编码失败，跳过这一块");
                continue;
            }
        };
        stats.audio_packets.fetch_add(1, Ordering::Relaxed);
        stats
            .audio_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        let msg = Message::AudioFrame(hrafnspan_proto::AudioFrame {
            seq,
            capture_ts_us: started.elapsed().as_micros() as u64,
            data,
        });
        // Real-time audio cannot wait behind an old queue of packets.
        match ctrl.try_send(msg) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => break,
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                stats.audio_dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        seq = seq.wrapping_add(1);
    }
    // 汇总一行：audience 是"这次会话上行到底占了多少带宽"，也是 DTX 开关的现场证据
    // （开着时静音平均 1～2 字节/包，关掉后几十字节）。
    let packets = stats.audio_packets.load(Ordering::Relaxed);
    let bytes = stats.audio_bytes.load(Ordering::Relaxed);
    let errors = stats.audio_errors.load(Ordering::Relaxed);
    if packets > 0 || errors > 0 {
        info!(
            packets,
            bytes,
            avg = bytes / packets.max(1),
            errors,
            dropped = stats.audio_dropped.load(Ordering::Relaxed),
            "音频上行结束"
        );
    }
}

/// 被控端的语音播放端：Opus 解码与声卡写入都在专属线程上。
///
/// 语音播放端的统计：线程里自增，主结构退出时读出来打一条汇总。
#[derive(Default)]
struct VoiceCounters {
    packets: AtomicU64,
    /// 收到的语音负载字节数：DTX 生效时它会远小于 packets × 240，
    /// 这是"静音几乎不占带宽"唯一可观测的证据。
    bytes: AtomicU64,
    lost: AtomicU64,
    /// 由带内 FEC 恢复的帧数（包含在 concealed 里，单独计数是为了区分来源）。
    fec: AtomicU64,
    concealed: AtomicU64,
    underruns: AtomicU64,
    errors: AtomicU64,
}

/// 语音目标水位：3 帧 = 60 ms。语音对延迟敏感，不能再大；
/// 比 60 ms 更抖的链路宁可补帧，也不能让说话慢半拍。
const VOICE_TARGET_FRAMES: usize = 3;
/// 上限 15 帧 = 300 ms：超过就不是实时语音了，只保留最近的包。
const VOICE_MAX_FRAMES: usize = 15;
/// 起播最多等 120 ms：宁可开场少一点缓冲，也不要对方说完第一句才出声。
const VOICE_START_DEADLINE: Duration = Duration::from_millis(120);
/// 连续补帧上限 5 帧（100 ms），再长改用静音，避免外推出怪声。
const VOICE_MAX_PLC: u32 = 5;

/// 与采集线程同理：声卡写入可能阻塞，放进 async 读取任务会拖死心跳/注入/文件传输；容量 16 的同步通道，满了丢新包。
/// 线程里按序号排队、按 20 ms 墙钟节奏取帧：收一包写一包会让声卡缓冲在溢出与欠载之间来回跳（听感是断续与爆音）。
struct VoicePlayer {
    tx: Option<std::sync::mpsc::SyncSender<(u32, Vec<u8>)>>,
    thread: Option<std::thread::JoinHandle<()>>,
    counters: std::sync::Arc<VoiceCounters>,
}

/// 补一帧语音：先让 Opus 外推，超过上限就写静音（时间轴必须往前走）。
fn conceal_voice_frame(
    dec: &mut hrafnspan_audio::OpusAudioDecoder,
    sink: &mut dyn hrafnspan_audio::AudioSink,
    counters: &VoiceCounters,
    run: &mut u32,
) {
    let chunk = if *run < VOICE_MAX_PLC {
        *run += 1;
        dec.decode_plc()
    } else {
        Ok(hrafnspan_audio::PcmChunk::new(vec![
            0i16;
            hrafnspan_audio::FRAME_INTERLEAVED
        ]))
    };
    match chunk {
        Ok(pcm) => {
            if sink.write(&pcm).is_err() {
                counters.errors.fetch_add(1, Ordering::Relaxed);
            }
        }
        Err(e) => {
            debug!(error = %e, "语音补帧失败");
            counters.errors.fetch_add(1, Ordering::Relaxed);
        }
    }
    counters.concealed.fetch_add(1, Ordering::Relaxed);
}

impl VoicePlayer {
    /// 打开落点：给了 dump 路径就写 WAV（验证用），否则走默认播放设备。
    fn new(dump: Option<&std::path::Path>) -> Result<Self, hrafnspan_audio::AudioError> {
        let mut sink: Box<dyn hrafnspan_audio::AudioSink> = match dump {
            Some(path) => {
                let sink = hrafnspan_audio::WavSink::create(path)?;
                info!(path = %path.display(), "语音写入 WAV（不经过声卡）");
                Box::new(sink)
            }
            None => {
                #[cfg(windows)]
                {
                    Box::new(hrafnspan_audio::wasapi::RenderSink::new()?)
                }
                #[cfg(not(windows))]
                {
                    return Err(hrafnspan_audio::AudioError::Unsupported(
                        "当前平台没有播放实现".into(),
                    ));
                }
            }
        };
        let mut dec = hrafnspan_audio::OpusAudioDecoder::new()?;
        info!(
            event = "voice_play_ready",
            backend = sink.backend(),
            target_ms = VOICE_TARGET_FRAMES as u64 * hrafnspan_audio::FRAME_MS as u64,
            "语音播放已就绪（抖动缓冲）"
        );
        let counters = std::sync::Arc::new(VoiceCounters::default());
        let thread_counters = counters.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel::<(u32, Vec<u8>)>(4);
        let thread = std::thread::Builder::new()
            .name("voice-play".into())
            .spawn(move || {
                use std::sync::mpsc::TryRecvError;
                use std::time::Instant;
                let mut buf =
                    hrafnspan_audio::JitterBuffer::new(VOICE_TARGET_FRAMES, VOICE_MAX_FRAMES);
                let mut next_at = Instant::now();
                let mut started = false;
                // 起播前计时：只来了一两包时宁可先出声，也别一直等第三个包。
                let mut first_seen: Option<Instant> = None;
                let mut conceal_run: u32 = 0;
                loop {
                    // 先把已经到手的包全部入队：一次来五个包是常态。
                    let mut closed = false;
                    loop {
                        match rx.try_recv() {
                            Ok((seq, data)) => {
                                first_seen.get_or_insert_with(Instant::now);
                                match buf.push(seq, data) {
                                    hrafnspan_audio::PushOutcome::Queued => {}
                                    hrafnspan_audio::PushOutcome::Duplicate(s) => {
                                        debug!(seq = s, "语音重复包已丢弃")
                                    }
                                    hrafnspan_audio::PushOutcome::TooOld(s) => {
                                        debug!(seq = s, "语音迟到包已丢弃")
                                    }
                                }
                            }
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => {
                                closed = true;
                                break;
                            }
                        }
                    }
                    // 上行已断且缓冲排空：收工（否则空转只会不断累计欠载）。
                    if closed && buf.buffered() == 0 {
                        break;
                    }
                    if !started {
                        let waited = first_seen.map(|t| t.elapsed()).unwrap_or_default();
                        if buf.buffered() > 0 && (buf.can_start() || waited >= VOICE_START_DEADLINE)
                        {
                            buf.start();
                            started = true;
                            next_at = Instant::now();
                        } else {
                            // 没有帧可放：短睡等包，别空转烧 CPU。
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                    }
                    let now = Instant::now();
                    if now < next_at {
                        std::thread::sleep(next_at - now);
                    }
                    match buf.pop() {
                        Some(hrafnspan_audio::Popped {
                            data: Some(packet), ..
                        }) => {
                            conceal_run = 0;
                            match dec.decode(&packet) {
                                Ok(pcm) => {
                                    if sink.write(&pcm).is_ok() {
                                        thread_counters.packets.fetch_add(1, Ordering::Relaxed);
                                    } else {
                                        thread_counters.errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                                Err(e) => {
                                    debug!(error = %e, "语音解码失败，丢弃这一包");
                                    thread_counters.errors.fetch_add(1, Ordering::Relaxed);
                                }
                            }
                        }
                        Some(hrafnspan_audio::Popped { data: None, .. }) => {
                            thread_counters.lost.fetch_add(1, Ordering::Relaxed);
                            // 先用下一包里的带内 FEC 恢复：那是对端编码器给的冗余，
                            // 比本地 PLC 外推准。只在紧邻的一包上有效，取不到就退回 PLC。
                            let mut recovered = false;
                            if let Some(next) = buf.peek_next() {
                                match dec.decode_fec(next) {
                                    Ok(pcm) => {
                                        if sink.write(&pcm).is_ok() {
                                            thread_counters.fec.fetch_add(1, Ordering::Relaxed);
                                        } else {
                                            thread_counters.errors.fetch_add(1, Ordering::Relaxed);
                                        }
                                        thread_counters.concealed.fetch_add(1, Ordering::Relaxed);
                                        conceal_run = 0;
                                        recovered = true;
                                    }
                                    Err(e) => debug!(error = %e, "带内 FEC 恢复失败，改用 PLC"),
                                }
                            }
                            if !recovered {
                                conceal_voice_frame(
                                    &mut dec,
                                    &mut *sink,
                                    &thread_counters,
                                    &mut conceal_run,
                                );
                            }
                        }
                        None => {
                            thread_counters.underruns.fetch_add(1, Ordering::Relaxed);
                            conceal_voice_frame(
                                &mut dec,
                                &mut *sink,
                                &thread_counters,
                                &mut conceal_run,
                            );
                        }
                    }
                    next_at += Duration::from_millis(hrafnspan_audio::FRAME_MS as u64);
                    // 落后超过 200 ms 说明线程被调度走了或对端断流很久：硬追会连补
                    // 一大串帧、听起来像快进，直接对齐当前时间。
                    if next_at + Duration::from_millis(200) < Instant::now() {
                        next_at = Instant::now();
                    }
                }
            })
            .map_err(|e| hrafnspan_audio::AudioError::Io(format!("起语音线程失败: {e}")))?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
            counters,
        })
    }

    /// 投递一个已编码的语音包（不阻塞）。
    fn push(&mut self, seq: u32, data: Vec<u8>) {
        self.counters
            .bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        if let Some(tx) = self.tx.as_ref() {
            // 满了就丢新包：语音要的是新鲜，攒着迟早越说越落后。
            if tx.try_send((seq, data)).is_err() {
                debug!(seq, "语音播放队列已满，丢弃这一包");
            }
        }
    }
}

impl Drop for VoicePlayer {
    fn drop(&mut self) {
        // 关掉发送端，播放线程会在队列排空后退出。
        self.tx.take();
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        let packets = self.counters.packets.load(Ordering::Relaxed);
        let lost = self.counters.lost.load(Ordering::Relaxed);
        let concealed = self.counters.concealed.load(Ordering::Relaxed);
        let underruns = self.counters.underruns.load(Ordering::Relaxed);
        let errors = self.counters.errors.load(Ordering::Relaxed);
        if packets > 0 || lost > 0 || errors > 0 {
            let bytes = self.counters.bytes.load(Ordering::Relaxed);
            let fec = self.counters.fec.load(Ordering::Relaxed);
            info!(
                packets,
                bytes, lost, fec, concealed, underruns, errors, "语音上行结束"
            );
        }
    }
}

fn send_notice(ctrl: &tokio::sync::mpsc::Sender<Message>, notice: Notice) {
    let _ = ctrl.blocking_send(Message::Notice(notice));
}

/// 安全桌面期间把输入交给服务侧助手；返回 true 表示事件已被消费，不要再本地注入。
/// UAC / 登录界面不是同一个 Win32 桌面：SendInput 在那里投到一张看不见的桌面上，所以必须先问助手。
fn forward_to_secure(
    secure: &std::sync::Mutex<secure_stream::SecureDesktop>,
    ev: &hrafnspan_proto::InputEvent,
) -> bool {
    let mut sd = match secure.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    sd.handle_input(ev)
}

/// 文本同理：助手用 KEYEVENTF_UNICODE 逐字符发，绕开被控端的 IME/TSF。
fn forward_text_to_secure(
    secure: &std::sync::Mutex<secure_stream::SecureDesktop>,
    text: &str,
) -> bool {
    let mut sd = match secure.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    sd.send_text(text)
}

// ---- 显示模式切换握手 ----
// 复制会话活着时改模式会让 DXGI 进入 ACCESS_LOST 重建风暴，所以必须先释放 → 改模式 → 重开；
// 下面几个状态是这三段之间的红绿灯（采集线程与读取任务之间唯一的同步点）。
/// 面板踢人后建议控制端等待的秒数。
const KICK_RETRY_SEC: u32 = 30;

/// 被环境拒绝的注入次数：远程会话占着指针时每个鼠标事件都会被拒，逐条告警能刷出几百 MB，
/// 所以只报第 1 次与每 500 次一次。
static INPUT_BLOCKED_LOG: AtomicU64 = AtomicU64::new(0);

const MODE_IDLE: u8 = 0;
/// 控制端已请求改模式，等采集线程释放复制会话。
const MODE_REQUESTED: u8 = 1;
/// 采集线程已释放，等读取任务真正改模式。
const MODE_RELEASED: u8 = 2;
/// 模式已生效，等采集线程按新尺寸重开。
const MODE_DONE: u8 = 3;
/// 改模式失败（或超时取消），采集线程按旧尺寸重开。
const MODE_FAILED: u8 = 4;

/// 占位采集器：显示模式切换期间不产出任何帧，天然表达「这一刻没有画面」。
/// 用它而不是把 cap 改成 Option：采集循环里 cap 被用在约十处，包一层就处处要解包。
struct SuspendedCapture {
    report_access_lost: bool,
}

impl Capture for SuspendedCapture {
    fn size(&self) -> (u32, u32) {
        (0, 0)
    }

    fn next_frame(&mut self, _timeout_ms: u32) -> Result<Option<FrameData>, CaptureError> {
        if self.report_access_lost {
            Err(CaptureError::AccessLost)
        } else {
            Ok(None)
        }
    }

    fn backend(&self) -> &'static str {
        "suspended"
    }
}

/// 采集线程需要的跨线程句柄。
/// 打包成结构体只为可读性：三个句柄寿命都与会话一致，逐个传会让参数表看不出重点。
struct CaptureShared {
    stats: Arc<Stats>,
    // 编码后的画面尺寸：注入器要把控制端的「画面像素」换算成「屏幕像素」。
    // 采集线程每帧写、注入器每事件读，所以是原子量（见 hrafnspan_input::VideoDims）。
    video_dims: Arc<hrafnspan_input::VideoDims>,
    input_geometry: Arc<std::sync::RwLock<hrafnspan_input::StreamGeometry>>,
    active_spec: Arc<std::sync::Mutex<CaptureSpec>>,
    ctrl: tokio::sync::mpsc::Sender<Message>,
    // 安全桌面画面源：助手出现时改由共享内存供帧，平时透传给内层采集器。
    secure: Arc<std::sync::Mutex<secure_stream::SecureDesktop>>,
    // 采集源描述：切换显示器时采集线程要按它重建采集器。
    spec: CaptureSpec,
    // 控制端要求切换到的显示器编号；u32::MAX 表示没有待处理请求。
    output_request: Arc<AtomicU32>,
    // 控制端要求的新显示尺寸（高 32 位 = 宽，低 32 位 = 高），0 表示没有待处理请求。
    // 用 u64 打包两个 u32：切换尺寸本身是原子的，拆成两个原子量会出现"宽变了高还没变"的中间态。
    mode_request: Arc<AtomicU64>,
    // 显示模式切换的三段式状态（见文件顶部的 MODE_*）。
    mode_stage: Arc<AtomicU8>,
    // 切换前的原显示模式。重开采集器失败时采集线程用它把模式退回去，
    // 否则会话会永久黑屏——用户看到的是"改分辨率把画面改没了"。
    mode_restore: Arc<std::sync::Mutex<Option<hrafnspan_capture::display::ModeRestore>>>,
    // 控制端要求的目标码率（kbps）。0 表示"还没被要求过"，用当前编码器配置。
    target_kbps: Arc<AtomicU32>,
    // 控制端要求的目标帧率。采集线程每帧读一次，变了就重新排帧（不重建采集器/编码器）。
    target_fps: Arc<AtomicU8>,
    // 控制端请求关键帧时置位；采集线程每帧取一次并清零。
    // 用原子布尔而不是通道：只有「有没有待处理请求」两种状态，多来几次也只等价于一次。
    kf_request: Arc<AtomicBool>,
    peer_keyframe_request: Arc<AtomicBool>,
    // 静止画面是否跳过编码。跟随会话参数，不随运行期变化，所以是普通 bool。
    static_skip: bool,
    gpu_capture: bool,
    report_video_idle: Arc<AtomicBool>,
    datagram_video: bool,
    // 编码跟不上帧率时是否自动降分辨率（--auto-scale）。
    auto_scale: bool,
    // 编码后端偏好：分辨率变化重建编码器时必须沿用，否则一次换屏就悄悄换回 auto。
    encoder_backend: EncoderSelection,
    // 指定的编码显卡序号：同样要跨重建沿用，否则换分辨率后就换了块卡。
    encoder_adapter: Option<u32>,
    // 诊断用：每帧编码后额外睡这么多微秒，模拟编码端过载（验证控制端的过载决策）。
    fake_encode_us: u64,
    // 诊断用：开流这么多秒之后停止取帧，模拟显示器没有输出（0 = 关闭）。
    stall_after_secs: u64,
    // 采集与编码是否拆两级流水（--pipeline）。跟随会话参数，运行期不变。
    pipeline: bool,
    report_settings: bool,
}

/// 一批待推送的文件：启动清单与运行期拉取共用同一个队列。
/// 用「批」是因为目录拉取会一次展开成几十上百个文件，逐个投递撞上通道容量后永远等不齐 PullPlan 的数量。
#[derive(Debug)]
struct PushBatch {
    /// (本机路径, 相对目录, 是否来自目录展开)。相对目录为空但来自目录展开时，
    /// 仍然要发带目录的消息（树根文件），否则接收端无法记进续传清单。
    files: Vec<(PathBuf, String, bool)>,
    /// 是不是"控制端点名要的"：只影响日志，不影响发送路径。
    pull: bool,
}

/// 把一个本地文件推给控制端（反向推送）。
/// 与正向传输共用同一套消息，角色互换：本端发 FileStart/Chunk/Verify/Finish，控制端回 FileAccept/FileResult。
async fn push_file(
    ctrl: &tokio::sync::mpsc::Sender<Message>,
    replies: &mut tokio::sync::mpsc::Receiver<Message>,
    transfer_id: u32,
    path: &std::path::Path,
    dir: &str,
    force_tree: bool,
) -> Result<()> {
    let mut sender = FileSender::open(path).map_err(|e| anyhow::anyhow!("{e}"))?;
    let name = sender.name().to_string();
    let size = sender.size();
    // 摘要随 FileStart 一起给：接收方靠它判断已有的同名 .part 是不是同一个文件，
    // 内容不同就绝不续传。
    let digest = sender.digest();
    info!(
        event = "file_push_start",
        transfer_id,
        name = %name,
        size,
        dir,
        path = %path.display(),
        "开始反向推送文件"
    );
    // 带目录时用 31 号消息：接收方据此在子目录里落盘。
    // 空目录串一般走 16 号，老对端也能收——能力位在上层已经判过了；
    // 但来自目录展开的树根文件（force_tree）必须走 31 号，接收端才能记进续传清单。
    let start = if !force_tree && dir.is_empty() {
        Message::FileStart(FileStart {
            transfer_id,
            name,
            size,
            sha256: digest,
        })
    } else {
        Message::FileStartTree(FileStartTree {
            transfer_id,
            dir: dir.to_string(),
            name,
            size,
            sha256: digest,
        })
    };
    ctrl.send(start)
        .await
        .map_err(|_| anyhow::anyhow!("控制面已关闭"))?;

    // 等接收确认：30 秒足够对端建目录、清理半成品并算好已有字节。
    let deadline = Instant::now() + Duration::from_secs(30);
    let offset = loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            anyhow::bail!("等待接收确认超时（30 秒）");
        }
        match tokio::time::timeout(left, replies.recv()).await {
            Err(_) => anyhow::bail!("等待接收确认超时（30 秒）"),
            Ok(None) => anyhow::bail!("控制面已关闭"),
            Ok(Some(Message::FileAccept(a))) if a.transfer_id == transfer_id => break a.offset,
            Ok(Some(Message::FileResult(r))) if r.transfer_id == transfer_id => {
                anyhow::bail!("控制端拒绝接收: {}", r.error);
            }
            Ok(Some(Message::FileCancel(c))) if c.transfer_id == transfer_id => {
                anyhow::bail!("控制端取消: {}", c.reason);
            }
            Ok(Some(other)) => debug!(kind = ?other.kind(), "反向推送时忽略无关消息"),
        }
    };
    if offset > 0 {
        sender.seek_to(offset).map_err(|e| anyhow::anyhow!("{e}"))?;
        info!(offset, "控制端已有部分内容，从断点继续发送");
    }

    let mut chunks = 0u64;
    while let Some(chunk) = sender.next_chunk().map_err(|e| anyhow::anyhow!("{e}"))? {
        ctrl.send(Message::FileChunk(FileChunk {
            transfer_id,
            data: chunk,
        }))
        .await
        .map_err(|_| anyhow::anyhow!("控制面已关闭"))?;
        chunks += 1;
    }
    ctrl.send(Message::FileVerify(FileVerify {
        transfer_id,
        sha256: digest,
    }))
    .await
    .map_err(|_| anyhow::anyhow!("控制面已关闭"))?;
    ctrl.send(Message::FileFinish(FileFinish { transfer_id }))
        .await
        .map_err(|_| anyhow::anyhow!("控制面已关闭"))?;

    // 落盘可能涉及一次 sync_all（大文件到磁盘上可能上百毫秒），给足 600 秒。
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            anyhow::bail!("等待落盘结果超时（600 秒）");
        }
        match tokio::time::timeout(left, replies.recv()).await {
            Err(_) => anyhow::bail!("等待落盘结果超时（600 秒）"),
            Ok(None) => anyhow::bail!("控制面已关闭"),
            Ok(Some(Message::FileResult(r))) if r.transfer_id == transfer_id => {
                if !r.ok {
                    anyhow::bail!("控制端落盘失败: {}（已写 {} 字节）", r.error, r.written);
                }
                info!(
                    event = "file_push_ok",
                    transfer_id,
                    written = r.written,
                    chunks,
                    "反向推送完成"
                );
                return Ok(());
            }
            Ok(Some(Message::FileCancel(c))) if c.transfer_id == transfer_id => {
                anyhow::bail!("控制端取消: {}", c.reason);
            }
            Ok(Some(other)) => debug!(kind = ?other.kind(), "反向推送时忽略无关消息"),
        }
    }
}

/// 采集+编码线程。
/// 采集失败不退出线程：锁屏解锁、显示器切回后画面要自动恢复，退出判断交给上层看统计。
/// 创建编码器：硬件不可用时降级软编——连得上、看得见优先于画质与延迟。
/// 解析 --encoder-adapter：auto/空 → 自动（按 LUID 找 NVIDIA），其余必须是 DXGI 序号。
fn parse_encoder_adapter(raw: &str) -> anyhow::Result<Option<u32>> {
    let text = raw.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    text.parse::<u32>().map(Some).map_err(|_| {
        anyhow::anyhow!("--encoder-adapter 只能是 auto 或 DXGI 适配器序号，收到 {raw}")
    })
}

/// 把最终的选卡结果写成一行日志文本：序号、名字、LUID、CUDA 设备号。
/// 自动选卡按 nvenc 的同一条规则，保证「日志写的卡」就是「编码器会用的卡」。
fn describe_encoder_adapter(adapter: Option<u32>) -> String {
    let adapters = encoder_adapters();
    let picked = match adapter {
        Some(index) => adapters.iter().find(|a| a.index == index),
        None => adapters.iter().find(|a| a.cuda_index.is_some()),
    };
    match picked {
        Some(entry) => format!(
            "dxgi={} name={} luid={} cuda={:?}",
            entry.index,
            entry.name,
            hrafnspan_codec::nvenc::luid_text(&entry.luid),
            entry.cuda_index
        ),
        None => "none".to_string(),
    }
}

/// 选卡信息的进程级缓存：DXGI 适配器枚举 + CUDA 设备对应关系。
/// 进程内不变的事实，枚举一次就够（首次含 CUDA 加载约 50 ms），HelloAck 能力位与就绪日志都用它。
fn encoder_adapters() -> &'static [hrafnspan_codec::nvenc::AdapterEntry] {
    static ADAPTERS: std::sync::OnceLock<Vec<hrafnspan_codec::nvenc::AdapterEntry>> =
        std::sync::OnceLock::new();
    ADAPTERS.get_or_init(hrafnspan_codec::nvenc::adapters)
}

/// H.265 编码能力：静态判断（只看后端选路与显卡可见性，不建任何编码器会话）。
/// 实测建会话会占住 GPU 编码器并拖慢 HelloAck，所以能力位可能乐观，由 StartStream 真建会话失败时纠正（Notice + 回落 H.264）。
struct HevcCapability {
    ready: bool,
    /// 直接进日志/Notice 的原因文本（静态判断依据或明确的不可用原因）。
    detail: String,
}

fn codec_hevc_capability(args: &Args) -> HevcCapability {
    let selection = EncoderSelection::parse(&args.encoder).unwrap_or_default();
    if matches!(
        selection,
        EncoderSelection::Mft | EncoderSelection::Software
    ) {
        return HevcCapability {
            ready: false,
            detail: format!(
                "--encoder {} 没有 HEVC 编码实现（只有 NVENC）",
                selection.as_str()
            ),
        };
    }
    let list = encoder_adapters();
    let wanted = parse_encoder_adapter(&args.encoder_adapter).ok().flatten();
    if let Some(index) = wanted {
        let Some(entry) = list.iter().find(|a| a.index == index) else {
            return HevcCapability {
                ready: false,
                detail: format!("显卡序号 {index} 不存在（本机 DXGI 没有这块适配器）"),
            };
        };
        return match entry.cuda_index {
            Some(cuda) => HevcCapability {
                ready: true,
                detail: format!(
                    "静态判断：指定显卡 {}（dxgi={index}）在 CUDA 里可见（cuda={cuda}）",
                    entry.name
                ),
            },
            None => HevcCapability {
                ready: false,
                detail: format!(
                    "指定显卡 {}（dxgi={index}）在 CUDA 里没有对应设备，NVENC 不可用",
                    entry.name
                ),
            },
        };
    }
    match list.iter().find(|a| a.cuda_index.is_some()) {
        Some(entry) => HevcCapability {
            ready: true,
            detail: format!(
                "静态判断：{}（dxgi={}，cuda={}）是 NVENC 候选",
                entry.name,
                entry.index,
                entry.cuda_index.unwrap_or(-1)
            ),
        },
        None => HevcCapability {
            ready: false,
            detail: "本机 DXGI 里没有 CUDA 可用的 NVIDIA 适配器（NVENC 不可用）".to_string(),
        },
    }
}

/// 把控制端请求的码率夹到被控端的硬上限。
/// 0 表示不限：任何一侧为 0 都按另一侧走，两边都是 0 表示不收窄。
fn clamp_kbps(requested: u32, cap: u32) -> u32 {
    // 请求本身也先夹到协议上限：上游（手写脚本/旧客户端）可能给出超过协议
    // 上限的值，那不是"想要更高码率"，而是"参数写错了"，不能照单全收。
    let requested = if requested == 0 {
        0
    } else {
        requested.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
    };
    match (requested, cap) {
        (0, _) => cap,
        (_, 0) => requested,
        (r, c) => r.min(c),
    }
}

/// 启动参数 --max-kbps 的合法性校验：0 = 不限，其余夹到协议区间。
fn validate_max_kbps(kbps: u32) -> u32 {
    if kbps == 0 {
        0
    } else {
        kbps.clamp(MIN_BITRATE_KBPS, MAX_BITRATE_KBPS)
    }
}

fn open_encoder(
    codec: CodecId,
    cfg: EncoderConfig,
    selection: EncoderSelection,
    adapter: Option<u32>,
) -> anyhow::Result<Box<dyn VideoEncoder>> {
    // HEVC 只有 NVENC：绝不走下面的 Software 兜底——H.265 没有软件实现，而且
    // 换回 H.264 会让对端按错的格式解。失败由调用方发 Notice 后显式回落。
    if codec == CodecId::H265AnnexB {
        let choice = create_encoder_selected(codec, cfg, selection, adapter)
            .context("创建 H.265 编码器失败")?;
        info!(
            event = "encoder_effective",
            requested = selection.as_str(),
            backend = choice.backend(),
            codec = "h265",
            width = cfg.width,
            height = cfg.height,
            "H.265 编码器就绪"
        );
        return Ok(choice.encoder);
    }
    // 统一走 create_encoder_selected：它按 auto/nvenc/mft/software 选路，并把每一步的
    // 结果带回来。日志必须写清"实际后端 + 回退原因"，否则用户 --encoder nvenc 失败时
    // 分不清是 NVENC 没成，还是已经被换成了软编。
    match create_encoder_selected(codec, cfg, selection, adapter) {
        Ok(choice) => {
            let fallback = choice.fallback_reason();
            info!(
                event = "encoder_effective",
                requested = selection.as_str(),
                backend = choice.backend(),
                fallback = fallback.as_deref().unwrap_or("none"),
                width = cfg.width,
                height = cfg.height,
                "编码器就绪（实际后端与回退原因）"
            );
            Ok(choice.encoder)
        }
        // 只有 auto 允许换成软件：显式指定 nvenc/mft 时用户就是在查硬件，
        // 悄悄用 CPU 顶上会直接掩盖问题。
        Err(e) if selection.allows_software_fallback() => {
            warn!(
                event = "encoder_fallback",
                error = %e,
                requested = selection.as_str(),
                "硬件编码不可用，改用软件编码（延迟和 CPU 占用会变差，但会话可以继续）"
            );
            let choice = create_encoder_selected(codec, cfg, EncoderSelection::Software, adapter)
                .context("创建软件编码器失败")?;
            info!(
                event = "encoder_effective",
                requested = selection.as_str(),
                backend = choice.backend(),
                fallback = "hardware-unavailable",
                width = cfg.width,
                height = cfg.height,
                "编码器就绪（软件兜底）"
            );
            Ok(choice.encoder)
        }
        Err(e) => Err(e).context("创建编码器失败"),
    }
}

/// 采集/编码两级流水：后台线程只负责取帧，编码线程只负责编码。
/// 4K 下 DXGI 复制+读回约 16~19 ms、NVENC 约 13~14 ms，拆开后帧率上限变成 1/max(cap, enc)；
/// 队列只有 1 槽，满时丢最旧并计入 pipeline_dropped。
enum PumpMsg {
    Frame(FrameData),
    Err(CaptureError),
}

/// 1 槽信箱：生产端覆盖，消费端取走。
/// 用 Mutex + Condvar 而不是 mpsc：需要「满了就把旧的那条拿出来丢掉」，而 mpsc 只有消费端能腾位置。
struct PumpSlot {
    item: Mutex<Option<PumpMsg>>,
    cv: Condvar,
}

impl PumpSlot {
    fn new() -> Self {
        Self {
            item: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    /// 放入一条消息，返回被挤掉的旧消息（由采集线程自己回收像素缓冲）。
    fn put(&self, msg: PumpMsg) -> Option<PumpMsg> {
        let mut g = self.item.lock().unwrap_or_else(|e| e.into_inner());
        // A pointer-only DXGI update can arrive while a real desktop update
        // is waiting for the encoder. It must not erase the pending image.
        if matches!(&msg, PumpMsg::Frame(frame) if frame.is_unchanged())
            && g.as_ref().is_some_and(
                |pending| !matches!(pending, PumpMsg::Frame(frame) if frame.is_unchanged()),
            )
        {
            return Some(msg);
        }
        let old = g.replace(msg);
        drop(g);
        self.cv.notify_one();
        old
    }

    /// 等到有新消息或超时；超时返回 None。
    fn take(&self, timeout: Duration) -> Option<PumpMsg> {
        let mut g = self.item.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            let (next, _) = self
                .cv
                .wait_timeout(g, timeout)
                .unwrap_or_else(|e| e.into_inner());
            g = next;
        }
        g.take()
    }
}

enum PumpCmd {
    /// 换一个采集器：模式切换、切显示器、失败重建都走这条。
    Set(Box<dyn Capture>),
    Release {
        report_access_lost: bool,
        done: std_mpsc::SyncSender<()>,
    },
    Stop,
}

/// 采集器句柄：把「取帧」从编码线程里剥出去。
/// threaded=false 时同步取帧，行为与没有流水线时等价（留给 --pipeline off 对照）。
struct FramePump {
    threaded: bool,
    /// 未开流水时由编码线程独占采集器；开流水时恒为 None（对象在采集线程里）。
    direct: Option<Box<dyn Capture>>,
    slot: Option<Arc<PumpSlot>>,
    cmd: Option<std_mpsc::SyncSender<PumpCmd>>,
    ret: Option<std_mpsc::SyncSender<FrameData>>,
    join: Option<std::thread::JoinHandle<()>>,
    /// 采集器尺寸快照：开流水后对象在线程里，编码线程只能读这个缓存。
    size: (u32, u32),
    gpu: bool,
    stats: Arc<Stats>,
    secure: Arc<Mutex<secure_stream::SecureDesktop>>,
}

impl FramePump {
    fn new(
        cap: Box<dyn Capture>,
        threaded: bool,
        stats: Arc<Stats>,
        target_fps: Arc<AtomicU8>,
        secure: Arc<Mutex<secure_stream::SecureDesktop>>,
    ) -> Self {
        let cap: Box<dyn Capture> = Box::new(secure_stream::SwitchableCapture::new(
            cap,
            Arc::clone(&secure),
        ));
        let size = cap.size();
        let gpu = cap.outputs_gpu_frames();
        // DXGI and NVENC share the immediate D3D11 context for GPU frames.
        // Driver calls can wait for GPU work while holding the context lock;
        // running duplication concurrently can then deadlock both threads.
        // Keep this path on the encoder thread; CPU frames retain pipelining.
        let threaded = threaded && !gpu;
        if !threaded {
            return Self {
                threaded,
                direct: Some(cap),
                slot: None,
                cmd: None,
                ret: None,
                join: None,
                size,
                gpu,
                stats,
                secure,
            };
        }
        let slot = Arc::new(PumpSlot::new());
        let (cmd_tx, cmd_rx) = std_mpsc::sync_channel::<PumpCmd>(4);
        let (ret_tx, ret_rx) = std_mpsc::sync_channel::<FrameData>(2);
        let pump_slot = Arc::clone(&slot);
        let pump_stats = Arc::clone(&stats);
        let mut cap = cap;
        let join = std::thread::Builder::new()
            .name("capture-pump".into())
            .spawn(move || {
                // 这条线程和前一条采集线程一样，只有一个帧间隔的预算。
                let _ = hrafnspan_capture::boost_current_thread();
                let mut fps = target_fps.load(Ordering::Relaxed).max(1);
                let mut interval = Duration::from_micros(1_000_000 / fps as u64);
                let mut deadline = Instant::now();
                loop {
                    // 命令优先：换采集器必须先于"取下一帧"生效，否则模式切换会拿旧对象
                    // 多取一帧（那一帧的尺寸是旧的，会让编码器白白重建一次）。
                    let mut stop = false;
                    loop {
                        match cmd_rx.try_recv() {
                            Ok(PumpCmd::Set(new_cap)) => {
                                pump_slot
                                    .item
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .take();
                                cap = new_cap;
                            }
                            Ok(PumpCmd::Release {
                                report_access_lost,
                                done,
                            }) => {
                                pump_slot
                                    .item
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .take();
                                cap = Box::new(SuspendedCapture { report_access_lost });
                                let _ = done.send(());
                            }
                            Ok(PumpCmd::Stop) | Err(std_mpsc::TryRecvError::Disconnected) => {
                                stop = true;
                            }
                            Err(std_mpsc::TryRecvError::Empty) => break,
                        }
                        if stop {
                            break;
                        }
                    }
                    if stop {
                        return;
                    }
                    // 编码线程还回来的像素缓冲：只有这里能还给采集器。
                    while let Ok(f) = ret_rx.try_recv() {
                        cap.recycle(f);
                    }

                    let want = target_fps.load(Ordering::Relaxed).max(1);
                    if want != fps {
                        fps = want;
                        interval = Duration::from_micros(1_000_000 / fps as u64);
                        deadline = Instant::now();
                    }

                    let t = Instant::now();
                    let captured = cap.next_frame(interval.as_millis().clamp(1, 16) as u32);
                    if captured.is_ok() {
                        pump_stats.capture_polls.fetch_add(1, Ordering::Relaxed);
                    }
                    match captured {
                        Ok(Some(frame)) => {
                            pump_stats.captured_frames.fetch_add(1, Ordering::Relaxed);
                            pump_stats.note_capture_us(t.elapsed().as_micros() as u64);
                            if let Some(PumpMsg::Frame(f)) = pump_slot.put(PumpMsg::Frame(frame)) {
                                if !f.is_unchanged() {
                                    pump_stats.dropped.fetch_add(1, Ordering::Relaxed);
                                    pump_stats.pipeline_dropped.fetch_add(1, Ordering::Relaxed);
                                }
                                cap.recycle(f);
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            // 错误也走队列：编码线程那边的失败计数/重建逻辑一行都不用改。
                            let _ = pump_slot.put(PumpMsg::Err(e));
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    deadline += interval;
                    let now = Instant::now();
                    if deadline > now {
                        std::thread::sleep(deadline - now);
                    } else {
                        deadline = now;
                    }
                }
            })
            .expect("启动采集流水线线程失败");
        Self {
            threaded: true,
            direct: None,
            slot: Some(slot),
            cmd: Some(cmd_tx),
            ret: Some(ret_tx),
            join: Some(join),
            size,
            gpu,
            stats,
            secure,
        }
    }

    fn size(&self) -> (u32, u32) {
        self.size
    }

    /// 换采集器（模式切换/换屏/失败重建）。对象所有权转交采集线程。
    fn set_capture(&mut self, cap: Box<dyn Capture>) {
        let cap = Box::new(secure_stream::SwitchableCapture::new(
            cap,
            Arc::clone(&self.secure),
        ));
        self.size = cap.size();
        self.gpu = cap.outputs_gpu_frames();
        if self.threaded && self.gpu {
            self.stop();
            self.threaded = false;
            self.ret = None;
            info!(
                event = "pipeline",
                mode = "off(shared-gpu-context)",
                "GPU 采集与编码改为同线程执行"
            );
        }
        if !self.threaded {
            self.direct = Some(cap);
            return;
        }
        if let Some(tx) = self.cmd.as_ref() {
            if tx.try_send(PumpCmd::Set(cap)).is_err() {
                // 线程已经退了：这一帧起就没有画面，交给上面的失败计数去重建。
                warn!("采集流水线线程已退出，采集器替换失败");
            }
        }
    }

    fn rebind_gpu(
        &mut self,
        spec: &CaptureSpec,
        static_skip: bool,
        device: Option<hrafnspan_capture::dxgi::GpuCaptureDevice>,
    ) {
        if self.gpu || device.is_some() {
            // DXGI rejects a second duplication of this output while the
            // previous one is still alive in the capture thread.
            if !self.release_capture(true) {
                warn!("等待旧采集会话释放超时");
                return;
            }
            match open_capture_for_stream(spec, static_skip, device) {
                Ok(capture) => self.set_capture(capture),
                Err(error) => warn!(%error, "编码设备变化后无法重开采集器"),
            }
        }
    }

    fn release_capture(&mut self, report_access_lost: bool) -> bool {
        if !self.threaded {
            self.direct = Some(Box::new(SuspendedCapture { report_access_lost }));
            self.gpu = false;
            return true;
        }
        let (done, released) = std_mpsc::sync_channel(1);
        if !self.cmd.as_ref().is_some_and(|cmd| {
            cmd.try_send(PumpCmd::Release {
                report_access_lost,
                done,
            })
            .is_ok()
        }) || released.recv_timeout(Duration::from_secs(2)).is_err()
        {
            return false;
        }
        self.gpu = false;
        true
    }

    /// 取下一帧。threaded 模式下这里等的是"新帧到达"，不是"拷贝像素"。
    fn next(&mut self, timeout_ms: u32) -> Result<Option<FrameData>, CaptureError> {
        if !self.threaded {
            let Some(cap) = self.direct.as_mut() else {
                return Ok(None);
            };
            let t = Instant::now();
            let out = cap.next_frame(timeout_ms);
            if out.is_ok() {
                self.stats.capture_polls.fetch_add(1, Ordering::Relaxed);
            }
            if matches!(out, Ok(Some(_))) {
                self.stats.note_capture_us(t.elapsed().as_micros() as u64);
                self.stats.captured_frames.fetch_add(1, Ordering::Relaxed);
            }
            return out;
        }
        let Some(slot) = self.slot.as_ref() else {
            return Ok(None);
        };
        let t = Instant::now();
        let msg = slot.take(Duration::from_millis(timeout_ms.max(1) as u64));
        // 等帧时间要单独记：串行路径上它恒为 0，流水线开了才会 >0，
        // 这是"采集与编码重叠"最直接的证据（每秒日志里的 pipe_wait_us）。
        self.stats.note_pipe_wait(t.elapsed().as_micros() as u64);
        match msg {
            Some(PumpMsg::Frame(f)) => Ok(Some(f)),
            Some(PumpMsg::Err(e)) => Err(e),
            None => Ok(None),
        }
    }

    /// 把像素缓冲还给采集器（桌面没变、静止跳过、被新帧替换时都要还）。
    fn recycle(&mut self, frame: FrameData) {
        if !self.threaded {
            if let Some(cap) = self.direct.as_mut() {
                cap.recycle(frame);
            }
            return;
        }
        if let Some(tx) = self.ret.as_ref() {
            // 归还通道满了就直接丢：它只是缓冲复用优化，不值得为它阻塞编码线程。
            let _ = tx.try_send(frame);
        }
    }

    fn stop(&mut self) {
        if let Some(tx) = self.cmd.take() {
            let _ = tx.try_send(PumpCmd::Stop);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        self.slot = None;
    }
}

impl Drop for FramePump {
    fn drop(&mut self) {
        self.stop();
    }
}

fn publish_input_geometry(
    geometry: &std::sync::RwLock<hrafnspan_input::StreamGeometry>,
    dims: &hrafnspan_input::VideoDims,
    (x, y, width, height): (i32, i32, i32, i32),
) {
    if width <= 0 || height <= 0 {
        return;
    }
    let (video_width, video_height) = dims.get();
    *geometry.write().unwrap_or_else(|e| e.into_inner()) = hrafnspan_input::StreamGeometry {
        video_width,
        video_height,
        screen: hrafnspan_input::VirtualScreen {
            x,
            y,
            width,
            height,
        },
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FrameActivity {
    Still,
    Small,
    Active,
}

// Small updates can use less budget, but keep a native-resolution detail floor.
fn small_update_bitrate(requested: u32, width: u32, height: u32, fps: u8) -> u32 {
    let detail_floor = (u64::from(width) * u64::from(height) * u64::from(fps) * 6 / 100_000)
        .min(u64::from(u32::MAX)) as u32;
    (requested.saturating_mul(3) / 4)
        .max(detail_floor.max(500))
        .min(requested)
}

fn frame_activity(previous: Option<&FrameData>, frame: &FrameData) -> FrameActivity {
    let Some(previous) =
        previous.filter(|prev| (prev.width, prev.height) == (frame.width, frame.height))
    else {
        return FrameActivity::Active;
    };
    if frame.is_unchanged() {
        return FrameActivity::Still;
    }
    let max_changed = (u64::from(frame.width) * u64::from(frame.height) / 200).max(1);
    if frame.is_gpu() {
        return match frame.dirty {
            Some(0) => FrameActivity::Still,
            Some(pixels) if pixels <= max_changed => FrameActivity::Small,
            _ => FrameActivity::Active,
        };
    }
    if previous.bgra == frame.bgra {
        return FrameActivity::Still;
    }
    if previous.bgra.len() != frame.bgra.len() {
        return FrameActivity::Active;
    }
    // Compare against the last encoded frame so damage accumulates across skipped frames.
    let mut changed = 0;
    for (old, new) in previous.bgra.chunks(256).zip(frame.bgra.chunks(256)) {
        if old != new {
            let (old_px, _) = old.as_chunks::<4>();
            let (new_px, _) = new.as_chunks::<4>();
            changed += old_px.iter().zip(new_px).filter(|(a, b)| a != b).count() as u64;
            if changed > max_changed {
                return FrameActivity::Active;
            }
        }
    }
    FrameActivity::Small
}

fn capture_thread(
    cap: Box<dyn Capture>,
    mut enc: Box<dyn VideoEncoder>,
    mut enc_cfg: EncoderConfig,
    codec: CodecId,
    fps: u8,
    tx: tokio::sync::mpsc::Sender<EncodedOut>,
    shared: CaptureShared,
) {
    let CaptureShared {
        stats,
        video_dims,
        input_geometry,
        active_spec,
        ctrl,
        spec,
        output_request,
        mode_request,
        mode_stage,
        mode_restore,
        encoder_backend,
        encoder_adapter,
        kf_request,
        peer_keyframe_request,
        target_kbps,
        target_fps,
        static_skip,
        mut gpu_capture,
        report_video_idle,
        datagram_video,
        auto_scale,
        fake_encode_us,
        stall_after_secs,
        pipeline,
        report_settings,
        secure,
    } = shared;
    // 安全桌面出现时改由共享内存供帧，平时完全透传；包在最外层，编码器/静态帧/断流重建都只认识 Capture。
    // 诊断开关 --stall-after-secs 必须走串行路径：流水线里取帧在另一条线程，captured_frames 会照常涨，停滞通告永不触发。
    // 注入器起步时还没有帧，先用编码器配置里的尺寸兜底（首帧之前也可能有输入）。
    video_dims.set(enc_cfg.width, enc_cfg.height);
    let threaded = pipeline && stall_after_secs == 0;
    let capture_fps = Arc::new(AtomicU8::new(fps.max(1)));
    let mut pump = FramePump::new(
        cap,
        threaded,
        Arc::clone(&stats),
        Arc::clone(&capture_fps),
        Arc::clone(&secure),
    );
    info!(
        event = "pipeline",
        mode = if pump.threaded {
            "on"
        } else if threaded && pump.gpu {
            "off(shared-gpu-context)"
        } else if pipeline {
            "off(stall-diagnostic)"
        } else {
            "off"
        },
        queue = 1,
        "采集与编码的流水线模式（on 时满队列丢最旧，延迟优先）"
    );
    // 采集线程只有一个帧间隔的预算，先把自己提上去再干活（失败不影响功能，只是更容易被抢）。
    if hrafnspan_capture::boost_current_thread() {
        info!(event = "capture_thread_priority", priority = "highest");
    } else {
        debug!(
            event = "capture_thread_priority_failed",
            "采集线程优先级没提上去，高负载下可能掉帧"
        );
    }
    let mut spec = spec;
    let mut geometry_spec = spec;
    let mut geometry_at = Instant::now();
    let mut refresh_limit = spec.refresh_limit();
    let mut refresh_at = Instant::now();
    let mut screen_rect = spec.frame_geometry();
    // 采集线程起步时刻：诊断用的 --stall-after-secs 按它计时。
    let thread_started = Instant::now();
    // 已经下发给编码器的码率，避免每帧都重复设置同一个值。
    let mut applied_kbps: u32 = enc_cfg.bitrate_kbps;
    let mut last_bitrate_request: u32 = enc_cfg.bitrate_kbps;
    let mut last_settings = None;
    // 码率下发失败后的退避：raw/合成源这类编码器不支持改码率，逐帧重试会把日志打爆。
    let mut bitrate_retry_at: Option<Instant> = None;
    let mut bitrate_failures: u32 = 0;
    // 未压缩流上一次真正发帧的时刻：raw 没有码率控制点，只能靠"两帧之间至少隔多久"
    // 把平均速率压到目标值以下。
    let mut last_raw_send: Option<Instant> = None;
    let mut frame_interval = Duration::from_micros(1_000_000 / fps.max(1) as u64);
    let mut applied_fps = fps.max(1);
    let mut last_fps_target = applied_fps;
    let mut frame_id: u32 = 0;
    let mut next_deadline = Instant::now();
    let mut availability = AvailabilityTracker::new();
    // 上一帧的完整像素：静止补刷新与整帧比较都要用它；只保留一帧，换新帧时旧帧归还后端复用。
    // 用 move 而不是每帧拷贝：1080p 一帧 8 MB，每帧复制一次就是 480 MB/s 的无谓内存流量。
    let mut prev_frame: Option<FrameData> = None;
    // 自适应降分辨率：编码耗时长期超过帧预算就按 2 的幂降边长；关掉时退化倍数恒为 1。
    // 下限 480 行：再降就是一张糊图，宁可掉帧。
    const AUTO_SCALE_MIN_HEIGHT: u32 = 480;
    const AUTO_SCALE_MAX: u32 = 2;
    let mut autoscale = if auto_scale {
        Some(hrafnspan_common::AutoScale::new(
            AUTO_SCALE_MIN_HEIGHT,
            AUTO_SCALE_MAX,
        ))
    } else {
        None
    };
    // 采集画面的原始尺寸。编码尺寸可能比它小（降档），所以分辨率变化必须跟它比，
    // 不能跟 enc_cfg 比——否则降档后每一帧都会被当成「分辨率变了」而重建编码器。
    let (mut capture_w, mut capture_h) = pump.size();
    // 降采样缓冲：跨帧复用，避免降档时每帧重新分配几 MB。
    let mut scaled_frame: Option<FrameData> = None;
    let mut last_video = Instant::now();
    let mut last_busy = last_video;
    let mut recovery_keyframe_pending = false;
    let mut idle_reported = false;
    // 连续采集失败次数：复制会话失效后采集器对象本身已不可用，只重试同一个对象永远等不回来，必须整体重建。
    // 按「任何错误」计数而不是只认 AccessLost：改分辨率/切显示模式常常先返回 E_ACCESSDENIED 或空帧。
    let mut capture_fail_streak: u32 = 0;
    // 连续编码失败次数：单个后端可能"建起来了但每帧都失败"（例如驱动的资源映射坏了）。
    // 这种情况上层只看 stats 是发现不了的——控制端就是一直黑屏。连续失败到阈值就重建并降级。
    let mut enc_fail_streak: u32 = 0;
    // 推流期间别让显示器睡着：显示器一休眠，桌面复制就永久失效，
    // 而"用户正在远程看画面"恰好是最不该休眠的时候。结束时在下面恢复。
    hrafnspan_capture::power::keep_awake(true);

    loop {
        if tx.is_closed() {
            break;
        }
        // 安全桌面期间禁止任何显示拓扑写操作：拓扑由系统控制，改分辨率/切显示器只会让画面黑掉且远端无法自救。
        // 做法是「请求直接作废」而不是排队等退出。
        {
            let mut sd = match secure.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            sd.maintain();
            if sd.size().is_some() {
                let had_output = output_request.swap(u32::MAX, Ordering::Relaxed) != u32::MAX;
                let had_mode = mode_request.swap(0, Ordering::Relaxed) != 0;
                if had_output || had_mode {
                    send_notice(
                        &ctrl,
                        Notice::new(
                            NoticeLevel::Info,
                            NoticeCode::Generic,
                            "安全桌面期间不能切换显示器或分辨率，请求已忽略",
                        ),
                    );
                }
            }
        }
        // 帧率变化：只改节奏，不重建采集器/编码器。
        // 重排 next_deadline 是必须的：从 15 fps 提到 60 fps 时，旧的下一个截止时间还在
        // 几十毫秒之后（按 15 fps 算的），不重置就会先慢一整拍才开始跑快。
        let requested_fps = target_fps.load(Ordering::Relaxed).max(1);
        let want_fps = requested_fps.min(refresh_limit);
        if want_fps != last_fps_target && pump.size() == (capture_w, capture_h) {
            last_fps_target = want_fps;
            let mut next_cfg = enc_cfg;
            next_cfg.fps = want_fps;
            next_cfg.bitrate_kbps = if applied_kbps > 0 {
                applied_kbps
            } else {
                target_kbps.load(Ordering::Relaxed)
            };
            match open_encoder(codec, next_cfg, encoder_backend, encoder_adapter) {
                Ok(next_encoder) => {
                    if pump.gpu {
                        pump.rebind_gpu(&spec, static_skip, next_encoder.capture_device());
                        prev_frame = None;
                    }
                    enc = next_encoder;
                    enc_cfg = next_cfg;
                    applied_fps = want_fps;
                    capture_fps.store(want_fps, Ordering::Relaxed);
                    frame_interval = Duration::from_micros(1_000_000 / u64::from(want_fps));
                    next_deadline = Instant::now();
                    kf_request.store(true, Ordering::Relaxed);
                    info!(
                        event = "fps",
                        fps = want_fps,
                        requested_fps,
                        "采集与编码帧率已同步调整"
                    );
                }
                Err(e) => {
                    warn!(error = %e, requested = want_fps, actual = applied_fps, "编码器无法应用所选帧率")
                }
            }
        }

        // 诊断用停滞：到点之后一帧都不取，等价于「显示器关掉了」。
        // 只睡一个帧间隔再 continue——不能忙等，否则 CPU 顶满会掩盖真正的问题。
        if stall_after_secs > 0 && thread_started.elapsed().as_secs() >= stall_after_secs {
            std::thread::sleep(frame_interval);
            continue;
        }

        // ---- 显示模式切换：三段式握手（释放 -> 改 -> 重开）----
        // 复制会话活着时改模式会让 DXGI 进入 ACCESS_LOST 重建风暴；这里只负责握手，真正改模式的是读取任务。
        match mode_stage.load(Ordering::Acquire) {
            MODE_REQUESTED => {
                // 第一步：把真实采集器换成一个不产出帧的占位，等于释放复制会话。
                if !pump.release_capture(false) {
                    mode_stage.store(MODE_FAILED, Ordering::Release);
                    continue;
                }
                prev_frame = None;
                // 释放要真落到底层：Drop 之后给驱动约 200 ms 回收时间，否则紧接着改模式仍可能拿到 ACCESS_LOST。
                std::thread::sleep(Duration::from_millis(200));
                if mode_stage
                    .compare_exchange(
                        MODE_REQUESTED,
                        MODE_RELEASED,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_err()
                {
                    mode_stage.store(MODE_FAILED, Ordering::Release);
                }
                info!("已释放采集器，等待显示模式切换完成");
                continue;
            }
            MODE_RELEASED => {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            MODE_DONE => {
                // 第三步：模式已生效，按新尺寸重开。
                let packed = mode_request.swap(0, Ordering::Relaxed);
                let want_w = (packed >> 32) as u32;
                let want_h = (packed & 0xFFFF_FFFF) as u32;
                let output = output_request.swap(u32::MAX, Ordering::Relaxed);
                let next = match spec {
                    CaptureSpec::Dxgi { .. } if output != u32::MAX => CaptureSpec::Dxgi {
                        output: output as usize,
                    },
                    _ => spec.with_size(want_w, want_h),
                };
                // The VDD path has already captured a frame at the requested size.
                // Keep the settling delay for physical displays, whose mode setter only checks DEVMODE.
                let virtual_output_ready = matches!(next, CaptureSpec::Dxgi { output }
                    if hrafnspan_capture::display::device_name(output)
                        .is_ok_and(|name| hrafnspan_vdd::is_mtt_display(&name)));
                if !virtual_output_ready {
                    std::thread::sleep(Duration::from_millis(600));
                }
                // 重开最多试三次：切完模式的前一两秒驱动常常还在重排，第一次 E_ACCESSDENIED
                // 不代表永久失败；而无限重试会让会话永远黑屏。
                let mut reopened = None;
                let mut last_error = String::new();
                for attempt in 0..3 {
                    match open_capture_for_stream(
                        &next,
                        static_skip,
                        gpu_capture.then(|| enc.capture_device()).flatten(),
                    ) {
                        Ok(new_cap) if (want_w, want_h) == new_cap.size() => {
                            reopened = Some(new_cap);
                            break;
                        }
                        Ok(new_cap) => {
                            let (w, h) = new_cap.size();
                            last_error = format!("采集输出为 {w}x{h}，目标为 {want_w}x{want_h}");
                            warn!(error = %last_error, attempt, "等待目标屏幕模式");
                            std::thread::sleep(Duration::from_millis(700));
                        }
                        Err(e) => {
                            last_error = e.to_string();
                            warn!(error = %e, attempt, "显示模式切换后重建采集器失败，稍后重试");
                            std::thread::sleep(Duration::from_millis(700));
                        }
                    }
                }
                match reopened {
                    Some(new_cap) => {
                        let (nw, nh) = new_cap.size();
                        pump.set_capture(new_cap);
                        prev_frame = None;
                        kf_request.store(true, Ordering::Relaxed);
                        spec = next;
                        refresh_limit = spec.refresh_limit();
                        refresh_at = Instant::now();
                        *active_spec.lock().unwrap_or_else(|e| e.into_inner()) = spec;
                        autoscale = None;
                        info!(
                            event = "display_mode",
                            width = nw,
                            height = nh,
                            "显示模式切换完成，采集器已按新尺寸重建"
                        );
                    }
                    None => {
                        // 三次都打不开：把显示模式退回原样，保证会话至少还能继续。
                        // 只回退模式不做别的——用户看到的"改分辨率失败"必须能自己恢复。
                        warn!(
                            error = %last_error,
                            "显示模式切换后采集器无法重建，回退到原显示模式"
                        );
                        if let Ok(mut g) = mode_restore.lock() {
                            if let Some(restore) = g.as_mut() {
                                let _ = restore.restore();
                            }
                        }
                        std::thread::sleep(Duration::from_millis(800));
                        match open_capture_for_stream(
                            &spec,
                            static_skip,
                            gpu_capture.then(|| enc.capture_device()).flatten(),
                        ) {
                            Ok(old) => {
                                pump.set_capture(old);
                                info!(
                                    event = "display_mode_rollback",
                                    "已回退显示模式，采集器按原尺寸恢复"
                                );
                            }
                            Err(e) => {
                                warn!(error = %e, "回退显示模式后仍无法重建采集器");
                            }
                        }
                    }
                }
                mode_stage.store(MODE_IDLE, Ordering::Release);
            }
            MODE_FAILED => {
                // 模式没改成（或超时取消）：按旧尺寸把采集器接回来。
                mode_request.store(0, Ordering::Relaxed);
                if let Ok(old) = open_capture_for_stream(
                    &spec,
                    static_skip,
                    (gpu_capture && current_scale(&autoscale) == 1)
                        .then(|| enc.capture_device())
                        .flatten(),
                ) {
                    pump.set_capture(old);
                }
                mode_stage.store(MODE_IDLE, Ordering::Release);
                info!("显示模式切换未生效，采集器已按旧尺寸恢复");
            }
            _ => {}
        }

        // 切换显示器：重建采集器是唯一办法（DXGI 复制会话绑定在一个输出上）；
        // 放在取帧之前而不是消息处理处，是因为这里才持有采集器句柄（pump）。
        if spec.can_switch_output() {
            let want = output_request.swap(u32::MAX, Ordering::Relaxed);
            if want != u32::MAX {
                // 保留同类后端：模拟多屏要把基线尺寸带过去，否则一切换就跳回原尺寸。
                let next = match spec {
                    CaptureSpec::SyntheticMulti { width, height, .. } => {
                        CaptureSpec::SyntheticMulti {
                            width,
                            height,
                            output: want as usize,
                        }
                    }
                    _ => CaptureSpec::Dxgi {
                        output: want as usize,
                    },
                };
                // 刚切过显示器时 DXGI 常短暂拿不到新输出；切回主屏第一次 DuplicateOutput 会失败、下一次成功，所以重试一次。
                let mut attempt = 0u32;
                let opened = loop {
                    match open_capture_for_stream(
                        &next,
                        static_skip,
                        gpu_capture.then(|| enc.capture_device()).flatten(),
                    ) {
                        Ok(new_cap) => break Some(new_cap),
                        Err(e) if attempt == 0 => {
                            attempt = 1;
                            warn!(
                                error = %e,
                                output = want,
                                "切换显示器首次失败，250 ms 后重试"
                            );
                            std::thread::sleep(std::time::Duration::from_millis(250));
                        }
                        Err(e) => {
                            warn!(error = %e, output = want, "切换显示器失败，继续采集当前显示器");
                            break None;
                        }
                    }
                };
                if let Some(new_cap) = opened {
                    let (nw, nh) = new_cap.size();
                    pump.set_capture(new_cap);
                    prev_frame = None;
                    kf_request.store(true, Ordering::Relaxed);
                    spec = next;
                    *active_spec.lock().unwrap_or_else(|e| e.into_inner()) = spec;
                    autoscale = None;
                    info!(
                        event = "output_switch",
                        output = want,
                        width = nw,
                        height = nh,
                        "已切换采集显示器"
                    );
                }
            }
        }

        // External resolution/DPI/topology changes can occur without a command.
        // Enumerate geometry at most four times a second; publish video + desktop
        // bounds together, before forwarding frames using the new mapping.
        if spec != geometry_spec || geometry_at.elapsed() >= Duration::from_millis(250) {
            if spec != geometry_spec || refresh_at.elapsed() >= Duration::from_secs(1) {
                refresh_limit = spec.refresh_limit();
                refresh_at = Instant::now();
            }
            screen_rect = spec.frame_geometry();
            geometry_at = Instant::now();
            geometry_spec = spec;
        }
        publish_input_geometry(&input_geometry, &video_dims, screen_rect);

        // 安全桌面接管/退出时发一条通告：控制端状态条据此显示「登录界面 / UAC」。
        // 放在取帧之前：尺寸变化要在这一帧就生效，否则编码器会按旧尺寸建好又立刻重建。
        {
            let mut sd = match secure.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            sd.maintain();
            if let Some(t) = sd.take_transition() {
                if matches!(
                    t,
                    secure_stream::Transition::Entered { .. } | secure_stream::Transition::Left
                ) {
                    if let Some(previous) = prev_frame.take() {
                        pump.recycle(previous);
                    }
                    kf_request.store(true, Ordering::Relaxed);
                }
                // 用 Generic 而不是 CaptureUnavailable：后者会让控制端进入「没画面」等待态，
                // 而安全桌面这里帧是连续出的，Generic 才只显示一条横幅、不遮挡画面。
                send_notice(
                    &ctrl,
                    Notice::new(NoticeLevel::Info, NoticeCode::Generic, t.notice_text()),
                );
            }
        }
        let frame: Option<FrameData> = match pump.next(16) {
            Ok(f) => {
                capture_fail_streak = 0;
                if let Some(notice) = availability.on_ok() {
                    send_notice(&ctrl, notice);
                }
                f
            }
            Err(e) => {
                let (notice, wait) = availability.on_err(&e);
                if let Some(notice) = notice {
                    idle_reported = false;
                    warn!(error = %e, "采集不可用，进入等待恢复状态");
                    send_notice(&ctrl, notice);
                }
                // 复制会话失效（锁屏、切用户、显示器休眠、改分辨率、全屏独占切换）后，
                // 采集器内部的重建已经用尽，必须由这里换一个新对象。
                // 用连续计数而不是每次失败都重建：短暂失效时内部自愈就够了。
                capture_fail_streak = capture_fail_streak.saturating_add(1);
                if capture_fail_streak >= 3 {
                    // 屏黑着时 DXGI 会一直返回 ACCESS_LOST，重建多少次都没用，而远端没法替这台机器按键，
                    // 所以被控端自己发广播点亮；只对真实桌面采集做，且用不节流的版本（否则失败重建路径会被 5 秒节流挡掉）。
                    if matches!(spec, CaptureSpec::Dxgi { .. })
                        && hrafnspan_capture::power::wake_display_force()
                    {
                        info!(
                            event = "display_wake",
                            error = %e,
                            "采集持续失败，已请求点亮显示器后重建"
                        );
                    }
                    if pump.gpu {
                        gpu_capture = false;
                    }
                    match open_capture_for_stream(
                        &spec,
                        static_skip,
                        (gpu_capture && current_scale(&autoscale) == 1)
                            .then(|| enc.capture_device())
                            .flatten(),
                    ) {
                        Ok(new_cap) => {
                            let (w, h) = new_cap.size();
                            let backend = new_cap.backend();
                            pump.set_capture(new_cap);
                            capture_fail_streak = 0;
                            // 采样基准跟着旧采集器一起作废：尺寸变了就比不出「静止」，
                            // 不做这一步会让静态跳过在改分辨率后误判一次。
                            prev_frame = None;
                            kf_request.store(true, Ordering::Relaxed);
                            info!(
                                event = "capture_rebuild",
                                backend,
                                width = w,
                                height = h,
                                error = %e,
                                "采集器已整体重建（连续失败 3 次）"
                            );
                        }
                        Err(err) => {
                            // 显示器可能真的没了（休眠/拔线/模式切换中），下一轮继续试。
                            // 计数清零让下一次重试要再等 3 次失败，避免每轮都猛敲 DXGI。
                            capture_fail_streak = 0;
                            warn!(error = %err, "重建采集器失败，稍后重试");
                        }
                    }
                }
                std::thread::sleep(wait);
                continue;
            }
        };
        let now = Instant::now();
        let report_video_idle = report_video_idle.load(Ordering::Relaxed);
        let idle_refresh_interval = match (report_video_idle, datagram_video) {
            (false, _) => Some(Duration::from_secs(1)),
            (true, true) => Some(Duration::from_secs(6)),
            (true, false) => None,
        };
        let idle_refresh_due =
            idle_refresh_interval.is_some_and(|period| now.duration_since(last_video) >= period);
        let frame = match (frame, prev_frame.as_ref()) {
            (Some(frame), _) => frame,
            (None, Some(previous))
                if static_skip
                    && (kf_request.load(Ordering::Relaxed)
                        || peer_keyframe_request.load(Ordering::Relaxed)
                        || recovery_keyframe_pending
                        || idle_refresh_due
                        || (report_video_idle
                            && !idle_reported
                            && now.duration_since(last_video) >= Duration::from_millis(300))) =>
            {
                FrameData::unchanged(previous.width, previous.height)
            }
            _ => continue,
        };
        if let Some(texture) = frame.texture.as_ref() {
            if unsafe { texture.GetDevice() }.ok() != enc.capture_device() || !pump.gpu {
                pump.recycle(frame);
                continue;
            }
        }
        let mut activity = if static_skip {
            frame_activity(prev_frame.as_ref(), &frame)
        } else {
            FrameActivity::Active
        };
        let last_input_us = stats.last_input_us.load(Ordering::Relaxed);
        if activity == FrameActivity::Small
            && last_input_us != 0
            && stats.clock.micros().saturating_sub(last_input_us) < 350_000
        {
            activity = FrameActivity::Active;
        }
        if activity == FrameActivity::Active {
            last_busy = now;
        }
        if report_video_idle {
            let idle = activity == FrameActivity::Still
                && now.duration_since(last_video) >= Duration::from_millis(300);
            if idle != idle_reported && (idle || activity != FrameActivity::Still) {
                let code = if idle {
                    NoticeCode::VideoIdle
                } else {
                    NoticeCode::VideoActive
                };
                if ctrl
                    .try_send(Message::Notice(Notice::new(NoticeLevel::Info, code, "")))
                    .is_ok()
                {
                    idle_reported = idle;
                }
            }
        }

        // 采集耗时由采集线程量好放在 last_capture_us 里（两种模式下都是"每编码帧"的口径）。
        let cap_us = stats.last_capture_us();

        // 采集尺寸变了只能重建编码器：H.264 的分辨率写在 SPS 里，改尺寸等于换一路码流；
        // 占位帧不参与尺寸判断，真换分辨率时第一帧一定带脏矩形、走完整帧。
        if !frame.is_unchanged() && (frame.width != capture_w || frame.height != capture_h) {
            let source_w = frame.width.max(1);
            let source_h = frame.height.max(1);
            // 换屏不重置降档状态：编码能力不会因为换了个分辨率就变好，
            // 重新从原生尺寸试起只会再抖一次（重建 = 黑屏 + 关键帧）。
            let (tw, th) = scaled_dims(source_w, source_h, current_scale(&autoscale));
            let new_cfg = EncoderConfig {
                width: tw,
                height: th,
                fps: requested_fps.min(refresh_limit),
                ..enc_cfg
            };
            match open_encoder(codec, new_cfg, encoder_backend, encoder_adapter) {
                Ok(new_enc) => {
                    let device = (gpu_capture && current_scale(&autoscale) == 1)
                        .then(|| new_enc.capture_device())
                        .flatten();
                    // A display switch can leave the old D3D11 device unable to
                    // duplicate the new output. Retry with the new device even
                    // if the first frames came from the compatible capturer.
                    let rebind = pump.gpu || device.is_some();
                    if rebind {
                        pump.rebind_gpu(&spec, static_skip, device);
                        prev_frame = None;
                    }
                    enc = new_enc;
                    enc_cfg = new_cfg;
                    applied_fps = new_cfg.fps;
                    last_fps_target = applied_fps;
                    capture_fps.store(applied_fps, Ordering::Relaxed);
                    frame_interval = Duration::from_micros(1_000_000 / u64::from(applied_fps));
                    next_deadline = Instant::now();
                    capture_w = source_w;
                    capture_h = source_h;
                    kf_request.store(true, Ordering::Relaxed);
                    // 尺寸变了：注入坐标的换算比例要跟着变，否则降档后点哪儿都偏。
                    video_dims.set(new_cfg.width, new_cfg.height);
                    screen_rect = spec.frame_geometry();
                    publish_input_geometry(&input_geometry, &video_dims, screen_rect);
                    // 新编码器还没设过码率：清零让它下一帧重新下发。
                    applied_kbps = 0;
                    bitrate_failures = 0;
                    bitrate_retry_at = None;
                    info!(
                        event = "resolution_change",
                        width = new_cfg.width,
                        height = new_cfg.height,
                        capture_width = capture_w,
                        capture_height = capture_h,
                        scale = current_scale(&autoscale),
                        backend = enc.name(),
                        "采集分辨率变化，已重建编码器"
                    );
                    if rebind && frame.is_gpu() {
                        continue;
                    }
                }
                Err(e) => {
                    warn!(error = %e, "重建编码器失败，跳过该帧");
                    stats.encode_errors.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
        }

        // 码率变化在这里落地：协议只传目标值，真正调用编码器在采集线程里做，
        // 因为 ICodecAPI 有线程亲和性，必须和 encode 在同一线程串行。
        let requested_kbps = target_kbps.load(Ordering::Relaxed);
        // Inter prediction reuses unchanged blocks. Only gently reduce small-update
        // budgets; active interaction and refresh frames retain the requested budget.
        let quiet = activity == FrameActivity::Small
            && now.duration_since(last_busy) >= Duration::from_millis(750)
            && !enc.has_content_adaptive_bitrate()
            && codec != CodecId::RawBgra;
        let want_kbps = if quiet {
            small_update_bitrate(requested_kbps, capture_w, capture_h, applied_fps)
        } else {
            requested_kbps
        };
        if want_kbps != last_bitrate_request {
            last_bitrate_request = want_kbps;
            bitrate_failures = 0;
            bitrate_retry_at = None;
        }
        if matches!(codec, CodecId::RawBgra) && want_kbps != 0 && want_kbps != applied_kbps {
            // raw 没有码率控制点，调编码器只会得到 applied=false 然后一路刷日志。
            // 直接认下这个目标值，由下面的丢帧逻辑兑现。
            applied_kbps = want_kbps;
            info!(
                event = "bitrate",
                kbps = want_kbps,
                applied = true,
                mode = "frame-drop",
                "未压缩模式没有码率控制点，改按丢帧兑现码率上限"
            );
        }
        if want_kbps != 0 && want_kbps != applied_kbps {
            let now = Instant::now();
            let due = bitrate_failures < 3 && bitrate_retry_at.is_none_or(|at| now >= at);
            if due {
                let applied = enc.set_bitrate(want_kbps);
                if applied {
                    applied_kbps = want_kbps;
                    bitrate_failures = 0;
                    bitrate_retry_at = None;
                    info!(
                        event = "bitrate",
                        kbps = want_kbps,
                        applied = true,
                        "已按要求调整码率"
                    );
                } else {
                    bitrate_failures = bitrate_failures.saturating_add(1);
                    // 前三次按 2 秒退避重试（给编码器初始化留时间），之后认命：
                    // 这个后端就是没有码率控制，继续抄下去只会白费一条消息。
                    if bitrate_failures < 3 {
                        bitrate_retry_at = Some(now + Duration::from_secs(2));
                    }
                    warn!(
                        event = "bitrate",
                        kbps = want_kbps,
                        applied = false,
                        failures = bitrate_failures,
                        "编码器不接受码率调整"
                    );
                }
            }
        }

        if report_settings {
            let report = hrafnspan_proto::StreamSettings {
                requested_kbps: if requested_kbps == 0 {
                    enc_cfg.bitrate_kbps
                } else {
                    requested_kbps
                },
                applied_kbps,
                requested_fps,
                applied_fps,
                width: enc_cfg.width,
                height: enc_cfg.height,
            };
            if last_settings != Some(report)
                && ctrl.try_send(Message::StreamSettings(report)).is_ok()
            {
                last_settings = Some(report);
            }
        }

        let requested_by_peer = peer_keyframe_request.swap(false, Ordering::Relaxed);
        let requested_key = kf_request.swap(false, Ordering::Relaxed) || requested_by_peer;
        recovery_keyframe_pending |= requested_by_peer && codec != CodecId::RawBgra;
        let force_key = requested_key
            || (activity == FrameActivity::Still
                && (idle_refresh_due || recovery_keyframe_pending));
        if requested_key {
            info!(event = "keyframe", frame_id, "按控制端请求生成关键帧");
        }

        // Small moving regions still need smooth updates. Their lower bitrate
        // is handled above. Only discard frames with no visual change.
        let skip_frame = activity == FrameActivity::Still;
        if skip_frame && !force_key {
            stats.static_skipped.fetch_add(1, Ordering::Relaxed);
            // 这一帧不要了，把缓冲还给后端（开了静止跳过时它本来就是空的）。
            pump.recycle(frame);
            // 仍然按帧间隔退让，否则会把一个核跑满。
            pace_capture(&pump, &mut next_deadline, frame_interval);
            continue;
        }

        // 未压缩 BGRA 没有码率控制点：1080p 一帧 8.3 MB（+8 字节帧头），2 Mbps 折下来每 33 秒才允许一帧；
        // 只能按目标速率折算最小发送间隔，不够就主动丢帧——这是 raw 模式兑现码率的唯一办法。
        if matches!(codec, CodecId::RawBgra) && applied_kbps > 0 {
            let scale = current_scale(&autoscale).max(1);
            let (rw, rh) = ((frame.width / scale).max(1), (frame.height / scale).max(1));
            let frame_bytes = rw as u64 * rh as u64 * 4 + 8;
            let per_sec = (applied_kbps as u64 * 1000 / 8).max(1);
            let min_interval = Duration::from_secs_f64(frame_bytes as f64 / per_sec as f64);
            if let Some(last) = last_raw_send {
                if last.elapsed() < min_interval {
                    if requested_key {
                        kf_request.store(true, Ordering::Relaxed);
                    }
                    stats.rate_limited.fetch_add(1, Ordering::Relaxed);
                    pump.recycle(frame);
                    pace_capture(&pump, &mut next_deadline, frame_interval);
                    continue;
                }
            }
            last_raw_send = Some(Instant::now());
        }

        // 桌面没变时 DXGI 连像素都不给（空 bgra 的占位帧）：用上一帧的像素补刷新。
        // 内容本来就一样，这一帧的作用只是「让控制端知道画面还在、没坏」。
        let encode_source: Option<&FrameData> = if !frame.has_pixels() {
            prev_frame.as_ref()
        } else {
            Some(&frame)
        };
        let Some(encode_source) = encode_source else {
            // 刚连上就静止、还没有任何完整帧：这一拍跳过，等下一帧。
            debug!(
                event = "unchanged_without_prev",
                "桌面没变但还没有上一帧像素，跳过补刷新"
            );
            pump.recycle(frame);
            pace_capture(&pump, &mut next_deadline, frame_interval);
            continue;
        };
        // 降档时先把像素按盒式平均缩小再编码：1080p → 540p 能让编码耗时降到约 1/4，
        // 而盒式平均本身只要 1~2 ms（比省下来的编码时间少一个数量级）。
        let scale_now = current_scale(&autoscale);
        // 升回原生分辨率时必须显式清掉上一档留下的缓冲：否则 scaled_frame 里还是
        // 旧的 1920x1080 像素，而编码器已按 3840x2160 重建，之后每一帧都会因
        // 「帧尺寸与编码器不一致」被丢弃——画面永久冻结，不是掉帧。
        if scale_now > 1 {
            if !hrafnspan_capture::downscale::box_downscale_into(
                encode_source,
                scale_now,
                &mut scaled_frame,
            ) {
                // 缩小失败（画面比倍数还小之类的极端情况）：退回原生尺寸，不留灰边。
                scaled_frame = None;
            }
        } else {
            scaled_frame = None;
        }
        let encode_source: &FrameData = scaled_frame.as_ref().unwrap_or(encode_source);
        let (out_w, out_h) = (encode_source.width as u16, encode_source.height as u16);

        let t_enc = Instant::now();
        let encoded = match enc.encode(encode_source, force_key) {
            Ok(e) => {
                enc_fail_streak = 0;
                e
            }
            Err(e) => {
                stats.encode_errors.fetch_add(1, Ordering::Relaxed);
                if encode_source.is_gpu() {
                    warn!(error = %e, "GPU 纹理编码失败，本次会话回退到 CPU 采集");
                    gpu_capture = false;
                    pump.rebind_gpu(&spec, static_skip, None);
                    prev_frame = None;
                    kf_request.store(true, Ordering::Relaxed);
                    continue;
                }
                enc_fail_streak = enc_fail_streak.saturating_add(1);
                // 3 秒（30 帧）都编不出来就不是偶发问题了：重建一个软件编码器顶上。
                // 不这么做的话，会话表面上还连着，但控制端永远是一张静止的旧画面。
                if enc_fail_streak >= 30 {
                    enc_fail_streak = 0;
                    warn!(
                        event = "encoder_rebuild",
                        error = %e,
                        backend = enc.name(),
                        "连续 30 帧编码失败，重建编码器（降级软件编码）"
                    );
                    match open_encoder(codec, enc_cfg, EncoderSelection::Software, encoder_adapter)
                    {
                        Ok(new_enc) => {
                            enc = new_enc;
                            // 新编码器没设过码率：清零让下一帧重新下发。
                            applied_kbps = 0;
                            bitrate_failures = 0;
                            bitrate_retry_at = None;
                            // 对端此刻的画面是坏的，主动来一个关键帧让它立刻恢复。
                            kf_request.store(true, Ordering::Relaxed);
                            info!(
                                event = "encoder_downgraded",
                                backend = enc.name(),
                                "已切到软件编码并请求关键帧"
                            );
                        }
                        Err(re) => {
                            warn!(error = %re, "重建编码器也失败，继续丢帧");
                        }
                    }
                } else {
                    warn!(error = %e, "编码失败，丢弃该帧");
                }
                continue;
            }
        };
        // 诊断：把编码耗时人为拉长（sleep 在计时区间内，才会真的被统计到）。
        if fake_encode_us > 0 {
            std::thread::sleep(Duration::from_micros(fake_encode_us));
        }
        let enc_us = t_enc.elapsed().as_micros() as u64;
        // 阶段耗时：上传+转换 / 等码流。只有拆分了这两段的后端才报。
        if let Some((convert_us, wait_us)) = enc.take_stage_timings() {
            stats.push_stage_timings(convert_us, wait_us);
        }

        // 编码耗时长期超过帧预算 → 降一档分辨率，把帧率保下来。
        // 重建放在这一帧发出去之后：当前这一帧仍按旧尺寸编码完成，避免半途丢帧。
        if let Some(auto) = autoscale.as_mut() {
            let old_scale = auto.scale();
            let budget_us = frame_interval.as_micros() as f64;
            if let Some(new_scale) = auto.observe(enc_us, budget_us, capture_h) {
                let (tw, th) = scaled_dims(capture_w, capture_h, new_scale);
                let new_cfg = EncoderConfig {
                    width: tw,
                    height: th,
                    ..enc_cfg
                };
                match open_encoder(codec, new_cfg, encoder_backend, encoder_adapter) {
                    Ok(new_enc) => {
                        if pump.gpu || gpu_capture && new_scale == 1 {
                            let device = (gpu_capture && new_scale == 1)
                                .then(|| new_enc.capture_device())
                                .flatten();
                            pump.rebind_gpu(&spec, static_skip, device);
                            prev_frame = None;
                        }
                        enc = new_enc;
                        enc_cfg = new_cfg;
                        // 降档也改了画面尺寸：注入换算比例必须同步，否则越降越偏。
                        video_dims.set(new_cfg.width, new_cfg.height);
                        screen_rect = spec.frame_geometry();
                        publish_input_geometry(&input_geometry, &video_dims, screen_rect);
                        // 新编码器没设过码率：清零让下一帧重新下发。
                        applied_kbps = 0;
                        bitrate_failures = 0;
                        bitrate_retry_at = None;
                        // 尺寸变了，控制端必须拿到关键帧才能重建解码器。
                        kf_request.store(true, Ordering::Relaxed);
                        info!(
                            event = "auto_scale",
                            scale = new_scale,
                            width = tw,
                            height = th,
                            capture_width = capture_w,
                            capture_height = capture_h,
                            ema_us = auto.ema_us(),
                            budget_us = budget_us as u64,
                            "编码跟不上帧率，已自动调整分辨率（帧率优先）"
                        );
                    }
                    Err(e) => {
                        // 建不起来就把档位退回去，否则下一帧会用新倍数缩放、却喂给旧编码器，
                        // 每帧都会因尺寸不符失败——比不降档更糟。
                        auto.force_scale(old_scale);
                        warn!(
                            event = "auto_scale_rebuild_failed",
                            error = %e,
                            scale = new_scale,
                            "自适应降分辨率时重建编码器失败，保持原尺寸"
                        );
                    }
                }
            }
        }

        stats.capture_us_sum.fetch_add(cap_us, Ordering::Relaxed);
        stats.encode_us_sum.fetch_add(enc_us, Ordering::Relaxed);
        stats.push_timings(cap_us, enc_us);
        stats.encoded_frames.fetch_add(1, Ordering::Relaxed);

        // 把这一帧留作「上一帧」：下一帧做整帧比较、桌面静止时补刷新都要用它。
        // 只有完整帧才换；占位帧没有像素，换了反而会把补刷新的素材弄丢。
        // 旧帧归还给后端复用，省掉下一帧 8 MB 的分配。
        if frame.has_pixels() && (!frame.is_gpu() || pump.gpu) {
            if let Some(old) = prev_frame.replace(frame) {
                pump.recycle(old);
            }
        }

        if encoded.data.is_empty() {
            // 双缓冲重叠的预热帧：编码器已经收下这一帧，但码流要等下一次调用才吐出来。
            // 没有输出就不占传输帧号，避免控制端把编码器预热误判为网络缺帧。
            debug!(
                event = "encode_warmup",
                frame_id, "重叠编码预热帧，暂无码流可发"
            );
        } else {
            let out = EncodedOut {
                data: encoded.data,
                keyframe: encoded.keyframe,
                recovery_keyframe: recovery_keyframe_pending && encoded.keyframe,
                frame_id,
                capture_ts_us: stats.clock.micros(),
                width: out_w,
                height: out_h,
                codec,
            };
            frame_id = frame_id.wrapping_add(1);

            if let Err(e) = tx.try_send(out) {
                kf_request.store(true, Ordering::Relaxed);
                stats.dropped.fetch_add(1, Ordering::Relaxed);
                // Closed = 会话结束（发送端已被丢弃）：这时必须退出线程，
                // 否则每连一次就留下一个仍在采集的死线程，而且"别休眠"的请求一直挂着。
                if matches!(e, tokio::sync::mpsc::error::TrySendError::Closed(_)) {
                    break;
                }
            } else {
                if encoded.keyframe {
                    recovery_keyframe_pending = false;
                }
                last_video = Instant::now();
            }
        }

        pace_capture(&pump, &mut next_deadline, frame_interval);
    }
    // 会话结束：撤销"别休眠"的请求，把机器的电源策略还给用户。
    hrafnspan_capture::power::keep_awake(false);
}

fn pace_capture(pump: &FramePump, deadline: &mut Instant, interval: Duration) {
    // The capture worker already supplies the cadence. A second timer here can
    // land just after the producer publishes, adding jitter and replacing frames.
    if pump.threaded {
        return;
    }
    *deadline += interval;
    let now = Instant::now();
    if *deadline > now {
        std::thread::sleep(*deadline - now);
    } else {
        *deadline = now;
    }
}

/// 解析 WxH 形式的分辨率。
fn parse_size(raw: Option<&str>) -> Result<(u32, u32)> {
    let Some(raw) = raw else {
        anyhow::bail!("--resize-after 需要同时给出 --resize-to 640x360");
    };
    let (w, h) = raw
        .split_once(['x', 'X'])
        .with_context(|| format!("--resize-to 格式应为 640x360，收到: {raw}"))?;
    let w: u32 = w.trim().parse().context("--resize-to 宽度不是数字")?;
    let h: u32 = h.trim().parse().context("--resize-to 高度不是数字")?;
    if w == 0 || h == 0 {
        anyhow::bail!("--resize-to 宽高必须大于 0");
    }
    Ok((w, h))
}

/// 采集画面左上角在虚拟桌面里的位置（以及画面尺寸）。
///
/// 诊断模式下的合成光标行为。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorTest {
    Off,
    /// 固定位置（100, 80），用来断言"某一像素被涂白了"。
    Still,
    /// 沿圆周运动，用来断言"位置在持续更新"。
    Move,
    /// 把系统里真实的动画光标（aero_busy.ani）整套发出去，用来验证 CAP_CURSOR_ANIM 全链路（拆帧 + 传输 + 控制端本地循环）。
    Anim,
}

/// 控制管道重新生成连接码所需的上下文：本机公钥 + 当前监听端口的候选地址。
/// 启动时算一次：监听端口与网卡列表在进程生命周期内不变，每次要码时重新枚举既慢又可能与真实端口不一致。
#[cfg(windows)]
struct PipeCodeCtx {
    pubkey: [u8; 32],
    endpoints: Vec<hrafnspan_proto::linkcode::LinkEndpoint>,
    auth: Option<Arc<auth::AuthContext>>,
}

/// 控制管道的一条命令的解析结果（纯数据，不碰 IO）。
enum PipeReply {
    /// 收到就办完、回 "ok" 的（status）。
    Ok,
    /// 断开当前会话：除了回 "ok"，还要唤醒发送主循环。
    Disconnect,
    /// 新生成的连接码，回 "CODE=<码>"。
    Code(String),
    Invitation {
        code: String,
        pair: Option<String>,
    },
    /// 失败，回 "error <原因>"。
    Error(String),
    /// 不认识，回 "unknown <原文>"。
    Unknown(String),
    /// 已投递给发送任务，回 "ok"（sendfile/senddir）。
    Queued,
}

impl PipeReply {
    fn to_line(&self) -> String {
        match self {
            Self::Ok | Self::Disconnect | Self::Queued => "ok\n".to_string(),
            Self::Code(code) => format!("CODE={code}\n"),
            Self::Invitation { code, pair } => format!(
                "CODE={code}\nPAIR_CODE={}\nTTL={}\n",
                pair.as_deref().unwrap_or(""),
                hrafnspan_linkcode::DEFAULT_TTL_SECS
            ),
            Self::Error(err) => format!("error {err}\n"),
            Self::Unknown(cmd) => format!("unknown {cmd}\n"),
        }
    }
}

/// 解析一条控制命令；除 `newcode` 外的命令都不需要上下文。
/// 单独拆出来是为了能单测：管道要 Windows 命名管道，测起来重。
/// 运行期把本机文件推给控制端：面板在同一台机器上，走本机管道比让对端点名更直接。
/// `sendfile <绝对路径>`：推单个文件；绝对路径/存在/普通文件的校验放在这里。
#[cfg(windows)]
fn parse_sendfile(rest: &str) -> PipeReply {
    let path = std::path::PathBuf::from(rest.trim());
    if rest.trim().is_empty() {
        return PipeReply::Error("sendfile 需要绝对路径".to_string());
    }
    if !path.is_absolute() {
        return PipeReply::Error("sendfile 只接受绝对路径".to_string());
    }
    match std::fs::metadata(&path) {
        Ok(m) if m.is_file() => PipeReply::Queued,
        Ok(_) => PipeReply::Error(format!("不是普通文件：{}", path.display())),
        Err(e) => PipeReply::Error(format!("打不开该文件：{e}")),
    }
}

#[cfg(windows)]
fn control_reply(
    cmd: &str,
    code_ctx: Option<&PipeCodeCtx>,
    push: Option<&std::sync::Arc<std::sync::Mutex<Option<tokio::sync::mpsc::Sender<PushBatch>>>>>,
) -> PipeReply {
    // 带参数的命令先按第一个空格切开，参数原样保留（路径里有空格）。
    if let Some(rest) = cmd.strip_prefix("sendfile ") {
        let reply = parse_sendfile(rest);
        if !matches!(reply, PipeReply::Queued) {
            return reply;
        }
        let path = std::path::PathBuf::from(rest.trim());
        let Some(slot) = push else {
            return PipeReply::Error("控制管道未接发送队列".to_string());
        };
        let queued = match slot.lock() {
            Ok(g) => match g.as_ref() {
                Some(tx) => tx
                    .try_send(PushBatch {
                        files: vec![(path.clone(), String::new(), false)],
                        pull: false,
                    })
                    .is_ok(),
                None => false,
            },
            Err(_) => false,
        };
        return if queued {
            info!(event = "file_push_queued", path = %path.display(), "面板要求把本机文件推给控制端");
            PipeReply::Queued
        } else {
            // 会话结束时队列的对端被丢弃，try_send 会失败——那正是"没有活动会话"。
            PipeReply::Error("没有活动会话（或发送队列已满）".to_string())
        };
    }
    match cmd {
        "disconnect" => PipeReply::Disconnect,
        "status" => PipeReply::Ok,
        "newcode" => match code_ctx {
            // 回复用 `CODE=...`：与启动时 stdout 的 LINK_CODE= 同构，
            // 面板的解析代码两头可以共用一条。
            Some(ctx) => match hrafnspan_linkcode::generate_with_endpoints(
                &ctx.pubkey,
                ctx.endpoints.clone(),
                hrafnspan_linkcode::DEFAULT_TTL_SECS,
            ) {
                Ok(g) => {
                    let reply = match &ctx.auth {
                        Some(auth) => match auth.signed_invitation(&g.code, true) {
                            Ok((code, pair)) => PipeReply::Invitation { code, pair },
                            Err(error) => PipeReply::Error(error.to_string()),
                        },
                        None => PipeReply::Code(g.text),
                    };
                    let code = match &reply {
                        PipeReply::Invitation { code, .. } | PipeReply::Code(code) => {
                            Some(code.as_str())
                        }
                        _ => None,
                    };
                    if code.is_some() {
                        info!(
                            event = "link_code",
                            ttl_secs = hrafnspan_linkcode::DEFAULT_TTL_SECS,
                            "按面板请求重新生成连接码"
                        );
                    }
                    reply
                }
                Err(err) => {
                    warn!(event = "link_code_failed", error = %err, "重新生成连接码失败");
                    PipeReply::Error(err.to_string())
                }
            },
            // 面板在中继模式下也会点「重新生成」：这里拿不到 relay 参数，
            // 但用户需要知道"码没了"不等于"不能连"，所以把该填的两样东西写进错误里。
            None => PipeReply::Error(
                "中继模式下不提供连接码（码里只能装直连 IP）：请在中继地址与房间名两栏里手动填写"
                    .to_string(),
            ),
        },
        other => PipeReply::Unknown(other.to_string()),
    }
}

/// 本机控制管道：一行一条命令，支持 `disconnect` / `status` / `newcode`。
/// 用命名管道而不是网络端口：这是「同一台机器上的面板对 agent」的私事；newcode 让面板在码过期后不必重启 agent。
#[cfg(windows)]
async fn control_pipe_loop(
    name: String,
    network: network_settings::RuntimeNetwork,
    kick: std::sync::Arc<tokio::sync::Notify>,
    code_ctx: Option<std::sync::Arc<PipeCodeCtx>>,
    push_slot: Option<
        std::sync::Arc<std::sync::Mutex<Option<tokio::sync::mpsc::Sender<PushBatch>>>>,
    >,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ServerOptions;

    let path = format!(r"\\.\pipe\{name}");
    info!(pipe = %path, "本机控制管道已就绪（面板可要求断开当前连接）");
    loop {
        // 每一轮都新建实例：一个实例只能服务一个客户端，
        // 面板重启后旧实例上的读取会失败，重新建才连得上。
        let server = match ServerOptions::new()
            .first_pipe_instance(false)
            .create(&path)
        {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "创建控制管道失败，1 秒后重试");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        if let Err(e) = server.connect().await {
            debug!(error = %e, "控制管道连接失败");
            continue;
        }
        let mut reader = BufReader::new(server);
        let mut line = String::new();
        match reader.read_line(&mut line).await {
            Ok(0) => continue,
            Ok(_) => {}
            Err(e) => {
                debug!(error = %e, "读取控制管道失败");
                continue;
            }
        }
        let cmd = line.trim();
        debug!(command = cmd, "收到控制命令");
        // 解析与执行分开：解析是纯函数（可单测），执行只做"通知一下"和"写回一行"。
        let reply = if let Some(json) = cmd.strip_prefix("network ") {
            match network.update(json) {
                Ok(()) => {
                    info!(
                        event = "network_settings_applied",
                        "网络配置已更新，现有串流保持连接"
                    );
                    PipeReply::Ok
                }
                Err(error) => PipeReply::Error(error.to_string()),
            }
        } else {
            control_reply(cmd, code_ctx.as_deref(), push_slot.as_ref())
        };
        if matches!(reply, PipeReply::Disconnect) {
            // 必须用 notify_one 而不是 notify_waiters：后者只唤醒此刻正停在 notified() 上的任务、不存许可，
            // 而主循环大部分时间在 select! 里等别的分支，回来时通知已丢；notify_one 会把许可存下来。
            kick.notify_one();
        }
        let text = reply.to_line();
        let mut w = reader.into_inner();
        let _ = w.write_all(text.as_bytes()).await;
        let _ = w.flush().await;
        // 一条连接只处理一条命令：reader 不跨命令复用，下一次是从新实例读的。
    }
}

#[cfg(not(windows))]
async fn control_pipe_loop(
    _name: String,
    _network: network_settings::RuntimeNetwork,
    _kick: std::sync::Arc<tokio::sync::Notify>,
    _code_ctx: Option<std::sync::Arc<PipeCodeCtx>>,
    _push_slot: Option<
        std::sync::Arc<std::sync::Mutex<Option<tokio::sync::mpsc::Sender<PushBatch>>>>,
    >,
) {
}

fn parse_cursor_test(raw: &str) -> Result<CursorTest> {
    match raw {
        "off" | "" => Ok(CursorTest::Off),
        "still" => Ok(CursorTest::Still),
        "move" => Ok(CursorTest::Move),
        "anim" => Ok(CursorTest::Anim),
        other => Err(anyhow::anyhow!(
            "--cursor-test 只能是 off / still / move / anim，收到 {other}"
        )),
    }
}

/// 合成光标：24x24 的白块（热点左上角），白色对 JPEG/H.264 的量化足够鲁棒。
/// 光标形状的内容指纹：句柄换掉但图案一样（每个窗口各自注册指针是常态）时不必重传。
fn cursor_shape_hash(shape: &hrafnspan_proto::CursorShape) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    shape.width.hash(&mut h);
    shape.height.hash(&mut h);
    shape.hotspot_x.hash(&mut h);
    shape.hotspot_y.hash(&mut h);
    shape.bgra.hash(&mut h);
    h.finish()
}

fn synthetic_cursor_shape(id: u32) -> hrafnspan_proto::CursorShape {
    const SIZE: usize = 24;
    let mut bgra = vec![0u8; SIZE * SIZE * 4];
    for px in bgra.as_chunks_mut::<4>().0 {
        px[0] = 255;
        px[1] = 255;
        px[2] = 255;
        px[3] = 255;
    }
    hrafnspan_proto::CursorShape {
        id,
        width: SIZE as u16,
        height: SIZE as u16,
        hotspot_x: 0,
        hotspot_y: 0,
        bgra,
    }
}

/// 诊断模式取一整套真实动画光标：优先 aero_busy.ani，其次光标方案里任意一个。
///
/// 只解析一次：诊断模式每轮都要同一个结果，反复读盘没有意义。
fn test_animation_frames() -> Option<Vec<hrafnspan_capture::ani::AniFrame>> {
    static FRAMES: std::sync::OnceLock<Option<Vec<hrafnspan_capture::ani::AniFrame>>> =
        std::sync::OnceLock::new();
    FRAMES
        .get_or_init(|| {
            let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
            let busy = std::path::Path::new(&root)
                .join("Cursors")
                .join("aero_busy.ani");
            if let Some(frames) = hrafnspan_capture::animated::load_ani_cached(&busy) {
                return Some(frames);
            }
            hrafnspan_capture::animated::scheme_ani_paths()
                .iter()
                .find_map(|p| hrafnspan_capture::animated::load_ani_cached(p))
        })
        .clone()
}

/// 动画光标的指纹：帧数、每帧时长与像素都参与，用来判断"还是不是同一套动画"。
fn anim_fingerprint(frames: &[hrafnspan_capture::ani::AniFrame]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    frames.len().hash(&mut h);
    for f in frames {
        f.duration_ms.hash(&mut h);
        h.write_u32(f.shape.width);
        h.write_u32(f.shape.height);
        h.write_i32(f.shape.hotspot_x);
        h.write_i32(f.shape.hotspot_y);
        f.shape.bgra.hash(&mut h);
    }
    h.finish()
}

/// 把整套动画帧发出去：先逐帧 CursorShape，再一条 CursorAnim 引用这些 id。
/// 返回 false 表示通道满（调用方下轮重试整套）；半套帧没有意义，所以任何一步失败只记日志。
fn send_animation(
    ctrl: &tokio::sync::mpsc::Sender<Message>,
    shape_id: &mut u32,
    frames: &[hrafnspan_capture::ani::AniFrame],
    sent_shapes: &mut u64,
) -> bool {
    let base = *shape_id;
    for (i, f) in frames.iter().enumerate() {
        let shape = hrafnspan_proto::CursorShape {
            id: base.wrapping_add(i as u32),
            width: f.shape.width as u16,
            height: f.shape.height as u16,
            hotspot_x: f.shape.hotspot_x as i16,
            hotspot_y: f.shape.hotspot_y as i16,
            bgra: f.shape.bgra.clone(),
        };
        match ctrl.try_send(Message::CursorShape(shape)) {
            Ok(()) => *sent_shapes += 1,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return false,
            Err(_) => return false,
        }
    }
    let ids: Vec<u32> = (0..frames.len() as u32)
        .map(|i| base.wrapping_add(i))
        .collect();
    let durations: Vec<u16> = frames.iter().map(|f| f.duration_ms).collect();
    let anim = hrafnspan_proto::CursorAnim {
        ids,
        durations_ms: durations,
    };
    match ctrl.try_send(Message::CursorAnim(anim)) {
        Ok(()) => {
            *shape_id = base.wrapping_add(frames.len() as u32);
            tracing::debug!(frames = frames.len(), "已发送动画光标");
            true
        }
        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => false,
        Err(_) => false,
    }
}

/// 光标线程：把位置（高频）与形状（低频）分别发给控制端。
/// 位置独立采样（桌面静止时视频帧被跳过，光标仍要更新）；形状只在句柄变化时提取；通道满就丢，最新位置有效。
fn cursor_thread(
    ctrl: tokio::sync::mpsc::Sender<Message>,
    geometry: Arc<std::sync::RwLock<hrafnspan_input::StreamGeometry>>,
    test: CursorTest,
    interval: std::time::Duration,
    anim_ok: bool,
) {
    let mut last_pos: Option<(i32, i32, bool)> = None;
    let mut last_token: Option<u64> = None;
    let mut last_shape_hash: Option<u64> = None;
    let mut last_anim_hash: Option<u64> = None;
    let mut shape_id: u32 = 0;
    let mut phase: f32 = 0.0;
    let mut sent_updates: u64 = 0;
    let mut sent_shapes: u64 = 0;
    let mut hidden_since: Option<Instant> = None;
    while !ctrl.is_closed() {
        // 1) 取位置（屏幕坐标）与可见性
        let (screen_x, screen_y, showing, token) = match test {
            CursorTest::Still | CursorTest::Anim => (100, 80, true, Some(0)),
            CursorTest::Move => {
                phase += 0.15;
                let radius = 80.0_f32;
                (
                    (160.0 + radius * phase.cos()) as i32,
                    (120.0 + radius * phase.sin()) as i32,
                    true,
                    Some(0),
                )
            }
            CursorTest::Off => match hrafnspan_capture::cursor::cursor_sample() {
                Some(sample) => sample,
                None => {
                    std::thread::sleep(interval);
                    continue;
                }
            },
        };

        // 2) 形状：诊断模式用白块，真实模式按句柄缓存
        if token.is_some() && token != last_token {
            // 动画光标优先：GDI 只给第 0 帧，整套帧要自己从 .ani 里读。
            // 只在对端声明了 CAP_CURSOR_ANIM 时发（老控制端收到 49 号消息会断连）。
            let anim_frames = match test {
                CursorTest::Anim => test_animation_frames(),
                _ if anim_ok => hrafnspan_capture::animated::current_animated_frames(),
                _ => None,
            };
            if let Some(frames) = anim_frames.filter(|f| f.len() >= 2) {
                let fp = anim_fingerprint(&frames);
                if Some(fp) == last_anim_hash {
                    // 同一套动画（句柄换了但文件没变），不必重传几百 KB。
                    last_token = token;
                } else if send_animation(&ctrl, &mut shape_id, &frames, &mut sent_shapes) {
                    last_anim_hash = Some(fp);
                    // 静态形状缓存作废：下次回到箭头时要重新发。
                    last_shape_hash = None;
                    last_token = token;
                    continue;
                } else {
                    // 通道满：下轮重试整套（宁可晚 33 ms，也不要发半套）。
                    last_token = None;
                    std::thread::sleep(interval);
                    continue;
                }
            }
            let shape = match test {
                CursorTest::Off => hrafnspan_capture::cursor::current_cursor_shape().map(|s| {
                    hrafnspan_proto::CursorShape {
                        id: shape_id,
                        width: s.width as u16,
                        height: s.height as u16,
                        hotspot_x: s.hotspot_x as i16,
                        hotspot_y: s.hotspot_y as i16,
                        bgra: s.bgra,
                    }
                }),
                _ => Some(synthetic_cursor_shape(shape_id)),
            };
            if let Some(shape) = shape {
                let hash = cursor_shape_hash(&shape);
                if Some(hash) == last_shape_hash {
                    // 内容一样：句柄换了也不必重发。
                    // 每个窗口各自注册指针是常态，同一支箭头会反复换句柄，
                    // 一次重传是几十 KB，光标频繁进出窗口时这笔开销看得见。
                    last_token = token;
                } else {
                    let id = shape.id;
                    match ctrl.try_send(Message::CursorShape(shape)) {
                        Ok(()) => {
                            shape_id = shape_id.wrapping_add(1);
                            sent_shapes += 1;
                            last_shape_hash = Some(hash);
                            // 静态形状到了，动画状态要结束（控制端据此停止循环）。
                            last_anim_hash = None;
                            tracing::debug!(id, "已发送光标形状");
                        }
                        Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                        Err(_) => {
                            // 通道满：形状下轮再发（句柄没变也不会重发，所以清掉 token 让它重试）。
                            last_token = None;
                        }
                    }
                }
            }
        }

        // 3) 位置：换到画面坐标，画出画面外就当不可见
        let view = *geometry.read().unwrap_or_else(|e| e.into_inner());
        let local_x = screen_x - view.screen.x;
        let local_y = screen_y - view.screen.y;
        let (fw, fh) = (view.screen.width, view.screen.height);
        let in_frame =
            fw == 0 || fh == 0 || (local_x >= 0 && local_y >= 0 && local_x < fw && local_y < fh);
        let mut visible = showing && in_frame;
        if visible || !in_frame {
            hidden_since = None;
        } else if last_pos.is_some_and(|(_, _, was_visible)| was_visible) {
            // Ignore short pointer suppression during touch/mouse transitions.
            visible =
                hidden_since.get_or_insert_with(Instant::now).elapsed() < Duration::from_millis(90);
        }
        let local_x = if fw > 0 {
            (i64::from(local_x) * i64::from(view.video_width) / i64::from(fw)) as i32
        } else {
            local_x
        };
        let local_y = if fh > 0 {
            (i64::from(local_y) * i64::from(view.video_height) / i64::from(fh)) as i32
        } else {
            local_y
        };
        let changed = last_pos != Some((local_x, local_y, visible));
        if changed {
            match ctrl.try_send(Message::CursorUpdate(hrafnspan_proto::CursorUpdate::new(
                local_x, local_y, visible,
            ))) {
                Ok(()) => {
                    last_pos = Some((local_x, local_y, visible));
                    sent_updates += 1;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return,
                Err(_) => {}
            }
        }

        if changed && sent_updates > 0 && sent_updates.is_multiple_of(300) {
            tracing::debug!(updates = sent_updates, shapes = sent_shapes, "光标同步中");
        }
        std::thread::sleep(interval);
    }
}

/// 多显示器时帧坐标从 0 开始，而注入要的是整个虚拟桌面的坐标：差值就是这个偏移。
/// 枚举失败只警告并返回 None（退回按虚拟桌面原点处理），不能因为没有显示器列表
/// 就让整个会话起不来——采集本身可能已经成功了。
fn output_origin(output: usize) -> Option<(i32, i32, i32, i32)> {
    match hrafnspan_capture::dxgi::list_outputs() {
        Ok(outputs) => outputs
            .iter()
            .find(|o| o.index as usize == output)
            .map(|o| (o.left, o.top, o.width as i32, o.height as i32)),
        Err(e) => {
            warn!(error = %e, output, "枚举显示器失败，输入坐标不做屏幕偏移");
            None
        }
    }
}

/// 采集源的完整描述。
/// 不直接传 Box<dyn Capture>：切换显示器要在采集线程里重建采集器，trait 对象擦掉了「怎么建」，
/// 留下构造参数才能用 open_capture(&spec) 重建。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureSpec {
    Synthetic {
        width: u32,
        height: u32,
        resize: Option<(u32, u32, u32)>,
        /// 产出逐字节相同的帧（模拟静止桌面，验证静态跳过编码）。
        static_image: bool,
    },
    Dxgi {
        output: usize,
    },
    /// GDI 回退：整块虚拟桌面一起采，采不到 DXGI 时用它保证「有画面」。
    Gdi,
    /// 多显示器模拟器：只给自动化验证用。
    /// 锁屏/无桌面时 DXGI 采不到画面，而切换逻辑本身是纯数据流；用第 N 号输出把画面放大 (N+1) 倍模拟「换了块更大的屏」。
    SyntheticMulti {
        width: u32,
        height: u32,
        output: usize,
    },
}

impl CaptureSpec {
    /// A request above the source's refresh rate cannot produce more unique frames.
    fn refresh_limit(self) -> u8 {
        let Self::Dxgi { output } = self else {
            return u8::MAX;
        };
        hrafnspan_capture::display::device_name(output)
            .and_then(|name| hrafnspan_capture::display::current_mode(&name))
            .ok()
            .and_then(|mode| u8::try_from(mode.refresh).ok())
            .filter(|refresh| *refresh > 1)
            .unwrap_or(u8::MAX)
    }

    /// 按新的显示尺寸派生一份采集源描述。
    ///
    /// DXGI 不用改：物理模式已经由系统改了，重新打开采集器就是新尺寸。
    fn with_size(&self, width: u32, height: u32) -> Self {
        match self {
            Self::Synthetic { resize, .. } => Self::Synthetic {
                width,
                height,
                resize: *resize,
                static_image: false,
            },
            // 模拟多屏的"缩放"是它自己的语义，换尺寸时保留输出编号。
            Self::SyntheticMulti { output, .. } => Self::SyntheticMulti {
                width,
                height,
                output: *output,
            },
            Self::Dxgi { output } => Self::Dxgi { output: *output },
            // GDI 采的是整块虚拟桌面，尺寸由系统决定，这里原样返回。
            Self::Gdi => Self::Gdi,
        }
    }

    /// 只有 DXGI 与模拟后端能换显示器；普通合成源换不了，声明能力位时就靠这个判断。
    fn can_switch_output(&self) -> bool {
        matches!(self, Self::Dxgi { .. } | Self::SyntheticMulti { .. })
    }

    /// 采集画面在屏幕坐标系里的原点与尺寸（把屏幕坐标换成画面坐标要用）。
    /// 合成源从 (0,0) 开始；DXGI 要减去显示器自身偏移，否则多屏时光标会被画到画面外。
    fn frame_geometry(&self) -> (i32, i32, i32, i32) {
        match self {
            Self::Dxgi { output } => match output_origin(*output) {
                Some((left, top, width, height)) => (left, top, width, height),
                None => (0, 0, 0, 0),
            },
            // 模拟后端第 N 号把画面放大 (N+1) 倍；原点始终是 0。
            Self::SyntheticMulti {
                width,
                height,
                output,
            } => {
                let scale = (*output as u32 + 1).min(4) as i32;
                (0, 0, *width as i32 * scale, *height as i32 * scale)
            }
            Self::Synthetic { width, height, .. } => (0, 0, *width as i32, *height as i32),
            Self::Gdi => {
                // GDI 从虚拟桌面原点开始采：多显示器时原点可能是负数（左边/上面还挂着屏）。
                let (x, y, w, h) = hrafnspan_capture::gdi::virtual_screen();
                (x, y, w as i32, h as i32)
            }
        }
    }
}

fn parse_capture_spec(args: &Args, vdd_output: Option<usize>) -> Result<CaptureSpec> {
    // 虚拟显示器的序号优先于 --output：用户开了虚拟屏又不指定序号时，意图显然是采它。
    let output = vdd_output.or(args.output).unwrap_or(0);
    match args.capture.as_str() {
        "synthetic" => {
            let resize = if args.resize_after > 0 {
                let (rw, rh) = parse_size(args.resize_to.as_deref())?;
                Some((args.resize_after, rw, rh))
            } else {
                None
            };
            Ok(CaptureSpec::Synthetic {
                width: args.width,
                height: args.height,
                resize,
                static_image: parse_switch("--static-pattern", &args.static_pattern)?,
            })
        }
        "dxgi" => Ok(CaptureSpec::Dxgi { output }),
        "synthetic-multi" => Ok(CaptureSpec::SyntheticMulti {
            width: args.width,
            height: args.height,
            output,
        }),
        // 回退后端：DXGI 在这台机器上开不起来（虚拟显示器驱动异常、纯远程会话）时的自救路径。
        // 采的是整块虚拟桌面，没有按输出切换，也没有脏矩形。
        "gdi" => Ok(CaptureSpec::Gdi),
        other => anyhow::bail!("未知捕获后端: {other}"),
    }
}

/// 把当前采集源能提供的显示器列表推给控制端。
/// 失败只记日志不上抛：列表只是让选择界面更好用，老控制端不认识也不该因此建不起会话。
async fn send_output_list(
    conn: &mut hrafnspan_transport::Connection<hrafnspan_transport::BoxedStream>,
    spec: CaptureSpec,
) -> Result<usize> {
    let outputs = enumerate_outputs(spec);
    if outputs.is_empty() {
        return Ok(0);
    }
    let count = outputs.len();
    let list = hrafnspan_proto::OutputList::new(outputs);
    conn.send(&Message::OutputList(list))
        .await
        .context("发送显示器列表失败")?;
    Ok(count)
}

fn enumerate_outputs(spec: CaptureSpec) -> Vec<hrafnspan_proto::OutputDesc> {
    match spec {
        CaptureSpec::Dxgi { .. } => match hrafnspan_capture::dxgi::list_outputs() {
            Ok(list) => list
                .into_iter()
                .map(|o| hrafnspan_proto::OutputDesc {
                    index: o.index,
                    width: o.width,
                    height: o.height,
                    left: o.left,
                    top: o.top,
                    primary: o.primary,
                    name: if hrafnspan_vdd::is_mtt_display(&o.device_name) {
                        "MTT VDD".to_string()
                    } else {
                        o.device_name
                    },
                })
                .collect(),
            Err(e) => {
                tracing::debug!(error = %e, "枚举显示器失败，不推列表");
                Vec::new()
            }
        },
        CaptureSpec::SyntheticMulti { width, height, .. } => (0..4u32)
            .map(|i| {
                let scale = (i + 1).min(4);
                hrafnspan_proto::OutputDesc {
                    index: i,
                    width: width * scale,
                    height: height * scale,
                    left: 0,
                    top: 0,
                    primary: i == 0,
                    name: format!("synthetic-{}", i + 1),
                }
            })
            .collect(),
        CaptureSpec::Synthetic { width, height, .. } => vec![hrafnspan_proto::OutputDesc {
            index: 0,
            width,
            height,
            left: 0,
            top: 0,
            primary: true,
            name: "synthetic".to_string(),
        }],
        CaptureSpec::Gdi => {
            let (x, y, w, h) = hrafnspan_capture::gdi::virtual_screen();
            vec![hrafnspan_proto::OutputDesc {
                index: 0,
                width: w & !1,
                height: h & !1,
                left: x,
                top: y,
                primary: true,
                name: "屏幕（GDI 回退）".to_string(),
            }]
        }
    }
}

/// 每块显示器的真实模式表（控制端的分辨率下拉只能来自这里）。
/// enumerate_outputs 回答「有几块屏、各自多大」，这里回答「每块屏能被切成哪些规格」；写死列表在带鱼屏上会被拒。
fn build_display_modes(spec: CaptureSpec) -> DisplayModes {
    let outputs = match spec {
        CaptureSpec::Dxgi { .. } => build_dxgi_output_modes(),
        CaptureSpec::SyntheticMulti { width, height, .. } => (0..4u32)
            .map(|i| {
                let scale = (i + 1).min(4);
                let entry = DisplayModeEntry::new(width * scale, height * scale, 0);
                OutputModes::new(i, entry, vec![entry])
            })
            .collect(),
        CaptureSpec::Synthetic { width, height, .. } => {
            let entry = DisplayModeEntry::new(width, height, 0);
            vec![OutputModes::new(0, entry, vec![entry])]
        }
        CaptureSpec::Gdi => {
            // GDI 改不了显示模式：只报"当前这一种"，控制端面板据此显示不可改。
            let (_, _, w, h) = hrafnspan_capture::gdi::virtual_screen();
            let entry = DisplayModeEntry::new(w & !1, h & !1, 0);
            vec![OutputModes::new(0, entry, vec![entry])]
        }
    };
    // 合成源可以比真实屏幕小得多（自测常用 320x240），而协议对显示模式边长有下限 MIN_DISPLAY_DIM；
    // 留着这种条目会让整条 DisplayModes 消息校验失败、会话当场结束，宁可这张表是空的。
    let outputs: Vec<OutputModes> = outputs
        .into_iter()
        .filter_map(|mut o| {
            o.modes.retain(|m| m.validate().is_ok());
            if o.current.validate().is_err() {
                // 当前模式本身不合法时，退回清单里第一条合法模式；一条都没有就整块丢掉。
                o.current = *o.modes.first()?;
            }
            Some(o)
        })
        .collect();
    DisplayModes::new(outputs)
}

/// DXGI 后端的模式表：一块屏读失败不该拖垮整张表。
/// 读不到当前模式就退回显示器列表里的宽高，读不到模式清单时至少留当前这一条。
fn build_dxgi_output_modes() -> Vec<OutputModes> {
    let listed = match hrafnspan_capture::dxgi::list_outputs() {
        Ok(list) => list,
        Err(e) => {
            debug!(error = %e, "枚举显示器失败，模式表为空");
            return Vec::new();
        }
    };
    listed
        .into_iter()
        .map(|o| {
            // 优先按序号换算设备名：`device_name` 是唯一有单测覆盖的映射，
            // 取不到时再用枚举结果里的名字（两者都可能是空串）。
            let device = hrafnspan_capture::display::device_name(o.index as usize)
                .unwrap_or_else(|_| o.device_name.clone());
            let current = hrafnspan_capture::display::current_mode(&device)
                .map(|m| DisplayModeEntry::new(m.width, m.height, m.refresh))
                .unwrap_or_else(|_| DisplayModeEntry::new(o.width, o.height, 0));
            let mut modes = hrafnspan_capture::display::list_modes(&device)
                .map(fit_modes)
                .unwrap_or_default();
            // 当前模式可能不在驱动清单里（有的驱动只列「可以切到的其它模式」），
            // 补一条进去，下拉才选得中当前状态。
            if !modes.contains(&current) {
                modes.insert(0, current);
            }
            OutputModes::new(o.index, current, modes)
        })
        .collect()
}

/// 把驱动返回的模式整理成协议能收的清单。
/// 去重是因为 EnumDisplaySettings 会对同一宽高反复报多种刷新率；过滤则是因为一条非法条目会让整条消息校验失败、等于把整张表弄丢。
fn fit_modes(list: Vec<hrafnspan_capture::display::ModeInfo>) -> Vec<DisplayModeEntry> {
    let mut out: Vec<DisplayModeEntry> = Vec::new();
    for m in list {
        let entry = DisplayModeEntry::new(m.width, m.height, m.refresh);
        if entry.validate().is_err() || out.contains(&entry) {
            continue;
        }
        out.push(entry);
        if out.len() >= MAX_DISPLAY_MODES_PER_OUTPUT {
            break;
        }
    }
    out.sort_by(|a, b| (b.width * b.height, a.refresh).cmp(&(a.width * a.height, b.refresh)));
    out
}

/// 把模式表推给控制端。
async fn send_display_modes(
    conn: &mut Connection<BoxedStream>,
    spec: CaptureSpec,
) -> Result<usize> {
    let modes = build_display_modes(spec);
    let count = modes.outputs.len();
    if count == 0 {
        // 合成源小于协议允许的最小边长时会走到这里：不发消息，控制端自然不会去请求切换。
        debug!("没有可用的显示模式（采集画布小于协议下限），跳过模式表下发");
        return Ok(0);
    }
    conn.send(&Message::DisplayModes(modes))
        .await
        .context("发送显示器模式表失败")?;
    Ok(count)
}

/// 处理一次显示模式切换请求（新旧两种消息共用同一段三段式握手）。
/// target_output 为 Some 时只接受当前正在采集的那块屏：改了别的屏既看不见，也没有回滚的时机。
async fn suspend_capture_for_mode(stage: &AtomicU8) -> bool {
    for _ in 0..150 {
        if stage
            .compare_exchange(
                MODE_IDLE,
                MODE_REQUESTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
        {
            for _ in 0..150 {
                if stage.load(Ordering::Acquire) == MODE_RELEASED {
                    return true;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            stage.store(MODE_FAILED, Ordering::Release);
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Handle a mode request that may enter or leave the session virtual display.
#[allow(clippy::too_many_arguments)]
async fn try_vdd_for_mode(
    vdd: &Arc<Mutex<capture_vdd::OnDemand>>,
    display_mode_enabled: bool,
    spec: CaptureSpec,
    output_request: &Arc<AtomicU32>,
    mode_guard: &Arc<Mutex<Option<hrafnspan_capture::display::ModeRestore>>>,
    stage: &AtomicU8,
    mode_request: &AtomicU64,
    ctrl: &tokio::sync::mpsc::Sender<Message>,
    target: (u32, u32, u32),
    follow_controller: bool,
) -> bool {
    let (width, height, refresh) = target;
    if !display_mode_enabled {
        return false;
    }
    let (enabled, active) = {
        let vdd = vdd.lock().unwrap_or_else(|e| e.into_inner());
        (vdd.enabled(), vdd.active().is_some())
    };
    if !active
        && !(follow_controller && capture_vdd::should_serve(enabled, spec, width, height, refresh))
    {
        return false;
    }
    if !active {
        let unavailable = match tokio::task::spawn_blocking(capture_vdd::unavailable_reason).await {
            Ok(reason) => reason,
            Err(error) => Some(format!("未能检查虚拟显示器：{error}")),
        };
        if let Some(reason) = unavailable {
            let (w, h) = capture_size(&spec).unwrap_or((0, 0));
            ctrl.send(Message::DisplayModeResult(DisplayModeResult::new(
                false, w, h, 0, reason,
            )))
            .await
            .ok();
            return true;
        }
    }
    if !suspend_capture_for_mode(stage).await {
        let (w, h) = capture_size(&spec).unwrap_or((0, 0));
        ctrl.send(Message::DisplayModeResult(DisplayModeResult::new(
            false,
            w,
            h,
            0,
            "采集器没有释放，已取消切换",
        )))
        .await
        .ok();
        return true;
    }
    // 加屏 + 改模式 + 切主屏都是阻塞调用（枚举显示器、等驱动挂载），不能压在 tokio
    // worker 上：那会把这一路的心跳和输入一起卡住几秒。
    let requested = format!("{width}x{height}@{refresh}");
    let vdd = Arc::clone(vdd);
    let restore_guard = Arc::clone(mode_guard);
    let outcome = match tokio::task::spawn_blocking(move || {
        // Hold the same lease through every mutation. Aborting the async reader
        // cannot let teardown restore while this blocking task is still adding a display.
        let mut baseline = restore_guard
            .lock()
            .map_err(|_| ("屏幕恢复状态不可用".to_string(), None))?;
        let saved = baseline
            .as_mut()
            .ok_or_else(|| ("未记录连接前的屏幕配置，已取消调整".to_string(), None))?;
        let mut display = vdd.lock().unwrap_or_else(|e| e.into_inner());
        if !follow_controller {
            let mut original = display
                .restore_target(saved)
                .map_err(|error| (error, None))?;
            let device = saved.device().to_owned();
            match saved.apply(&device, width, height, refresh) {
                Ok(mode) => {
                    original.width = mode.width;
                    original.height = mode.height;
                    original.refresh = mode.refresh;
                    return Ok(original);
                }
                Err(error) => {
                    let _ = saved.restore();
                    return Err((error.to_string(), Some(original)));
                }
            }
        }
        if let Some(target) = display.active() {
            if (target.width, target.height) == (width, height)
                && (refresh == 0 || target.refresh == refresh)
            {
                return Ok(target);
            }
        }
        let result = (|| {
            if active {
                display
                    .restore_and_release(saved)
                    .map_err(|e| e.to_string())?;
            }
            saved.prepare_change().map_err(|e| e.to_string())?;
            display.ensure(width, height, refresh)
        })();
        result.map_err(|error| match display.restore_target(saved) {
            Ok(original) => (error, Some(original)),
            Err(restore_error) => (format!("{error}；恢复失败：{restore_error}"), None),
        })
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => Err((format!("按需虚拟屏任务没能执行：{e}"), None)),
    };
    match outcome {
        Ok(t) => {
            // 采集线程每帧检查一次这个原子量：登记意图后它会重建到虚拟屏上。
            output_request.store(t.output as u32, Ordering::Relaxed);
            mode_request.store(
                ((t.width as u64) << 32) | t.height as u64,
                Ordering::Relaxed,
            );
            stage.store(MODE_DONE, Ordering::Release);
            info!(
                event = "virtual_display",
                output = t.output,
                width = t.width,
                height = t.height,
                refresh = t.refresh,
                requested = %requested,
                "已切换显示模式及采集输出"
            );
            let reply = DisplayModeResult::new(
                true,
                t.width,
                t.height,
                t.refresh,
                format!("已切换到 {}x{} @ {} Hz", t.width, t.height, t.refresh),
            );
            ctrl.send(Message::DisplayModeResult(reply)).await.ok();
            // 新屏建好之后控制端缓存里还没有它的模式表：这里主动补发一次。
            // 让控制端再问一次会多一个来回，中间那一拍下拉会显示"暂无可用模式"。
            let ctrl_modes = ctrl.clone();
            let spec_now = CaptureSpec::Dxgi { output: t.output };
            match tokio::task::spawn_blocking(move || {
                (enumerate_outputs(spec_now), build_display_modes(spec_now))
            })
            .await
            {
                Ok((outputs, modes)) if !modes.outputs.is_empty() => {
                    if !outputs.is_empty() {
                        ctrl_modes
                            .send(Message::OutputList(hrafnspan_proto::OutputList::new(
                                outputs,
                            )))
                            .await
                            .ok();
                    }
                    let count = modes.outputs.len();
                    if ctrl_modes.send(Message::DisplayModes(modes)).await.is_err() {
                        debug!("控制通道已关闭，虚拟屏模式表没有补发出去");
                    } else {
                        info!(
                            event = "display_modes_repush",
                            outputs = count,
                            "已补发切换后的模式表"
                        );
                    }
                }
                Ok(_) => debug!("切换后没有可用模式，跳过补发"),
                Err(e) => warn!(error = %e, "补发虚拟屏模式表时枚举失败"),
            }
        }
        Err((e, original)) => {
            let (cw, ch) = if let Some(original) = original {
                output_request.store(original.output as u32, Ordering::Relaxed);
                mode_request.store(
                    ((original.width as u64) << 32) | original.height as u64,
                    Ordering::Relaxed,
                );
                stage.store(MODE_DONE, Ordering::Release);
                (original.width, original.height)
            } else {
                stage.store(MODE_FAILED, Ordering::Release);
                capture_size(&spec).unwrap_or((0, 0))
            };
            warn!(error = %e, requested = %requested, "按需虚拟显示器不可用");
            let reply = DisplayModeResult::new(false, cw, ch, 0, e);
            ctrl.send(Message::DisplayModeResult(reply)).await.ok();
        }
    }
    true
}

#[allow(clippy::too_many_arguments)]
async fn apply_display_mode(
    spec: CaptureSpec,
    supported: bool,
    enabled: bool,
    stage: &Arc<AtomicU8>,
    mode_guard: &Arc<std::sync::Mutex<Option<hrafnspan_capture::display::ModeRestore>>>,
    mode_request: &Arc<AtomicU64>,
    ctrl: &tokio::sync::mpsc::Sender<Message>,
    target_output: Option<u32>,
    target: (u32, u32, u32),
) {
    // 先按能力位拒绝：被控端没开这个开关时，控制端本该看到「不支持」，
    // 只有能力位协商出错才会走到这里，所以回一条能说清原因的拒绝。
    if !supported {
        let (cw, ch) = capture_size(&spec).unwrap_or((0, 0));
        let reason = if enabled {
            "当前采集后端不支持改显示模式（改物理屏会让桌面复制失效，等虚拟显示器落地）"
        } else {
            "被控端未允许修改显示模式（需要在被控端加 --display-mode on）"
        };
        let reply = DisplayModeResult::new(false, cw, ch, 0, reason);
        ctrl.send(Message::DisplayModeResult(reply)).await.ok();
        return;
    }

    if let Some(idx) = target_output {
        let current_output = match spec {
            CaptureSpec::Dxgi { output } => output as u32,
            CaptureSpec::SyntheticMulti { output, .. } => output as u32,
            CaptureSpec::Synthetic { .. } | CaptureSpec::Gdi => 0,
        };
        if idx != current_output {
            let (cw, ch) = capture_size(&spec).unwrap_or((0, 0));
            let reply = DisplayModeResult::new(
                false,
                cw,
                ch,
                0,
                format!("只能修改正在采集的显示器（当前是 {current_output}）"),
            );
            ctrl.send(Message::DisplayModeResult(reply)).await.ok();
            return;
        }
    }

    // 改显示模式是阻塞的（要等显示驱动切换），绝不能放在 tokio 的 worker 上跑：
    // 那会把这一路的心跳与输入一起卡住几百毫秒。
    let device = match spec {
        CaptureSpec::Dxgi { output } => hrafnspan_capture::display::device_name(output).ok(),
        CaptureSpec::Gdi => Some("屏幕（GDI 回退）".to_string()),
        // 合成源没有物理设备：改的是采集源尺寸，不会碰任何屏幕。
        _ => None,
    };

    if let Some(name) = device.clone() {
        let (width, height, refresh) = target;
        let current = tokio::task::spawn_blocking(move || {
            let current = hrafnspan_capture::display::current_mode(&name).ok()?;
            if (current.width, current.height) != (width, height) {
                return None;
            }
            let requested_refresh = if refresh == 0 {
                hrafnspan_capture::display::list_modes(&name)
                    .ok()?
                    .into_iter()
                    .filter(|mode| (mode.width, mode.height) == (width, height))
                    .map(|mode| mode.refresh)
                    .max()?
            } else {
                refresh
            };
            (current.refresh == requested_refresh).then_some(current)
        })
        .await
        .ok()
        .flatten();
        if let Some(mode) = current {
            ctrl.send(Message::DisplayModeResult(DisplayModeResult::new(
                true,
                mode.width,
                mode.height,
                mode.refresh,
                "已使用所选显示模式",
            )))
            .await
            .ok();
            return;
        }
    }

    // ---- 第一段：请采集线程释放复制会话 ----
    // 复制会话活着时改模式，DXGI 会一直 ACCESS_LOST、几十秒出不了帧，所以先让采集线程把采集器换掉。
    if !suspend_capture_for_mode(stage).await {
        warn!("采集器没有在 3 秒内释放，取消本次显示模式切换");
        let (cw, ch) = capture_size(&spec).unwrap_or((0, 0));
        let reply = DisplayModeResult::new(false, cw, ch, 0, "采集器没有释放，已取消本次切换");
        ctrl.send(Message::DisplayModeResult(reply)).await.ok();
        return;
    }

    // ---- 第二段：真的改模式 ----
    let guard = Arc::clone(mode_guard);
    let stage_task = Arc::clone(stage);
    let mode_request_task = Arc::clone(mode_request);
    let applied = tokio::task::spawn_blocking(move || {
        let (w, h, refresh) = target;
        let outcome = match device {
            Some(dev) => match guard.lock() {
                Ok(mut saved) => {
                    if let Some(restore) = saved.as_mut() {
                        restore
                            .apply(&dev, w, h, refresh)
                            .map_err(|e| e.to_string())
                    } else {
                        Err("未记录连接前的屏幕配置，已取消调整".to_string())
                    }
                }
                Err(_) => Err("屏幕恢复状态不可用，已取消调整".into()),
            },
            None => Ok(hrafnspan_capture::display::ModeInfo {
                width: w,
                height: h,
                refresh,
            }),
        };
        // 先把结果放到红绿灯上再返回：采集线程要靠它决定按新尺寸还是旧尺寸重开。
        match &outcome {
            Ok(info) => {
                mode_request_task.store(
                    ((info.width as u64) << 32) | info.height as u64,
                    Ordering::Relaxed,
                );
                stage_task.store(MODE_DONE, Ordering::Release);
            }
            Err(_) => stage_task.store(MODE_FAILED, Ordering::Release),
        }
        outcome
    })
    .await;

    match applied {
        Ok(Ok(info)) => {
            info!(
                event = "display_mode_request",
                width = info.width,
                height = info.height,
                refresh = info.refresh,
                "已按控制端要求切换显示模式"
            );
            let reply = DisplayModeResult::new(
                true,
                info.width,
                info.height,
                info.refresh,
                format!("已切换到 {}", info.describe()),
            );
            ctrl.send(Message::DisplayModeResult(reply)).await.ok();
        }
        Ok(Err(e)) => {
            warn!(error = %e, "切换显示模式失败");
            let (cw, ch) = capture_size(&spec).unwrap_or((0, 0));
            let reply = DisplayModeResult::new(false, cw, ch, 0, e);
            ctrl.send(Message::DisplayModeResult(reply)).await.ok();
        }
        Err(e) => {
            // 任务没能执行（panic/取消）：也要把红绿灯放开，否则采集器永远挂着。
            stage.store(MODE_FAILED, Ordering::Release);
            warn!(error = %e, "切换显示模式的任务未能执行");
        }
    }
}
/// 采集尺寸，**不创建复制接口**。
/// 存在的唯一理由：HelloAck 需要一个宽高，而复制接口必须拖到「马上就要取帧」时才建（见 open_capture）。
fn capture_size(spec: &CaptureSpec) -> Result<(u32, u32)> {
    match *spec {
        CaptureSpec::Synthetic {
            width,
            height,
            resize,
            ..
        } => {
            // 有 resize 时 HelloAck 先报初始尺寸：首帧到来后控制端会按帧头重建解码器。
            let _ = resize;
            Ok((width, height))
        }
        CaptureSpec::SyntheticMulti {
            width,
            height,
            output,
        } => {
            let scale = (output as u32).saturating_add(1).min(4);
            Ok((width * scale, height * scale))
        }
        CaptureSpec::Gdi => {
            let (_, _, w, h) = hrafnspan_capture::gdi::virtual_screen();
            Ok((w & !1, h & !1))
        }
        CaptureSpec::Dxgi { output } => {
            let outputs = hrafnspan_capture::dxgi::list_outputs().unwrap_or_default();
            let want = u32::try_from(output).unwrap_or(u32::MAX);
            let Some(info) = outputs.iter().find(|o| o.index == want) else {
                if outputs.is_empty() {
                    anyhow::bail!(
                        "没有可采集的显示器（output {output}）：无头机器/部分虚拟机/纯远程会话里没有任何输出。\n\
                         先装虚拟显示器驱动，\n\
                         或者用 --capture synthetic 只验证管线是否通"
                    );
                }
                let names: Vec<String> = outputs.iter().map(|o| o.describe()).collect();
                anyhow::bail!(
                    "显示器 {output} 不存在：当前共 {} 块（{}）。用 --list-outputs 看编号。",
                    outputs.len(),
                    names.join(" / ")
                );
            };
            // 与采集器保持一致：DxgiCapture 会把奇数尺寸裁到偶数（NV12 要求偶数），
            // 握手时声明的尺寸必须和真实帧头一样，否则控制端会白重建一次解码器。
            Ok((info.width & !1, info.height & !1))
        }
    }
}

/// 给推流用的采集器：打开后立刻把「桌面没变就不拷像素」的提示传下去。
/// 只有推流线程会保管上一帧并归还缓冲，所以这个优化只能在这里开；只取一帧的调用方用 open_capture。
fn open_capture_for_stream(
    spec: &CaptureSpec,
    static_skip: bool,
    device: Option<hrafnspan_capture::dxgi::GpuCaptureDevice>,
) -> Result<Box<dyn Capture>> {
    let gpu = if let (CaptureSpec::Dxgi { output }, Some(device)) = (spec, device) {
        let virtual_display = hrafnspan_capture::display::device_name(*output)
            .is_ok_and(|name| hrafnspan_vdd::is_mtt_display(&name));
        let mut capture = hrafnspan_capture::dxgi::DxgiCapture::new_gpu(*output, device.clone());
        if virtual_display {
            // The indirect display appears in the output list before desktop
            // duplication is ready. Give DWM time to bind the new output.
            for delay_ms in [250, 500] {
                if capture.is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(delay_ms));
                capture = hrafnspan_capture::dxgi::DxgiCapture::new_gpu(*output, device.clone());
            }
        }
        match capture {
            Ok(capture) => {
                info!(
                    output,
                    virtual_display,
                    event = "dxgi_gpu_capture",
                    "DXGI 采集纹理直接交给 NVENC"
                );
                Some(Box::new(capture) as Box<dyn Capture>)
            }
            Err(error) => {
                info!(output, virtual_display, error = %error, "GPU 采集不可用，使用兼容采集");
                None
            }
        }
    } else {
        None
    };
    let mut cap = match gpu {
        Some(capture) => capture,
        None => open_capture(spec)?,
    };
    if cap.supports_static_skip() {
        cap.set_static_skip(static_skip);
    }
    Ok(cap)
}

/// 按降档倍数算编码尺寸。
/// 必须向下取整数倍（盒式平均要求）且取偶数边长（NV12 是 2x2 宏块，奇数宽高会被编码器拒绝）；最小 2x2。
fn scaled_dims(width: u32, height: u32, scale: u32) -> (u32, u32) {
    let s = scale.max(1);
    let w = (width / s) & !1;
    let h = (height / s) & !1;
    (w.max(2), h.max(2))
}

/// 自适应降分辨率关闭（或还没建起来）时倍数恒为 1，调用点不用到处判断 Option。
fn current_scale(auto: &Option<hrafnspan_common::AutoScale>) -> u32 {
    auto.as_ref().map(|a| a.scale()).unwrap_or(1)
}

fn open_capture(spec: &CaptureSpec) -> Result<Box<dyn Capture>> {
    match *spec {
        CaptureSpec::Synthetic {
            width,
            height,
            resize,
            static_image,
        } => {
            let mut cap = hrafnspan_capture::synthetic::Synthetic::new(width, height);
            if let Some((after, rw, rh)) = resize {
                cap = cap.with_resize(after, rw, rh);
            }
            if static_image {
                cap = cap.with_static();
            }
            Ok(Box::new(cap))
        }
        CaptureSpec::SyntheticMulti {
            width,
            height,
            output,
        } => {
            // 第 N 号输出 = 放大 (N+1) 倍，切一次就能同时验证"重建采集器"与"控制端重建解码器"。
            let scale = (output as u32).saturating_add(1).min(4);
            Ok(Box::new(hrafnspan_capture::synthetic::Synthetic::new(
                width * scale,
                height * scale,
            )))
        }
        CaptureSpec::Gdi => Ok(Box::new(hrafnspan_capture::gdi::GdiCapture::new()?)),
        CaptureSpec::Dxgi { output } => {
            if let Ok(outputs) = hrafnspan_capture::dxgi::list_outputs() {
                if let Some(target) = outputs.iter().find(|item| item.index as usize == output) {
                    if hrafnspan_vdd::is_mtt_display(&target.device_name) {
                        // 虚拟屏刚切完模式时 DXGI 桌面复制可能还拿不到（输出已出现，
                        // DWM 还没绑定）；GDI 绑定到这块显示器，用来兜住这段窗口。
                        info!(output, device = %target.device_name, "使用 GDI 采集 MTT 虚拟屏");
                        return Ok(Box::new(hrafnspan_capture::gdi::GdiCapture::for_output(
                            target,
                        )));
                    }
                }
            }
            match hrafnspan_capture::dxgi::DxgiCapture::new(output) {
                Ok(cap) => Ok(Box::new(cap)),
                Err(e) => {
                    // 打开失败时再枚举一次显示器，把"没有显示目标"和"编号越界"区分开：
                    // 这两种情况下用户在无头机器上看到同一句笼统错误会白查半天。
                    let outputs = hrafnspan_capture::dxgi::list_outputs().unwrap_or_default();
                    if outputs.is_empty() {
                        anyhow::bail!(
                            "没有可采集的显示器（output {output}）：无头机器/部分虚拟机/纯远程会话里没有任何输出。\n\
                             先装虚拟显示器驱动，\n\
                             或者用 --capture synthetic 只验证管线是否通。原始错误：{e}"
                        );
                    }
                    let Some(target) = outputs.iter().find(|item| item.index as usize == output)
                    else {
                        let names: Vec<String> = outputs.iter().map(|o| o.describe()).collect();
                        anyhow::bail!(
                            "显示器 {output} 不存在：当前共 {} 块（{}）。用 --list-outputs 看编号。原始错误：{e}",
                            outputs.len(),
                            names.join(" / ")
                        );
                    };
                    // DXGI 失败不等于"这台机器不能串流"：虚拟显示器驱动异常、DWM 重启之后
                    // DuplicateOutput 会持续失败，而 GDI 仍然能拿到画面。宁可降级并说清楚，
                    // 也不要让用户面对"连上了但黑屏"。
                    tracing::warn!(
                        event = "capture_fallback",
                        backend = "gdi", output,
                        width = target.width, height = target.height,
                        error = %e,
                        "桌面复制不可用，退回 GDI 采集所选显示器"
                    );
                    Ok(Box::new(hrafnspan_capture::gdi::GdiCapture::for_output(
                        target,
                    )))
                }
            }
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // 第一件事：把进程钉在物理像素空间。晚于任何 GetSystemMetrics / GetCursorPos 调用都会留下已换算的缓存值。
    let dpi_aware = hrafnspan_input::ensure_dpi_aware();
    let mut args = Args::parse();
    if let Some(pid) = args.display_watchdog {
        let path = args
            .display_journal
            .as_deref()
            .context("缺少屏幕恢复快照路径")?;
        return hrafnspan_capture::display::watch_parent_and_restore(pid, path).map_err(Into::into);
    }
    if args.display_cleanup_mtt {
        anyhow::ensure!(
            hrafnspan_vdd::has_non_driver_display(),
            "没有可保留的其他显示器"
        );
        capture_vdd::cleanup_temporary_mtt(false)?;
        return Ok(());
    }
    if let Some(mode) = &args.display_roundtrip {
        let (width, height, refresh) = hrafnspan_vdd::parse_mode(mode)?;
        if args.display_roundtrip_fallback {
            anyhow::ensure!(
                hrafnspan_vdd::has_non_driver_display()
                    && hrafnspan_vdd::mtt::list_displays()?.is_empty(),
                "恢复自检要求桌面已有其他显示器，且 MTT 尚未启用"
            );
        }
        let device = hrafnspan_capture::display::device_name(0)?;
        let mut baseline = hrafnspan_capture::display::ModeRestore::capture(&device)?;
        baseline.prepare_change()?;
        let mut virtual_display = capture_vdd::OnDemand::new(true);
        let outcome = (|| -> Result<_> {
            let target = virtual_display
                .ensure(width, height, refresh)
                .map_err(anyhow::Error::msg)?;
            let outputs = hrafnspan_capture::dxgi::list_outputs()?;
            anyhow::ensure!(outputs.len() == 1, "独占模式必须只保留一个活动屏幕");
            let selected = hrafnspan_capture::display::device_name(target.output)?;
            anyhow::ensure!(
                hrafnspan_vdd::is_mtt_display(&selected)
                    && !hrafnspan_vdd::has_non_driver_display(),
                "虚拟屏启用后仍有其他显示输出"
            );
            let actual = hrafnspan_capture::display::current_mode(&selected)?;
            anyhow::ensure!(
                actual.width == width && actual.height == height && actual.refresh == refresh,
                "虚拟屏实际模式与请求不符"
            );
            if args.display_roundtrip_fallback {
                // Exercise the real cleanup path before applying the saved topology.
                capture_vdd::cleanup_temporary_mtt(true)?;
                anyhow::ensure!(
                    hrafnspan_vdd::has_non_driver_display(),
                    "兜底未恢复其他显示输出"
                );
            } else {
                std::thread::sleep(Duration::from_secs(2));
            }
            Ok((outputs.len(), actual.width, actual.height, actual.refresh))
        })();
        virtual_display.restore_and_release(&mut baseline)?;
        let (outputs, width, height, refresh) = outcome?;
        println!("DISPLAY_ROUNDTRIP outputs={outputs} width={width} height={height} refresh={refresh} restored=true");
        if args.display_roundtrip_fallback {
            println!("DISPLAY_RECOVERY_FALLBACK mtt_detached=true");
        }
        return Ok(());
    }
    // helper 由服务拉起时没有控制台（SCM 的 stdio 没有接收者），日志必须落文件；
    // 普通被控端仍然写 stderr，交互式排障更直接。
    tracing::info!(
        event = "dpi_aware",
        ok = dpi_aware,
        "输入坐标按物理像素工作（每显示器 DPI 感知）"
    );
    let helper_enabled = parse_switch("--helper", &args.helper)?;
    if helper_enabled {
        let _ = hrafnspan_common::init_logging_to_file("Hrafnspan");
    } else {
        init_logging();
    }
    install_panic_hook("Hrafnspan");
    // 编码器偏好在这里就校验掉：参数是启动时给的，写错了不该等到"有控制端连进来"
    // 才在会话建立阶段报错（那时用户已经以为服务端起来了）。
    EncoderSelection::parse(&args.encoder).ok_or_else(|| {
        anyhow::anyhow!(
            "--encoder 只能是 auto / nvenc / mft / software（hardware 为兼容旧脚本保留），收到 {}",
            args.encoder
        )
    })?;
    // --pipeline 同理：默认 on，值写错要在这里就失败，而不是等会话建起来才发现。
    let _ = parse_switch("--pipeline", &args.pipeline)?;
    // --max-kbps 校验：0 表示不限，其余夹进协议认可的区间。
    // 裸 u32 多打个零会让整形器按不存在的码率摊发，小于下限同样判非法；夹一次并留日志。
    let requested_cap = args.max_kbps;
    args.max_kbps = validate_max_kbps(requested_cap);
    if args.max_kbps != requested_cap {
        warn!(
            event = "kbps_arg_clamped",
            requested = requested_cap,
            applied = args.max_kbps,
            min = MIN_BITRATE_KBPS,
            max = MAX_BITRATE_KBPS,
            "--max-kbps 超出合法区间，已夹到边界值"
        );
    }
    if args.list_outputs {
        // 纯诊断：打印枚举结果就退出，不建鉴权、不监听端口，锁屏下也能跑。
        match hrafnspan_capture::dxgi::list_outputs() {
            Ok(list) if list.is_empty() => println!("没有找到可采集的显示器"),
            Ok(list) => {
                println!(
                    "共 {} 块显示器（编号用于 --output 与外壳的切换）:",
                    list.len()
                );
                for item in list {
                    println!("  {}", item.describe());
                }
            }
            Err(e) => {
                eprintln!("枚举显示器失败: {e}");
                std::process::exit(2);
            }
        }
        return Ok(());
    }
    // ---- 授权管理：一次性操作，不建监听，也不依赖端口（放在 helper/监听之前）。
    if args.list_trusted || args.forget_trusted.is_some() {
        let data_dir = args.data_dir.clone().unwrap_or_else(default_data_dir);
        if args.list_trusted {
            let list = auth::list_trusted(&data_dir).context("读取授权列表失败")?;
            if list.is_empty() {
                println!(
                    "没有已授权的控制端（目录 {}）",
                    data_dir.join("trusted").display()
                );
            } else {
                println!(
                    "已授权 {} 个控制端（撤销：--forget-trusted <id|all>）:",
                    list.len()
                );
                for item in &list {
                    match item.granted_at {
                        Some(t) => println!(
                            "  client={} key={}... granted_at={}",
                            item.client_id,
                            item.key_prefix(),
                            format_system_time(t)
                        ),
                        None => {
                            println!("  client={} key={}...", item.client_id, item.key_prefix())
                        }
                    }
                }
            }
        }
        if let Some(which) = args.forget_trusted.clone() {
            let removed = auth::forget_trusted(&data_dir, &which).context("撤销授权失败")?;
            if removed == 0 {
                println!("没有匹配的授权记录（{which}）");
            } else {
                println!("已撤销 {removed} 条授权（{which}）");
            }
            // 说清楚边界：撤销的是「下一次连接」，不是当前会话。
            println!("注意：已经连上的会话不会被断开，从下一次连接开始生效");
        }
        return Ok(());
    }
    // ---- helper 模式：先连服务控制面，再按它给的地址监听——端口由服务决定，必须在建 acceptor 之前拿到。
    let mut helper: Option<hrafnspan_service::HelperLink> = None;
    if helper_enabled {
        let pipe = args
            .pipe
            .clone()
            .context("--helper 需要 --pipe <管道名>（服务端用 pipe_name(会话号) 生成）")?;
        if args.relay.is_some() {
            anyhow::bail!("helper 模式不支持 --relay：服务控制面只下发监听地址");
        }
        let mut link = hrafnspan_service::HelperLink::connect(&pipe, env!("CARGO_PKG_VERSION"))
            .await
            .context("连接服务控制面失败")?;
        info!(
            event = "helper_online",
            session = link.session_id(),
            listen = link.listen_addr(),
            pipe = %pipe,
            "helper 已连上服务控制面"
        );
        args.listen = link.listen_addr().to_string();
        link.spawn_control_loop();
        helper = Some(link);
    }

    let windows_session_id = helper
        .as_ref()
        .map(|link| link.session_id())
        .unwrap_or_else(|| hrafnspan_service::session::current_session_id().unwrap_or(0));

    // 在建立监听之前就把「别休眠」挂上：屏幕睡着后唤醒并不可靠；守护线程在 main 结束（或析构）时自己撤销。
    let _awake = if parse_switch("--keep-awake", &args.keep_awake)? {
        info!("已阻止显示器休眠（--keep-awake off 可关闭）");
        Some(hrafnspan_capture::power::AwakeGuard::start())
    } else {
        info!("未阻止显示器休眠（--keep-awake off）：熄屏后桌面复制会持续失败");
        None
    };

    // 熄屏自救的最后一层是「注入 1 像素移动」，但独占全屏/D3D 游戏里这会抢走输入焦点；
    // 轻量监视线程把 SHQueryUserNotificationState 的结论同步给 power::perform_wake（原子开关），且必须在建立监听之前启动。
    // capture 不依赖 anyhow，这里把它的 String 错误转成 anyhow 的形式。
    let wake_mode = hrafnspan_capture::power::WakeMode::parse(&args.wake_input)
        .map_err(|e| anyhow::anyhow!(e))?;
    let _wake_input = hrafnspan_capture::power::WakeInputGuard::start(wake_mode);

    // ---- 虚拟显示器（复用外部已签名的间接显示驱动；我们自己不写驱动）----
    let virtual_display_enabled = match args.virtual_display.as_str() {
        "off" => false,
        "auto" | "on" => {
            hrafnspan_vdd::parse_mode(&args.virtual_display_mode)?;
            true
        }
        other => anyhow::bail!("未知 --virtual-display 取值: {other}（off/auto/on）"),
    };

    let single_session = parse_switch("--single-session", &args.single_session)?;
    let input_mode = InputMode::parse(&args.input)?;
    // 虚拟 HID 的模式只解析不动作：真正启动进程是在会话建立时（见下面 6904 附近），
    // 没有控制端连着的时候不该有一个常驻的 VIIPER 在跑。
    let hid_mode = hid_input::HidMode::parse(&args.hid_input)?;
    let clipboard_enabled = parse_switch("--clipboard", &args.clipboard)?;
    let file_enabled = parse_switch("--file-transfer", &args.file_transfer)?;
    let allow_pull = parse_switch("--allow-pull", &args.allow_pull)?;
    let retransmit_enabled = parse_switch("--retransmit", &args.retransmit)?;
    let crash_report_enabled = parse_switch("--crash-report", &args.crash_report)?;
    let fec_enabled = parse_switch("--fec", &args.fec)?;
    // 改显示器模式默认关闭：它是唯一会改变被控端物理状态的开关。
    let display_mode_enabled = parse_switch("--display-mode", &args.display_mode)?;
    // 开局给一层基础保护（8 片一组），控制端数到真实丢包率后再调强弱：
    // 一上来就关闭的话，第一个关键帧遇上抖动就已经花屏了，而丢包率统计要等一个窗口。
    // --fec off 表示"这个功能不用"：不声明能力位，控制端也不会下发强度。
    let fec_group = Arc::new(AtomicU8::new(if fec_enabled {
        hrafnspan_proto::FEC_BLOCK as u8
    } else {
        0
    }));
    if fec_enabled {
        info!(
            block = hrafnspan_proto::FEC_BLOCK,
            "QUIC datagram 前向纠错已启用（每组分片补一个校验片）"
        );
    }
    let audio_mode = AudioMode::parse(&args.audio)?;
    let voice_enabled = parse_switch("--voice-play", &args.voice_play)?;

    let data_dir = args.data_dir.clone().unwrap_or_else(default_data_dir);
    // 文件默认落在数据目录下的 recv：用户装完就知道去哪找，不需要额外配置。
    let recv_dir = args
        .recv_dir
        .clone()
        .unwrap_or_else(|| data_dir.join("recv"));
    if file_enabled {
        std::fs::create_dir_all(&recv_dir)
            .with_context(|| format!("创建接收目录失败: {}", recv_dir.display()))?;
        info!(dir = %recv_dir.display(), "文件接收入口已就绪");
    }
    let mut auth = auth::AuthContext::load(&data_dir, args.pair_code.clone(), !args.no_auth)
        .context("初始化鉴权失败")?;
    // --pair-each-time：不信任已记住的设备，每次连接都要配对码。
    if args.pair_each_time {
        auth.set_pair_each_time(true);
        if auth.enabled() && auth.active_pair_code().is_none() {
            warn!("已要求每次连接都配对，但当前没有有效配对码：重启被控端拿新码，否则谁也连不上");
        } else {
            info!("已要求每次连接都配对（已授权设备不再免码）");
        }
    }
    if auth.enabled() {
        match auth.active_pair_code() {
            Some(code) => {
                info!(%code, pair_each_time = auth.pair_each_time(), device = %hex_bytes(&auth.device_id()), "配对码（10 分钟内有效，配对成功后即可免码连接）")
            }
            None => info!(device = %hex_bytes(&auth.device_id()), "未设置配对码，只接受已授权设备"),
        }
    } else {
        warn!("鉴权已关闭（--no-auth），任何能连上本端口的人都可以控制本机");
    }
    // 从这里起鉴权状态要被账号模式的后台线程共享（应答会话后给对端免码），
    // 所以装进 Arc：下面所有 auth.xxx() 调用都不用改，方法调用会自动解引用。
    let auth = Arc::new(auth);

    // TLS 身份落在数据目录里复用；换机器或删目录会生成新证书，
    // 已经固定过指纹的控制端会因此报错——这是有意的，逼用户确认一次。
    let tls_mode = args.tls.clone();
    let transport = Transport::parse(&args.transport)?;
    anyhow::ensure!(
        !args.broker_channel
            || (helper_enabled
                && tls_mode == "on"
                && transport == Transport::Tcp
                && !args.no_auth
                && !args.pair_each_time),
        "服务会话代理需要 helper、TCP、强制 TLS 与设备鉴权"
    );
    let tls_identity = if tls_mode == "off" {
        None
    } else {
        Some(TlsIdentity::load_or_create(&data_dir.join("tls")).context("初始化 TLS 证书失败")?)
    };
    if let Some(identity) = &tls_identity {
        auth.set_tls_certificate(identity.fingerprint, matches!(transport, Transport::Quic));
    }
    let tls_server_cfg = match &tls_identity {
        Some(id) => {
            let cfg = hrafnspan_tls::server_config(id).context("构建 TLS 服务端配置失败")?;
            info!(
                fingerprint = %hrafnspan_tls::fingerprint_short(&id.fingerprint),
                mode = %tls_mode,
                "TLS 已就绪（这是证书标识；信任与连接码用的是设备公钥指纹）"
            );
            Some(cfg)
        }
        None => {
            warn!("TLS 已关闭（--tls off），画面与输入在网络上明文可见");
            None
        }
    };

    anyhow::ensure!(
        args.offline_offer.is_none()
            || (matches!(transport, Transport::Quic) && args.relay.is_none()),
        "离线配对需要 --transport quic，且不能同时配置中继"
    );
    let mut offline_controller = None;
    let cc = hrafnspan_quic::Congestion::parse(&args.cc)
        .ok_or_else(|| anyhow::anyhow!("--cc 只能是 bbr / cubic / reno，收到 {}", args.cc))?;
    if transport == Transport::Quic {
        info!(cc = cc.as_str(), "QUIC 拥塞控制算法");
    }
    if args.relay.is_some() && transport == Transport::Quic {
        anyhow::bail!("--relay 只承载 TCP + TLS；QUIC 走 UDP，无法经中继（去掉 --transport quic）");
    }
    let relay_token = resolve_relay_token(args.relay_token.clone())?;
    let account_cfg = parse_account_args(&args)?;
    let account_login = if args.relay.is_none() {
        account_cfg.as_ref().and_then(login_for_account)
    } else {
        None
    };
    // 预登录留给账号线程复用：2FA 的 TOTP 码只能用一次，不能再登录一遍。
    let account_login_client = account_login.map(|login| login.client);
    let acceptor = match (&args.relay, transport) {
        (Some(relay_addr), _) => {
            let room = match (&args.room, args.room_from_device) {
                (Some(room), false) => room.clone(),
                (None, true) => {
                    let pubkey = auth.public_key();
                    hrafnspan_relay::device_room(&pubkey)
                }
                (None, false) => {
                    anyhow::bail!(
                        "--relay 需要 --room（两端约定）或 --room-from-device（按设备公钥派生）"
                    )
                }
                (Some(_), true) => {
                    anyhow::bail!("--room 与 --room-from-device 只能选一个")
                }
            };
            hrafnspan_relay::validate_room(&room)
                .map_err(|e| anyhow::anyhow!("中继房间名非法: {e}"))?;
            info!(relay = %relay_addr, %room, capture = %args.capture, input = ?input_mode, "agent 就绪（中继），等待控制端配对");
            Acceptor::Relay {
                addr: relay_addr.clone(),
                cc,
                room,
                relay_token: relay_token.clone(),
                tls: tls_server_cfg.clone(),
                require_tls: tls_mode == "on",
                identity: tls_identity.clone().map(Arc::new),
                punch: match args.stun.clone() {
                    Some(stun) => {
                        let mut cfg = hrafnspan_relay::PunchConfig::with_stun(stun);
                        if let Some(alt) = args.stun_alt.clone() {
                            cfg = cfg.with_stun_alt(alt);
                        }
                        if let Some(raw) = args.punch_extra.as_deref() {
                            cfg.extra = hrafnspan_punch::parse_extra_list(raw)
                                .map_err(|e| anyhow::anyhow!("--punch-extra 条目无效: {e}"))?;
                        }
                        cfg.physical_only = args.physical_only;
                        cfg.relay_token = relay_token.clone();
                        Some(cfg)
                    }
                    None => {
                        // 没开打洞却填了额外出口：地址本身没错，只是这条路用不上，
                        // 提示一句比静默忽略好（用户会以为自己填的生效了）。
                        if args.punch_extra.is_some() {
                            warn!("--punch-extra 只在 --stun 生效时使用，本次忽略");
                        }
                        None
                    }
                },
            }
        }
        (None, Transport::Tcp) => {
            // 端口被占时只说"监听失败"等于让用户自己去 netstat：面板上那一行字
            // 是唯一的线索，所以这里按 AddrInUse 补上"是谁占的、该怎么办"。
            let listener = Listener::bind(&args.listen).await.map_err(|e| match &e {
                hrafnspan_transport::TransportError::Io(io)
                    if io.kind() == std::io::ErrorKind::AddrInUse =>
                {
                    anyhow::anyhow!(
                        "监听失败：{} 已被占用（多半是另一个 Hrafnspan 被控端或它的残留进程）；请先关掉那个进程，或在「设置 → 被控」里换一个监听端口",
                        args.listen
                    )
                }
                _ => anyhow::Error::new(e).context("监听失败"),
            })?;
            let addr = listener.local_addr().context("取本地地址失败")?;
            info!(%addr, capture = %args.capture, input = ?input_mode, "agent 就绪（TCP），等待控制端连接");
            // 监听成功后才谈放行：端口都没绑上时查规则没有意义，而且用户换端口重启
            // 会留下一堆指向错端口的规则。自检在后台线程里跑，不拖慢接受连接。
            firewall_hint::audit_async(addr, firewall_hint::proto_for(false));
            Acceptor::Tcp {
                listener,
                quic: if args.transport == "auto" && !args.broker_channel {
                    tls_identity.as_ref().and_then(|identity| {
                        match hrafnspan_quic::server_endpoint_with(addr, identity, cc) {
                            Ok(endpoint) => {
                                firewall_hint::audit_async(addr, firewall_hint::proto_for(true));
                                info!(%addr, "QUIC and TCP listeners ready (auto)");
                                Some(endpoint)
                            }
                            Err(error) => {
                                warn!(%error, "QUIC listener unavailable; keeping TCP");
                                None
                            }
                        }
                    })
                } else {
                    None
                },
                tls: tls_server_cfg.clone(),
                require_tls: tls_mode == "on",
            }
        }
        (None, Transport::Quic) => {
            // QUIC 必须加密：没有证书就没法握手，所以这里强制要求身份存在。
            let identity = tls_identity
                .as_ref()
                .context("QUIC 必须加密，不能同时使用 --tls off（请去掉或改成 on/auto）")?;
            let addr: std::net::SocketAddr = args
                .listen
                .parse()
                .with_context(|| format!("QUIC 监听地址必须写成 ip:port，收到: {}", args.listen))?;
            let endpoint = if let Some(offer_path) = args.offline_offer.clone() {
                let return_path = args.offline_return.clone().context("缺少回传码路径")?;
                let stun = args.stun.clone().context("缺少 STUN 地址")?;
                let stun_alt = args.stun_alt.clone();
                let auth = Arc::clone(&auth);
                let timeout = Duration::from_secs(args.offline_timeout_secs);
                let extra = hrafnspan_punch::parse_extra_list(
                    args.punch_extra.as_deref().unwrap_or_default(),
                )
                .map_err(|error| anyhow::anyhow!("手填出口无效: {error}"))?;
                let bind = if args.physical_only {
                    let iface = hrafnspan_punch::physical_iface()
                        .context("找不到可用物理网卡，取消离线打洞")?;
                    std::net::SocketAddr::new(iface.ip.into(), addr.port())
                } else {
                    addr
                };
                let prepared = tokio::task::spawn_blocking(move || {
                    offline::prepare(
                        auth,
                        bind,
                        &stun,
                        &offer_path,
                        &return_path,
                        timeout,
                        &extra,
                        stun_alt.as_deref(),
                    )
                })
                .await
                .context("离线配对任务失败")??;
                offline_controller = Some(prepared.controller);
                hrafnspan_quic::server_endpoint_on_with(prepared.socket, identity, cc)
                    .context("在离线打洞套接字上建立 QUIC 失败")?
            } else {
                hrafnspan_quic::server_endpoint_with(addr, identity, cc)
                    .context("建立 QUIC 监听失败")?
            };
            let bound = endpoint.local_addr().context("取 QUIC 本地地址失败")?;
            info!(
                %bound,
                capture = %args.capture,
                input = ?input_mode,
                fingerprint = %hrafnspan_tls::fingerprint_short(&identity.fingerprint),
                "agent 就绪（QUIC），等待控制端连接"
            );
            firewall_hint::audit_async(bound, firewall_hint::proto_for(true));
            Acceptor::Quic { endpoint }
        }
    };

    // 这条进程是"经中继等人连"还是"本地监听"：决定退避按什么记（见 auth::PairingGuard）。
    if args.broker_channel {
        helper
            .as_ref()
            .context("缺少服务控制面")?
            .enable_session_broker(
                auth.clone(),
                tls_identity.as_ref().context("缺少 TLS 身份")?.fingerprint,
            )
            .await?;
    }

    // ---- UPnP / NAT-PMP（--upnp，默认关）----
    // 放在账号/presence 之前：映射在后台任务里做，presence 每轮心跳读快照，第一轮抢不到也不丢端点；开关 off 时零网络副作用。
    let upnp_enabled = parse_switch("--upnp", &args.upnp)?;
    let listen_loopback_only = args
        .listen
        .parse::<std::net::SocketAddr>()
        .map(|addr| addr.ip().is_loopback())
        .unwrap_or(false);
    let upnp = if upnp_enabled {
        match direct_upnp::mapping_target(
            acceptor.local_port(),
            acceptor.upnp_proto(),
            listen_loopback_only,
        ) {
            Ok((port, proto)) => direct_upnp::spawn(port, proto),
            Err(reason) => {
                warn!(
                    event = "upnp_unavailable",
                    reason = reason,
                    "本次不建立端口映射（--upnp 只在直连监听且监听地址非回环时适用）"
                );
                direct_upnp::Shared::default()
            }
        }
    } else {
        direct_upnp::Shared::default()
    };

    // 安全桌面（UAC）采集能力：只有提权服务装好并在运行时才可用，缺失时提示一次。
    info!("{}", secure_helper::describe_state());

    // ---- 账号模式（信令服务器会合）----
    // 只把「本机在哪能被连上」告诉服务器；数据面仍是上面的 Acceptor，登录/注册在启动时做完，配置错误必须当场报错。
    // 设备名：--device-name 优先（与服务端设备列表一致），否则主机名，最后兜底「这台电脑」；只用于显示，可能是中文。
    let device_name = hello_ack_device_name(account_cfg.as_ref());
    // 账号上报是启动时一次性发给服务端的；UPnP 映射通常还要 1–3 秒才完成。
    // 这里最多等 5 秒，让公网端点赶上第一次 hello；等不到就按内网地址启动，
    // 绝不让一个不存在的网关拖住被控端。--upnp 关闭或只监听回环时完全不等待。
    let account_waited_upnp = upnp_enabled
        && !listen_loopback_only
        && acceptor.local_port().is_some()
        && account_cfg.is_some();
    let account_upnp = if account_waited_upnp {
        wait_for_upnp_snapshot(&upnp, Duration::from_secs(5)).await
    } else {
        None
    };
    let network_settings =
        network_settings::RuntimeNetwork::new(network_settings::NetworkSettings {
            stun: args
                .stun
                .clone()
                .unwrap_or_else(|| hrafnspan_punch::invitation::ACCOUNT_STUN.into()),
            stun_alt: args.stun_alt.clone(),
            physical_only: args.physical_only,
            extra: hrafnspan_punch::parse_extra_list(
                args.punch_extra.as_deref().unwrap_or_default(),
            )
            .map_err(anyhow::Error::msg)?,
        });
    let (account_udp_tx, mut account_udp_rx) = tokio::sync::mpsc::channel(2);
    let account = match account_cfg {
        Some(cfg) => {
            if let Some(mapped) = account_upnp.as_ref() {
                info!(
                    event = "upnp_account_endpoint",
                    addr = %mapped.addr,
                    "UPnP 公网端点将随账号候选地址一起上报"
                );
            }
            let candidates = with_upnp_addr(
                account_candidates(acceptor.local_port(), &args.listen)?,
                account_upnp.clone(),
                hrafnspan_signal::account::MAX_CANDIDATES,
            );
            let report_addrs = with_upnp_addr(
                account_report_addrs(acceptor.local_port(), &args.listen),
                account_upnp.clone(),
                hrafnspan_signal::account::MAX_REPORT_ADDRS,
            );
            info!(
                event = "account_start",
                route = "account",
                base = %cfg.base,
                device_name = %cfg.device_name,
                candidates = %candidates.join(","),
                report_count = report_addrs.len(),
                "账号模式已启用，正在登录信令服务器"
            );
            let uses_saved_session = cfg.session_file.is_some();
            let handle = account::start(
                cfg,
                Arc::clone(&auth),
                auth.public_key(),
                candidates,
                report_addrs,
                account_login_client,
                acceptor
                    .local_port()
                    .map(|local_port| account::RelayBridge {
                        runtime: tokio::runtime::Handle::current(),
                        local_port,
                        udp: if matches!(&acceptor, Acceptor::Tcp { .. })
                            && !args.no_auth
                            && !args.broker_channel
                        {
                            tls_identity.clone().map(|identity| account::UdpAcceptor {
                                sender: account_udp_tx,
                                identity: Arc::new(identity),
                                congestion: cc,
                                network: network_settings.clone(),
                            })
                        } else {
                            None
                        },
                    }),
            );
            match handle {
                Ok(handle) => {
                    info!(
                        event = "account_worker_started",
                        route = "account",
                        "账号被控端后台任务已启动"
                    );
                    Some(handle)
                }
                Err(error) if uses_saved_session => {
                    warn!(event = "account_start_failed", error = %error, "账号上线失败，继续提供直连");
                    None
                }
                Err(error) => return Err(error).context("账号模式启动失败"),
            }
        }
        None => None,
    };

    // ---- 连接码（配对模式的手工会合点）----
    // 打印一次就够，有效期由 DEFAULT_TTL_SECS 决定；同时写 stdout 一行 LINK_CODE=...，让冒烟脚本不必解析日志格式。
    let link_code_enabled = parse_switch("--link-code", &args.link_code)?;
    // 连接码只打印一次时 UPnP 映射通常还没完成：--upnp 且非回环时等一个有界时间（账号模式已等过就不再重复）。
    let link_upnp = if link_code_enabled
        && upnp_enabled
        && !listen_loopback_only
        && acceptor.local_port().is_some()
    {
        if account_waited_upnp {
            account_upnp.clone()
        } else {
            wait_for_upnp_snapshot(&upnp, Duration::from_secs(5)).await
        }
    } else {
        None
    };
    if link_code_enabled {
        if let Some(port) = acceptor.local_port() {
            // 只监听回环时（单机调试、或刻意不暴露到局域网），码里必须给 127.0.0.1：
            // local_ipv4_addrs 故意跳过回环，照默认路径生成的码在本机都连不上。
            let loopback_only = args
                .listen
                .parse::<std::net::SocketAddr>()
                .map(|addr| addr.ip().is_loopback())
                .unwrap_or(false);
            let generated = if loopback_only {
                hrafnspan_linkcode::generate_with_endpoints(
                    &auth.public_key(),
                    vec![hrafnspan_proto::linkcode::LinkEndpoint::V4(
                        [127, 0, 0, 1],
                        port,
                    )],
                    hrafnspan_linkcode::DEFAULT_TTL_SECS,
                )
            } else if parse_switch("--link-code-loopback", &args.link_code_loopback)? {
                // 末尾补一个回环候选：移动端用 adb reverse / 端口转发时，码里的
                // 局域网地址手机根本连不到，回环才是唯一通路。放最后不挤占真实地址。
                let endpoints = link_code_endpoints_with_upnp(
                    hrafnspan_discovery::local_ipv4_addrs(),
                    port,
                    true,
                    link_upnp.as_ref(),
                );
                hrafnspan_linkcode::generate_with_endpoints(
                    &auth.public_key(),
                    endpoints,
                    hrafnspan_linkcode::DEFAULT_TTL_SECS,
                )
            } else if link_upnp.is_some() {
                // 有公网映射时不能走 hrafnspan_linkcode::generate：它只取内网地址，
                // 跨网用户抄到的码里没有可达端点。这里预留一格给 UPnP 公网地址。
                let endpoints = link_code_endpoints_with_upnp(
                    hrafnspan_discovery::local_ipv4_addrs(),
                    port,
                    false,
                    link_upnp.as_ref(),
                );
                hrafnspan_linkcode::generate_with_endpoints(
                    &auth.public_key(),
                    endpoints,
                    hrafnspan_linkcode::DEFAULT_TTL_SECS,
                )
            } else {
                hrafnspan_linkcode::generate(
                    &auth.public_key(),
                    port,
                    hrafnspan_linkcode::DEFAULT_TTL_SECS,
                )
            };
            if let Some(mapped) = link_upnp.as_ref() {
                info!(
                    event = "link_code_upnp",
                    addr = %mapped.addr,
                    "连接码包含 UPnP 公网端点"
                );
            }
            match generated {
                Ok(code) => {
                    let (signed_text, _) = auth.signed_invitation(&code.code, false)?;
                    info!(
                        event = "link_code",
                        port,
                        ttl_secs = hrafnspan_linkcode::DEFAULT_TTL_SECS,
                        "连接码（{} 秒内有效，抄到控制端即可连接，不必记 IP）",
                        hrafnspan_linkcode::DEFAULT_TTL_SECS
                    );
                    println!("LINK_CODE={}", signed_text);
                }
                Err(err) => warn!(event = "link_code_failed", error = %err, "生成连接码失败"),
            }
        } else {
            // 中继模式：本机没有对外监听端口，v1 连接码也装不下"中继地址 + 房间名"
            // （码里只有 IP 候选，见 hrafnspan-proto 的 linkcode 帧格式）。给一个连不上的码
            // 比不给更坏，所以明确说清用户真正要填的两样东西。
            match args.relay.as_deref() {
                Some(relay) => {
                    let room = args.room.as_deref().unwrap_or("");
                    // tracing 的字段必须写成 key = value，不能像函数参数那样省掉键。
                    warn!(
                        event = "link_code_skipped",
                        relay = relay,
                        room = room,
                        "中继模式不提供连接码（码里只能装直连 IP）：请在控制端填中继地址 {} 与房间名 {}，两者都要一致",
                        relay,
                        room
                    )
                }
                None => warn!(
                    event = "link_code_skipped",
                    "没有对外监听端口，无法生成连接码（请检查 --listen）"
                ),
            }
        }
    }

    // ---- 局域网广播 ----
    // 信标里带名字、端口与设备指纹：指纹让对端换 IP/端口后仍认出同一台机器，连接仍走完整 TLS/鉴权。
    // 指纹必须与连接码、信任列表同一算法：SHA-256(设备公钥) 前 8 字节（hrafnspan_linkcode::fingerprint_of），不能用 TLS 证书 DER。
    let discovery_fp_bytes = hrafnspan_linkcode::fingerprint_of(&auth.public_key());
    let discovery_fp = Some(discovery_fp_bytes);
    let discovery_fp_text = hrafnspan_linkcode::short_fingerprint(&discovery_fp_bytes);

    let _announcer = {
        let discover_on = parse_switch("--discover", &args.discover)?;
        let bind_port = if args.relay.is_some() {
            // 中继模式下本机没有对外监听端口，广播出去也连不上。
            None
        } else {
            args.listen
                .parse::<std::net::SocketAddr>()
                .ok()
                .map(|a| a.port())
        };
        match (discover_on, bind_port) {
            (true, Some(port)) if port != 0 => {
                let name = args
                    .discover_name
                    .clone()
                    .or_else(|| std::env::var("COMPUTERNAME").ok())
                    .unwrap_or_else(|| "hrafnspan-agent".to_string());
                match hrafnspan_discovery::announce_with_fingerprint(
                    name.clone(),
                    port,
                    discovery_fp,
                ) {
                    Ok(a) => {
                        info!(
                            event = "discover",
                            name = %name,
                            port,
                            fingerprint = %discovery_fp_text,
                            "已开始局域网广播（控制端可扫描发现）"
                        );
                        Some(a)
                    }
                    Err(e) => {
                        warn!(error = %e, "局域网广播启动失败，不影响手动连接");
                        None
                    }
                }
            }
            (true, _) => {
                debug!("监听端口未知或为 0，跳过局域网广播");
                None
            }
            (false, _) => None,
        }
    };

    // ---- mDNS（可选补充通道）----
    // 与广播共用名字与端口：控制端无论从哪条通道发现，看到的都是同一台设备。
    let _mdns = {
        let mdns_on = parse_switch("--mdns", &args.mdns)?;
        let port = args
            .listen
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|a| a.port())
            .filter(|p| *p != 0);
        match (mdns_on, port, args.relay.is_some()) {
            (true, Some(port), false) => {
                let name = args
                    .discover_name
                    .clone()
                    .or_else(|| std::env::var("COMPUTERNAME").ok())
                    .unwrap_or_else(|| "hrafnspan-agent".to_string());
                match hrafnspan_discovery::mdns::advertise(&name, port) {
                    Ok(a) => {
                        info!(
                            event = "mdns",
                            name = %name,
                            port,
                            fullname = a.fullname(),
                            "已注册 mDNS 服务（广播被挡时仍可被发现）"
                        );
                        Some(a)
                    }
                    Err(e) => {
                        // 组播被防火墙挡住很常见，降级到广播即可，不该影响启动。
                        warn!(error = %e, "mDNS 注册失败，继续用局域网广播");
                        None
                    }
                }
            }
            (true, _, true) => {
                debug!("中继模式下没有对外监听端口，跳过 mDNS");
                None
            }
            (true, None, _) => {
                debug!("监听端口未知或为 0，跳过 mDNS");
                None
            }
            (false, _, _) => None,
        }
    };

    // 发现查询应答器：广播在「PC 开热点」「AP 开客户端隔离」的拓扑里到不了对端
    // （热点本质是 NAT，宿主发出的广播不会转发给客户端），但控制端主动发的查询
    // 能单播过来、这里单播回去。端口被占用（同机另一个 agent）只记一条日志。
    let _query_responder = {
        let discover_on = parse_switch("--discover", &args.discover)?;
        let port = args
            .listen
            .parse::<std::net::SocketAddr>()
            .ok()
            .map(|a| a.port())
            .filter(|p| *p != 0);
        match (discover_on, port, args.relay.is_some()) {
            (true, Some(port), false) => {
                let name = args
                    .discover_name
                    .clone()
                    .or_else(|| std::env::var("COMPUTERNAME").ok())
                    .unwrap_or_else(|| "hrafnspan-agent".to_string());
                match hrafnspan_discovery::respond_to_queries_with_fingerprint(
                    name,
                    port,
                    discovery_fp,
                ) {
                    Ok(r) => {
                        info!(event = "discover_query", "已启用发现查询应答（单播回包）");
                        Some(r)
                    }
                    Err(e) => {
                        warn!(error = %e, "发现查询应答未启用（端口被占用？）");
                        None
                    }
                }
            }
            _ => None,
        }
    };

    // ---- presence 上报（无账号会合）----
    // 默认关闭（服务端是第三方、地址由用户填）；开了之后每 60 秒用设备长期私钥签名上报地址与信任列表。
    // 中继模式没有对外监听端口，上报空地址没有意义，干脆不起线程。
    if let Some(url) = parse_presence_url(args.presence.as_deref()) {
        if !valid_presence_url(&url) {
            warn!(
                event = "presence_disabled",
                url = %url,
                "presence 地址必须是 http(s)://，本次不启用"
            );
        } else if let Some(port) = acceptor.local_port() {
            let loopback_only = args
                .listen
                .parse::<std::net::SocketAddr>()
                .map(|addr| addr.ip().is_loopback())
                .unwrap_or(false);
            start_presence_reporter(
                url,
                Arc::clone(&auth),
                data_dir.clone(),
                port,
                loopback_only,
                upnp.clone(),
            );
        } else {
            warn!(
                event = "presence_skipped",
                reason = "no_listen_port",
                "中继模式没有对外监听端口，presence 上报未启动"
            );
        }
    }

    // 本机控制管道：面板要求"断开当前连接"时，只结束会话，不结束进程。
    // 广播（Notify）而不是通道：会话可能一个都没有，也可能只有一个，
    // 广播天然支持"通知所有在等的会话"这个语义。
    let kick = std::sync::Arc::new(tokio::sync::Notify::new());
    // 面板运行期"把这个文件推给控制端"的入口：槽位里放当前会话的推送队列，
    // 会话没起来时是 None（管道会明确回「没有活动会话」，不假装成功）。
    let pipe_push: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::mpsc::Sender<PushBatch>>>> =
        std::sync::Arc::new(std::sync::Mutex::new(None));
    if let Some(name) = args.control_pipe.clone() {
        let kick = std::sync::Arc::clone(&kick);
        // 生成码的上下文：公钥 + 实际监听端口对应的候选地址。与 --link-code
        // 那条路径同一套地址算法，否则面板拿到的码会指向列表里没有的地址。
        let code_ctx = acceptor.local_port().map(|port| {
            let loopback_only = args
                .listen
                .parse::<std::net::SocketAddr>()
                .map(|a| a.ip().is_loopback())
                .unwrap_or(false);
            let endpoints = if loopback_only {
                vec![hrafnspan_proto::linkcode::LinkEndpoint::V4(
                    [127, 0, 0, 1],
                    port,
                )]
            } else {
                let add_loopback =
                    parse_switch("--link-code-loopback", &args.link_code_loopback).unwrap_or(false);
                // 面板“新码”只读启动时的快照：映射若已就绪就带上公网端点，
                // 没就绪也不会为了一个码再阻塞管道。
                link_code_endpoints_with_upnp(
                    hrafnspan_discovery::local_ipv4_addrs(),
                    port,
                    add_loopback,
                    upnp.snapshot().as_ref(),
                )
            };
            std::sync::Arc::new(PipeCodeCtx {
                pubkey: auth.public_key(),
                endpoints,
                auth: Some(Arc::clone(&auth)),
            })
        });
        let push_slot = std::sync::Arc::clone(&pipe_push);
        tokio::spawn(async move {
            control_pipe_loop(name, network_settings, kick, code_ctx, Some(push_slot)).await
        });
    }

    // 选卡信息在这里枚举一次（DXGI + CUDA，首次约 50 ms），让 HelloAck 的能力位判断只剩查表。
    let _ = encoder_adapters();

    // Admission stays live while the desktop is streaming. The input/capture
    // pipeline still has a single owner and is handed over only after teardown.
    let (incoming_tx, mut incoming_rx) = tokio::sync::mpsc::channel(1);
    let incoming_auth = Arc::clone(&auth);
    let _incoming_task = tokio::spawn(async move {
        let mut guard = auth::PairingGuard::default();
        loop {
            let accepted = tokio::select! {
                result = acceptor.accept() => result,
                Some(conn) = account_udp_rx.recv() => Ok(conn),
                _ = incoming_tx.closed() => return,
            };
            let connection = match accepted {
                Ok(connection) => connection,
                Err(error) => {
                    warn!(%error, "接受连接失败，继续等待下一个控制端");
                    tokio::time::sleep(acceptor.retry_delay()).await;
                    continue;
                }
            };
            // Keep QUIC alive until the peer receives a rejected handshake and closes.
            // Dropping its last handle can discard the queued authentication result.
            let rejected_quic = connection.2.clone();
            if let Some(controller) = authenticate_controller(
                connection,
                &incoming_auth,
                &mut guard,
                offline_controller.as_ref(),
            )
            .await
            {
                if incoming_tx.send(controller).await.is_err() {
                    return;
                }
            } else if let Some(connection) = rejected_quic {
                let _ = tokio::time::timeout(Duration::from_secs(1), connection.closed()).await;
            }
        }
    });

    let mut next_controller = None;
    let mut departed_controller: Option<(Vec<u8>, Instant)> = None;
    loop {
        if helper.as_ref().is_some_and(|h| h.stop_requested()) {
            info!(event = "helper_stop", "服务要求停止，helper 退出");
            return Ok(());
        }
        let controller = if let Some(controller) = next_controller.take() {
            Some(controller)
        } else if let Some(h) = &helper {
            let signal = h.stop_signal();
            tokio::select! {
                controller = incoming_rx.recv() => controller,
                _ = signal.notified() => None,
            }
        } else {
            incoming_rx.recv().await
        };
        let Some(IncomingController {
            connection: (mut conn, peer, quic_conn, encrypted, _),
            hello,
            hello_received_at,
        }) = controller
        else {
            return Ok(());
        };
        let account_session = account
            .as_ref()
            .and_then(|handle| handle.on_connected(&peer, &hello.client_pubkey));
        info!(event = "host_connecting", %peer, "正在连接控制端");
        let mut connection_state = HostConnectionState {
            auth: &auth,
            client_id: &hello.client_id,
            public_key: &hello.client_pubkey,
            replaced: false,
        };

        // 剪贴板实例在 HelloAck 之前建好：能力位必须反映「真的能用」，否则控制端会一直等一个永远不来的同步。
        let clipboard_impl = if clipboard_enabled {
            match hrafnspan_clipboard::create() {
                Ok(cb) => {
                    info!(backend = cb.name(), "剪贴板同步已就绪");
                    Some(cb)
                }
                Err(e) => {
                    warn!(error = %e, "剪贴板不可用，本次会话不做剪贴板同步");
                    None
                }
            }
        } else {
            None
        };
        let clipboard_cap = clipboard_impl.is_some();

        // 音频源在 HelloAck 之前建好：能力位必须反映「真的能出声」；回环采集失败（无声卡、被策略禁用）降级为本次没声音。
        let mut audio_source: Option<Box<dyn hrafnspan_audio::AudioSource>> = match audio_mode {
            AudioMode::Off => None,
            AudioMode::Tone => {
                info!("音频来源：合成音调（用于验证链路，不是机器真实声音）");
                Some(Box::new(hrafnspan_audio::tone::Tone::new()))
            }
            AudioMode::Silence => {
                info!("音频来源：全静音（验证 DTX / 语音活动检测开关，不是机器真实声音）");
                match hrafnspan_audio::create_source(hrafnspan_audio::SourceKind::Silence) {
                    Ok(src) => Some(src),
                    Err(e) => {
                        warn!(error = %e, "静音源不可用，本次会话只传画面");
                        None
                    }
                }
            }
            AudioMode::Loopback => {
                match hrafnspan_audio::create_source(hrafnspan_audio::SourceKind::Loopback) {
                    Ok(src) => {
                        info!(backend = src.backend(), "音频采集已就绪");
                        Some(src)
                    }
                    Err(e) => {
                        warn!(error = %e, "音频采集不可用，本次会话只传画面");
                        None
                    }
                }
            }
        };
        let audio_cap = audio_source.is_some();

        // 语音播放端也在 HelloAck 之前建好：能力位必须反映「真的能放」，否则控制端会打开麦克风往放不出来的被控端推流。
        let voice_player = if voice_enabled {
            match VoicePlayer::new(args.voice_dump.as_deref()) {
                Ok(p) => Some(p),
                Err(e) => {
                    warn!(error = %e, "语音播放不可用，本次会话不接收语音");
                    None
                }
            }
        } else {
            None
        };
        let voice_cap = voice_player.is_some();

        let capture_spec = parse_capture_spec(&args, None)?;
        // 切换前的显示模式记在这里；它随会话结束被丢弃，Drop 里恢复原模式。
        let original_display = match capture_spec {
            CaptureSpec::Dxgi { output } => hrafnspan_capture::display::device_name(output).ok(),
            CaptureSpec::Gdi => hrafnspan_capture::display::device_name(0).ok(),
            _ => None,
        };
        let original_display =
            original_display.and_then(
                |name| match hrafnspan_capture::display::ModeRestore::capture(&name) {
                    Ok(saved) => Some(saved),
                    Err(e) => {
                        warn!(error = %e, "无法记录连接前屏幕配置，本次连接禁止调整显示");
                        None
                    }
                },
            );
        let mode_guard: Arc<std::sync::Mutex<Option<hrafnspan_capture::display::ModeRestore>>> =
            Arc::new(std::sync::Mutex::new(original_display));
        let vdd_ondemand = capture_vdd::OnDemand::new(virtual_display_enabled);
        // Explicit host permission enables native modes. The per-connection restore guard
        // checkpoints the original topology before changes; capture is released and reopened
        // around the display switch. GDI remains read-only.
        let display_mode_supported =
            display_mode_enabled && !matches!(capture_spec, CaptureSpec::Gdi);
        // 尺寸先算、不建复制接口：接口建好后空转约 2 秒再取第一帧必定 ACCESS_LOST（0x887A0026），且此后进程内重建全部失败；
        // 握手往返 + 编码器初始化正好是两秒量级，所以复制接口留到最后才建。
        let (w, h) = capture_size(&capture_spec)?;
        if let CaptureSpec::Dxgi { output } = capture_spec {
            if let Ok(list) = hrafnspan_capture::dxgi::list_outputs() {
                info!(
                    count = list.len(),
                    outputs = %list.iter().map(|o| o.describe()).collect::<Vec<_>>().join(" | "),
                    "可用显示器"
                );
            }
            info!(output, width = w, height = h, "采集显示器")
        }
        // 文本与键鼠共用注入器：off 模式下两者都不该声明能力。
        let input_cap = !matches!(input_mode, InputMode::Off);
        // 触摸/笔的能力位按「后端真的建得起来」声明：老系统没有 CreateSyntheticPointerDevice 时声明了，控制端会一直发注定失败的事件。
        // 这里真建一次再销毁（毫秒级），比猜系统版本可靠；dry-run 不碰输入栈，只在 real 模式下探测。
        let touch_pen = if matches!(input_mode, InputMode::Real) {
            Some(hrafnspan_input::touch_pen_availability())
        } else {
            None
        };
        let (touch_ready, pen_ready) = touch_pen
            .as_ref()
            .map(|p| (p.touch_ready(), p.pen_ready()))
            .unwrap_or((false, false));
        if let Some(probe) = &touch_pen {
            info!(
                event = "touch_injector",
                ready = touch_ready,
                pen = pen_ready,
                reason = probe.reason().unwrap_or("ok"),
                "触摸/手写笔注入能力探测"
            );
        }
        // 光标同步：off 时连能力位都不声明，控制端就不会等这条消息。
        let cursor_enabled = parse_switch("--cursor", &args.cursor)?;
        // H.265 能力位：静态判断（后端选路 + 显卡在 CUDA 里可见），握手阶段不建探针会话；
        // 真建会话的结论留给 StartStream，失败发 Notice 回落 H.264。
        let hevc_capability = codec_hevc_capability(&args);
        info!(
            event = "codec_hevc_capability",
            ready = hevc_capability.ready,
            source = "static",
            detail = %hevc_capability.detail,
            "H.265 能力位按静态判断声明（握手阶段不建探针会话）"
        );
        let hello_ack = Message::HelloAck(HelloAck {
            protocol_version: hrafnspan_proto::PROTOCOL_VERSION,
            server_name: format!("hrafnspan-agent {}", hrafnspan_common::version()),
            // server_name 是「这是什么程序」，device_name 是「这是哪台机器」：
            // 前者给排查用，后者给设备列表显示用。
            device_name: device_name.clone(),
            session_id: windows_session_id,
            width: w as u16,
            height: h as u16,
            caps: (if auth.enabled() { 0 } else { CAP_NO_AUTH })
                | if clipboard_cap {
                    CAP_CLIPBOARD | CAP_CLIPBOARD_IMAGE | CAP_CLIPBOARD_FILES
                } else {
                    0
                }
                | if file_enabled {
                    // FileWritten 不是"能传文件"，而是"我会回报最终落盘路径"：
                    // 接收侧会因重名改名，发送侧不知道真实名字就没法把它写进对端剪贴板。
                    // CAP_PULL 不是"能传文件"，而是"我允许你点名要文件"（默认关）。
                    CAP_FILE_TRANSFER
                        | CAP_FILE_TREE
                        | CAP_FILE_WRITTEN
                        | if allow_pull { CAP_PULL } else { 0 }
                } else {
                    0
                }
                // 关键帧请求总是支持：它只影响下一次编码，不会引入新状态。
                | CAP_KEYFRAME_REQUEST
                // 只表示"看得懂 SetBitrate"，能否生效取决于编码器，见编码器日志 applied=。
                | CAP_BITRATE_CONTROL
                // 重传靠发送历史；--retransmit off 时干脆不声明，控制端就会直接走关键帧路径。
                | if retransmit_enabled { CAP_RETRANSMIT } else { 0 }
                // 音频只由被控端声明：控制端据此决定要不要先备解码器与播放设备。
                | if audio_cap { CAP_AUDIO } else { 0 }
                // 语音是反方向：控制端能把麦克风声音推上来，被控端负责播放。
                | if voice_cap { CAP_VOICE } else { 0 }
                // 只有 DXGI 能换输出；合成源不声明，控制端也就不会发 SetOutput。
                | if capture_spec.can_switch_output() { CAP_OUTPUT_SELECT } else { 0 }
                // 编码耗时总是能报：它只是被控端侧的观测数据，不改变任何行为。
                | CAP_ENCODER_STATS
                | hrafnspan_proto::CAP_MANAGEMENT | hrafnspan_proto::CAP_STREAM_SETTINGS
                // 报告要不要收由控制端决定：它不声明，这份能力位就不会被用到。
                | if crash_report_enabled { CAP_CRASH_REPORT } else { 0 }
                // FEC 只在 datagram 上有意义：TCP 分片是一次顺序写，没有"丢一个包"
                // 这种事，声明了反而会让控制端白发 SetFec。--fec off 同理不声明：
                // 声明了控制端就会在丢包时把强度加回来，等于 --fec off 无效。
                | if quic_conn.is_some() && fec_enabled { CAP_FEC_CONTROL } else { 0 }
                | CAP_FPS_CONTROL
                // 文本注入需要注入器：--input off 时不声明，控制端就不会发 35 号消息。
                | if input_cap { CAP_INPUT_TEXT } else { 0 }
                // 改显示器模式：默认关闭、或采集的是物理屏（DXGI）时都不声明，
                // 控制端就不会发请求（也就不会看到"被拒绝"）。理由见 display_mode_supported 的注释。
                | if display_mode_supported { CAP_DISPLAY_MODE } else { 0 }
                // 光标位置/形状：--cursor off 时不声明，控制端就不会期待这两条消息。
                 | if cursor_enabled { CAP_CURSOR_SHAPE } else { 0 }
                 // 动画光标要求控制端能本地循环（否则收到 49 号消息会断连）；
                 // 诊断模式发的是合成白块，不涉及动画。
                 | if cursor_enabled
                     && args.cursor_test == "off"
                     && (hello.caps & CAP_CURSOR_ANIM) != 0
                 {
                     CAP_CURSOR_ANIM
                 } else {
                     0
                 }
                // 显示器列表：合成源也能给（诊断用），DXGI 给真实枚举结果。
                | CAP_OUTPUT_LIST
                // 模式表始终可读：它只是查系统信息，不改任何状态；真正切换仍要
                // display_mode_supported，否则会按「不能改物理屏」明确拒绝。
                | CAP_DISPLAY_MODES
                // H.265：静态判断说本机有 NVENC 候选才声明；不声明控制端就不会请求 H265AnnexB，也就不会「按 HEVC 解 H.264」花屏。
                // 声明了但真建会话失败，在 StartStream 里发 Notice 回落 H.264，并把真实错误原文带给控制端。
                | if hevc_capability.ready { CAP_CODEC_HEVC } else { 0 }
                // 相对鼠标需要真的能注入（--input off 时声明了也只会报错）。
                // 只声明能力，不代表默认开启：控制端要自己切进相对模式才会发这两类事件。
                | if input_cap { CAP_RELATIVE_MOUSE } else { 0 }
                // 触摸/笔：只有后端真的建起来才声明，否则控制端会一直白发事件。
                | if touch_ready { CAP_TOUCH } else { 0 }
                | if pen_ready { CAP_PEN } else { 0 }
                // 会话状态通告：总是提供（锁屏是系统级事实，不依赖任何采集后端）。
                | CAP_SESSION_NOTICE,
            // 身份：控制端要用它核对连接码里的指纹，或做首次配对的 TOFU 记录。
            device_pubkey: auth.public_key().to_vec(),
            device_id: auth.device_id().to_vec(),
        });
        if let Err(e) = conn.send(&hello_ack).await {
            // 对端在 HelloAck 写出去之前就跑了：常见于探测脚本读完端口就关。
            handshake_abandoned(peer, "hello_ack", e);
            continue;
        }
        info!(
            event = "handshake_timing",
            stage = "hello_ack",
            hello_ack_ms = hello_received_at.elapsed().as_millis() as u64,
            "握手计时：HelloAck 已发出"
        );

        // ---- 显示器列表（外壳的选择界面据此显示真实分辨率与主屏标记） ----
        if let Ok(list) = send_output_list(&mut conn, capture_spec).await {
            info!(
                event = "output_list",
                count = list,
                "已把可采集的显示器列表推给控制端"
            );
        }

        // ---- 显示器模式表（控制端的分辨率预设只能来自真实模式） ----
        //
        // 只在对方声明了能力位时才发：老控制端收到 51 号消息会当成未知类型号直接断连。
        if (hello.caps & CAP_DISPLAY_MODES) != 0 {
            match send_display_modes(&mut conn, capture_spec).await {
                Ok(n) => info!(
                    event = "display_modes",
                    outputs = n,
                    "已把显示器模式表推给控制端"
                ),
                Err(e) => debug!(error = %e, "推送显示器模式表失败"),
            }
        }

        // ---- 崩溃报告（先于推流：报告很小，且不该被后面的帧挤掉） ----
        if crash_report_enabled
            && (hello.caps & CAP_CRASH_REPORT) != 0
            && args.max_crash_reports > 0
        {
            let dir = hrafnspan_common::crash::crash_dir("Hrafnspan");
            let pending = hrafnspan_common::crash::list_pending(&dir);
            let mut sent = 0usize;
            for path in pending.iter().take(args.max_crash_reports) {
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default()
                    .to_string();
                let data = match std::fs::read(path) {
                    Ok(d) => d,
                    Err(e) => {
                        warn!(error = %e, file = %name, "读崩溃报告失败，跳过");
                        continue;
                    }
                };
                if data.len() > hrafnspan_proto::MAX_CRASH_BYTES {
                    warn!(file = %name, bytes = data.len(), "崩溃报告超过单条上限，跳过");
                    continue;
                }
                let report = hrafnspan_proto::CrashReport::new(name.clone(), data);
                if let Err(e) = conn.send(&Message::CrashReport(report)).await {
                    warn!(error = %e, "推送崩溃报告失败");
                    break;
                }
                // 发送成功才改名：中途断开时下次连接会重试，而不是永久丢掉。
                match hrafnspan_common::crash::mark_sent(path) {
                    Ok(done) => {
                        sent += 1;
                        info!(event = "crash_report_sent", file = %name, to = %done.display(), "崩溃报告已推给控制端");
                    }
                    Err(e) => warn!(error = %e, file = %name, "标记崩溃报告已上报失败"),
                }
            }
            if sent > 0 {
                info!(event = "crash_report_batch", sent, "崩溃报告上报完成");
            }
        }

        // ---- 启动推流 ----
        // 等 StartStream 同样有读超时：拿到 HelloAck 就不再说话的对端（半死的控制端、只做能力探测的扫描器）不能长期占住槽位。
        let start = match tokio::time::timeout(HANDSHAKE_START_STREAM_TIMEOUT, conn.recv()).await {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => {
                // 对端拿到 HelloAck 后直接断开（探测/取消/崩溃）：只结束这一条连接，不能带走进程。
                handshake_abandoned(peer, "start_stream", e);
                continue;
            }
            Err(_) => {
                handshake_timeout(peer, "start_stream", HANDSHAKE_START_STREAM_TIMEOUT);
                continue;
            }
        };
        let Message::StartStream(StartStream {
            mut codec,
            fps: requested_fps,
            max_kbps: requested_kbps,
        }) = start
        else {
            handshake_abandoned(peer, "start_stream", "首包不是 StartStream");
            continue;
        };
        let fps = requested_fps.min(capture_spec.refresh_limit());
        // 被控端自己的硬上限：先把请求夹到 --max-kbps，后面的发送整形、
        // 编码器码率与 raw 丢帧限速都只认这个夹过的值——只在一处收窄，
        // 才不会出现"日志写着 2 Mbps、实际按 8 Mbps 发"。
        let max_kbps = clamp_kbps(requested_kbps, args.max_kbps);
        if max_kbps < requested_kbps {
            warn!(
                event = "bitrate_capped",
                requested = requested_kbps,
                cap = max_kbps,
                "控制端请求的码率超过本机 --max-kbps 上限，已按上限下发"
            );
            let notice = Notice::new(
                NoticeLevel::Warn,
                NoticeCode::Generic,
                format!(
                    "被控端把码率限制为 {max_kbps} kbps（本机 --max-kbps 上限，控制端请求的是 {requested_kbps} kbps）"
                ),
            );
            if let Err(e) = conn.send(&Message::Notice(notice)).await {
                warn!(error = %e, "发送码率上限通告失败");
            }
        }

        // 首帧计时起点：StartStream 解析完成。之后的一切（按协商建编码器、
        // 建复制接口、首帧编码与发送）都算在 StartStream→首帧里。
        let start_stream_at = Instant::now();
        // 控制端可能在不认识能力位的情况下直接请求 H.265（手写脚本、老外壳）。
        // 编码器编不出来时必须显式回落并在会话里通告，不能静默继续——否则对端
        // 会按 H.265 解析 H.264 码流，表现为花屏而不是"参数不支持"。
        if codec == CodecId::H265AnnexB && !hevc_capability.ready {
            warn!(
                event = "codec_fallback",
                requested = "h265",
                fallback = "h264",
                reason = %hevc_capability.detail,
                "控制端请求 H.265，但本机静态判断没有可用的 HEVC 编码器，回落 H.264"
            );
            let notice = Notice::new(
                NoticeLevel::Warn,
                NoticeCode::Generic,
                format!(
                    "被控端暂不支持 H.265 编码（{}），本次会话已回落到 H.264",
                    hevc_capability.detail
                ),
            );
            if let Err(e) = conn.send(&Message::Notice(notice)).await {
                warn!(error = %e, "发送 H.265 回落通告失败");
            }
            codec = CodecId::H264AnnexB;
        }
        info!(
            event = "host_stream_start",
            ?codec,
            fps,
            requested_fps,
            max_kbps,
            w,
            h,
            "开始推流"
        );

        let _hi_res_timer = HighResTimerGuard::acquire();
        // 发送侧整形：速率给目标码率的 1.5 倍——整形器只该压掉微突发，不能变成码率上限
        // （压到 1.0 倍会把编码器正常的关键帧突发也拖慢，反过来拉低帧率）。
        // 未压缩 BGRA 或没给码率时不整形：那时没有"目标速率"可以依据。
        let pacing_on = parse_switch("--pacing", &args.pacing)?;
        let mut pacer_kbps = max_kbps;
        let mut pacer: Option<hrafnspan_quic::Pacer> = if quic_conn.is_some()
            && codec != hrafnspan_proto::CodecId::RawBgra
            && max_kbps > 0
            && pacing_on
        {
            let rate = max_kbps as u64 * 1000 / 8 * 3 / 2;
            info!(
                event = "pacing",
                rate_bytes_per_s = rate,
                burst_bytes = rate / 40,
                "发送整形已启用（按目标码率的 1.5 倍摊开发）"
            );
            Some(hrafnspan_quic::Pacer::new(rate))
        } else {
            None
        };
        if quic_conn.is_some() && codec == hrafnspan_proto::CodecId::RawBgra {
            warn!(
                bytes = w * h * 4,
                "QUIC 下使用未压缩 BGRA：一帧要拆成上千个 datagram，带宽与 CPU 都不划算；建议 --codec h264"
            );
        }

        // 会话审计：开始时刻与传输方式。结束时追加一行到 <data-dir>/audit/sessions.jsonl，
        // 回答"谁在什么时候连过这台机器"——无人值守机器上日志会轮转、默认还只走 stderr，
        // 出事之后唯一查得到的就是这个小文件（只记元数据，不记画面/输入/文件名）。
        let audit_started_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let audit_start = std::time::Instant::now();
        // 记录"这次连接实际用的传输"，不是配置意图：--tls auto 时同一个被控端
        // 既可能被 TLS 客户端连，也可能被明文客户端连。
        let audit_transport = if quic_conn.is_some() {
            "quic"
        } else if encrypted {
            if args.relay.is_some() {
                "relay+tls"
            } else {
                "tls"
            }
        } else if args.relay.is_some() {
            "relay+tcp"
        } else {
            "tcp"
        };

        let cfg = EncoderConfig {
            width: w,
            height: h,
            fps,
            bitrate_kbps: max_kbps,
        };
        let encoder_backend = EncoderSelection::parse(&args.encoder).ok_or_else(|| {
            anyhow::anyhow!(
                "--encoder 只能是 auto / nvenc / mft / software（hardware 为兼容旧脚本保留），收到 {}",
                args.encoder
            )
        })?;
        let encoder_adapter = parse_encoder_adapter(&args.encoder_adapter)?;
        // 色彩转换位置是进程级策略（见 codec::nvenc::set_gpu_convert 的注释）：
        // 所有会话、包括分辨率变化后的重建都读同一个值，所以要在这里设一次。
        let gpu_convert = match args.gpu_convert.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" | "" => true,
            "off" | "false" | "0" => false,
            other => {
                return Err(anyhow::anyhow!(
                    "--gpu-convert 只能是 on 或 off，收到 {other}"
                ));
            }
        };
        hrafnspan_codec::nvenc::set_gpu_convert(gpu_convert);
        // 重叠是同样口径的进程级策略：每个会话重建编码器时读同一个值。
        let encode_overlap = match args.encode_overlap.trim().to_ascii_lowercase().as_str() {
            "on" | "true" | "1" => true,
            "off" | "false" | "0" | "" => false,
            other => {
                return Err(anyhow::anyhow!(
                    "--encode-overlap 只能是 on 或 off，收到 {other}"
                ));
            }
        };
        hrafnspan_codec::nvenc::set_encode_overlap(encode_overlap);
        let enc = match open_encoder(codec, cfg, encoder_backend, encoder_adapter) {
            Ok(enc) => enc,
            // 能力位说能编、真正建会话却失败（驱动被别的进程占满、会话数上限、
            // 换分辨率后重建失败等）：仍然不能静默换格式，发 Notice 说明错误原文。
            Err(err) if codec == CodecId::H265AnnexB => {
                warn!(
                    event = "codec_fallback",
                    requested = "h265",
                    fallback = "h264",
                    error = %err,
                    "H.265 编码器创建失败，回落 H.264"
                );
                let notice = Notice::new(
                    NoticeLevel::Warn,
                    NoticeCode::Generic,
                    format!("被控端 H.265 编码器创建失败（{err}），本次会话已回落到 H.264"),
                );
                if let Err(e) = conn.send(&Message::Notice(notice)).await {
                    warn!(error = %e, "发送 H.265 回落通告失败");
                }
                codec = CodecId::H264AnnexB;
                open_encoder(codec, cfg, encoder_backend, encoder_adapter)?
            }
            Err(err) => return Err(err),
        };
        // 日志里给出"最终选中哪块卡"的可核对信息：序号 + 名字 + LUID。nvenc 侧还会
        // 自己打一条 event="encoder_adapter"，那条带 cuda 设备号，两边应对得上。
        info!(
            backend = enc.backend_label(),
            preference = encoder_backend.as_str(),
            gpu_convert,
            encode_overlap,
            adapter = encoder_adapter.map(|i| i as i64).unwrap_or(-1),
            adapter_info = %describe_encoder_adapter(encoder_adapter),
            "编码器就绪"
        );

        // 只有双方都声明了 CAP_CLIPBOARD 才建立共享状态；否则这个会话完全不碰剪贴板。
        // 图片单独一位：老控制端只认文本，硬塞图片会让它收到未知消息类型而断连。
        let clipboard_images = clipboard_cap && (hello.caps & CAP_CLIPBOARD_IMAGE) != 0;
        let clipboard_files = clipboard_cap && (hello.caps & CAP_CLIPBOARD_FILES) != 0;
        // 文件落盘路径回报：需要文件传输开启，且对端声明看得懂这条消息。
        let file_written_cap = file_enabled && (hello.caps & CAP_FILE_WRITTEN) != 0;
        // 控制端能不能收文件：文件能力位通常意味着它给了 --recv-dir；拉取（我方作发送方）也要看这一位。
        let peer_files = (hello.caps & CAP_FILE_TRANSFER) != 0;
        let clipboard = if clipboard_cap && (hello.caps & CAP_CLIPBOARD) != 0 {
            clipboard_impl.map(|cb| {
                Arc::new(std::sync::Mutex::new(ClipboardShared {
                    cb,
                    state: hrafnspan_clipboard::SyncState::new(),
                    images: clipboard_images,
                    files: clipboard_files,
                }))
            })
        } else {
            None
        };

        // 诊断开关在读取任务里用：每个文件块后睡一会，便于验证脚本中途掐断连接。
        let file_chunk_delay_ms = args.file_chunk_delay_ms;
        let stats = Arc::new(Stats::new());
        let (tx, mut rx) = tokio::sync::mpsc::channel::<EncodedOut>(2);
        // 控制面通道要先于采集线程建立：采集线程需要它能发"采集不可用/已恢复"通告
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::channel::<Message>(32);
        // helper 模式下把控制通道登记给服务控制面：服务叫停时它往这里投一条 Bye，
        // 正在推流的会话就能立刻收尾，而不是等用户主动断开。
        if let Some(h) = &helper {
            h.attach_control(ctrl_tx.clone());
            h.sample().clients.store(1, Ordering::Relaxed);
        }
        // 重传请求不能当场满足：真正发字节的是发送主循环（独占 writer / QUIC 句柄），读取任务只投递「要补哪几帧」。
        let (resend_tx, mut resend_rx) = tokio::sync::mpsc::channel::<Vec<u32>>(8);
        // 反向推送的文件回执（FileAccept/FileResult/FileCancel）由读取任务转发到这里：
        // 读取任务独占 reader，发送任务独占 ctrl_tx，两边都需要对方的输入。
        let (file_reply_tx, file_reply_rx) = tokio::sync::mpsc::channel::<Message>(16);
        // 运行期的拉取请求（以及对端读得到的启动清单）都投进这个队列：
        // 读取任务不能直接发文件，它不持有 writer。
        let (push_tx, mut push_rx) = tokio::sync::mpsc::channel::<PushBatch>(16);
        // 把这个会话的推送队列挂到控制管道上：面板发 sendfile 时就是往这里投。
        if let Ok(mut g) = pipe_push.lock() {
            *g = Some(push_tx.clone());
        }
        let (reader, writer) = conn.split();
        let mut writer = hrafnspan_transport::PriorityWriter::new(writer);
        let (audio_tx, mut audio_rx) = tokio::sync::mpsc::channel::<Message>(2);
        let audio_writer = writer.clone();
        let audio_forward = AbortTask(tokio::spawn(async move {
            while let Some(message) = audio_rx.recv().await {
                if audio_writer.send(&message).await.is_err() {
                    break;
                }
            }
        }));

        let kf_request = Arc::new(AtomicBool::new(true));
        let peer_keyframe_request = Arc::new(AtomicBool::new(false));
        let report_video_idle = Arc::new(AtomicBool::new(false));
        let target_kbps = Arc::new(AtomicU32::new(max_kbps));
        let target_fps = Arc::new(AtomicU8::new(requested_fps));
        let output_request = Arc::new(AtomicU32::new(u32::MAX));
        let mode_request = Arc::new(AtomicU64::new(0));
        let mode_stage = Arc::new(AtomicU8::new(MODE_IDLE));
        let stage = Arc::clone(&mode_stage);
        let mode_guard_task = Arc::clone(&mode_guard);
        // 静止画面是否跳过编码（逐会话解析：参数解析失败不该让整机退出）。
        let static_skip = parse_switch("--static-skip", &args.static_skip)?;
        let cursor_test = parse_cursor_test(&args.cursor_test)?;
        // ---- 建复制接口：紧挨着采集线程，中间不插任何耗时动作 ----
        // 接口建好后只要空转约 2 秒，第一次 AcquireNextFrame 就返回 0x887A0026（ACCESS_LOST），且进程内重建 5 次全失败。
        // 注入换算比例的事实来源：采集线程每帧写一次编码尺寸，注入器按它把「画面像素」换算成「屏幕像素」。
        let video_dims = Arc::new(hrafnspan_input::VideoDims::new());
        let active_spec = Arc::new(std::sync::Mutex::new(capture_spec));
        let (gx, gy, gw, gh) = capture_spec.frame_geometry();
        let input_geometry = Arc::new(std::sync::RwLock::new(hrafnspan_input::StreamGeometry {
            video_width: w,
            video_height: h,
            screen: hrafnspan_input::VirtualScreen {
                x: gx,
                y: gy,
                width: gw.max(1),
                height: gh.max(1),
            },
        }));
        let gpu_capture = parse_switch("--dxgi-gpu", &args.dxgi_gpu)?;
        let probe = open_capture_for_stream(
            &capture_spec,
            static_skip,
            gpu_capture.then(|| enc.capture_device()).flatten(),
        )?;
        // 安全桌面画面源：采集线程与输入分发共用一个实例（锁内只做探测/转发）。
        let secure_desktop_enabled = parse_switch("--secure-desktop", &args.secure_desktop)?;
        let secure_desktop = Arc::new(std::sync::Mutex::new(secure_stream::SecureDesktop::new(
            secure_stream::current_session(),
            secure_desktop_enabled,
        )));
        let capture_task = {
            let shared = CaptureShared {
                stats: Arc::clone(&stats),
                video_dims: Arc::clone(&video_dims),
                input_geometry: Arc::clone(&input_geometry),
                active_spec: Arc::clone(&active_spec),
                ctrl: ctrl_tx.clone(),
                spec: capture_spec,
                output_request: Arc::clone(&output_request),
                mode_request: Arc::clone(&mode_request),
                mode_stage: Arc::clone(&mode_stage),
                mode_restore: Arc::clone(&mode_guard),
                kf_request: Arc::clone(&kf_request),
                peer_keyframe_request: Arc::clone(&peer_keyframe_request),
                target_kbps: Arc::clone(&target_kbps),
                target_fps: Arc::clone(&target_fps),
                static_skip,
                gpu_capture,
                report_video_idle: Arc::clone(&report_video_idle),
                datagram_video: quic_conn.is_some(),
                auto_scale: args.auto_scale != "off",
                encoder_backend,
                encoder_adapter,
                fake_encode_us: args.fake_encode_us,
                stall_after_secs: args.stall_after_secs,
                pipeline: parse_switch("--pipeline", &args.pipeline)?,
                report_settings: hello.caps & hrafnspan_proto::CAP_STREAM_SETTINGS != 0,
                secure: Arc::clone(&secure_desktop),
            };
            std::thread::Builder::new()
                .name("capture".into())
                .spawn(move || capture_thread(probe, enc, cfg, codec, fps, tx, shared))
                .context("启动采集线程失败")?
        };

        // ---- 安全桌面（UAC）采集通告 ----
        // 采集由 LocalSystem 服务自己完成（它看到安全桌面就派生一次性助手）；这里只把
        // 「又有一张安全桌面截图」转成既有 Notice 发给控制端，服务没装时目录为空、任务空转。
        let _secure_notice =
            secure_helper::spawn_notice_watcher(ctrl_tx.clone(), Duration::from_secs(1));

        // 便携模式（没装被控服务）明确告知一句，而不是让用户对着"锁屏永远是黑屏"猜。
        // 只在策略开启时提示：--secure-desktop off 的机器收到这条只会更困惑。
        if secure_desktop_enabled
            && hrafnspan_elevate::feed::service_state()
                != hrafnspan_elevate::feed::ServiceState::Running
        {
            let _ = ctrl_tx
                .send(Message::Notice(Notice::new(
                    NoticeLevel::Info,
                    NoticeCode::Generic,
                    "未检测到安全桌面服务：管理员窗口与 UAC 支持需以管理员身份运行 hrafnspan-setup.exe --elevation install",
                )))
                .await;
        }

        // ---- 光标线程 ----
        // 与采集线程分开：桌面静止时画面可以被静态跳过，光标却还在动。
        if cursor_enabled {
            let cursor_ctrl = ctrl_tx.clone();
            let cursor_geometry = Arc::clone(&input_geometry);
            let interval = if cursor_test == CursorTest::Off {
                Duration::from_micros(1_000_000 / u64::from(requested_fps.clamp(60, 120)))
            } else {
                // 诊断模式跑快一点，验证脚本不必等太久就攒够样本。
                std::time::Duration::from_millis(20)
            };
            // 只有对端明确说"我能自己播放动画光标"时才取整套帧：
            // 老控制端读到 49 号消息会直接断连（未知类型号），协商过才安全。
            let anim_ok = cursor_test == CursorTest::Off && (hello.caps & CAP_CURSOR_ANIM) != 0;
            std::thread::Builder::new()
                .name("cursor".into())
                .spawn(move || {
                    cursor_thread(cursor_ctrl, cursor_geometry, cursor_test, interval, anim_ok)
                })
                .context("启动光标线程失败")?;
            info!(test = ?cursor_test, "光标同步已启动");
        } else {
            info!("光标同步已关闭（--cursor off），控制端看不到鼠标指针");
        }

        // ---- 音频线程 ----
        // 独立 OS 线程：WASAPI 的 20 ms 节奏与采集/编码线程解耦，
        // 任何一边慢都不该拖另一边（视频掉帧是丢一帧，音频掉包是丢 20 ms）。
        if let Some(src) = audio_source.take() {
            let ctrl = audio_tx.clone();
            let stats_audio = Arc::clone(&stats);
            let kbps = args.audio_kbps;
            let dtx = parse_switch("--audio-dtx", &args.audio_dtx)?;
            if !dtx {
                info!("语音活动检测已关闭（--audio-dtx off）：静音也照常编码，带宽按码率计");
            }
            let fmt = hrafnspan_proto::AudioFormat::new(
                hrafnspan_audio::SAMPLE_RATE,
                hrafnspan_audio::CHANNELS,
            );
            // 参数先于数据：控制端必须拿到 AudioFormat 才能初始化解码器。
            if audio_tx.send(Message::AudioFormat(fmt)).await.is_err() {
                warn!("控制面已关闭，跳过音频");
            } else {
                std::thread::Builder::new()
                    .name("audio".into())
                    .spawn(move || audio_thread(src, ctrl, stats_audio, kbps, dtx))
                    .context("启动音频线程失败")?;
            }
        }

        // ---- 控制面读取任务 ----
        // 注入器按模式构建：off 完全不碰输入栈，dry-run 只记录，real 才提交系统事件
        let mut injector: Option<Box<dyn hrafnspan_input::Injector>> = match input_mode {
            InputMode::Off => None,
            InputMode::DryRun => Some(Box::new(hrafnspan_input::RecordingInjector::new())),
            InputMode::Real => Some(hrafnspan_elevate::desktop_input::wrap(
                hrafnspan_input::create().context("创建输入注入器失败")?,
            )),
        };
        if let Some(inner) = injector.take() {
            injector = Some(Box::new(hrafnspan_input::DynamicDisplayInjector::new(
                inner,
                Arc::clone(&input_geometry),
            )));
        }
        // 虚拟 HID（默认关闭）：会话建立时初始化一次，这里是唯一拉起 VIIPER 的地方；
        // init 在任何失败下都只返回一句状态，不会让会话失败。
        // 顺序：HidFirst 必须在 DynamicDisplayInjector 外面——它要看到原始协议事件（绝对坐标交给内层换算）。
        hid_input::start_background(hid_mode);
        let injector = injector.map(|inner| hid_input::wrap_while_starting(hid_mode, inner));

        // 最外层再包一层「断线释放」：里层（可能是换算/平移层）看到的仍是原始事件。
        // 这里刻意用具体类型而不是 Box<dyn>：收尾时要能直接调 release_all()。
        let mut injector = injector.map(ReleaseOnDrop::new);
        if let Some(inj) = &injector {
            // caps 是 HelloAck 之外的第二手证据：会话日志里能直接看到
            // 「键鼠通了但触摸没通」这种情况，不必去翻能力位。
            let caps = hrafnspan_input::Injector::caps(inj);
            info!(
                backend = inj.backend(),
                touch = caps.touch,
                pen = caps.pen,
                "输入注入器已就绪"
            );
        }

        let vdd_ondemand = Arc::new(Mutex::new(vdd_ondemand));
        let reader_task = {
            let realtime_writer = writer.clone();
            let vdd_ondemand = Arc::clone(&vdd_ondemand);
            let secure_desktop = Arc::clone(&secure_desktop);
            let input_stats = Arc::clone(&stats);
            let ctrl_tx = ctrl_tx.clone();
            let mut reader = reader;
            let reader_clip = clipboard.clone();
            let recv_dir = recv_dir.clone();
            let peer_keyframe_request = Arc::clone(&peer_keyframe_request);
            let target_kbps = Arc::clone(&target_kbps);
            let fec_group = Arc::clone(&fec_group);
            let file_reply_tx = file_reply_tx.clone();
            let mut voice_player = voice_player;
            let management_auth = Arc::clone(&auth);
            let management_id = hello.client_id.clone();
            let management_key = hello.client_pubkey.clone();
            let management_negotiated = hello.caps & hrafnspan_proto::CAP_MANAGEMENT != 0;
            tokio::spawn(async move {
                // 注入器现在是具体类型（收尾要调 release_all），注入方法仍来自 trait。
                use hrafnspan_input::Injector as _;
                // 接收器建在读取任务里：文件写入是同步阻塞的，但块只有 64 KiB，
                // 落地到页缓存通常几十微秒，不值得再开一条线程和队列。
                let mut files = if file_enabled {
                    Some(FileReceiver::new(recv_dir))
                } else {
                    None
                };
                // 发送方在 FileFinish 之前给的摘要；不发就是 None，此时只比长度。
                let mut pending_digest: Option<[u8; 32]> = None;
                let mut prefetched: Option<Result<Message, hrafnspan_transport::TransportError>> =
                    None;
                loop {
                    let received = match prefetched.take() {
                        Some(r) => r,
                        None => reader.recv().await,
                    };
                    let capture_spec = *active_spec.lock().unwrap_or_else(|e| e.into_inner());
                    match received {
                        Ok(Message::Bye) => {
                            // 对端主动挂断：这是明确的结束，半成品没有续传价值，删掉。
                            if let Some(rx) = files.as_mut() {
                                rx.cancel("控制端主动断开");
                            }
                            ctrl_tx.send(Message::Bye).await.ok();
                            break;
                        }
                        Err(e) => {
                            warn!(event = "control_read_failed", error = %e, "控制消息读取失败，结束本次连接");
                            // 连接是被掐断的：保留 .part，控制端重连后能按摘要续传。
                            if let Some(rx) = files.as_mut() {
                                if let Some((path, written)) = rx.abandon() {
                                    debug!(
                                        error = %e,
                                        written,
                                        path = %path.display(),
                                        "连接中断，半成品已保留"
                                    );
                                }
                            }
                            ctrl_tx.send(Message::Bye).await.ok();
                            break;
                        }
                        Ok(Message::FileStartTree(s)) => {
                            pending_digest = None;
                            let reply = match files.as_mut() {
                                Some(rx) => match rx.begin_tree(
                                    s.transfer_id,
                                    &s.dir,
                                    &s.name,
                                    s.size,
                                    s.sha256,
                                ) {
                                    Ok((path, offset)) => {
                                        info!(
                                            event = "file_start_tree",
                                            transfer_id = s.transfer_id,
                                            dir = %s.dir,
                                            name = %s.name,
                                            size = s.size,
                                            offset,
                                            path = %path.display(),
                                            "开始接收文件（带目录）"
                                        );
                                        ctrl_tx
                                            .send(Message::FileAccept(FileAccept::new(
                                                s.transfer_id,
                                                offset,
                                            )))
                                            .await
                                            .ok();
                                        None
                                    }
                                    Err(e) => Some(FileResult {
                                        transfer_id: s.transfer_id,
                                        ok: false,
                                        written: 0,
                                        error: e.to_string(),
                                    }),
                                },
                                None => Some(FileResult {
                                    transfer_id: s.transfer_id,
                                    ok: false,
                                    written: 0,
                                    error: "被控端未启用文件传输".into(),
                                }),
                            };
                            match reply {
                                Some(r) => {
                                    warn!(
                                        event = "file_rejected",
                                        transfer_id = r.transfer_id,
                                        error = %r.error,
                                        "拒绝文件传输"
                                    );
                                    ctrl_tx.send(Message::FileResult(r)).await.ok();
                                }
                                // 拒绝时也必须把起点告诉发送方，否则它会一直等 FileAccept。
                                None => {
                                    ctrl_tx
                                        .send(Message::FileAccept(FileAccept::new(
                                            s.transfer_id,
                                            0,
                                        )))
                                        .await
                                        .ok();
                                }
                            };
                        }
                        // 控制端点名要文件（需要 --allow-pull on）。
                        // 拒绝时回 transfer_id = 0 的 FileResult：编号 0 约定为
                        // "这不是某次传输的答复，而是请求本身被拒的理由"。
                        Ok(Message::PullRequest(p)) => {
                            let reject = |error: String| FileResult {
                                transfer_id: 0,
                                ok: false,
                                written: 0,
                                error,
                            };
                            if !allow_pull {
                                warn!(path = %p.path, "收到拉取请求但未开启 --allow-pull，已拒绝");
                                ctrl_tx
                                    .send(Message::FileResult(reject(
                                        "被控端未允许拉取文件（需要 --allow-pull on）".into(),
                                    )))
                                    .await
                                    .ok();
                                continue;
                            }
                            if !peer_files {
                                warn!(path = %p.path, "控制端没有接收目录，无法把文件推过去");
                                ctrl_tx
                                    .send(Message::FileResult(reject(
                                        "控制端没有 --recv-dir，拉回来的文件没有落盘位置".into(),
                                    )))
                                    .await
                                    .ok();
                                continue;
                            }
                            let path = std::path::PathBuf::from(&p.path);
                            if !path.is_absolute() {
                                warn!(event = "file_pull_rejected", path = %p.path, "拒绝拉取请求：不是绝对路径");
                                ctrl_tx
                                    .send(Message::FileResult(reject(
                                        "拉取路径必须是绝对路径".into(),
                                    )))
                                    .await
                                    .ok();
                                continue;
                            }
                            // 文件与目录走同一个入口：目录会递归展开成一批文件，
                            // 并先回一条 PullPlan 告诉控制端"要等几个"。
                            let meta = match std::fs::metadata(&path) {
                                Ok(m) => m,
                                Err(e) => {
                                    let reason = format!("打不开该路径：{e}");
                                    warn!(event = "file_pull_rejected", path = %p.path, reason = %reason, "拒绝拉取请求");
                                    ctrl_tx.send(Message::FileResult(reject(reason))).await.ok();
                                    continue;
                                }
                            };
                            let mut files: Vec<(PathBuf, String)> = Vec::new();
                            let problem = if meta.is_file() {
                                if meta.len() > MAX_FILE_SIZE {
                                    Some(format!(
                                        "文件太大：{} 字节，上限 {} 字节",
                                        meta.len(),
                                        MAX_FILE_SIZE
                                    ))
                                } else {
                                    files.push((path.clone(), String::new()));
                                    None
                                }
                            } else if meta.is_dir() {
                                let mut found: Vec<(PathBuf, String)> = Vec::new();
                                match hrafnspan_files::collect_files(&path, "", &mut found) {
                                    Ok(()) if found.is_empty() => {
                                        Some("目录里没有可拉取的文件".to_string())
                                    }
                                    Ok(()) if found.len() > MAX_PULL_FILES => Some(format!(
                                        "目录展开出 {} 个文件，上限 {} 个",
                                        found.len(),
                                        MAX_PULL_FILES
                                    )),
                                    Ok(()) => {
                                        files = found;
                                        None
                                    }
                                    Err(e) => Some(format!("展开目录失败：{e}")),
                                }
                            } else {
                                Some("只能拉取普通文件或目录".to_string())
                            };
                            if let Some(reason) = problem {
                                warn!(event = "file_pull_rejected", path = %p.path, reason = %reason, "拒绝拉取请求");
                                ctrl_tx.send(Message::FileResult(reject(reason))).await.ok();
                                continue;
                            }
                            let is_dir = meta.is_dir();
                            // 目录拉取保留源目录名：落到 recv/<目录名>/...。这样粘贴出来仍是同一个
                            // 文件夹，不同目录里的同名文件也不会在接收根里互相覆盖。
                            let root_name = if is_dir {
                                path.file_name()
                                    .and_then(|n| n.to_str())
                                    .map(|n| n.to_string())
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            };
                            if is_dir {
                                // 先把数量告诉控制端（它靠这个数字判断这一批收齐没有），且必须在第一个 FileStart 之前。
                                if ctrl_tx
                                    .send(Message::PullPlan(PullPlanMsg::new(
                                        p.path.clone(),
                                        files.len() as u32,
                                    )))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                                info!(
                                    event = "file_pull_plan",
                                    path = %path.display(),
                                    files = files.len(),
                                    "目录拉取：已展开文件清单"
                                );
                            }
                            info!(
                                event = "file_pull_request",
                                path = %path.display(),
                                files = files.len(),
                                "收到拉取请求"
                            );
                            // 目录拉取也按"目录树"发（含树根文件）：接收端据此把相对目录还原，
                            // 并把已收到的文件记进续传清单——再拉一次同一个目录时整份跳过。
                            let batch_files = files
                                .into_iter()
                                .map(|(path, dir)| {
                                    let dir = if root_name.is_empty() {
                                        dir
                                    } else if dir.is_empty() {
                                        root_name.clone()
                                    } else {
                                        format!("{root_name}/{dir}")
                                    };
                                    (path, dir, is_dir)
                                })
                                .collect();
                            if let Err(e) = push_tx.try_send(PushBatch {
                                files: batch_files,
                                pull: true,
                            }) {
                                warn!(error = %e, "拉取队列已满，已拒绝本次请求");
                                ctrl_tx
                                    .send(Message::FileResult(reject(
                                        "推送队列已满，请稍后重试".into(),
                                    )))
                                    .await
                                    .ok();
                            }
                        }
                        Ok(Message::FileStart(s)) => {
                            // 新传输开始：上一次可能没走完（例如被中止），摘要不能串到这一次。
                            pending_digest = None;
                            // 先告诉发送方从第几字节开始（可能是续传），再等数据块。
                            let reply = match files.as_mut() {
                                Some(rx) => {
                                    match rx.begin(s.transfer_id, &s.name, s.size, s.sha256) {
                                        Ok((path, offset)) => {
                                            info!(
                                                event = "file_start",
                                                transfer_id = s.transfer_id,
                                                name = %s.name,
                                                size = s.size,
                                                offset,
                                                path = %path.display(),
                                                "开始接收文件"
                                            );
                                            ctrl_tx
                                                .send(Message::FileAccept(FileAccept::new(
                                                    s.transfer_id,
                                                    offset,
                                                )))
                                                .await
                                                .ok();
                                            None
                                        }
                                        Err(e) => Some(FileResult {
                                            transfer_id: s.transfer_id,
                                            ok: false,
                                            written: 0,
                                            error: e.to_string(),
                                        }),
                                    }
                                }
                                None => Some(FileResult {
                                    transfer_id: s.transfer_id,
                                    ok: false,
                                    written: 0,
                                    error: "被控端未启用文件传输".into(),
                                }),
                            };
                            match reply {
                                Some(r) => {
                                    warn!(
                                        event = "file_rejected",
                                        transfer_id = r.transfer_id,
                                        error = %r.error,
                                        "拒绝文件传输"
                                    );
                                    ctrl_tx.send(Message::FileResult(r)).await.ok();
                                }
                                // 拒绝时也必须把起点告诉发送方，否则它会一直等 FileAccept。
                                None => {
                                    ctrl_tx
                                        .send(Message::FileAccept(FileAccept::new(
                                            s.transfer_id,
                                            0,
                                        )))
                                        .await
                                        .ok();
                                }
                            };
                        }
                        Ok(Message::FileVerify(v)) => {
                            let Some(rx) = files.as_ref() else { continue };
                            if rx.is_active() {
                                pending_digest = Some(v.sha256);
                                debug!(transfer_id = v.transfer_id, "收到文件摘要，落盘前校验");
                            }
                        }
                        Ok(Message::FileChunk(c)) => {
                            let Some(rx) = files.as_mut() else { continue };
                            let result = rx.write(c.transfer_id, &c.data);
                            if result.is_ok() && file_chunk_delay_ms > 0 {
                                // 诊断开关：把传输拖慢，验证脚本才能稳定地在半路掐断连接。
                                tokio::time::sleep(std::time::Duration::from_millis(
                                    file_chunk_delay_ms,
                                ))
                                .await;
                            }
                            if let Err(e) = result {
                                let written = rx.written();
                                // 出错必须立刻回结果并把 .part 删掉：
                                // 让发送端继续灌数据既浪费带宽又掩盖了失败原因。
                                rx.cancel(&e.to_string());
                                warn!(
                                    event = "file_write_failed",
                                    transfer_id = c.transfer_id,
                                    written,
                                    error = %e,
                                    "写入文件失败，已中止传输"
                                );
                                ctrl_tx
                                    .send(Message::FileResult(FileResult {
                                        transfer_id: c.transfer_id,
                                        ok: false,
                                        written,
                                        error: e.to_string(),
                                    }))
                                    .await
                                    .ok();
                            }
                        }
                        Ok(Message::FileFinish(f)) => {
                            let Some(rx) = files.as_mut() else { continue };
                            let digest = pending_digest.take();
                            // 落盘成功后还要回报最终路径（可能被改名），所以先留一份。
                            let mut written_path: Option<String> = None;
                            let reply = match rx.finish(f.transfer_id, digest) {
                                Ok((path, written)) => {
                                    info!(
                                        event = "file_received",
                                        transfer_id = f.transfer_id,
                                        path = %path.display(),
                                        written,
                                        "文件接收完成"
                                    );
                                    written_path = Some(path.display().to_string());
                                    FileResult {
                                        transfer_id: f.transfer_id,
                                        ok: true,
                                        written,
                                        error: String::new(),
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        event = "file_finish_failed",
                                        transfer_id = f.transfer_id,
                                        error = %e,
                                        "文件收尾失败"
                                    );
                                    FileResult {
                                        transfer_id: f.transfer_id,
                                        ok: false,
                                        written: 0,
                                        error: e.to_string(),
                                    }
                                }
                            };
                            // 顺序很重要：先报路径再报结果。发送方的 send_file 在收到
                            // FileResult 那一刻就返回了，反过来的话它拿不到路径（还在路上），
                            // 于是"写进对端剪贴板"永远只能拿到 None。
                            if let Some(path) = written_path.take() {
                                if file_written_cap {
                                    ctrl_tx
                                        .send(Message::FileWritten(FileWritten::new(
                                            f.transfer_id,
                                            path,
                                        )))
                                        .await
                                        .ok();
                                }
                            }
                            ctrl_tx.send(Message::FileResult(reply)).await.ok();
                        }
                        Ok(Message::SetBitrate(b)) => {
                            // 只记下目标值，真正设置交给采集线程（ICodecAPI 有线程亲和性）。
                            target_kbps.store(b.kbps, Ordering::Relaxed);
                            debug!(kbps = b.kbps, "控制端要求调整码率");
                        }
                        Ok(Message::SetFps(f)) => {
                            // 只写原子量：真正改节奏在采集线程里（帧间隔与下一个截止时间都在那儿）。
                            target_fps.store(f.fps, Ordering::Relaxed);
                            debug!(fps = f.fps, "控制端要求调整帧率");
                        }
                        Ok(Message::SetFec(f)) => {
                            // 强度由控制端决定：它数得到真丢了多少，被控端只知道自己发了什么。
                            // 这里只写入原子量，下一帧发送时按新值分组，不需要重启编码器。
                            fec_group.store(f.group, Ordering::Relaxed);
                            info!(group = f.group, "按控制端要求调整 FEC 强度（0 = 关闭）");
                        }
                        Ok(Message::VoiceFormat(f)) => {
                            // 参数只做日志：解码器固定 48 kHz 立体声，
                            // 对端要是换了参数，声音会变调但不会崩——比断流好。
                            info!(
                                sample_rate = f.sample_rate,
                                channels = f.channels,
                                "控制端开始上行语音"
                            );
                        }
                        Ok(Message::VoiceFrame(f)) => match voice_player.as_mut() {
                            Some(p) => p.push(f.seq, f.data),
                            None => debug!(seq = f.seq, "收到语音帧但没有播放端，已忽略"),
                        },
                        Ok(Message::RetransmitRequest(r)) => {
                            // try_send：队列满了就丢掉这次请求，控制端到点没等到会自动退回要关键帧，
                            // 在这里等反而会卡住整个读取任务（心跳也跟着断）。
                            if resend_tx.try_send(r.frame_ids).is_err() {
                                debug!("重传请求队列已满，丢弃本次请求");
                            }
                        }
                        Ok(Message::RequestKeyframe) => {
                            // 连续请求会被合并成一次：原子布尔只能表达「有/没有」。
                            peer_keyframe_request.store(true, Ordering::Relaxed);
                            debug!("控制端请求关键帧");
                        }
                        Ok(Message::Notice(notice))
                            if notice.code == NoticeCode::Generic
                                && notice.text == hrafnspan_proto::VIDEO_IDLE_OPT_IN =>
                        {
                            report_video_idle.store(true, Ordering::Relaxed);
                        }
                        Ok(Message::Management(hrafnspan_proto::Management::Request(request))) => {
                            if !management_negotiated {
                                continue;
                            }
                            use hrafnspan_proto::{Management, ManagementAction, ManagementResult};
                            let revoke = matches!(request.action, ManagementAction::RevokePairing);
                            let result = match request.action {
                                ManagementAction::WindowsSessions
                                | ManagementAction::SelectWindowsSession(_) => {
                                    ManagementResult::Error("此连接未启用 Windows 会话代理".into())
                                }
                                ManagementAction::RevokePairing => {
                                    match management_auth
                                        .revoke_pairing(&management_id, &management_key)
                                    {
                                        Ok(()) => ManagementResult::PairingRevoked,
                                        Err(_) => {
                                            ManagementResult::Error("撤销配对失败，请重试".into())
                                        }
                                    }
                                }
                                ManagementAction::DisplayScale { output, percent } => {
                                    let guard = Arc::clone(&mode_guard_task);
                                    match tokio::task::spawn_blocking(move || -> Result<_> {
                                        let device = hrafnspan_capture::display::device_name(
                                            output as usize,
                                        )?;
                                        let scale = if let Some(percent) = percent {
                                            anyhow::ensure!(
                                                display_mode_enabled,
                                                "被控端未允许调整显示设置"
                                            );
                                            let mut saved =
                                                guard.lock().unwrap_or_else(|e| e.into_inner());
                                            saved
                                                .as_mut()
                                                .context("无法恢复连接前显示设置")?
                                                .apply_scale(&device, percent)?
                                        } else {
                                            hrafnspan_capture::dpi::for_device(&device)?
                                        };
                                        Ok(ManagementResult::DisplayScale {
                                            output,
                                            current: scale.current,
                                            choices: scale.supported,
                                        })
                                    })
                                    .await
                                    {
                                        Ok(Ok(result)) => result,
                                        Ok(Err(e)) => ManagementResult::Error(
                                            e.to_string().chars().take(160).collect(),
                                        ),
                                        Err(_) => {
                                            ManagementResult::Error("读取 Windows 缩放失败".into())
                                        }
                                    }
                                }
                            };
                            let revoked =
                                revoke && matches!(result, ManagementResult::PairingRevoked);
                            if ctrl_tx
                                .send(Message::Management(Management::Reply {
                                    id: request.id,
                                    result,
                                }))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            if revoked {
                                // FIFO control channel guarantees the durable revocation ACK
                                // precedes Bye; teardown restores the display and releases input.
                                ctrl_tx.send(Message::Bye).await.ok();
                                break;
                            }
                        }
                        Ok(Message::SetDisplayMode(req)) => {
                            // 旧消息没有显示器序号：只改当前采集的这块屏，老控制端因此不用改。
                            let target = (req.width, req.height, req.refresh);
                            let capture_spec =
                                *active_spec.lock().unwrap_or_else(|e| e.into_inner());
                            // Release a session virtual display before applying a native mode.
                            if !try_vdd_for_mode(
                                &vdd_ondemand,
                                display_mode_enabled,
                                capture_spec,
                                &output_request,
                                &mode_guard_task,
                                &stage,
                                &mode_request,
                                &ctrl_tx,
                                target,
                                false,
                            )
                            .await
                            {
                                apply_display_mode(
                                    capture_spec,
                                    display_mode_supported,
                                    display_mode_enabled,
                                    &stage,
                                    &mode_guard_task,
                                    &mode_request,
                                    &ctrl_tx,
                                    None,
                                    target,
                                )
                                .await;
                            }
                        }
                        Ok(
                            message @ (Message::SetOutputMode(_) | Message::FollowController(_)),
                        ) => {
                            let follow_controller = matches!(message, Message::FollowController(_));
                            let (Message::SetOutputMode(req) | Message::FollowController(req)) =
                                message
                            else {
                                unreachable!();
                            };
                            let target = (req.width, req.height, req.refresh);
                            let capture_spec =
                                *active_spec.lock().unwrap_or_else(|e| e.into_inner());
                            // A virtual output can be renumbered when its topology changes.
                            // While it is active, a normal mode request targets the restored screen.
                            let current = match capture_spec {
                                CaptureSpec::Dxgi { output } => output as u32,
                                CaptureSpec::SyntheticMulti { output, .. } => output as u32,
                                CaptureSpec::Synthetic { .. } | CaptureSpec::Gdi => 0,
                            };
                            let leaving_virtual = !follow_controller
                                && vdd_ondemand
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .active()
                                    .is_some();
                            let served = (req.output == current || leaving_virtual)
                                && try_vdd_for_mode(
                                    &vdd_ondemand,
                                    display_mode_enabled,
                                    capture_spec,
                                    &output_request,
                                    &mode_guard_task,
                                    &stage,
                                    &mode_request,
                                    &ctrl_tx,
                                    target,
                                    follow_controller,
                                )
                                .await;
                            if !served {
                                apply_display_mode(
                                    capture_spec,
                                    display_mode_supported,
                                    display_mode_enabled,
                                    &stage,
                                    &mode_guard_task,
                                    &mode_request,
                                    &ctrl_tx,
                                    Some(req.output),
                                    target,
                                )
                                .await;
                            }
                        }
                        Ok(Message::DisplayModesRequest) => {
                            // 切完输出/模式后控制端会重新要一次。枚举是阻塞调用（每块屏几十次
                            // EnumDisplaySettings），扔到阻塞线程池，别把心跳与输入卡在这一条上。
                            let spec = capture_spec;
                            match tokio::task::spawn_blocking(move || build_display_modes(spec))
                                .await
                            {
                                Ok(modes) => {
                                    // 空表绝不能发：控制端会拿它覆盖握手时缓存的真实表。
                                    if modes.outputs.is_empty() {
                                        debug!("没有可用的显示模式，跳过这次模式表请求");
                                    } else if ctrl_tx
                                        .send(Message::DisplayModes(modes))
                                        .await
                                        .is_err()
                                    {
                                        debug!("控制通道已关闭，模式表没有发出去");
                                    }
                                }
                                Err(e) => warn!(error = %e, "枚举显示器模式表失败"),
                            }
                        }
                        Ok(Message::SetOutput(s)) => {
                            // 这里只登记意图，真正重建采集器在采集线程（只有它持有 cap）。
                            if capture_spec.can_switch_output() {
                                // 只保留"最新一次意图"：采集线程每帧才检查一次，两条请求挤在
                                // 一帧之内时先到的那条会被覆盖。这是合理的（用户点 1 又点 2，
                                // 想要的是 2），但日志里要说清楚，否则排障时会以为指令丢了。
                                let prev = output_request.swap(s.index, Ordering::Relaxed);
                                if prev != u32::MAX && prev != s.index {
                                    debug!(
                                        superseded = prev,
                                        applied = s.index,
                                        "上一次切换请求还没执行就被新请求覆盖"
                                    );
                                }
                                info!(output = s.index, "控制端要求切换显示器");
                            } else {
                                warn!(output = s.index, "当前采集后端不支持切换显示器，已忽略");
                            }
                        }
                        Ok(Message::FileCancel(c)) => {
                            if let Some(rx) = files.as_mut() {
                                rx.cancel(&c.reason);
                            }
                            // 反向推送时这条是控制端在取消；转发给 push_file 让它立刻停。
                            file_reply_tx
                                .send(Message::FileCancel(c.clone()))
                                .await
                                .ok();
                            info!(
                                event = "file_cancel_remote",
                                transfer_id = c.transfer_id,
                                reason = %c.reason,
                                "对端取消了文件传输"
                            );
                        }
                        // 反向推送（被控端 → 控制端）的回执：本任务只转发，
                        // 真正的发送方是下面的 push_file 任务。
                        Ok(Message::FileAccept(a)) => {
                            file_reply_tx.send(Message::FileAccept(a)).await.ok();
                        }
                        Ok(Message::FileResult(r)) => {
                            file_reply_tx.send(Message::FileResult(r)).await.ok();
                        }
                        Ok(Message::Ping(t)) => {
                            realtime_writer.send(&Message::Pong(t)).await.ok();
                        }
                        // 安全桌面里本地注入无效：先问助手，接住了就只记输入时间。
                        // 收到 Input 后尽量把已经进缓冲区的连续输入事件一起合并，丢弃旧移动只保语义。
                        Ok(Message::Input(first_ev)) => {
                            let mut batch = Vec::with_capacity(8);
                            hrafnspan_proto::push_coalesced_input(&mut batch, first_ev);
                            for _ in 0..64 {
                                match reader.try_recv() {
                                    Ok(Some(Message::Input(ev))) => {
                                        hrafnspan_proto::push_coalesced_input(&mut batch, ev);
                                    }
                                    Ok(Some(other)) => {
                                        prefetched = Some(Ok(other));
                                        break;
                                    }
                                    Ok(None) => break,
                                    Err(e) => {
                                        prefetched = Some(Err(e));
                                        break;
                                    }
                                }
                            }
                            for ev in batch {
                                if forward_to_secure(&secure_desktop, &ev) {
                                    input_stats
                                        .last_input_us
                                        .store(input_stats.clock.micros(), Ordering::Relaxed);
                                    continue;
                                }
                                match injector.as_mut() {
                                    Some(inj) => match inj.inject(&ev) {
                                        // debug 级：输入事件每秒可能上百条，info 级会把日志刷爆；
                                        // 但 dry-run 演练时正好需要这条可观测证据。
                                        Ok(()) => {
                                            input_stats.last_input_us.store(
                                                input_stats.clock.micros(),
                                                Ordering::Relaxed,
                                            );
                                            // 触摸/手写笔只在手势边界记 info：Move 每秒几十条，
                                            // 全记会把日志刷爆；而「按下/抬起」各一条正好能证明
                                            // 注入链路是通的（验收脚本就是抓这两行）。
                                            match &ev {
                                                hrafnspan_proto::InputEvent::Touch {
                                                    phase,
                                                    points,
                                                } if !matches!(
                                                    phase,
                                                    hrafnspan_proto::TouchPhase::Move
                                                ) =>
                                                {
                                                    info!(
                                                        event = "touch_injected",
                                                        phase = ?phase,
                                                        points = points.len(),
                                                        "注入触摸"
                                                    )
                                                }
                                                hrafnspan_proto::InputEvent::Pen {
                                                    phase,
                                                    pressure,
                                                    ..
                                                } if !matches!(
                                                    phase,
                                                    hrafnspan_proto::PenPhase::Move
                                                ) =>
                                                {
                                                    info!(
                                                        event = "pen_injected",
                                                        phase = ?phase,
                                                        pressure,
                                                        "注入手写笔"
                                                    )
                                                }
                                                _ => debug!(event = ?ev, "注入输入事件"),
                                            }
                                        }
                                        // 指针被远程会话/别的程序接管时每个鼠标事件都会被拒；
                                        // 逐个告警会把日志刷到几百 MB，只报第一次与每 500 次一次。
                                        Err(e) if e.is_environment_blocked() => {
                                            let n = INPUT_BLOCKED_LOG
                                                .fetch_add(1, Ordering::Relaxed)
                                                + 1;
                                            if n == 1 || n.is_multiple_of(500) {
                                                warn!(
                                                    event = "input_blocked",
                                                    count = n,
                                                    error = %e,
                                                    "注入被环境拒绝（指针由别的会话或程序接管），已跳过；画面不受影响"
                                                );
                                            }
                                        }
                                        Err(e) => warn!(error = %e, "输入注入失败"),
                                    },
                                    None => {
                                        warn!("收到输入事件但注入未启用（--input off）");
                                    }
                                }
                            }
                        }
                        Ok(Message::InputText(m))
                            if forward_text_to_secure(&secure_desktop, &m.text) => {}
                        Ok(Message::InputText(m)) => match injector.as_mut() {
                            Some(inj) => match inj.inject_text(&m.text) {
                                // 只记长度不记内容：注入的常常是密码或聊天内容，
                                // 落进日志等于把用户输入抄一份到磁盘上。
                                Ok(()) => info!(
                                    event = "input_text",
                                    chars = m.text.chars().count(),
                                    bytes = m.text.len(),
                                    "已注入文本"
                                ),
                                Err(e) => {
                                    warn!(event = "input_text_failed", error = %e, "文本注入失败")
                                }
                            },
                            None => warn!("收到文本但注入未启用（--input off）"),
                        },
                        Ok(Message::ClipboardFiles(cf)) => match &reader_clip {
                            Some(clip) => match clip.lock() {
                                Ok(mut g) => {
                                    let ClipboardShared {
                                        cb, state, files, ..
                                    } = &mut *g;
                                    if !*files {
                                        warn!("收到剪贴板文件列表，但对端没有协商文件能力，已忽略");
                                        continue;
                                    }
                                    let paths: Vec<std::path::PathBuf> =
                                        cf.paths.iter().map(std::path::PathBuf::from).collect();
                                    match state.apply_remote_files(cb.as_mut(), &paths) {
                                        Ok(()) => info!(
                                            event = "clipboard_files",
                                            count = paths.len(),
                                            "剪贴板文件列表已同步（来自控制端）"
                                        ),
                                        Err(e) => warn!(
                                            event = "clipboard_files_failed",
                                            error = %e,
                                            "写入剪贴板文件列表失败"
                                        ),
                                    }
                                }
                                Err(_) => warn!("剪贴板状态锁失效，忽略本次文件列表"),
                            },
                            None => warn!("收到剪贴板文件列表但本会话未启用同步"),
                        },
                        Ok(Message::ClipboardImage(img)) => match &reader_clip {
                            Some(clip) => match clip.lock() {
                                Ok(mut g) => {
                                    let ClipboardShared { cb, state, .. } = &mut *g;
                                    let image = hrafnspan_clipboard::ImageData {
                                        width: img.width,
                                        height: img.height,
                                        bgra: img.bgra.clone(),
                                    };
                                    // 指纹是给验证脚本用的：它能证明"收到的字节与发送端一致"，
                                    // 而不必依赖"再从系统剪贴板读一次"（那块板上随时可能被别的程序改写）。
                                    let fingerprint = format!(
                                        "{:016x}",
                                        hrafnspan_clipboard::image_fingerprint(&image)
                                    );
                                    match state.apply_remote_image(cb.as_mut(), &image) {
                                        Ok(()) => info!(
                                            event = "clipboard_image",
                                            width = img.width,
                                            height = img.height,
                                            bytes = img.bgra.len(),
                                            fingerprint = %fingerprint,
                                            "剪贴板图片已同步（来自控制端）"
                                        ),
                                        Err(e) => warn!(
                                            event = "clipboard_image_failed",
                                            error = %e,
                                            "写入剪贴板图片失败"
                                        ),
                                    }
                                }
                                Err(_) => warn!("剪贴板状态锁失效，忽略本次图片"),
                            },
                            None => warn!("收到剪贴板图片但本会话未启用同步"),
                        },
                        Ok(Message::Clipboard(u)) => match &reader_clip {
                            Some(clip) => match clip.lock() {
                                Ok(mut g) => {
                                    let ClipboardShared { cb, state, .. } = &mut *g;
                                    match state.apply_remote(cb.as_mut(), &u.text) {
                                        Ok(()) => info!(
                                            event = "clipboard",
                                            chars = u.text.chars().count(),
                                            "剪贴板已同步（来自控制端）"
                                        ),
                                        Err(e) => {
                                            warn!(event = "clipboard_write_failed", error = %e, "写入剪贴板失败")
                                        }
                                    }
                                }
                                Err(_) => warn!("剪贴板状态锁失效，忽略本次更新"),
                            },
                            None => warn!("收到剪贴板更新但本会话未启用同步"),
                        },
                        Ok(Message::StopStream) => {
                            info!("收到停止推流请求");
                            ctrl_tx.send(Message::Bye).await.ok();
                            break;
                        }
                        Ok(_) => {}
                    }
                }
                // 会话结束（对端断开、被踢、出错都走这里）：把还按着的输入收回去。
                // 必须显式做，不能只靠 Drop：运行时丢弃任务时不保证跑析构。
                if let Some(inj) = injector.as_mut() {
                    inj.release_all();
                }
                // 安全桌面：放开助手那边按着的键，并让它关掉画面（服务随后结束本次画面期）。
                if let Ok(mut sd) = secure_desktop.lock() {
                    sd.shutdown();
                }
                // 会话结束：拆掉虚拟设备并结束 VIIPER（下一次连上再按需拉起）。
                // 不做会留一个空跑的 server 进程；Job 对象的兜底只在进程异常退出时生效。
                hid_input::shutdown();
            })
        };

        // ---- 反向推送（被控端 → 控制端）----
        // 两个来源共用一条发送通道：启动清单（--send-file / --send-dir）与运行期拉取
        // （控制端 PullRequest）。没有协商到文件能力就不推：老对端收到 FileStart 会直接断连。
        if peer_files && (!args.send_file.is_empty() || !args.send_dir.is_empty() || allow_pull) {
            // 先把两种来源展开成一份 (文件, 相对目录) 清单：
            // 一个目录里的多个文件是同一次推送里的多条传输，编号仍然连续。
            // 第三项表示"来自目录展开"：树根文件的 dir 是空串，但仍要走带目录的消息。
            let mut initial_jobs: Vec<(PathBuf, String, bool)> = Vec::new();
            for path in &args.send_file {
                initial_jobs.push((path.clone(), String::new(), false));
            }
            for dir in &args.send_dir {
                let mut found: Vec<(PathBuf, String)> = Vec::new();
                if let Err(e) = hrafnspan_files::collect_files(dir, "", &mut found) {
                    warn!(
                        event = "file_push_scan_failed",
                        dir = %dir.display(),
                        error = %e,
                        "展开待推送目录失败"
                    );
                }
                initial_jobs.extend(found.into_iter().map(|(path, dir)| (path, dir, true)));
            }
            info!(
                event = "file_push_plan",
                files = initial_jobs.len(),
                pull_allowed = allow_pull,
                "反向推送清单已展开"
            );
            let ctrl = ctrl_tx.clone();
            let peer_tree = (hello.caps & CAP_FILE_TREE) != 0;
            let mut replies = file_reply_rx;
            tokio::spawn(async move {
                let mut transfer_id = 0u32;
                let total = initial_jobs.len();
                let mut failed = 0usize;
                for (path, dir, from_tree) in initial_jobs {
                    transfer_id = transfer_id.saturating_add(1);
                    // 对端没有目录能力就退化成平铺：宁可不还原目录，也不让整次推送失败。
                    let use_dir = if peer_tree { dir.as_str() } else { "" };
                    let use_tree = peer_tree && from_tree;
                    if !peer_tree && !dir.is_empty() {
                        debug!(path = %path.display(), "对端不支持目录，按平铺发送");
                    }
                    if let Err(e) =
                        push_file(&ctrl, &mut replies, transfer_id, &path, use_dir, use_tree).await
                    {
                        failed += 1;
                        warn!(
                            event = "file_push_failed",
                            path = %path.display(),
                            error = %e,
                            "反向推送文件失败"
                        );
                    }
                }
                if total > 0 {
                    info!(event = "file_push_batch", total, failed, "反向推送结束");
                }
                // 之后就是运行期的拉取请求：每来一个推一个，编号继续往上加。
                while let Some(batch) = push_rx.recv().await {
                    for (path, dir, from_tree) in batch.files {
                        transfer_id = transfer_id.saturating_add(1);
                        // 拉取与启动清单走同一条发送路径，但日志要分开：
                        // 出问题得能一眼看出是"被控端自己要发"还是"控制端点名要"。
                        if batch.pull {
                            info!(
                                event = "file_pull_start",
                                transfer_id,
                                path = %path.display(),
                                "按控制端请求推送文件"
                            );
                        }
                        let use_dir = if peer_tree { dir.as_str() } else { "" };
                        if let Err(e) = push_file(
                            &ctrl,
                            &mut replies,
                            transfer_id,
                            &path,
                            use_dir,
                            peer_tree && from_tree,
                        )
                        .await
                        {
                            warn!(
                                event = "file_pull_failed",
                                path = %path.display(),
                                error = %e,
                                "按请求推送文件失败"
                            );
                        }
                    }
                }
            });
        } else if allow_pull && !peer_files {
            warn!(
                "已开启 --allow-pull，但控制端未声明文件能力（它没给 --recv-dir？），拉取会被拒绝"
            );
        }

        // ---- 每秒统计 ----
        {
            let stats = Arc::clone(&stats);
            let ctrl_tx = ctrl_tx.clone();
            let peer_stats = (hello.caps & CAP_ENCODER_STATS) != 0;
            let helper_sample = helper.as_ref().map(|h| h.sample());
            // 停滞告警要带后端名字：现场得一眼看出是合成源、桌面复制还是虚拟屏卡住了。
            let stall_backend = args.capture.clone();
            // 流水线是否开启只影响日志字段，不影响决策，所以在任务外先算好。
            let pipeline_on = args.pipeline != "off";
            tokio::spawn(async move {
                let mut ticker = tokio::time::interval(Duration::from_secs(1));
                ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // 上一秒的累计值。发送窗口平均而不是累计平均：累计平均对突发过载
                // 反应太慢（跑了十分钟之后再卡，读数几乎不动），控制端需要的是现在。
                let mut prev_frames = 0u64;
                let mut prev_capture = 0u64;
                let mut prev_encode = 0u64;
                let mut prev_captured = 0u64;
                let mut prev_capture_polls = 0u64;
                // 等帧耗时的本秒增量（串行路径恒为 0）。
                let mut prev_wait_sum = 0u64;
                let mut prev_wait_cnt = 0u64;
                // 采集"不报错也不出帧"时日志里只有一串 sent=0，事后分不清原因；
                // 连续 5 秒一帧都没取到就记一条告警，恢复时再记一条。
                let mut stall = hrafnspan_common::StallWatch::new(5);
                // 停滞时除了写日志，还要明确告诉控制端"不是网络卡"：采集不报错也不出帧
                // （屏黑着、没有活动显示输出）在控制端看来就是一张冻结画面，与断流无法区分。
                // 只在一次停滞里通告一次，恢复时再通告一次。
                let mut stall_notice_sent = false;
                // 会话状态（锁屏）通告：复用这条 1 秒节拍，不单开线程（线程要等控制通道建好，那时会话已开始几秒）。
                // 锁屏后采集只会 ACCESS_LOST、画面冻结，明确通告一次，控制端才能显示「远端已锁屏」。
                let simulate_lock = args.simulate_lock;
                let mut tick: u64 = 0;
                let mut last_locked = false;
                loop {
                    ticker.tick().await;
                    tick += 1;
                    let report = stats.report();
                    // 先把本秒增量算出来再打日志：fps 与分位数都是"本秒"的口径，
                    // 用累计值算分位数会把开流前一秒的冷启动拖进后面每一秒。
                    let frames = stats.encoded_frames.load(Ordering::Relaxed);
                    let capture_sum = stats.capture_us_sum.load(Ordering::Relaxed);
                    let encode_sum = stats.encode_us_sum.load(Ordering::Relaxed);
                    let d_frames = frames.saturating_sub(prev_frames);
                    let d_capture = capture_sum.saturating_sub(prev_capture);
                    let d_encode = encode_sum.saturating_sub(prev_encode);
                    prev_frames = frames;
                    prev_capture = capture_sum;
                    prev_encode = encode_sum;
                    // 停滞看的是"采集有没有取到帧"，不是"编码了多少帧"：
                    // 静态桌面会合法地跳过编码，那种情况不该告警。
                    let captured = stats.captured_frames.load(Ordering::Relaxed);
                    let d_captured = captured.saturating_sub(prev_captured);
                    prev_captured = captured;
                    let capture_polls = stats.capture_polls.load(Ordering::Relaxed);
                    let d_capture_polls = capture_polls.saturating_sub(prev_capture_polls);
                    prev_capture_polls = capture_polls;
                    let wait_sum = stats.pipe_wait_us_sum.load(Ordering::Relaxed);
                    let wait_cnt = stats.pipe_wait_count.load(Ordering::Relaxed);
                    let d_wait = wait_sum.saturating_sub(prev_wait_sum);
                    let d_wait_cnt = wait_cnt.saturating_sub(prev_wait_cnt);
                    prev_wait_sum = wait_sum;
                    prev_wait_cnt = wait_cnt;
                    // 平均等帧耗时：流水线开了它才 >0，且与 cap_p50 的差值就是重叠掉的采集时间。
                    let pipe_wait_us = d_wait.checked_div(d_wait_cnt).unwrap_or(0);
                    let (cap_p50, cap_p95, enc_p50, enc_p95) = stats.take_timing_percentiles();
                    let (convert_p50_us, enc_wait_p50_us) = stats.take_stage_percentiles();
                    info!(
                        sent = report.frames_sent,
                        fps = d_frames,
                        cap_fps = d_captured,
                        dropped = report.frames_dropped,
                        mbps = stats.mbps(),
                        cap_us = report.capture_us_avg,
                        cap_p50_us = cap_p50,
                        cap_p95_us = cap_p95,
                        enc_us = report.encode_us_avg,
                        enc_p50_us = enc_p50,
                        enc_p95_us = enc_p95,
                        convert_p50_us = convert_p50_us,
                        enc_wait_p50_us = enc_wait_p50_us,
                        errs = stats.encode_errors.load(Ordering::Relaxed),
                        static_skipped = stats.static_skipped.load(Ordering::Relaxed),
                        rate_limited = stats.rate_limited.load(Ordering::Relaxed),
                        pipe = if pipeline_on { "on" } else { "off" },
                        pipe_drop = stats.pipeline_dropped.load(Ordering::Relaxed),
                        pipe_wait_us = pipe_wait_us,
                        "推流统计"
                    );
                    // Ok(None) means a healthy unchanged desktop, not capture failure.
                    match stall.observe(d_capture_polls) {
                        hrafnspan_common::StallEvent::Stalled { after_secs } => {
                            warn!(
                                event = "stream_stalled",
                                backend = %stall_backend,
                                secs = after_secs,
                                errs = stats.encode_errors.load(Ordering::Relaxed),
                                "连续 {} 秒没有取到画面：控制端看到的是冻结画面",
                                after_secs
                            );
                            if !stall_notice_sent {
                                stall_notice_sent = true;
                                let notice = Notice::new(
                                    NoticeLevel::Warn,
                                    NoticeCode::CaptureUnavailable,
                                    format!(
                                        "画面已经 {after_secs} 秒没有更新：远端显示器可能已关闭或没有活动的显示输出，恢复后会自动继续"
                                    ),
                                );
                                if ctrl_tx.send(Message::Notice(notice)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        hrafnspan_common::StallEvent::Resumed { after_secs } => {
                            info!(
                                event = "stream_resumed",
                                backend = %stall_backend,
                                secs = after_secs,
                                "画面恢复出帧"
                            );
                            if stall_notice_sent {
                                stall_notice_sent = false;
                                let notice = Notice::new(
                                    NoticeLevel::Info,
                                    NoticeCode::CaptureResumed,
                                    "画面已恢复更新",
                                );
                                if ctrl_tx.send(Message::Notice(notice)).await.is_err() {
                                    break;
                                }
                            }
                        }
                        hrafnspan_common::StallEvent::None => {}
                    }
                    // 屏黑掉后「请求点亮」必须反复做：三层唤醒里只有真实输入那一层稳定有效，而系统空闲计时器会再次关屏。
                    // wake_display 内部有 5 秒节流，所以每秒调一次不会真的每秒挪光标；只在完全取不到帧时试，合成源跳过。
                    if stall.stalled_secs() > 0
                        && stall_backend != "synthetic"
                        && hrafnspan_capture::power::wake_display()
                    {
                        info!(
                            event = "display_wake",
                            stage = "no_frames",
                            stalled_secs = stall.stalled_secs(),
                            "画面已经停了这么久，重新请求点亮显示器"
                        );
                    }
                    if peer_stats {
                        // 这一秒没有编码（静态画面全跳过）时平均耗时是「没有意义」的，
                        // 报 0 让控制端知道「本窗口没有样本」，而不是当成 0 微秒飞快。
                        let cap_avg = d_capture.checked_div(d_frames).unwrap_or(0) as u32;
                        let enc_avg = d_encode.checked_div(d_frames).unwrap_or(0) as u32;
                        let stats_msg = Message::EncoderStats(EncoderStats::new(
                            d_frames.min(u32::MAX as u64) as u32,
                            cap_avg,
                            enc_avg,
                        ));
                        if ctrl_tx.send(stats_msg).await.is_err() {
                            break;
                        }
                    }
                    if let Some(sample) = &helper_sample {
                        sample
                            .fps
                            .store(d_frames.min(u32::MAX as u64) as u32, Ordering::Relaxed);
                        sample
                            .kbps
                            .store((stats.mbps() * 1000.0) as u32, Ordering::Relaxed);
                    }
                    let (locked, detail) = match simulate_lock {
                        // 诊断开关：会话开始 N 秒后假装锁屏 3 秒（真实锁屏没法在脚本里造）。
                        Some(after) => {
                            let faked = tick >= after && tick < after + 3;
                            (faked, if faked { "模拟锁屏" } else { "" })
                        }
                        None => match hrafnspan_capture::desktop::session_state() {
                            hrafnspan_capture::desktop::SessionState::Active => (false, ""),
                            hrafnspan_capture::desktop::SessionState::Locked(name) => {
                                tracing::debug!(desktop = %name, "输入桌面不是 Default，判定为锁屏");
                                (true, "已锁屏")
                            }
                            // 查不出来就保持上一次判断：宁可少报一次，也不要在正常桌面上误报。
                            hrafnspan_capture::desktop::SessionState::Unknown => continue,
                        },
                    };
                    if locked != last_locked {
                        last_locked = locked;
                        if locked {
                            tracing::info!(event = "session_lock", "被控端已锁屏，画面无法采集");
                        } else {
                            tracing::info!(event = "session_unlock", "被控端已解锁，画面恢复");
                        }
                        let notice = hrafnspan_proto::SessionNotice::new(locked, detail);
                        if ctrl_tx.send(Message::SessionNotice(notice)).await.is_err() {
                            break;
                        }
                    }
                    if ctrl_tx.send(Message::Stats(report)).await.is_err() {
                        break;
                    }
                }
            });
        }
        // ---- 剪贴板轮询 ----
        // 用独立 OS 线程而不是 tokio 任务：Win32 剪贴板 API 是同步阻塞的，
        // 被别的进程占用时会小睡重试，放进异步运行时会拖住整个 worker。
        if let Some(clip) = clipboard.clone() {
            let ctrl = ctrl_tx.clone();
            std::thread::Builder::new()
                .name("clipboard".into())
                .spawn(move || loop {
                    std::thread::sleep(Duration::from_millis(300));
                    let msg = match clip.lock() {
                        Ok(mut g) => {
                            let ClipboardShared {
                                cb,
                                state,
                                images,
                                files,
                            } = &mut *g;
                            // 文本优先（高频且廉价）；图片要等文本没变化再看，否则刚复制的文字会被上一张图覆盖；
                            // 文件列表排最后：复制文件时文本已被清空，前两步都不会命中。
                            if let Some(text) = state.poll(cb.as_ref()) {
                                Some(Message::Clipboard(ClipboardUpdate::new(text)))
                            } else {
                                // 必须「取不到再往下试」，不能用 match 的 None 加守卫：
                                // 图片能力开着但当前没有图片时，守卫为真的那条会吞掉 None，后面的文件列表永远轮不到。
                                let image = if *images {
                                    state.poll_image(cb.as_ref()).map(|image| {
                                        Message::ClipboardImage(ClipboardImage::new(
                                            image.width,
                                            image.height,
                                            image.bgra,
                                        ))
                                    })
                                } else {
                                    None
                                };
                                match image {
                                    Some(msg) => Some(msg),
                                    // 本机剪贴板里出现了文件列表 → 通知控制端"远端剪贴板有几个文件"。
                                    // 注意这是**通知**：路径是本机的，控制端不能拿它直接打开。
                                    None if *files => {
                                        state.poll_files(cb.as_ref()).and_then(|paths| {
                                            // 只报本机真实存在的路径：剪贴板里可能是控制端刚拉走的文件列表，
                                            // 报过去只会让对端再拉一遍我们自己写下的名字。
                                            let existing: Vec<String> = paths
                                                .iter()
                                                .filter(|p| p.exists())
                                                .map(|p| p.display().to_string())
                                                .collect();
                                            if existing.is_empty() {
                                                debug!(
                                                    "剪贴板文件列表里的路径本机都不存在，跳过上报"
                                                );
                                                return None;
                                            }
                                            Some(Message::ClipboardFiles(ClipboardFiles::new(
                                                existing,
                                            )))
                                        })
                                    }
                                    None => None,
                                }
                            }
                        }
                        Err(_) => None,
                    };
                    if let Some(msg) = msg {
                        // 会话结束时通道关闭，线程自然退出。
                        if ctrl.blocking_send(msg).is_err() {
                            break;
                        }
                    }
                })
                .context("启动剪贴板线程失败")?;
        }
        // ---- 诊断：主动推一次剪贴板文本 ----
        // 不看系统剪贴板、也不受「内容没变就不发」的约束：这是一条脱离同步状态的
        // 单向探针，专门用来验证控制端的收侧策略真的会拦住远端写本地剪贴板。
        if let Some(text) = args.simulate_clipboard_text.clone() {
            let ctrl = ctrl_tx.clone();
            std::thread::Builder::new()
                .name("sim-clipboard".into())
                .spawn(move || {
                    std::thread::sleep(Duration::from_millis(1200));
                    let msg = Message::Clipboard(ClipboardUpdate::new(text.clone()));
                    if ctrl.blocking_send(msg).is_err() {
                        debug!("诊断剪贴板没送出去：会话通道已关闭");
                    }
                })
                .context("启动诊断剪贴板线程失败")?;
        }

        drop(ctrl_tx);

        // ---- 发送主循环 ----
        let mut send_error: Option<String> = None;
        let mut kicked_by_host = false;
        // 最近发出的若干帧：控制端点名补发时从这里取，取不到就让对方退回要关键帧。
        let mut history: std::collections::VecDeque<EncodedOut> = std::collections::VecDeque::new();
        let mut history_bytes: usize = 0;
        let mut startup_keyframe_sent = false;
        loop {
            tokio::select! {
                biased;
                _ = kick.notified() => {
                    info!(event = "kick", "被控端要求断开当前连接");
                    kicked_by_host = true;
                    break;
                }
                replacement = incoming_rx.recv(), if !single_session => {
                    let Some(replacement) = replacement else { break };
                    // Control clients may race several paths for the same
                    // device. Only a different authenticated identity takes over.
                    let key = &replacement.hello.client_pubkey;
                    let stale = departed_controller.as_ref().is_some_and(|(departed, cutoff)| {
                        key == departed && replacement.hello_received_at <= *cutoff
                    });
                    if auth.enabled() && (key == &hello.client_pubkey || stale) {
                        tokio::spawn(reject_duplicate_controller(replacement));
                        continue;
                    }
                    departed_controller = Some((hello.client_pubkey.clone(), Instant::now()));
                    info!(event = "session_takeover", peer = %replacement.connection.1, "新控制端接管当前会话");
                    connection_state.replaced = true;
                    next_controller = Some(replacement);
                    break;
                }
                maybe = ctrl_rx.recv() => {
                    let Some(msg) = maybe else { break };
                    match msg {
                        Message::Bye => { info!("控制端断开"); break; }
                        other => {
                            if let Err(e) = writer.send(&other).await {
                                // 剪贴板是尽力而为的旁路功能：一张超过协议上限的图片
                                // （比如整屏截图）不该把正在传的画面一起打断。
                                if hrafnspan_proto::Message::is_clipboard_like(&other) {
                                    warn!(
                                        event = "clipboard_send_skipped",
                                        error = %e,
                                        "剪贴板内容发送失败，跳过本次（不影响画面）"
                                    );
                                } else {
                                    send_error = Some(e.to_string());
                                    break;
                                }
                            }
                        }
                    }
                }
                maybe = rx.recv() => {
                    let Some(f) = maybe else { break };
                    let cur_kbps = target_kbps.load(Ordering::Relaxed);
                    if cur_kbps > 0 && cur_kbps != pacer_kbps {
                        pacer_kbps = cur_kbps;
                        if let Some(p) = pacer.as_mut() {
                            p.set_rate(cur_kbps as u64 * 1000 / 8 * 3 / 2);
                        }
                    }
                    let bytes = f.data.len() as u64;
                    // 先记历史再判断丢帧：模拟丢帧等价于「发出去了但没到」，补发应当能救回来。
                    remember_frame(&mut history, &mut history_bytes, &f);
                    // 人为丢帧（仅诊断用）：帧号照常前进，控制端会看到缺口并请求补发。
                    if args.simulate_frame_loss > 0
                        && f.frame_id % (args.simulate_frame_loss + 1) == 0
                    {
                        debug!(frame_id = f.frame_id, "模拟丢帧");
                        stats.dropped.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let group = fec_group.load(Ordering::Relaxed);
                    let startup_keyframe = f.keyframe && f.codec != CodecId::RawBgra
                        && !startup_keyframe_sent;
                    // Protect startup and requested recovery frames from further datagram loss.
                    let video_transport = if startup_keyframe || f.recovery_keyframe {
                        &None
                    } else {
                        &quic_conn
                    };
                    match send_encoded(video_transport, &mut writer, &f, group, &mut pacer).await {
                        Ok(()) => {
                            startup_keyframe_sent |= startup_keyframe;
                            if stats.sent_frames.load(Ordering::Relaxed) == 0 {
                                // 用户感知的「连上后多久看见画面」：起点是收到 StartStream，
                                // 里面含编码器初始化 + 采集接口 + 首帧编码。
                                info!(
                                    event = "first_frame",
                                    since_start_stream_ms =
                                        start_stream_at.elapsed().as_millis() as u64,
                                    ?codec,
                                    "首帧已发出"
                                );
                            }
                            stats.sent_frames.fetch_add(1, Ordering::Relaxed);
                            stats.sent_bytes.fetch_add(bytes, Ordering::Relaxed);
                        }
                        Err(fail) if fail.fatal => {
                            send_error = Some(fail.message);
                            break;
                        }
                        Err(fail) => {
                            debug!(error = %fail.message, "datagram 发送失败，丢弃该帧");
                            stats.dropped.fetch_add(1, Ordering::Relaxed);
                            kf_request.store(true, Ordering::Relaxed);
                        }
                    }
                }
                maybe = resend_rx.recv() => {
                    let Some(ids) = maybe else { break };
                    let mut sent = 0usize;
                    let mut missing = 0usize;
                    let mut skipped = 0usize;
                    let mut resent_bytes = 0u64;
                    let mut delta_bytes = 0u64;
                    let mut fatal = false;
                    // 重传优先级：关键帧在前，同一档里最新的帧在前。
                    // 客户端缺帧只等 REORDER_HOLD（250ms）就跳过，重传过期的 P 帧纯属浪费带宽；关键帧丢了整个 GOP 都糊。
                    let mut order: Vec<u32> = ids.iter().take(MAX_RETRANSMIT_IDS).copied().collect();
                    order.sort_by_key(|id| {
                        let keyframe = history
                            .iter()
                            .find(|x| x.frame_id == *id)
                            .map(|x| x.keyframe)
                            .unwrap_or(false);
                        (!keyframe, std::cmp::Reverse(*id))
                    });
                    for id in order {
                        // 先取出副本再 await：不让 history 的借用跨过 await 点。
                        let frame = history.iter().find(|x| x.frame_id == id).cloned();
                        let Some(frame) = frame else {
                            missing += 1;
                            continue;
                        };
                        // 非关键帧有字节预算：一次丢包风暴里请求几十帧时，把带宽
                        // 全砸在 P 帧上反而会挤掉正在发的实时帧。关键帧不受此限。
                        if !frame.keyframe
                            && delta_bytes + frame.data.len() as u64 > RETRANSMIT_DELTA_BYTES
                        {
                            skipped += 1;
                            continue;
                        }
                        let group = fec_group.load(Ordering::Relaxed);
                        match send_encoded(&quic_conn, &mut writer, &frame, group, &mut pacer).await {
                            Ok(()) => {
                                sent += 1;
                                resent_bytes += frame.data.len() as u64;
                                if !frame.keyframe {
                                    delta_bytes += frame.data.len() as u64;
                                }
                            }
                            Err(fail) if fail.fatal => {
                                send_error = Some(fail.message);
                                fatal = true;
                                break;
                            }
                            Err(fail) => {
                                debug!(error = %fail.message, frame_id = id, "重传失败");
                                missing += 1;
                            }
                        }
                    }
                    if fatal {
                        break;
                    }
                    info!(
                        event = "retransmit",
                        requested = ids.len(),
                        sent,
                        missing,
                        skipped,
                        bytes = resent_bytes,
                        "按控制端请求补发历史帧（关键帧优先）"
                    );
                }
            }
        }

        // Stop capture and command processing before restoring the connection baseline.
        // In particular, a frozen/static capture must not keep its restore guard alive forever.
        drop(audio_forward);
        drop(audio_tx);
        reader_task.abort();
        let _ = reader_task.await;
        if kicked_by_host || next_controller.is_some() {
            let msg = if (hello.caps & CAP_KICK) != 0 {
                Message::Kicked(Kicked::new(KICK_RETRY_SEC))
            } else {
                Message::Bye
            };
            let _ = tokio::time::timeout(Duration::from_millis(350), async {
                writer.send(&msg).await?;
                writer.flush().await
            })
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        drop(writer);
        if let Some(connection) = &quic_conn {
            connection.close(0u32.into(), b"session ended");
        }
        rx.close();
        ctrl_rx.close();
        if let Err(e) = tokio::task::spawn_blocking(move || capture_task.join()).await {
            warn!(error = %e, "等待采集线程结束失败");
        }
        let mut saved = mode_guard.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut restore) = saved.take() {
            let mut vdd = vdd_ondemand.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = vdd.restore_and_release(&mut restore) {
                tracing::error!(error = %e, "连接结束后恢复屏幕失败");
            }
        }
        drop(saved);

        let audit_end = if next_controller.is_some() {
            "replaced"
        } else if kicked_by_host {
            "kicked"
        } else if send_error.is_some() {
            "error"
        } else {
            "peer_closed"
        };
        if let Some(e) = send_error {
            warn!(error = %e, "会话结束");
        }
        // 统一收尾日志：面板靠它把"正在推流"改回"等待连接"，
        // 不管这次结束是对方断开、面板踢人还是出错，都需要这一句。
        info!(
            frames = stats.sent_frames.load(Ordering::Relaxed),
            duration_ms = audit_start.elapsed().as_millis() as u64,
            "会话已结束，等待下一个控制端"
        );
        drop(account_session);
        // 审计写失败不影响会话：它不是业务路径，只是一条给人看的记录。
        let record = hrafnspan_common::SessionRecord {
            started_unix: audit_started_unix,
            duration_ms: audit_start.elapsed().as_millis() as u64,
            peer: peer.to_string(),
            transport: audit_transport.to_string(),
            frames: stats.sent_frames.load(Ordering::Relaxed),
            bytes: stats.sent_bytes.load(Ordering::Relaxed),
            end: audit_end.to_string(),
        };
        match hrafnspan_common::append_session(&hrafnspan_common::audit_dir(&data_dir), &record) {
            Ok(path) => debug!(
                path = %path.display(),
                peer = %record.peer,
                duration_ms = record.duration_ms,
                frames = record.frames,
                "会话审计已记录"
            ),
            Err(e) => warn!(error = %e, "会话审计写入失败（不影响会话）"),
        }
        if let Some(h) = &helper {
            h.detach_control();
            h.sample().clients.store(0, Ordering::Relaxed);
        }
        if single_session {
            info!("单会话模式，退出");
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ThreadCheckedCapture {
        gpu: bool,
        owner: std::thread::ThreadId,
    }

    impl Capture for ThreadCheckedCapture {
        fn size(&self) -> (u32, u32) {
            (2, 2)
        }

        fn backend(&self) -> &'static str {
            "thread-check"
        }

        fn outputs_gpu_frames(&self) -> bool {
            self.gpu
        }

        fn next_frame(&mut self, _: u32) -> Result<Option<FrameData>, CaptureError> {
            if self.gpu {
                assert_eq!(std::thread::current().id(), self.owner);
            }
            Ok(Some(FrameData::new(2, 2, vec![0; 16])))
        }
    }

    fn thread_checked_pump(gpu: bool) -> FramePump {
        FramePump::new(
            Box::new(ThreadCheckedCapture {
                gpu,
                owner: std::thread::current().id(),
            }),
            true,
            Arc::new(Stats::new()),
            Arc::new(AtomicU8::new(60)),
            Arc::new(Mutex::new(secure_stream::SecureDesktop::new(0, false))),
        )
    }

    #[test]
    fn gpu_capture_stays_on_encoder_thread() {
        let mut pump = thread_checked_pump(true);
        assert!(!pump.threaded);
        assert!(pump.join.is_none());
        assert!(pump.next(1).unwrap().is_some());
    }

    #[test]
    fn switching_to_gpu_capture_joins_cpu_pipeline() {
        let mut pump = thread_checked_pump(false);
        assert!(pump.threaded);
        assert!(pump.join.is_some());
        pump.set_capture(Box::new(ThreadCheckedCapture {
            gpu: true,
            owner: std::thread::current().id(),
        }));
        assert!(!pump.threaded);
        assert!(pump.join.is_none());
        assert!(pump.next(1).unwrap().is_some());
    }

    #[test]
    fn pointer_update_keeps_the_pending_desktop_frame() {
        let slot = PumpSlot::new();
        let desktop = FrameData::new(2, 2, vec![0; 16]);
        assert!(slot.put(PumpMsg::Frame(desktop.clone())).is_none());
        let ignored = slot.put(PumpMsg::Frame(FrameData::unchanged(2, 2)));
        assert!(matches!(ignored, Some(PumpMsg::Frame(frame)) if frame.is_unchanged()));
        assert!(
            matches!(slot.take(Duration::ZERO), Some(PumpMsg::Frame(frame)) if frame == desktop)
        );
    }

    #[test]
    fn desktop_capture_is_the_windows_default_and_test_capture_is_explicit() {
        let default = Args::try_parse_from(["hrafnspan-agent"]).unwrap();
        assert_eq!(
            default.capture,
            if cfg!(windows) { "dxgi" } else { "synthetic" }
        );
        let test = Args::try_parse_from(["hrafnspan-agent", "--capture", "synthetic"]).unwrap();
        assert_eq!(test.capture, "synthetic");
    }

    #[test]
    fn kbps_is_clamped_by_the_host_cap() {
        // 被控端设了上限：请求再大也只按上限下发。
        assert_eq!(clamp_kbps(8000, 2000), 2000);
        // 请求比上限低就尊重请求（客户端自己省流量时不该被抬高）。
        assert_eq!(clamp_kbps(1500, 4000), 1500);
        // 上限 0 = 不限，原样放行。
        assert_eq!(clamp_kbps(8000, 0), 8000);
        // 请求 0（老客户端/脚本没给码率）按上限兜底。
        assert_eq!(clamp_kbps(0, 2000), 2000);
        // 两边都 0：不收窄。
        assert_eq!(clamp_kbps(0, 0), 0);
    }

    #[test]
    fn link_code_loopback_is_appended_last_and_keeps_limit() {
        let addrs = vec![
            std::net::Ipv4Addr::new(192, 168, 5, 11),
            std::net::Ipv4Addr::new(172, 25, 80, 1),
            std::net::Ipv4Addr::new(192, 168, 77, 1),
            std::net::Ipv4Addr::new(10, 0, 0, 5),
        ];
        let eps = link_code_endpoints(addrs.clone(), 9700, true);
        assert_eq!(eps.len(), hrafnspan_proto::linkcode::MAX_ENDPOINTS);
        assert_eq!(
            eps.last(),
            Some(&hrafnspan_proto::linkcode::LinkEndpoint::V4(
                [127, 0, 0, 1],
                9700
            )),
            "回环必须排最后，不能挤掉真实网卡地址的顺序"
        );
        // 关掉时保持原顺序、不出现回环。
        let plain = link_code_endpoints(addrs, 9700, false);
        assert_eq!(plain.len(), hrafnspan_proto::linkcode::MAX_ENDPOINTS);
        assert!(!plain.iter().any(|e| matches!(
            e,
            hrafnspan_proto::linkcode::LinkEndpoint::V4([127, 0, 0, 1], _)
        )));
    }

    /// 有 UPnP 映射时连接码必须给它留一格：4 个槽位里内网、公网、回环各就各位，
    /// 不能因为先 take(4) 再把公网追加到第 5 个而被 generate_with_endpoints 截掉。
    #[test]
    fn link_code_reserves_slot_for_upnp_endpoint() {
        use hrafnspan_proto::linkcode::LinkEndpoint;
        let addrs = vec![
            std::net::Ipv4Addr::new(192, 168, 5, 11),
            std::net::Ipv4Addr::new(172, 25, 80, 1),
            std::net::Ipv4Addr::new(192, 168, 77, 1),
            std::net::Ipv4Addr::new(10, 0, 0, 5),
        ];
        let mapped = direct_upnp::MappedEndpoint {
            addr: "8.8.8.8:40000".to_string(),
            external_ip: "8.8.8.8".parse().expect("测试 IP"),
            external_port: 40000,
            internal_port: 9700,
        };
        let eps = link_code_endpoints_with_upnp(addrs, 9700, true, Some(&mapped));
        assert_eq!(eps.len(), hrafnspan_proto::linkcode::MAX_ENDPOINTS);
        assert_eq!(eps[0], LinkEndpoint::V4([192, 168, 5, 11], 9700));
        assert_eq!(eps[1], LinkEndpoint::V4([172, 25, 80, 1], 9700));
        assert_eq!(eps[2], LinkEndpoint::V4([8, 8, 8, 8], 40000));
        assert_eq!(eps[3], LinkEndpoint::V4([127, 0, 0, 1], 9700));

        // 没有内网地址时公网端点自己也能成码。
        let only_upnp = link_code_endpoints_with_upnp(Vec::new(), 9700, false, Some(&mapped));
        assert_eq!(only_upnp, vec![LinkEndpoint::V4([8, 8, 8, 8], 40000)]);
    }

    /// IPv6 外部地址不属于本 crate 的 UPnP 能力范围，不能混进 IPv4 连接码。
    #[test]
    fn link_code_ignores_ipv6_upnp_endpoint() {
        let mapped = direct_upnp::MappedEndpoint {
            addr: "[2001:db8::1]:40000".to_string(),
            external_ip: "2001:db8::1".parse().expect("测试 IP"),
            external_port: 40000,
            internal_port: 9700,
        };
        let eps = link_code_endpoints_with_upnp(Vec::new(), 9700, false, Some(&mapped));
        assert!(eps.is_empty());
    }

    #[test]
    fn first_failure_notifies_then_stays_quiet() {
        let mut t = AvailabilityTracker::new();
        let (n1, w1) = t.on_err(&CaptureError::AccessLost);
        let n = n1.expect("首次失败必须通告，否则控制端会以为画面只是卡了");
        assert_eq!(n.code, NoticeCode::CaptureUnavailable);
        assert_eq!(n.level, NoticeLevel::Warn);
        assert!(
            n.text.contains("恢复后会自动继续"),
            "措辞必须说明连接仍然在、画面会自己回来: {}",
            n.text
        );
        assert_eq!(w1, Duration::from_millis(100));

        let (n2, w2) = t.on_err(&CaptureError::AccessLost);
        assert!(n2.is_none(), "连续失败不应重复通告");
        assert!(w2 > w1, "重试间隔应指数退避");
    }

    #[test]
    fn recovery_notifies_once_and_resets_backoff() {
        let mut t = AvailabilityTracker::new();
        assert!(t.on_ok().is_none(), "正常状态不该产生恢复通告");
        let _ = t.on_err(&CaptureError::Platform("设备被移除".into()));
        let n = t.on_ok().expect("恢复必须通告");
        assert_eq!(n.code, NoticeCode::CaptureResumed);
        assert!(t.on_ok().is_none(), "恢复通告只发一次");
        assert_eq!(t.backoff, Duration::from_millis(100), "恢复后应重置退避");
    }

    /// 驱动报的模式要去重、过滤非法值、按面积排序：下拉框的顺序与可点性全靠这一步。
    #[test]
    fn fit_modes_dedups_filters_and_sorts() {
        use hrafnspan_capture::display::ModeInfo;
        let raw = vec![
            ModeInfo {
                width: 1280,
                height: 720,
                refresh: 60,
            },
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 60,
            },
            // EnumDisplaySettings 会对同一规格原样重复，不去重会在下拉里出现两条一样的。
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 60,
            },
            ModeInfo {
                width: 1920,
                height: 1080,
                refresh: 144,
            },
            // 协议不收 0 尺寸：留在表里会让整条消息校验失败，等于把整张表弄丢。
            ModeInfo {
                width: 0,
                height: 0,
                refresh: 60,
            },
        ];
        let fit = fit_modes(raw);
        assert_eq!(fit.len(), 3, "重复项与非法项都应被丢掉: {fit:?}");
        assert_eq!(
            fit[0],
            DisplayModeEntry::new(1920, 1080, 60),
            "面积大的排前面"
        );
        assert_eq!(
            fit[1],
            DisplayModeEntry::new(1920, 1080, 144),
            "同面积按刷新率升序"
        );
        assert_eq!(fit[2], DisplayModeEntry::new(1280, 720, 60));
    }

    #[test]
    fn fit_modes_caps_entry_count() {
        use hrafnspan_capture::display::ModeInfo;
        let raw: Vec<ModeInfo> = (0..(MAX_DISPLAY_MODES_PER_OUTPUT as u32 + 50))
            // 每条宽都不同，否则去重会先把它们的数量降下来、测不到截断。
            .map(|i| ModeInfo {
                width: 320 + i * 2,
                height: 480,
                refresh: 60,
            })
            .collect();
        let fit = fit_modes(raw);
        assert_eq!(fit.len(), MAX_DISPLAY_MODES_PER_OUTPUT);
        // 截断后仍必须是协议收得下的表，否则被控端会一条都发不出去。
        let modes = DisplayModes::new(vec![OutputModes::new(
            0,
            DisplayModeEntry::new(1280, 720, 60),
            fit,
        )]);
        assert!(modes.validate().is_ok());
    }

    /// 小于协议下限（320）的合成画布不能进模式表：
    /// 非法条目会让整条 DisplayModes 消息校验失败、会话当场结束，所以这里直接过滤。
    #[test]
    fn tiny_synthetic_canvas_advertises_no_modes() {
        let spec = CaptureSpec::Synthetic {
            width: 320,
            height: 240,
            resize: None,
            static_image: false,
        };
        let modes = build_display_modes(spec);
        assert!(
            modes.outputs.is_empty(),
            "240 高的模式发不出去，必须整块丢掉"
        );
        assert!(
            modes.validate().is_ok(),
            "空表本身要能通过校验（send 会跳过它）"
        );

        // 多屏模拟同样是"大屏合法、小屏不合法"时只留下能发的那些。
        let multi = CaptureSpec::SyntheticMulti {
            width: 160,
            height: 120,
            output: 0,
        };
        let modes = build_display_modes(multi);
        // 每条 160x120 的倍数都要过"宽高都不小于 320"这一关：160x120、320x240 都不行，
        // 只剩 480x360 与 640x480。
        assert_eq!(modes.outputs.len(), 2, "只有 480x360 与 640x480 是合法模式");
        assert!(modes.validate().is_ok());
    }
    /// 合成源的预设必须就是它真实的画布尺寸，不能编造一批"标准分辨率"糊弄界面。
    #[test]
    fn synthetic_display_modes_report_real_canvas() {
        let spec = CaptureSpec::Synthetic {
            width: 1280,
            height: 720,
            resize: None,
            static_image: false,
        };
        let modes = build_display_modes(spec);
        assert_eq!(modes.outputs.len(), 1);
        let o = &modes.outputs[0];
        assert_eq!(o.index, 0);
        assert_eq!(o.current, DisplayModeEntry::new(1280, 720, 0));
        assert_eq!(o.modes, vec![DisplayModeEntry::new(1280, 720, 0)]);
        assert!(modes.validate().is_ok());

        // 多屏模拟：每块屏的尺寸都真实可采，只报第一块会让控制端以为另外三块不存在。
        let multi = CaptureSpec::SyntheticMulti {
            width: 640,
            height: 360,
            output: 0,
        };
        let modes = build_display_modes(multi);
        assert_eq!(modes.outputs.len(), 4);
        assert_eq!(
            modes.outputs[1].current,
            DisplayModeEntry::new(1280, 720, 0)
        );
        assert_eq!(
            modes.outputs[3].current,
            DisplayModeEntry::new(2560, 1440, 0)
        );
        assert!(modes.validate().is_ok());
    }

    /// 带序号的请求只能改正在采集的那块屏：改了别的屏既看不见，也没有回滚时机。
    #[tokio::test]
    async fn set_output_mode_refuses_other_output() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let stage = Arc::new(AtomicU8::new(MODE_IDLE));
        let guard = Arc::new(std::sync::Mutex::new(None));
        let request = Arc::new(AtomicU64::new(0));
        let spec = CaptureSpec::SyntheticMulti {
            width: 640,
            height: 360,
            output: 0,
        };
        apply_display_mode(
            spec,
            true,
            true,
            &stage,
            &guard,
            &request,
            &tx,
            Some(1),
            (1280, 720, 60),
        )
        .await;
        match rx.recv().await.expect("必须回一条结果，控制端不能靠猜") {
            Message::DisplayModeResult(r) => {
                assert!(!r.ok);
                assert!(
                    r.message.contains("正在采集"),
                    "拒绝理由要指出只能改正在采集的屏: {}",
                    r.message
                );
            }
            other => panic!("期望 DisplayModeResult，实际 {other:?}"),
        }
        // 拒绝必须发生在动红绿灯之前，否则采集器会被挂在一个等不到的请求上。
        assert_eq!(stage.load(Ordering::Acquire), MODE_IDLE);
        assert_eq!(request.load(Ordering::Relaxed), 0);
    }

    /// 没开 --display-mode 时必须给出能照做的理由，而不是一句"失败"。
    #[tokio::test]
    async fn display_mode_refused_when_disabled() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let stage = Arc::new(AtomicU8::new(MODE_IDLE));
        let guard = Arc::new(std::sync::Mutex::new(None));
        let request = Arc::new(AtomicU64::new(0));
        let spec = CaptureSpec::Synthetic {
            width: 640,
            height: 360,
            resize: None,
            static_image: false,
        };
        apply_display_mode(
            spec,
            false,
            false,
            &stage,
            &guard,
            &request,
            &tx,
            None,
            (1280, 720, 60),
        )
        .await;
        match rx.recv().await.expect("必须回一条结果") {
            Message::DisplayModeResult(r) => {
                assert!(!r.ok);
                assert!(
                    r.message.contains("--display-mode on"),
                    "拒绝理由要告诉用户怎么打开: {}",
                    r.message
                );
            }
            other => panic!("期望 DisplayModeResult，实际 {other:?}"),
        }
        assert_eq!(stage.load(Ordering::Acquire), MODE_IDLE);
    }
    /// 降档后的编码尺寸必须仍是偶数：H.264 的 NV12 输入按 2x2 宏块处理，
    /// 奇数边长会被编码器拒掉（真机上表现为「每帧编码失败」）。
    #[test]
    fn scaled_dims_are_even_and_halve() {
        assert_eq!(scaled_dims(1920, 1080, 1), (1920, 1080), "1 倍必须原样");
        assert_eq!(scaled_dims(1920, 1081, 1), (1920, 1080), "奇数高要向下取偶");
        assert_eq!(scaled_dims(1920, 1080, 2), (960, 540));
        assert_eq!(scaled_dims(2560, 1600, 2), (1280, 800));
        assert_eq!(scaled_dims(1919, 1079, 2), (958, 538));
    }

    #[test]
    fn frame_activity_distinguishes_identical_small_and_large_updates() {
        let original = FrameData::new(40, 40, vec![0; 40 * 40 * 4]);
        let mut changed = FrameData::new(40, 40, original.bgra.clone());
        assert_eq!(
            frame_activity(Some(&original), &changed),
            FrameActivity::Still
        );
        changed.bgra[0] = 1;
        assert_eq!(
            frame_activity(Some(&original), &changed),
            FrameActivity::Small
        );
        changed.bgra[..48].fill(1);
        assert_eq!(
            frame_activity(Some(&original), &changed),
            FrameActivity::Active
        );
        assert_eq!(frame_activity(None, &changed), FrameActivity::Active);
    }

    /// 极小的窗口除以倍数后不能变成 0（0 尺寸的编码器建不起来，会让整条推流挂掉）。
    #[test]
    fn scaled_dims_never_collapse_to_zero() {
        assert_eq!(scaled_dims(3, 3, 2), (2, 2));
        assert_eq!(scaled_dims(1, 1, 8), (2, 2));
        assert_eq!(scaled_dims(0, 0, 2), (2, 2));
    }

    /// 降档后再升回原生分辨率时，上一档的缩小缓冲必须被丢弃。
    /// 否则 scaled_frame 里还是 1920x1080 的旧像素，而编码器已按 3840x2160 重建，每帧都因尺寸不一致被丢弃、画面永久冻结。
    #[test]
    fn upscale_clears_scaled_frame() {
        use hrafnspan_capture::downscale::box_downscale_into;
        let native = FrameData::new(3840, 2160, vec![0u8; 3840 * 2160 * 4]);
        let mut scaled_frame: Option<FrameData> = None;
        // 第一拍：降档到 2 倍，缓冲里是 1920x1080。
        let scale_now = 2;
        assert!(box_downscale_into(&native, scale_now, &mut scaled_frame));
        assert_eq!(
            scaled_frame.as_ref().map(|f| (f.width, f.height)),
            Some((1920, 1080))
        );
        // 第二拍：升回原生。与 main 循环里同一段逻辑。
        let scale_now = 1;
        if scale_now > 1 {
            let _ = box_downscale_into(&native, scale_now, &mut scaled_frame);
        } else {
            scaled_frame = None;
        }
        assert!(
            scaled_frame.is_none(),
            "升回原生分辨率后不能残留上一档的缩小缓冲"
        );
    }

    /// 关闭自适应时 current_scale 恒为 1：调用点由此可以无条件走同一条路径。
    #[test]
    fn current_scale_defaults_to_one() {
        assert_eq!(current_scale(&None), 1);
        let auto = Some(hrafnspan_common::AutoScale::new(480, 2));
        assert_eq!(current_scale(&auto), 1, "刚建起来是 1 倍");
    }

    #[test]
    fn backoff_is_capped() {
        let mut t = AvailabilityTracker::new();
        let mut last = Duration::ZERO;
        for _ in 0..40 {
            last = t.on_err(&CaptureError::AccessLost).1;
        }
        assert_eq!(
            last, MAX_BACKOFF,
            "退避必须收敛到上限，否则恢复会被拖到几十秒后"
        );
    }

    /// 真实局域网地址必须排在虚拟网卡/链路本地地址前面：
    /// 控制端照列表顺序拨，顺序反了就是每次连接先等两三个 TCP 超时。
    #[test]
    fn presence_endpoint_rank_prefers_real_lan_over_virtual_adapters() {
        let order = [
            [192, 168, 5, 11],
            [10, 0, 0, 2],
            [172, 20, 0, 1],
            [172, 30, 48, 1],
            [8, 8, 8, 8],
            [198, 18, 0, 1],
            [198, 19, 255, 254],
            [169, 254, 3, 4],
            [127, 0, 0, 1],
        ];
        let ranks: Vec<u8> = order.iter().map(|ip| presence_endpoint_rank(*ip)).collect();
        assert!(
            ranks.windows(2).all(|pair| pair[0] <= pair[1]),
            "排序权重必须单调不降: {ranks:?}"
        );
        // 排最后的两类：链路本地与回环；198.18/15 排在它们之前、真实局域网之后。
        assert_eq!(presence_endpoint_rank([169, 254, 3, 4]), 8);
        assert_eq!(presence_endpoint_rank([127, 0, 0, 1]), 9);
        assert!(presence_endpoint_rank([198, 18, 0, 1]) < 8);
        assert!(presence_endpoint_rank([198, 18, 0, 1]) > presence_endpoint_rank([8, 8, 8, 8]));
    }

    /// UPnP 端点只能来自网关的真实答复：有映射时追加在最后，没有时不动列表。
    #[test]
    fn presence_appends_upnp_endpoint_after_lan_addresses() {
        use hrafnspan_signal::presence::PresenceEndpoint;
        let lan = vec![PresenceEndpoint::new("192.168.1.5:9500", "lan")];

        // 没有映射：列表原样（只做一次可拨号过滤）。
        let unchanged = with_upnp_endpoint(lan.clone(), None);
        assert_eq!(unchanged, lan);

        let mapped = direct_upnp::MappedEndpoint {
            addr: "8.8.8.8:40000".to_string(),
            external_ip: "8.8.8.8".parse().expect("测试 IP"),
            external_port: 40000,
            internal_port: 9500,
        };
        let merged = with_upnp_endpoint(lan, Some(mapped));
        assert_eq!(merged.len(), 2);
        assert_eq!(
            merged[0].addr, "192.168.1.5:9500",
            "内网地址必须还排在前面，同网段时它是更快的那条"
        );
        assert_eq!(merged[1].addr, "8.8.8.8:40000");
        assert_eq!(merged[1].source, "upnp");
    }

    /// 只监听回环时 presence 本来就没有可报端点；插进来的 UPnP 端点必须能独立成行，
    /// 不能被「回环被过滤」一起带走。
    #[test]
    fn presence_upnp_endpoint_survives_dialable_filter() {
        use hrafnspan_signal::presence::PresenceEndpoint;
        let only_loopback = vec![PresenceEndpoint::new("127.0.0.1:9500", "loopback")];
        let mapped = direct_upnp::MappedEndpoint {
            addr: "8.8.4.4:9500".to_string(),
            external_ip: "8.8.4.4".parse().expect("测试 IP"),
            external_port: 9500,
            internal_port: 9500,
        };
        let merged = with_upnp_endpoint(only_loopback, Some(mapped));
        assert_eq!(merged.len(), 1, "回环被过滤，公网端点保留");
        assert_eq!(merged[0].source, "upnp");
    }

    /// 账号候选/上报地址：没有映射时一条都不加；有映射时排在最后。
    #[test]
    fn account_addrs_append_upnp_endpoint_last() {
        let lan = vec!["192.168.1.5:9500".to_string()];
        assert_eq!(with_upnp_addr(lan.clone(), None, 8), lan);

        let mapped = direct_upnp::MappedEndpoint {
            addr: "8.8.8.8:40000".to_string(),
            external_ip: "8.8.8.8".parse().expect("测试 IP"),
            external_port: 40000,
            internal_port: 9500,
        };
        let merged = with_upnp_addr(lan, Some(mapped), 8);
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0], "192.168.1.5:9500");
        assert_eq!(merged[1], "8.8.8.8:40000");
    }

    /// 服务端只收 8 条：满了要替换最末一条，而不是把公网端点丢掉。
    #[test]
    fn account_addrs_respect_limit_and_keep_upnp() {
        let full: Vec<String> = (1..=8).map(|i| format!("10.0.0.{i}:9500")).collect();
        let mapped = direct_upnp::MappedEndpoint {
            addr: "8.8.4.4:40000".to_string(),
            external_ip: "8.8.4.4".parse().expect("测试 IP"),
            external_port: 40000,
            internal_port: 9500,
        };
        let merged = with_upnp_addr(full, Some(mapped), 8);
        assert_eq!(merged.len(), 8);
        assert_eq!(merged[7], "8.8.4.4:40000");
        assert!(!merged.iter().any(|addr| addr == "10.0.0.8:9500"));
    }

    #[test]
    fn account_addrs_dedupe_upnp_endpoint() {
        let addrs = vec!["8.8.8.8:40000".to_string(), "192.168.1.5:9500".to_string()];
        let mapped = direct_upnp::MappedEndpoint {
            addr: "8.8.8.8:40000".to_string(),
            external_ip: "8.8.8.8".parse().expect("测试 IP"),
            external_port: 40000,
            internal_port: 9500,
        };
        let merged = with_upnp_addr(addrs, Some(mapped), 8);
        assert_eq!(merged, vec!["192.168.1.5:9500", "8.8.8.8:40000"]);
    }
}

#[cfg(all(test, windows))]
mod control_pipe_tests {
    use super::{control_reply, PipeCodeCtx, PipeReply};
    use hrafnspan_proto::linkcode::LinkEndpoint;

    /// 没有监听端口的场景（例如 --helper 模式）：要明确回 error，而不是假装给了码。
    #[test]
    fn newcode_without_port_reports_error() {
        let reply = control_reply("newcode", None, None);
        assert!(matches!(reply, PipeReply::Error(_)), "缺上下文时应回 error");
        assert!(reply.to_line().starts_with("error "));
    }

    /// 有上下文时必须给出一条能被 control 端解析的码：格式与启动时的 LINK_CODE 一致。
    #[test]
    fn newcode_with_context_returns_code_line() {
        let ctx = PipeCodeCtx {
            pubkey: [7u8; 32],
            endpoints: vec![LinkEndpoint::V4([127, 0, 0, 1], 9611)],

            auth: None,
        };
        let reply = control_reply("newcode", Some(&ctx), None);
        let line = reply.to_line();
        assert!(line.starts_with("CODE="), "拿到的是: {line}");
        let code = line.trim_end().trim_start_matches("CODE=");
        // 码本身必须能被解析器认回来，否则面板复制给用户也是废的。
        let parsed = hrafnspan_linkcode::parse(code).expect("生成的码应能解析");
        // 过期由 parse 自己判（内部用系统时钟），能解析回来就说明有效期还在。
        assert_eq!(parsed.endpoints().len(), 1);
    }

    /// 命令表：disconnect 要额外唤醒主循环，未知命令要原样回显便于排查。
    #[test]
    fn known_and_unknown_commands() {
        assert!(matches!(
            control_reply("disconnect", None, None),
            PipeReply::Disconnect
        ));
        assert_eq!(control_reply("disconnect", None, None).to_line(), "ok\n");
        assert!(matches!(control_reply("status", None, None), PipeReply::Ok));
        match control_reply("restart", None, None) {
            PipeReply::Unknown(cmd) => assert_eq!(cmd, "restart"),
            other => panic!("未知命令应回 Unknown，实际 {}", other.to_line()),
        }
        assert_eq!(
            control_reply("restart", None, None).to_line(),
            "unknown restart\n"
        );
    }

    /// sendfile：相对路径、空路径、不存在的路径都必须在本地就被拒，
    /// 不能投进会话再失败（那时用户只看到"发了没反应"）。
    #[test]
    fn sendfile_validates_path_locally() {
        use super::parse_sendfile;
        assert!(matches!(
            parse_sendfile("relative-a.bin"),
            PipeReply::Error(_)
        ));
        assert!(matches!(parse_sendfile(""), PipeReply::Error(_)));
        assert!(matches!(
            parse_sendfile("D:\\definitely-missing-hrafnspan-s3.bin"),
            PipeReply::Error(_)
        ));
        // 校验通过但槽位为空（没有活动会话）：必须回 error。
        let file = std::env::temp_dir().join("hrafnspan-s3-sendfile-probe.bin");
        std::fs::write(&file, b"x").unwrap();
        let slot: std::sync::Arc<
            std::sync::Mutex<Option<tokio::sync::mpsc::Sender<super::PushBatch>>>,
        > = std::sync::Arc::new(std::sync::Mutex::new(None));
        let reply = control_reply(&format!("sendfile {}", file.display()), None, Some(&slot));
        assert!(
            matches!(reply, PipeReply::Error(_)),
            "实际: {}",
            reply.to_line()
        );
        let _ = std::fs::remove_file(&file);
    }
}

#[cfg(test)]
mod cursor_shape_hash_tests {
    use super::cursor_shape_hash;
    use hrafnspan_proto::CursorShape;

    fn shape(id: u32, pixel: u8) -> CursorShape {
        CursorShape {
            id,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 1,
            bgra: vec![pixel; 16],
        }
    }

    #[test]
    fn same_pixels_with_a_new_handle_hash_the_same() {
        // 句柄换了（id 不同）但图案一样：不该重传。
        assert_eq!(
            cursor_shape_hash(&shape(1, 200)),
            cursor_shape_hash(&shape(2, 200))
        );
    }

    #[test]
    fn different_pixels_hash_differently() {
        assert_ne!(
            cursor_shape_hash(&shape(1, 200)),
            cursor_shape_hash(&shape(1, 201))
        );
    }

    #[test]
    fn hotspot_is_part_of_the_identity() {
        let mut a = shape(1, 10);
        let mut b = shape(1, 10);
        b.hotspot_y = 0;
        assert_ne!(cursor_shape_hash(&a), cursor_shape_hash(&b));
        a.hotspot_y = 0;
        assert_eq!(cursor_shape_hash(&a), cursor_shape_hash(&b));
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    /// 测试用注入器：把注入过的事件记下来，供测试验证「断线会释放」。
    struct EchoInjector {
        seen: Arc<std::sync::Mutex<Vec<hrafnspan_proto::InputEvent>>>,
    }

    impl hrafnspan_input::Injector for EchoInjector {
        fn inject(
            &mut self,
            event: &hrafnspan_proto::InputEvent,
        ) -> Result<(), hrafnspan_input::InputError> {
            self.seen.lock().unwrap().push(event.clone());
            Ok(())
        }

        fn name(&self) -> &'static str {
            "echo"
        }
    }

    #[test]
    fn drop_releases_held_keys_and_buttons() {
        use hrafnspan_input::Injector;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let mut inj = ReleaseOnDrop::new(Box::new(EchoInjector {
                seen: Arc::clone(&seen),
            }));
            inj.inject(&hrafnspan_proto::InputEvent::MouseButtonDown {
                button: 0,
                x: 40,
                y: 30,
            })
            .unwrap();
            inj.inject(&hrafnspan_proto::InputEvent::KeyDown {
                vk: 0x11,
                scan: 0x1D,
                extended: false,
            })
            .unwrap();
            assert_eq!(seen.lock().unwrap().len(), 2);
        }
        let events = seen.lock().unwrap();
        assert_eq!(
            events.len(),
            4,
            "会话结束必须补发两个抬起，否则远端会卡住按键"
        );
        assert!(matches!(
            events[2],
            hrafnspan_proto::InputEvent::MouseButtonUp {
                button: 0,
                x: 40,
                y: 30
            }
        ));
        assert!(matches!(
            events[3],
            hrafnspan_proto::InputEvent::KeyUp { vk: 0x11, .. }
        ));
    }

    #[test]
    fn drop_without_held_input_injects_nothing() {
        use hrafnspan_input::Injector;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        {
            let mut inj = ReleaseOnDrop::new(Box::new(EchoInjector {
                seen: Arc::clone(&seen),
            }));
            // 按下又抬起：会话结束时没有东西需要收回。
            inj.inject(&hrafnspan_proto::InputEvent::KeyDown {
                vk: 65,
                scan: 0x1E,
                extended: false,
            })
            .unwrap();
            inj.inject(&hrafnspan_proto::InputEvent::KeyUp {
                vk: 65,
                scan: 0x1E,
                extended: false,
            })
            .unwrap();
        }
        assert_eq!(seen.lock().unwrap().len(), 2);
    }
}

#[cfg(test)]
mod desktop_quality_tests {
    use super::small_update_bitrate;
    #[test]
    fn small_updates_have_a_native_detail_floor() {
        assert_eq!(small_update_bitrate(8_000, 1920, 1080, 60), 7_464);
        assert_eq!(small_update_bitrate(20_000, 1920, 1080, 60), 15_000);
        assert_eq!(small_update_bitrate(8_000, 3840, 2160, 60), 8_000);
    }
    #[test]
    fn never_exceeds_user_or_network_cap() {
        assert_eq!(small_update_bitrate(2_000, 1920, 1080, 60), 2_000);
        assert_eq!(small_update_bitrate(0, 1920, 1080, 60), 0);
    }
}
