//! 主控端：数据面全部委托给 hrafnspan-client，这里只做命令行、日志、可选导帧、重连与呈现胶水。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use hrafnspan_client::{
    rendezvous, write_bmp, BitrateController, BitratePolicy, Client, ClientConfig, ClientError,
    ClientEvent, FecController, LatencySnapshot, PresentSink, Spread,
};
use hrafnspan_common::{init_logging, install_panic_hook};
use hrafnspan_proto::{CodecId, InputEvent};

/// 回声参考：播放线程把刚放出去的 PCM 写进这个环形队列，上行麦克风线程取它做 AEC 的参考信号。
///
/// 用共享队列而不是把 sink 直接交给 AEC：播放与采集是两条独立线程，抖动缓冲与声卡延迟让它们无法逐样本对齐。
type EchoRef =
    std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<hrafnspan_audio::PcmChunk>>>;

/// 参考环里保留多少帧（20 ms/帧 → 200 ms）：够覆盖抖动缓冲带来的滞后。
const ECHO_REF_FRAMES: usize = 10;

/// 这一次会话实际用的那条呈现路径的分段统计。
///
/// 三条路（窗口 BitBlt / 共享内存 / 不呈现）分开记：混在一起时 p95 既不像窗口也不像共享内存；取样本最多的那条。
fn active_latency(l: &LatencySnapshot) -> (Spread, Spread, &'static str) {
    let mut best = (l.present_window, l.e2e_window, "window");
    if l.e2e_ipc.samples > best.1.samples {
        best = (l.present_ipc, l.e2e_ipc, "ipc");
    }
    if l.e2e_none.samples > best.1.samples {
        best = (l.present_none, l.e2e_none, "none");
    }
    best
}

/// 一组延迟的 JSON 表示。外壳只要显示数字，不该自己再算分位。
fn spread_json(s: &Spread) -> serde_json::Value {
    serde_json::json!({
        "p50": s.p50_us,
        "p95": s.p95_us,
        "max": s.max_us,
        "last": s.last_us,
        "samples": s.samples,
    })
}

mod account;
mod account_cli;
mod display_queue;
mod fast_input;
#[cfg(windows)]
mod ipcshm;
mod present;
mod segments;
use tracing::{debug, info, warn};

/// 接收侧的剪贴板策略：远端能不能把内容写进**本机**剪贴板。
///
/// 方向是不对称的：本地复制照常发给被控端（用户自己的操作），而远端往本机写是**对端可控的副作用**。默认三项全开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ClipboardPolicy {
    text: bool,
    image: bool,
    files: bool,
}

impl Default for ClipboardPolicy {
    fn default() -> Self {
        Self {
            text: true,
            image: true,
            files: true,
        }
    }
}

impl ClipboardPolicy {
    /// 由三个开关合成。总开关关掉时三项全拒（--accept-clipboard off 一把关）。
    fn from_switches(master: bool, image: bool, files: bool) -> Self {
        Self {
            text: master,
            image: master && image,
            files: master && files,
        }
    }

    /// 是否有任何一项被拒（用来决定要不要在会话开始打一行策略说明）。
    fn is_restrictive(&self) -> bool {
        !(self.text && self.image && self.files)
    }

    fn describe(&self) -> String {
        format!(
            "text={} image={} files={}",
            self.text, self.image, self.files
        )
    }
}

/// 收侧策略的拒绝计数：会话结束打一行总计，验证脚本据此判断策略真的生效。
#[derive(Debug, Default, Clone, Copy)]
struct ClipboardRejected {
    text: u64,
    image: u64,
    files: u64,
}

impl ClipboardRejected {
    fn total(&self) -> u64 {
        self.text + self.image + self.files
    }
}

/// 一次会话里跨迭代共享的可变状态：收帧数 + 收侧剪贴板策略与拒绝计数。
///
/// 合成一个结构体而不是三个参数：run_session 的参数已经很多（clippy too_many_arguments 是硬门禁）。
struct SessionTally {
    got: u64,
    policy: ClipboardPolicy,
    rejected: ClipboardRejected,
}

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-viewer", about = "Hrafnspan 主控端")]
struct Args {
    #[arg(skip = fast_input::InputRouter::live())]
    fast_input: fast_input::InputRouter,
    /// 被控端地址。给了 --link-code 时这个值被忽略（地址从码里展开）。
    #[arg(long, default_value = "127.0.0.1:9500")]
    connect: String,

    /// 用连接码连接（OR1- 开头，被控端 `--link-code on` 打印）。
    ///
    /// 码里带候选地址与对端公钥指纹，连上后会核对：不符直接断开，不会「先把画面给你看再说」。
    #[arg(long)]
    link_code: Option<String>,

    /// Read the host's signed offline offer; write the signed return code to --offline-return.
    #[arg(long, requires_all = ["offline_return", "stun"], conflicts_with_all = ["link_code", "relay", "account_base"])]
    offline_offer: Option<PathBuf>,
    #[arg(long, requires = "offline_offer")]
    offline_return: Option<PathBuf>,

    /// 账号模式：信令服务器地址（比如 https://signal.example.com）。四项都给才启用。
    ///
    /// 启用后先登录账号、建一次会合会话，拿到目标设备的候选地址再连；连上之后仍走原来的解码/显示路径。
    #[arg(long)]
    account_base: Option<String>,

    /// 账号模式：登录邮箱。
    #[arg(long)]
    account_email: Option<String>,

    /// 账号模式：登录密码。密码与 TOTP 永远不会出现在日志里。
    #[arg(long)]
    account_password: Option<String>,

    /// 账号模式：账号开启了两步验证时，填当前的 6 位验证码（30 秒一换）。
    #[arg(long)]
    account_totp: Option<String>,

    /// 账号模式：要连的被控端，设备 id（32 位十六进制）或设备名都行。
    #[arg(long)]
    account_target: Option<String>,

    /// 账号会话模式：复用已保存的登录态，只给 --account-target 就能连。
    ///
    /// 桌面外壳「点账号设备卡片直接连」走这里：控制端从身份文件旁读 Cookie/CSRF，登录过期时直接报错让外壳回到登录表单。
    #[arg(
        long,
        default_value_t = false,
        conflicts_with_all = [
            "account_base",
            "account_email",
            "account_password",
            "account_totp",
            "link_code",
            "relay"
        ]
    )]
    account_session: bool,

    /// 只列出账号下的设备（JSON 行，每行一台）后退出；不需要 --account-target。
    #[arg(long, default_value_t = false)]
    list_account_devices: bool,

    /// 账号 CLI：登录并把会话存进身份目录，stdout 打一行 JSON 后退出（不建会话、不连被控端）。
    #[arg(long, default_value_t = false)]
    account_login: bool,

    /// 账号 CLI：复用已保存的会话拉设备列表，stdout 打一行 JSON 后退出。
    #[arg(long, default_value_t = false)]
    account_devices: bool,

    /// 账号 CLI：拉账号设备表（/api/account/devices，分页抓全，默认含已吊销），stdout 一行 `{"ok":true,"devices":[...],"total":N}` 后退出。
    ///
    /// 这张表带吊销态与公钥指纹，但**没有可拨地址**；导入前再用 --account-device-addr 按 id 取地址。
    #[arg(long, default_value_t = false)]
    account_device_table: bool,

    /// 账号 CLI：按设备 id 取可拨地址（/api/devices/{id}），可给多个 --device-id。
    ///
    /// 查不到就进 missing，界面标「暂无可拨地址」，绝不拿设备 id 或服务器地址编一个目标。
    #[arg(long, default_value_t = false)]
    account_device_addr: bool,

    /// Remove a device from the signed-in account and revoke its device login.
    #[arg(long, default_value_t = false)]
    account_revoke_device: bool,

    /// 账号 CLI：读注册可用性（GET /api/auth/config），stdout 一行 JSON 后退出。
    #[arg(long, default_value_t = false)]
    account_auth_config: bool,

    /// 账号 CLI：注册新账号（POST /api/auth/register），成功不自动登录。
    #[arg(long, default_value_t = false)]
    account_register: bool,

    /// 账号 CLI：发送注册邮箱验证码（POST /api/auth/register/email-code）。
    #[arg(long, default_value_t = false)]
    account_register_email_code: bool,

    /// 账号 CLI：请求重置密码邮件（POST /api/auth/password/request，永远成功）。
    #[arg(long, default_value_t = false)]
    account_password_request: bool,

    /// 注册/发码用的一次性邀请码（服务端 registration=invite 时必填）。
    #[arg(long)]
    invite_code: Option<String>,

    /// 注册验证码的 challengeId（/api/auth/register/email-code 的返回）。
    #[arg(long)]
    email_challenge: Option<String>,

    /// 邮件里的 6 位注册验证码。
    #[arg(long)]
    email_code: Option<String>,

    /// 与 --account-device-addr 搭配：要解析的设备 id，可重复给。
    #[arg(long = "device-id")]
    device_id: Vec<String>,

    /// 向 presence 服务器查某台设备当前的可拨地址，stdout 一行 JSON 后退出。
    ///
    /// 与账号模式互补：presence 只要求被控端最近 3 分钟内报过到，账号会话过期时它是最后一条线索。
    #[arg(long, default_value_t = false)]
    presence_lookup: bool,

    /// 打印本机控制端身份（client_id 与公钥），必要时现生成，单行 JSON 后退出。
    ///
    /// 无人值守部署时用它拿公钥写进被控端 trusted/，省掉一次手动配对。
    #[arg(long, default_value_t = false)]
    identity_info: bool,

    /// Internal shell action: revoke machine trust without selecting a desktop.
    #[arg(long, hide = true)]
    revoke_pairing: bool,
    #[arg(long, hide = true)]
    revoke_device: Option<String>,
    #[arg(long, hide = true, default_value_t = 1)]
    revoke_request_id: u32,

    /// 可选的设备地址服务。旧地址无法连接时，用它查找已配对设备的新地址。
    #[arg(long)]
    presence: Option<String>,

    /// 地址服务的目标设备 ID（32 位十六进制）。
    #[arg(long = "presence-device")]
    presence_device: Option<String>,

    /// 账号 CLI 的服务端地址（--account-base 的别名，优先用 --server）。
    #[arg(long)]
    server: Option<String>,

    /// 账号 CLI 的登录邮箱（--account-email 的别名，优先用 --email）。
    #[arg(long)]
    email: Option<String>,

    /// 账号 CLI 的登录密码（--account-password 的别名；绝不进日志/stdout）。
    #[arg(long)]
    password: Option<String>,

    /// 账号 CLI 的两步验证码（--account-totp 的别名，优先用 --totp）。
    #[arg(long)]
    totp: Option<String>,

    /// 机器可读输出。--account-login/--account-devices 本来就是单行 JSON，
    /// 这个开关只是让外壳显式声明"我在按 JSON 解析"。
    #[arg(long, default_value_t = false)]
    json: bool,

    /// 请求的编码：raw / h264 / h265（h265 需要被控端声明 HEVC 编码能力，
    /// 且本机建得起 HEVC 解码器；任一条件不满足会记 codec_fallback 并回落 h264）。
    #[arg(long, default_value = "raw")]
    codec: String,

    /// 请求帧率。
    #[arg(long, default_value_t = 30)]
    fps: u8,

    /// 请求码率上限（kbps），0 表示不限。
    #[arg(long, default_value_t = 8000)]
    max_kbps: u32,

    /// 解码后端：auto（默认，硬件优先、失败回退软解）/ hardware / software；硬解出问题时靠它 `同一段码流换软解还花不花` 来判断。
    #[arg(long, default_value = "auto")]
    decoder: String,

    /// 收到多少帧后退出，0 表示一直跑。
    #[arg(long, default_value_t = 0)]
    frames: u64,

    /// 把第 N 帧（从 0 开始）导出为 BMP。
    #[arg(long)]
    dump_frame: Option<u32>,

    /// BMP 输出路径。
    #[arg(long, default_value = "frame.bmp")]
    dump_path: PathBuf,

    /// 打开呈现窗口（默认关闭，避免无头环境弹窗）。
    #[arg(long, default_value_t = false)]
    present: bool,

    /// 呈现多少帧后自动退出（0 表示一直显示到用户关闭）。
    #[arg(long, default_value_t = 0)]
    present_frames: u64,

    /// 退出前把窗口客户区存成 BMP，用于自动化验证渲染结果。
    #[arg(long)]
    capture_window: Option<PathBuf>,

    /// 呈现缩放用 HALFTONE（细腻）而不是默认的 COLORONCOLOR（丢像素，快）。
    ///
    /// 4K → 1536x864 时 HALFTONE 单帧约 28 ms，占满 30 fps 的整个帧预算；COLORONCOLOR 约 0.9 ms，代价是细文字边缘轻微锯齿。
    #[arg(long, default_value_t = false)]
    present_sharp: bool,

    /// 首次配对用的配对码（8 位数字）。配对成功后身份会保存，之后可省略。
    #[arg(long)]
    pair_code: Option<String>,

    /// Connect through the experimental Windows device-session broker.
    #[arg(long)]
    session_broker: bool,

    /// Select an available session by ID from the freshly authenticated catalog.
    #[arg(long)]
    windows_session: Option<u32>,

    /// Remembered full Windows session target (including SID and logon time).
    #[arg(long, hide = true)]
    windows_session_target: Option<String>,

    /// 控制端身份文件路径。默认存到 LOCALAPPDATA\Hrafnspan\client.bin。
    #[arg(long)]
    identity: Option<PathBuf>,

    /// 交互模式：窗口可获焦点，键盘/鼠标回传到被控端（需要 --input real|dry-run 的被控端）。
    #[arg(long, default_value_t = false)]
    interactive: bool,

    /// 收到第 8 帧后发送一组固定的键鼠事件，用于无人值守验证输入通道。
    #[arg(long, default_value_t = false)]
    test_input: bool,

    /// 第 5 帧时按下鼠标左键与 Ctrl 且故意不发抬起，然后照常退出：
    /// 用来验证被控端在会话结束时会把按住的输入收回去。
    #[arg(long, default_value_t = false)]
    input_hold: bool,

    /// 掉线后自动重连（默认开启）。被控端需要允许再次连接（不要加 --single-session）。
    /// 用 --reconnect false 关闭。
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    reconnect: bool,

    /// 重连退避上限（毫秒）。
    #[arg(long, default_value_t = 8000)]
    reconnect_max_ms: u64,

    /// 连续重连失败上限：达到后放弃重连并正常退出（0 = 不限，一直重试到用户停）。
    ///
    /// 没有上限时被控端静默消失会让控制端永远「重连→失败」；放弃时退出码仍是 0（会话建立过），--stats-json 照写。
    #[arg(long, default_value_t = 10)]
    reconnect_max_attempts: u32,

    /// 连接码候选的并发形态：stagger（默认，Happy-Eyeballs）/ parallel / serial（逐条串行，回退开关）。
    ///
    /// stagger = 首个立即拨号、之后每 --connect-stagger-ms 追加一个；parallel = 最多 --connect-race-max 个同时拨号。
    /// 不给时读环境变量 HRAFNSPAN_CONNECT_RACE，两者都没有则 stagger。
    #[arg(long)]
    connect_race: Option<String>,

    /// 竞速时同时在途的候选上限（夹取到 1~8，默认 3）；不给时读 HRAFNSPAN_CONNECT_RACE_MAX。
    #[arg(long)]
    connect_race_max: Option<usize>,

    /// Happy-Eyeballs 追加下一个候选的间隔（毫秒，默认 250）；不给时读 HRAFNSPAN_CONNECT_STAGGER_MS。
    #[arg(long)]
    connect_stagger_ms: Option<u64>,

    /// 单个连接码候选的尝试上限（毫秒，默认 3000，夹取到 200~15000）：局域网握手只需 40~62 ms，这个值只决定死地址要白等多久。
    /// 不给时读 HRAFNSPAN_CONNECT_ATTEMPT_MS。
    #[arg(long)]
    connect_attempt_ms: Option<u64>,

    /// 诊断：会话开始这么多秒后强制迁移一次 QUIC 套接字（0 = 不迁移）。
    ///
    /// 路径监视触发的迁移要真的换网才能复现，这个开关把它变成确定性动作，验证脚本才能断言「迁移后画面还在继续」。
    #[arg(long, default_value_t = 0)]
    rebind_test: u64,

    /// 回放录像（.h264 或其 .json 索引）：不连被控端，直接解码本地文件按时间轴播。
    #[arg(long)]
    play: Option<PathBuf>,

    /// 回放起始位置（毫秒），会退到它之前最近的关键帧。
    #[arg(long, default_value_t = 0)]
    play_from_ms: u64,

    /// 回放倍速：1.0 原速，2.0 两倍速。
    #[arg(long, default_value_t = 1.0)]
    play_speed: f64,

    /// 回放起播就暂停，配合 --ipc-stdin 的 pause/step 命令逐帧看。
    #[arg(long, default_value_t = false)]
    play_paused: bool,

    /// 回放时把录制旁路里的光标合成回画面：on（默认）/ off。关掉就是看纯屏幕内容——录像本身不含光标。
    #[arg(long, default_value = "on")]
    play_cursor: String,

    /// 把画面与状态以二进制帧写到 stdout，供 Qt 外壳通过 QProcess 读取。
    /// 日志仍然走 stderr，两者不混。
    #[arg(long, default_value_t = false)]
    ipc_stdout: bool,
    /// Publish cursor updates for a separate frontend overlay.
    #[arg(long)]
    ipc_cursor: bool,

    /// 剪贴板文本同步：on（默认）/ off。需要被控端也支持。
    #[arg(long, default_value = "on")]
    clipboard: String,

    /// 接收被控端剪贴板文本并写进本机：on（默认）/ off。
    ///
    /// 这是**收侧策略**：关掉后本地复制照常发给被控端，但远端写不进来。
    #[arg(long, default_value = "on")]
    accept_clipboard: String,

    /// 接收被控端剪贴板图片并写进本机：on（默认）/ off。语义同 --accept-clipboard。
    #[arg(long, default_value = "on")]
    accept_clipboard_image: String,

    /// 自动拉取被控端剪贴板里的文件：on（默认）/ off。关掉时仍会记 clipboard_files_remote，只是不下载。
    #[arg(long, default_value = "on")]
    accept_clipboard_files: String,

    /// accept-clipboard 系列开关合成后的策略（给 run_session 用，clap 不参与）。
    #[arg(skip)]
    clipboard_policy: ClipboardPolicy,

    /// 缺帧补发请求（NACK）：on（默认）/ off。
    ///
    /// 关掉是**诊断**用途：补发会把人为丢的帧全救回来，码率自适应与前向纠错就永远看不到真实的丢帧。
    #[arg(long, default_value = "on")]
    retransmit: String,

    /// 传输加密：on（默认，必须 TLS）、auto（对端不支持时退回明文）、off（明文）。
    #[arg(long, default_value = "on")]
    tls: String,

    /// 数据面传输：auto（默认，QUIC 优先、失败回退 TCP）/ tcp / quic。
    #[arg(long, default_value = "auto")]
    transport: String,

    /// QUIC 拥塞控制算法：bbr（默认，抗随机丢包）/ cubic / reno（仅 --transport quic）。
    #[arg(long, default_value = "bbr")]
    cc: String,

    /// 连上后把该文件发给被控端（对方落在 --recv-dir 目录）。
    /// 可以重复给出多个（`--send-file a.txt --send-file b.zip`），按顺序发送。
    #[arg(long)]
    send_file: Vec<PathBuf>,

    /// 把刚送达的文件写进被控端剪贴板（默认 on）：远端可以直接粘贴。关掉以免一次上传顶掉用户自己的剪贴板内容。
    #[arg(long, default_value = "on")]
    remote_clipboard_files: String,

    /// 连上后把整个目录（递归）发给被控端，子目录结构会在对方还原。
    #[arg(long)]
    send_dir: Vec<PathBuf>,

    /// 用通配符选文件发送；只支持最后一段带 * 与 ?，例如 logs\*.log。
    #[arg(long)]
    send_glob: Vec<String>,

    /// 接收被控端主动推送的文件，落在该目录（不给就不接收）。
    #[arg(long)]
    recv_dir: Option<PathBuf>,

    /// 连上后从被控端点名拉取文件（可重复），路径是**被控端机器上的**绝对路径；需被控端 --allow-pull on 且本端给了 --recv-dir。
    #[arg(long)]
    pull: Vec<String>,
    /// 诊断用：上传发到这么多字节时主动断链一次，检验重连后的续传。
    #[arg(long)]
    simulate_upload_drop: Option<u64>,
    /// 文件上传限速（kbit/s）。默认不限；值越小越不挤占画面。
    #[arg(long)]
    file_rate_kbps: Option<u32>,

    /// 被控端剪贴板里出现文件时自动拉过来并写进本机剪贴板（默认 on）。
    ///
    /// 「在远端 Ctrl+C，回本机 Ctrl+V」靠它：文件得先落到本机，剪贴板里的路径才指向真实存在的文件。
    #[arg(long, default_value = "on")]
    pull_clipboard_files: String,

    /// 连上后注入这段文本（IME 上屏、emoji 都能过），调试与脚本验证用。
    ///
    /// 送的是**已经确定的字**，所以被控端不需要输入法状态。
    #[arg(long)]
    send_text: Option<String>,

    /// 不收被控端推来的崩溃报告（公共机、或不想在盘上留别人的诊断数据）。
    #[arg(long, default_value_t = false)]
    no_crash_reports: bool,

    /// 崩溃报告的接收目录（默认 %LOCALAPPDATA%\Hrafnspan\crashes-received）。
    #[arg(long)]
    crash_dir: Option<PathBuf>,

    /// 扫描局域网里的被控端并退出（不连接）。
    #[arg(long, default_value_t = false)]
    discover: bool,

    /// 扫描窗口（秒）。默认 3 秒：广播间隔 2 秒，够收到至少一轮。
    #[arg(long, default_value_t = 3)]
    discover_timeout: u64,

    /// 扫描结果按 JSON 行输出（外壳解析用）。
    #[arg(long, default_value_t = false)]
    discover_json: bool,

    /// 扫描时同时问一次 mDNS（广播被企业 AP/热点挡住时的补充通道）。
    ///
    /// 默认关闭：组播要额外开监听；打开后结果按连接地址去重，与广播发现的同一台设备只出现一次。
    #[arg(long, default_value_t = false)]
    discover_mdns: bool,

    /// 码率自适应：on（默认，按丢帧/解码错误自动升降码率）/ off（固定用 --max-kbps）。
    #[arg(long, default_value = "on")]
    adaptive: String,

    /// GPU 零拷贝（默认关）：画面留在 D3D11 纹理里，经 NT 共享句柄直接给外壳的 RHI 采样，跳过「NV12→BGRA + 整帧 memcpy」。
    ///
    /// 等价环境变量 HRAFNSPAN_GPU_ZEROCOPY=1。当前解码器还没有共享纹理输出：打开时会先跑跨设备探针，结论写进日志后整体回退到共享内存路径，不会黑屏。
    #[arg(long, default_value_t = false)]
    gpu_zerocopy: bool,

    /// `--adaptive` 解析后的布尔值（不在命令行里，避免两处重复定义）。
    #[arg(skip)]
    adaptive_ok: bool,

    /// 解析后的 --pull-clipboard-files（给 run_session 用，clap 不参与）。
    #[arg(skip)]
    pull_clipboard_ok: bool,

    /// 通过中继连接（形如 relay.example.com:9802）。适合被控端不可直连的情况。
    #[arg(long)]
    relay: Option<String>,

    /// 中继房间名（两端必须一致）。--relay 时必填；账号模式自动回退时用作覆盖（默认目标设备 id）。
    #[arg(long)]
    room: Option<String>,

    /// 中继 token（与被控端和中继服务共享），也可用 HRAFNSPAN_RELAY_TOKEN。配置后 hello 会带 HMAC 证明，不再明文发送 token。
    #[arg(long)]
    relay_token: Option<String>,

    /// STUN 服务器地址（host:port）：经中继配对后先试一次 UDP 打洞，
    /// 打通就把媒体改走 QUIC 直连，失败自动回退中继。只有 --relay 时生效。
    #[arg(long)]
    stun: Option<String>,

    /// 第二个 STUN 服务器（host:port）：判断是否对称型 NAT，是则启用端口预测。
    /// 只有 --stun 时生效；不填按友好 NAT 处理。
    #[arg(long)]
    stun_alt: Option<String>,

    /// 手填的额外出口 IP（逗号分隔，只写 IP 不写端口），与自动候选一起报给对端。
    ///
    /// 出口做了策略分流时 STUN 只能看到一条出口的映射，其余（固定映射、端口转发）靠这里补；端口按 STUN 观测补齐，可标 NAT 类型（`203.0.113.7#nat4`）。只有 --stun 时生效。
    #[arg(long)]
    punch_extra: Option<String>,

    /// 打洞只走物理网卡（绕开 TUN / 代理虚拟网卡），只在 --stun 时有意义。
    ///
    /// 开着代理 TUN 时打洞包会从 TUN 出去、STUN 问到的映射属于代理出口；打开后套接字绑到物理网卡地址（WLAN 优先，可用 HRAFNSPAN_PHYSICAL_IFACE 指定）。
    #[arg(long)]
    physical_only: bool,

    /// 调试时强制公网打洞，失败即结束本次连接。
    #[arg(long)]
    punch_only: bool,

    /// 一次性探测：问这台 STUN「本机从哪个公网地址出去」，打印 mapped=ip:port 后退出（不建会话、不读身份文件）。
    #[arg(long)]
    probe_stun: Option<String>,

    /// 从 stdin 读控制命令（JSON 每行一条），供外壳在会话中调整参数。
    #[arg(long, default_value_t = false)]
    ipc_stdin: bool,

    /// 诊断用：每 N 个 datagram 丢弃 1 个（0 = 不丢）；回环上永远不丢包，不人为丢就没法验证前向纠错。
    #[arg(long, default_value_t = 0)]
    simulate_datagram_loss: u32,

    /// 采集第几块显示器（0 起，用被控端 `--list-outputs` 查看）。只在被控端支持时生效。
    #[arg(long)]
    output: Option<u32>,

    /// 请求被控端改显示模式，形如 1920x1080 或 1920x1080@60。
    ///
    /// 改的是**被控端的物理屏幕**，必须被控端显式 --display-mode on，否则只会收到「未允许修改显示模式」。
    #[arg(long)]
    display_mode: Option<String>,

    /// 声音：play（用默认播放设备，默认）/ off。
    #[arg(long, default_value = "play")]
    audio: String,

    /// 把收到的声音写成 WAV（给自动化验证用；设了就不走声卡）。
    #[arg(long)]
    audio_dump: Option<PathBuf>,

    /// 回声消除：on（默认）/ off。只在上行是麦克风、且本机有播放端时生效——没有参考信号就没有回声可消。
    #[arg(long, default_value = "on")]
    aec: String,

    /// 回声时延搜索上限（毫秒，默认 200）：扬声器/耳机放出来到麦克风收回去的最长延迟；调大会线性增加计算量与内存。
    #[arg(long, default_value_t = 200)]
    aec_max_delay: u32,

    /// 上行语音（控制端 → 被控端）：off（默认）/ mic / tone（440 Hz，锁屏或无麦克风也能验证链路）。
    #[arg(long, default_value = "off")]
    voice: String,

    /// 会话结束时把统计写成 JSON（排障/CI 用：不用再去翻日志里的每秒流水）。
    #[arg(long)]
    stats_json: Option<PathBuf>,

    /// 是否把远端光标画进画面：on（默认）/ off。被控端把光标位置/形状单独发过来（DXGI 帧里没有），控制端负责合成。
    #[arg(long, default_value = "on")]
    cursor: String,

    /// 把收到的视频码流录到文件（裸 H.264；同名 .json 是逐帧索引），只对 h264 有效。
    #[arg(long)]
    record: Option<PathBuf>,

    /// 录制收尾后是否顺手导出 MP4（on / off，默认 on）：裸码流能播但拖不了进度条。
    ///
    /// 导出失败只记一条 warn：原始码流与索引都还在，不因为封装失败丢掉整段录制。
    #[arg(long, default_value = "on")]
    record_mp4: String,

    /// 单片最大字节数（MiB，0 = 不分段，默认 0）。
    ///
    /// 几百 GB 的单文件既难拷走也经不起一次写坏；分段后每片有自己的 .json 索引，坏一片不影响其它片。
    #[arg(long, default_value_t = 0)]
    record_segment_mb: u64,

    /// 同一目录下本家族录制文件的总配额（MiB，0 = 不清理）：按总量删最旧的片，永远保留正在写的那一片。
    #[arg(long, default_value_t = 0)]
    record_max_total_mb: u64,

    /// 会话结束后把音频旁路一起导出：on（默认）/ off。
    ///
    /// 音频录的是收到的 Opus 包（系统声音或双向语音的远端），与视频分开落盘；目前还没有把它混进 MP4。
    #[arg(long, default_value = "on")]
    record_audio: String,

    /// 本地播放音量（0..=100，默认 100）。只在控制端生效，不影响被控端。
    #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(u8).range(0..=100))]
    volume: u8,

    /// 诊断用：每 (N + 1) 个音频包故意丢一个，用于验证丢包隐藏确实在补时间轴。
    #[arg(long, default_value_t = 0)]
    simulate_audio_loss: u32,

    /// 诊断用：每 (N + 1) 个语音包故意不发，用于验证语音侧抖动缓冲与补帧。
    #[arg(long, default_value_t = 0)]
    simulate_voice_loss: u32,
}
/// 默认身份文件：免码登录需要稳定的私钥，必须落盘。
fn default_identity_path() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => PathBuf::from(base).join("Hrafnspan").join("client.bin"),
        None => PathBuf::from("client.bin"),
    }
}

/// 账号模式参数校验：base/email/password/target 都齐才启用，否则报错——静默忽略会让用户以为走的是账号会合，实际连的是 127.0.0.1:9500。
fn parse_account_args(args: &Args) -> Result<Option<account::AccountConfig>> {
    let any = args.account_base.is_some()
        || args.account_email.is_some()
        || args.account_password.is_some()
        || args.account_target.is_some();
    if !any {
        if args.account_totp.is_some() {
            warn!("给了 --account-totp 但没有 --account-base，未启用账号模式");
        }
        return Ok(None);
    }
    let (Some(base), Some(email), Some(password), Some(target)) = (
        args.account_base.as_deref(),
        args.account_email.as_deref(),
        args.account_password.as_deref(),
        args.account_target.as_deref(),
    ) else {
        anyhow::bail!(
            "账号模式需要同时给出 --account-base / --account-email / --account-password / --account-target（缺一不可）"
        );
    };
    if args.link_code.is_some() {
        // 同时给是**有意的兜底**：账号信令先走，候选全失败再用码里的地址。
        // 顺序由连接计划固定（Account < LinkCode），这里只提示一句，避免用户以为它被忽略。
        warn!("同时给了 --account-* 与 --link-code：先按账号信令连接，失败再用连接码兜底");
    }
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
    let target = target.trim().to_string();
    if target.is_empty() {
        anyhow::bail!("--account-target 不能为空（给设备 id 或设备名）");
    }
    Ok(Some(account::AccountConfig {
        base,
        email,
        password: password.to_string(),
        totp: args
            .account_totp
            .as_deref()
            .map(str::trim)
            .filter(|code| !code.is_empty())
            .map(str::to_string),
        target,
        relay_token: None,
    }))
}

/// 剪贴板轮询间隔（同时也是 next_event 的等待上限）。
const CLIPBOARD_POLL: Duration = Duration::from_millis(200);

/// 本机网络路径的采样间隔（2 秒）。
///
/// 采样只是几次 UDP connect（内核路由查找，不发包），成本微秒级；换网是人的动作，2 秒内发现已经够快。
const PATH_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// QUIC 迁移后的观察窗口：这段时间内必须先收到新帧，否则判定迁移失败。
///
/// 6 秒是折中：太短会被正常抖动误判，太长用户已经明显感觉卡住；失败后立刻回退完整重连。
const MIGRATE_GRACE: Duration = Duration::from_secs(6);

/// 重连退避：500 ms 起翻倍，封顶由调用方给出（默认 8 s）。不随机抖动：单机演示场景下抖动只会拖慢恢复。
/// 重连后的录制路径：`a/b.h264` → `a/b-2.h264`（保留扩展名，播放器/系统才认得出格式）。
/// 录制选项：会话开始时就定下来，中途改没有意义（音轨与 MP4 的开关在建录制器前决定）。
#[derive(Clone, Copy)]
struct RecordOptions {
    /// 是否同时录音频旁路。
    audio: bool,
    /// 收尾时是否导出带音轨的 MP4。
    mp4: bool,
    /// 单片上限（字节），0 = 不分段。
    segment_bytes: u64,
    /// 本家族录制总量上限（字节），0 = 不清理。
    max_total_bytes: u64,
}

/// 本段会话的录制配置：开关 + 落点。打包成一个结构而不是两个参数——run_session 的参数已经很多（clippy too_many_arguments 是硬门禁），且这两项永远一起传。
#[derive(Clone)]
struct Recording {
    opts: RecordOptions,
    /// 本段会话第一片的落点；None = 本次不录。分段时由它派生 .pN。
    base: Option<PathBuf>,
}

/// 断线重连时接过来的录制器：重连不该把一次会话切成两个录像文件。
///
/// 录制器（视频 + 音频）连同落点路径一起跨会话携带，只在本段会话真的结束（不再重连）时才收尾写索引、导出 MP4。
struct CarriedRecording {
    video: hrafnspan_record::H264Recorder,
    audio: Option<hrafnspan_record::OpusRecorder>,
    path: PathBuf,
}

/// 会话中途开始录制时的默认落点：用 LOCALAPPDATA（从快捷方式启动时工作目录可能是 System32），文件名用 Unix 秒时间戳避免同名覆盖。
fn default_record_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    base.join("Hrafnspan")
        .join("records")
        .join(format!("rec-{stamp}.h264"))
}

/// 开始录制：视频记录器 +（可选）音频旁路。
fn start_recording(client: &mut Client, opts: RecordOptions, path: &std::path::Path) {
    match client.start_recording(path) {
        Ok(()) => info!(
            event = "record_start",
            path = %path.display(),
            "开始录制会话"
        ),
        Err(e) => {
            warn!(error = %e, "录制无法开始，本次会话不录制");
            return;
        }
    }
    // 音频旁路与视频同一基准文件名：clip.opus + clip.audio.json。
    // 没有音频时这个文件不会被创建（OpusRecorder 只在第一个包到达时才有内容）。
    if opts.audio && client.recording() {
        let audio_path = path.with_extension("opus");
        match client.start_audio_recording(&audio_path) {
            Ok(()) => info!(
                event = "record_audio_start",
                path = %audio_path.display(),
                "开始录制音频旁路"
            ),
            Err(e) => warn!(error = %e, "音频录制无法开始，本次会话只录画面"),
        }
    }
}

/// 录制收尾：写索引、收音频、导出 MP4。会话结束与外壳点「停止录制」共用这一条路径，否则会出现「手动停止的文件没有音轨」这种只在一半代码里修过的 bug。
fn finalize_recording(client: &mut Client, opts: RecordOptions) {
    // 先收尾录制再算统计：文件里必须包含最后收到的那些帧。
    let Some(rec) = client.take_recording() else {
        return;
    };
    let audio = client.take_audio_recording();
    finalize_parts(rec, audio, opts);
}

/// 把一对已经取出来的录制器收尾。单独拆出来是为了支持断线重连：真正收尾时手上只有录制器，没有 Client 了。
fn finalize_parts(
    rec: hrafnspan_record::H264Recorder,
    audio: Option<hrafnspan_record::OpusRecorder>,
    opts: RecordOptions,
) {
    match rec.finish() {
        Ok(sum) => {
            info!(
                event = "record_saved",
                path = %sum.path.display(),
                index = %sum.index_path.display(),
                frames = sum.frames,
                bytes = sum.bytes,
                duration_ms = sum.duration_ms,
                keyframes = sum.keyframes,
                kbps = sum.kbps(),
                "录制已保存"
            );
            let mut saved_audio: Option<hrafnspan_record::OpusSummary> = None;
            if opts.audio {
                if let Some(arec) = audio {
                    match arec.finish() {
                        Ok(asum) if asum.packets > 0 => {
                            info!(
                                event = "record_audio_saved",
                                path = %asum.path.display(),
                                index = %asum.index_path.display(),
                                packets = asum.packets,
                                bytes = asum.bytes,
                                duration_ms = asum.duration_ms,
                                gaps = asum.gaps,
                                "音频录制已保存"
                            );
                            saved_audio = Some(asum);
                        }
                        Ok(asum) => {
                            // 一个包都没收到：删掉空文件，别在输出目录里留垃圾。
                            let _ = std::fs::remove_file(&asum.path);
                            let _ = std::fs::remove_file(&asum.index_path);
                            info!("本次会话没有音频，未生成音频录制文件");
                        }
                        Err(e) => warn!(error = %e, "音频录制收尾失败"),
                    }
                }
            }

            if opts.mp4 {
                let out = sum.path.with_extension("mp4");
                // 先写临时文件再改名：录制路径本身可能就是 `x.mp4`（默认就带 .mp4），直接写 out 会在打开输出文件时把刚录好的裸码流截断，
                // 混流随后读不到字节，退回「只有视频」那条路也因源没了而失败，最后只剩一个 40 字节的空壳。
                let tmp = out.with_extension("mp4.part");
                let muxed = saved_audio
                    .as_ref()
                    .map(|audio| mux_audio_track(&sum.path, &sum.index_path, audio, &tmp));
                let export = match muxed {
                    Some(Ok(summary)) => {
                        info!(
                            event = "record_mp4_audio",
                            audio_samples = summary.audio_samples,
                            "音频已混入 MP4"
                        );
                        Ok(summary)
                    }
                    Some(Err(e)) => {
                        warn!(
                            error = %e,
                            "音频混流失败（视频 MP4 与音频旁路仍然可用），退回只有视频的 MP4"
                        );
                        hrafnspan_record::export_mp4(&sum.path, &sum.index_path, &tmp)
                    }
                    None => hrafnspan_record::export_mp4(&sum.path, &sum.index_path, &tmp),
                };
                match export {
                    Ok(m) => {
                        // 改名是最后一步：只有完整写成功才让它顶掉原文件，
                        // 中途失败时用户手里仍然是那份能播的裸码流。
                        if let Err(e) = std::fs::rename(&tmp, &out) {
                            warn!(error = %e, "MP4 改名失败，结果留在临时文件里");
                        }
                        info!(
                            event = "record_mp4",
                            path = %out.display(),
                            samples = m.samples,
                            keyframes = m.keyframes,
                            duration_ms = m.duration_ms,
                            bytes = m.bytes,
                            audio_samples = m.audio_samples,
                            "已导出 MP4"
                        );
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp);
                        warn!(error = %e, "导出 MP4 失败（裸码流与索引仍然可用）")
                    }
                }
            }
        }
        Err(e) => warn!(error = %e, "录制收尾失败"),
    }
}
fn numbered_path(base: &std::path::Path, index: u32) -> PathBuf {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "record".to_string());
    let mut name = format!("{stem}-{}", index + 1);
    if let Some(ext) = base.extension() {
        name.push_str(&format!(".{}", ext.to_string_lossy()));
    }
    match base.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name),
        _ => PathBuf::from(name),
    }
}
/// 分段文件名：`a/b.h264` 的第 2 片是 `a/b.p2.h264`。
///
/// 用 `.pN` 而不是 `-N`：`-N` 已经被「第几段会话」占用，两种编号混在一个命名空间里会互相覆盖。
fn segment_path(base: &std::path::Path, index: u32) -> PathBuf {
    let stem = base
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "record".to_string());
    let mut name = format!("{stem}.p{index}");
    if let Some(ext) = base.extension() {
        name.push_str(&format!(".{}", ext.to_string_lossy()));
    }
    match base.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name),
        _ => PathBuf::from(name),
    }
}

/// 一个录制家族（同一 base 的所有分片、索引、音频、MP4）占用的字节数。
///
/// 只统计文件名以 base 主干开头的文件——同目录下可能有用户自己的录像，配额清理绝不能碰。返回（路径, 字节数, 修改时间）按时间升序。
fn recording_family(
    base: &std::path::Path,
) -> Vec<(std::path::PathBuf, u64, std::time::SystemTime)> {
    let Some(dir) = base.parent() else {
        return Vec::new();
    };
    let Some(stem) = base.file_stem().map(|s| s.to_string_lossy().to_string()) else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        std::path::Path::new(".")
    } else {
        dir
    };
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // 前缀必须严格是主干加点或主干加后缀：避免把 b2.h264 当成 b.h264 的家族。
        let is_family = name == stem
            || name.starts_with(format!("{stem}.").as_str())
            || name.starts_with(format!("{stem}-").as_str());
        if !is_family {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let at = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        out.push((entry.path(), meta.len(), at));
    }
    out.sort_by_key(|(_, _, at)| *at);
    out
}

/// 按总量配额删最旧的片，返回删掉的文件数与字节数；正在写的那一片（newest）永不删除。
fn prune_recordings(base: &std::path::Path, max_total_bytes: u64) -> (usize, u64) {
    if max_total_bytes == 0 {
        return (0, 0);
    }
    let mut family = recording_family(base);
    let mut total: u64 = family.iter().map(|(_, size, _)| *size).sum();
    let mut removed = 0usize;
    let mut freed = 0u64;
    while total > max_total_bytes && family.len() > 1 {
        let (path, size, _) = family.remove(0);
        match std::fs::remove_file(&path) {
            Ok(()) => {
                total -= size;
                freed += size;
                removed += 1;
                tracing::info!(event = "record_pruned", path = %path.display(), bytes = size, "配额已满，删除最旧的录制片");
            }
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "删除旧录制失败，跳过");
            }
        }
    }
    (removed, freed)
}

/// 把音频旁路混进 MP4：Opus 包 -> PCM -> AAC -> 双轨 MP4。
///
/// 时间轴按包序号排，不按到达时刻：序号有缺口就补一帧静音，否则音频会比视频越来越早、越到后面对不上口型。
/// 解码与补静音在这一层，容器组装交给 hrafnspan_record::mux_pcm_audio；任何一步失败都由调用方退回「只有视频的 MP4」。
fn mux_audio_track(
    video_path: &std::path::Path,
    video_index: &std::path::Path,
    audio: &hrafnspan_record::OpusSummary,
    out: &std::path::Path,
) -> Result<hrafnspan_record::Mp4Summary> {
    let offset = hrafnspan_record::read_audio_index(&audio.index_path)?;
    let bytes = std::fs::read(&audio.path)?;
    let mut decoder = hrafnspan_audio::OpusAudioDecoder::new()?;
    let frame = hrafnspan_audio::FRAME_INTERLEAVED;
    let mut pcm: Vec<i16> = Vec::with_capacity(offset.packets as usize * frame);
    let mut expected = offset.first_seq;
    for entry in &offset.segments {
        while expected != entry.seq {
            pcm.extend(std::iter::repeat_n(0i16, frame));
            expected = expected.wrapping_add(1);
        }
        let start = entry.offset as usize;
        let end = start + entry.len as usize;
        if end > bytes.len() {
            warn!(
                offset = entry.offset,
                len = entry.len,
                "音频索引越界，后面的包全部跳过"
            );
            break;
        }
        match decoder.decode(&bytes[start..end]) {
            Ok(chunk) if chunk.samples.len() == frame => pcm.extend_from_slice(&chunk.samples),
            Ok(_) => pcm.extend(std::iter::repeat_n(0i16, frame)),
            Err(e) => {
                warn!(seq = entry.seq, error = %e, "音频包解码失败，用静音补齐");
                pcm.extend(std::iter::repeat_n(0i16, frame));
            }
        }
        expected = entry.seq.wrapping_add(1);
    }
    Ok(hrafnspan_record::mux_pcm_audio(
        video_path,
        video_index,
        &pcm,
        2,
        48_000,
        out,
    )?)
}
fn backoff_ms(attempt: u32, cap_ms: u64) -> u64 {
    (500u64 << attempt.min(4)).min(cap_ms)
}

/// 连续重连失败到上限了吗（`max_attempts = 0` 表示不限）。达到上限那一刻必须放弃，否则「被控端没了」又退回成无限重连。
fn reconnect_give_up(attempts: u32, max_attempts: u32) -> bool {
    max_attempts != 0 && attempts >= max_attempts
}

/// 重连等待期间也要能收到外壳的 stop 命令，返回 true 表示用户要求停止。
///
/// 没有这段，控制端一旦连不上（被控端没开、指纹变了），外壳点「停止」不会有任何反应。
async fn wait_or_stop(
    commands: &mut Option<tokio::sync::mpsc::Receiver<control::Command>>,
    delay_ms: Option<u64>,
    cfg: &mut ClientConfig,
) -> bool {
    let deadline = delay_ms.map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
    loop {
        let wait = async {
            if let Some(deadline) = deadline {
                tokio::time::sleep_until(deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let Some(rx) = commands.as_mut() else {
            if deadline.is_none() {
                return true;
            }
            wait.await;
            return false;
        };
        let mut closed = false;
        tokio::select! {
            _ = wait => return false,
            got = rx.recv() => match got {
                Some(control::Command::Stop) => {
                    info!(event = "control_command", command = "Stop", "断线等待期间收到停止命令");
                    return true;
                }
                Some(control::Command::SetFps { fps }) => {
                    cfg.fps = fps.clamp(hrafnspan_proto::MIN_FPS, hrafnspan_proto::MAX_FPS);
                }
                Some(control::Command::SetBitrate { kbps }) => {
                    cfg.max_kbps = kbps.clamp(hrafnspan_proto::MIN_BITRATE_KBPS, hrafnspan_proto::MAX_BITRATE_KBPS);
                }
                Some(control::Command::Reconnect { codec }) => {
                    match codec.as_deref().map(parse_codec).transpose() {
                        Ok(codec) => {
                            if let Some(codec) = codec { cfg.codec = codec; }
                            return false;
                        }
                        Err(error) => warn!(%error, "忽略无效的重连编码"),
                    }
                }
                Some(other) => debug!(command = ?other, "断线期间忽略会话命令"),
                None => closed = true,
            },
        }
        if closed {
            *commands = None;
            return deadline.is_none();
        }
    }
}

/// 解析 `WxH` 或 `WxH@刷新率`。
fn parse_display_mode(raw: &str) -> Result<(u32, u32, u32)> {
    let (size, refresh) = match raw.split_once('@') {
        Some((s, r)) => {
            let refresh: u32 = r.parse().with_context(|| format!("刷新率不是数字：{r}"))?;
            (s, refresh)
        }
        None => (raw, 0),
    };
    let (w, h) = size
        .split_once(['x', 'X'])
        .with_context(|| format!("显示模式要写成 1920x1080[@60]：{raw}"))?;
    let width: u32 = w.parse().with_context(|| format!("宽度不是数字：{w}"))?;
    let height: u32 = h.parse().with_context(|| format!("高度不是数字：{h}"))?;
    Ok((width, height, refresh))
}

/// 解析 on/off 开关。
fn parse_switch(name: &str, value: &str) -> Result<bool> {
    match value {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        other => anyhow::bail!("{name} 只接受 on/off，收到: {other}"),
    }
}

/// 中继 token 的统一入口：命令行优先，其次环境变量；空串视为未配置。
///
/// 最短 16 字符（太短的口令在公网入口上等于没有）；token 只参与 HMAC 证明，不会出现在日志里。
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

/// 剪贴板共享状态：主循环与（不等价于）异步事件之间共享。
type ClipboardSlot = Option<std::sync::Arc<std::sync::Mutex<ClipboardShared>>>;

struct ClipboardShared {
    cb: Box<dyn hrafnspan_clipboard::Clipboard>,
    state: hrafnspan_clipboard::SyncState,
    /// 对端是否支持图片（否则本端也不发，避免撞上未知消息类型）。
    images: bool,
}

/// 一次会话的结束原因：区分"主动结束"与"连接断了"，后者才值得重连。
enum SessionEnd {
    Done,
    Lost(anyhow::Error),
    /// 被控端主动踢掉本次会话：不是网络问题，重连只会再被踢一次。
    Kicked(u32),
    Restart(Option<CodecId>),
    Suspended,
}
#[derive(Debug, PartialEq, Eq)]
enum RestartAction {
    Connect,
    Suspend,
    Stop,
}

// Let the previous media pipeline release its host slot and fold queued codec
// changes into a single connection using the most recent quality settings.
async fn settle_restart(
    commands: &mut Option<tokio::sync::mpsc::Receiver<control::Command>>,
    cfg: &mut ClientConfig,
    deferred: &mut std::collections::VecDeque<control::Command>,
) -> RestartAction {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(350);
    loop {
        let Some(rx) = commands.as_mut() else {
            tokio::time::sleep_until(deadline).await;
            return RestartAction::Connect;
        };
        let command = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return RestartAction::Connect,
            command = rx.recv() => command,
        };
        match command {
            Some(control::Command::Stop) => return RestartAction::Stop,
            Some(control::Command::Disconnect) => return RestartAction::Suspend,
            Some(control::Command::SetFps { fps }) => {
                cfg.fps = fps.clamp(hrafnspan_proto::MIN_FPS, hrafnspan_proto::MAX_FPS);
            }
            Some(control::Command::SetBitrate { kbps }) => {
                cfg.max_kbps = kbps.clamp(
                    hrafnspan_proto::MIN_BITRATE_KBPS,
                    hrafnspan_proto::MAX_BITRATE_KBPS,
                );
            }
            Some(control::Command::Reconnect { codec }) => {
                match codec.as_deref().map(parse_codec).transpose() {
                    Ok(Some(codec)) => cfg.codec = codec,
                    Ok(None) => {}
                    Err(error) => warn!(%error, "忽略无效的重连编码"),
                }
            }
            Some(control::Command::Input { .. } | control::Command::Text { .. }) => {}
            Some(other) => deferred.push_back(other),
            None => return RestartAction::Stop,
        }
    }
}

/// stdout 二进制通道：给 Qt 外壳用的最小协议。
///
/// 帧格式：4 字节大端长度 + 1 字节类型 + 载荷。
/// - 类型 1：状态，载荷是 UTF-8 JSON
/// - 类型 2：画面，载荷是 4 字节宽 + 4 字节高 + BGRA 像素
///
/// 与网络协议分开是刻意的：只在本机父子进程之间，不需要版本协商。控制面命令由外壳从 stdin 按行送进来——
/// stdin 天然带生命周期绑定（外壳一死管道就断），也不用再考虑端口、鉴权、防火墙。
mod control {
    use hrafnspan_proto::InputEvent;
    use serde::Deserialize;
    use tokio::sync::mpsc;

    /// 一条命令。用 `cmd` 字段区分，未知命令只记日志不报错——
    /// 前端的版本可能比控制端新，不认识就当没发生，别把会话打断。
    #[derive(Debug, Deserialize)]
    #[serde(tag = "cmd", rename_all = "snake_case")]
    pub enum Command {
        /// Select a new adaptive bitrate ceiling (kbps), retained across reconnections.
        SetBitrate {
            kbps: u32,
        },
        /// 回放时拖动进度：跳到 `ms` 毫秒（会退到它之前最近的关键帧，H.264 不能从 P 帧起播）。
        Seek {
            ms: u64,
        },
        /// 回放暂停/继续。暂停时画面停住，但命令通道照常收。
        Pause {
            on: bool,
        },
        /// 回放单步：delta 为 +1 下一帧、-1 上一帧，会顺带进入暂停。
        Step {
            delta: i32,
        },
        /// 手动设定采集帧率（1..=120）。改的是节奏，不重建采集器/编码器。
        SetFps {
            fps: u8,
        },
        /// 立刻要一个关键帧（"刷新画面"）。
        Keyframe,
        /// Rebuild the media session while retaining its route and QUIC endpoint.
        Reconnect {
            codec: Option<String>,
        },
        Disconnect,
        /// 发一个文件给被控端。
        SendFile {
            path: String,
        },
        /// 递归发一个目录（保留相对目录结构，跳过符号链接）。
        SendTree {
            path: String,
        },
        /// 取消当前文件传输：清空待发队列，并给当前项报一条 file_done ok=false。
        ///
        /// 协议只有接收端取消帧（FileCancel 由接收方发），发送端没有对应的取消消息，所以只能停掉后续块。
        CancelTransfer,
        /// 切换被控端采集的显示器。
        SetOutput {
            index: u32,
        },
        /// 请求被控端重发每块显示器的真实模式表：那张表会随模式切换变化，不能只在会话开始时取一次。
        DisplayModes,
        Manage {
            request: hrafnspan_proto::ManagementRequest,
        },
        /// 按显示器序号切换显示模式（外壳的分辨率预设与自定义宽高都走这里）；与 --display-mode 只差寻址。
        SetDisplayMode {
            output: u32,
            width: u32,
            height: u32,
            refresh_hz: u32,
            #[serde(default)]
            follow_controller: bool,
        },
        /// 外壳送来的键鼠事件（坐标已经是画面像素坐标）。
        Input {
            event: InputPayload,
        },
        /// 外壳送来的文本（IME 上屏、粘贴、emoji）。
        Text {
            text: String,
        },
        /// 调整本地播放音量（0..=100）。只影响本端听到的声音。
        Volume {
            level: u8,
        },
        /// 开始录制本次会话（外壳点「录制」）。路径可选，不给就落在默认录制目录。
        ///
        /// 中途开始录是产品需求：用户通常是「看到问题出现了」才想录，而不是连上之前就开好录制。
        RecordStart {
            path: Option<String>,
        },
        /// 停止录制并收尾（写索引、导出 MP4）。收尾是同步的，见 finalize_recording。
        RecordStop,
        /// 结束本次会话（外壳点"断开"）。
        Stop,
    }

    /// 外壳送来的一条键鼠事件。
    ///
    /// 为什么不直接复用 hrafnspan_proto::InputEvent：前者是「外部前端送进来的形状」，
    /// 后者是「线上协议」。两者现在字段相同，但前端给的是 Qt 的按键码、可能还要带
    /// 触摸与笔的字段，而协议一旦定型就不该为前端改动；中间隔一层，改前端不动协议。
    #[derive(Clone, Copy, Debug, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    pub enum InputPayload {
        Move {
            x: i32,
            y: i32,
        },
        Down {
            button: u8,
            x: i32,
            y: i32,
        },
        Up {
            button: u8,
            x: i32,
            y: i32,
        },
        Wheel {
            delta: i16,
            x: i32,
            y: i32,
        },
        /// 相对移动：游戏/3D 场景下外壳把光标锁在窗口中心，每帧把「中心偏差」发过来。
        ///
        /// 不带绝对坐标是有意的：绝对坐标一到屏幕边缘就被钳住，视角转不满一圈。
        MoveRelative {
            dx: i32,
            dy: i32,
        },
        KeyDown {
            vk: u16,
            scan: u16,
            extended: bool,
        },
        KeyUp {
            vk: u16,
            scan: u16,
            extended: bool,
        },
    }

    impl InputPayload {
        pub fn to_event(self) -> InputEvent {
            match self {
                Self::Move { x, y } => InputEvent::MouseMove { x, y },
                Self::Down { button, x, y } => InputEvent::MouseButtonDown { button, x, y },
                Self::Up { button, x, y } => InputEvent::MouseButtonUp { button, x, y },
                Self::Wheel { delta, x, y } => InputEvent::Wheel { delta, x, y },
                Self::MoveRelative { dx, dy } => InputEvent::MouseMoveRelative { dx, dy },
                Self::KeyDown { vk, scan, extended } => InputEvent::KeyDown { vk, scan, extended },
                Self::KeyUp { vk, scan, extended } => InputEvent::KeyUp { vk, scan, extended },
            }
        }

        /// 日志用的短名：每秒可能上百条事件，整条 Debug 会把日志撑爆。
        pub fn kind_name(self) -> &'static str {
            match self {
                Self::Move { .. } => "move",
                Self::Down { .. } => "down",
                Self::Up { .. } => "up",
                Self::Wheel { .. } => "wheel",
                Self::MoveRelative { .. } => "move_relative",
                Self::KeyDown { .. } => "key_down",
                Self::KeyUp { .. } => "key_up",
            }
        }
    }

    impl Command {
        /// 解析一行命令：JSON 是主格式，另外兼容 `send-file <路径>` 这类纯文本。
        ///
        /// 纯文本取命令名之后的整段（保留空格与中文），因为 Windows 路径里空格很常见；
        /// 不认识的纯文本行返回 None，与旧版"忽略非 JSON 行"的行为一致。
        pub fn parse(line: &str) -> Option<Result<Command, String>> {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            if line.starts_with('{') {
                return Some(serde_json::from_str::<Command>(line).map_err(|e| e.to_string()));
            }
            Some(parse_text(line))
        }
    }

    /// 纯文本命令：给脚本和手工调试用，路径取命令名之后的全部内容。
    fn parse_text(line: &str) -> Result<Command, String> {
        if line == "cancel-transfer" {
            return Ok(Command::CancelTransfer);
        }
        for (prefix, tree) in [("send-file ", false), ("send-tree ", true)] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let path = rest.trim();
                if path.is_empty() {
                    return Err(format!("{prefix}缺少路径"));
                }
                return Ok(if tree {
                    Command::SendTree {
                        path: path.to_string(),
                    }
                } else {
                    Command::SendFile {
                        path: path.to_string(),
                    }
                });
            }
        }
        Err(format!("无法识别的控制命令: {line}"))
    }

    /// 起一条阻塞线程读 stdin。
    ///
    /// stdin 是阻塞的，不能放在 async 任务里；读到 EOF（外壳退出）就关通道，
    /// 上层的 `try_recv` 会自然变成 Disconnected，不需要额外的退出信号。
    pub fn spawn_reader() -> mpsc::Receiver<Command> {
        spawn_reader_with_selection(None)
    }

    pub fn spawn_reader_with_selection(
        selection: Option<hrafnspan_client::SessionSelectionHub>,
    ) -> mpsc::Receiver<Command> {
        spawn_reader_with_routes(selection, super::fast_input::InputRouter::default())
    }

    pub fn spawn_reader_with_routes(
        selection: Option<hrafnspan_client::SessionSelectionHub>,
        input: super::fast_input::InputRouter,
    ) -> mpsc::Receiver<Command> {
        let (tx, rx) = mpsc::channel(64);
        std::thread::Builder::new()
            .name("ipc-stdin".into())
            .spawn(move || {
                use std::io::BufRead;
                let stdin = std::io::stdin();
                for line in stdin.lock().lines() {
                    let Ok(line) = line else { break };
                    if let Some(selection) = &selection {
                        if line.contains("select_windows_session") {
                            if let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) {
                                if value.get("cmd").and_then(|value| value.as_str())
                                    == Some("select_windows_session")
                                {
                                    if let (Some(request), Some(target)) = (
                                        value
                                            .get("request")
                                            .and_then(|value| value.as_u64())
                                            .and_then(|value| u32::try_from(value).ok()),
                                        value.get("target"),
                                    ) {
                                        if let Ok(target) = serde_json::from_value::<
                                            hrafnspan_proto::WindowsSessionTarget,
                                        >(
                                            target.clone()
                                        ) {
                                            selection.submit(request, target);
                                        }
                                    }
                                    continue;
                                }
                            }
                        }
                    }
                    match Command::parse(&line) {
                        None => continue,
                        Some(Ok(cmd)) => {
                            if let Command::Input { ref event } = cmd {
                                if input.dispatch((*event).to_event()) {
                                    continue;
                                }
                            }
                            if matches!(cmd, Command::Stop) {
                                if let Some(selection) = &selection {
                                    selection.cancel();
                                }
                            }
                            if tx.blocking_send(cmd).is_err() {
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            tracing::warn!(error = %e, line = %line, "控制命令解析失败，已忽略");
                        }
                    }
                }
                if let Some(selection) = &selection {
                    selection.cancel();
                }
                tracing::debug!("控制命令通道已关闭（stdin EOF）");
            })
            .ok();
        rx
    }
}

mod ipc {
    use std::io::Write;

    pub const KIND_STATUS: u8 = 1;
    pub const KIND_FRAME: u8 = 2;

    fn write_block(kind: u8, payload: &[u8]) -> std::io::Result<()> {
        let mut out = std::io::stdout().lock();
        out.write_all(&(payload.len() as u32).to_be_bytes())?;
        out.write_all(&[kind])?;
        out.write_all(payload)?;
        out.flush()
    }

    pub fn status(json: &str) {
        let _ = write_block(KIND_STATUS, json.as_bytes());
    }

    pub fn frame(width: u32, height: u32, bgra: &[u8]) {
        let mut payload = Vec::with_capacity(8 + bgra.len());
        payload.extend_from_slice(&width.to_be_bytes());
        payload.extend_from_slice(&height.to_be_bytes());
        payload.extend_from_slice(bgra);
        let _ = write_block(KIND_FRAME, &payload);
    }

    /// 画帧：优先写共享内存，只在建通道或失败时才碰管道。
    ///
    /// 新通道建立后必须先把名字发给外壳——外壳不知道名字就没法映射，只会一直等管道帧（最慢的路径）。
    pub fn publish_frame(shm: &mut crate::ipcshm::FrameShm, width: u32, height: u32, bgra: &[u8]) {
        use crate::ipcshm::Publish;
        match shm.publish(width, height, bgra) {
            Publish::Published => {}
            Publish::Rebuilt => {
                if let Some(info) = shm.info() {
                    let payload = serde_json::json!({
                        "shm": {
                            "name": info.name,
                            "width": info.width,
                            "height": info.height,
                            "slotBytes": info.slot_bytes,
                            "slots": info.slots
                        }
                    });
                    status(&payload.to_string());
                }
            }
            Publish::Failed => frame(width, height, bgra),
        }
        // Wake the shell immediately instead of waiting for its polling timer.
        status(r#"{"frameReady":true}"#);
    }
}
/// 窗口输入 → 线上输入事件：只做坐标映射，不做业务判断。
#[cfg(windows)]
fn map_window_input(
    wi: present::WindowInput,
    client_w: i32,
    client_h: i32,
    remote_w: u32,
    remote_h: u32,
) -> InputEvent {
    use present::WindowInput as W;
    let at = |x: i32, y: i32| present::map_to_remote(x, y, client_w, client_h, remote_w, remote_h);
    match wi {
        W::Move { x, y } => {
            let (x, y) = at(x, y);
            InputEvent::MouseMove { x, y }
        }
        W::Button { down, button, x, y } => {
            let (x, y) = at(x, y);
            if down {
                InputEvent::MouseButtonDown { button, x, y }
            } else {
                InputEvent::MouseButtonUp { button, x, y }
            }
        }
        W::Wheel { delta, x, y } => {
            let (x, y) = at(x, y);
            InputEvent::Wheel { delta, x, y }
        }
        W::Key {
            down,
            vk,
            scan,
            extended,
        } => {
            if down {
                InputEvent::KeyDown { vk, scan, extended }
            } else {
                InputEvent::KeyUp { vk, scan, extended }
            }
        }
    }
}

/// 无人值守验证用的固定输入序列：覆盖移动、按压、滚轮、按键四类。
#[cfg(windows)]
fn scripted_input(width: u32, height: u32) -> Vec<InputEvent> {
    let cx = (width / 2) as i32;
    let cy = (height / 2) as i32;
    vec![
        InputEvent::MouseMove { x: 32, y: 24 },
        InputEvent::MouseMove { x: cx, y: cy },
        InputEvent::MouseButtonDown {
            button: 0,
            x: cx,
            y: cy,
        },
        InputEvent::MouseButtonUp {
            button: 0,
            x: cx,
            y: cy,
        },
        InputEvent::Wheel {
            delta: 120,
            x: cx,
            y: cy,
        },
        InputEvent::KeyDown {
            vk: 0x41,
            scan: 0x1E,
            extended: false,
        },
        InputEvent::KeyUp {
            vk: 0x41,
            scan: 0x1E,
            extended: false,
        },
    ]
}

fn parse_codec(s: &str) -> Result<CodecId> {
    match s {
        "raw" => Ok(CodecId::RawBgra),
        "h264" => Ok(CodecId::H264AnnexB),
        // H.265 只有被控端声明 CAP_CODEC_HEVC 才真正可用；连接后由
        // Client::supports_codec_hevc() 判定，不满足时回落 H.264 并打日志。
        "h265" | "hevc" => Ok(CodecId::H265AnnexB),
        other => anyhow::bail!("未知编码: {other}（可选 raw / h264 / h265）"),
    }
}

#[cfg(windows)]
type PresenterSlot = Option<present::Presenter>;
#[cfg(not(windows))]
type PresenterSlot = Option<()>;

/// 发一个文件，并把结果翻成「成功/失败 + 原因」。
///
/// 超时不是可选项：对端卡在磁盘 IO（大文件、慢盘、杀毒扫描）时，没有上限的等待会让整个控制端看起来像死掉。
async fn send_one_file(
    client: &mut Client,
    path: &std::path::Path,
    dir: &str,
    tree: bool,
) -> Result<u32, SendFileError> {
    let size = std::fs::metadata(path)
        .map_err(|e| {
            SendFileError::Permanent(anyhow::anyhow!("读取文件信息失败: {}: {e}", path.display()))
        })?
        .len();
    info!(
        event = "file_send_start",
        path = %path.display(),
        size,
        "开始发送文件"
    );
    // tree = true 表示这份文件来自目录展开：即使 dir 为空（目录树的根层文件）
    // 也要走 FileStartTree，接收端才能把它记进接收清单、下次重发时跳过。
    let result = if tree {
        tokio::time::timeout(
            Duration::from_secs(600),
            client.send_file_tree_at(path, dir),
        )
        .await
    } else {
        tokio::time::timeout(Duration::from_secs(600), client.send_file_at(path, dir)).await
    };
    match result {
        Ok(Ok(r)) if r.ok => {
            info!(
                event = "file_send_ok",
                transfer_id = r.transfer_id,
                written = r.written,
                "文件已送到被控端"
            );
            // 返回编号：调用方要拿它去查对端的最终路径（可能被改名）。
            Ok(r.transfer_id)
        }
        Ok(Ok(r)) => Err(SendFileError::Permanent(anyhow::anyhow!(
            "被控端拒绝: {}（已写 {} 字节）",
            r.error,
            r.written
        ))),
        Ok(Err(e)) => Err(classify_send_error(e)),
        // 超时按可重试处理：多半是连接被中间设备掐成了半开，重连一次常常就好了。
        Err(_) => Err(SendFileError::Retryable(anyhow::anyhow!(
            "发送超时（600 秒）"
        ))),
    }
}

/// 发送失败的两种性质：能重试的（连接断了，重连后从 .part 续传）和不能重试的。
///
/// 把「被控端拒绝」当可重试会一遍遍撞同一堵墙；把「连接断了」当永久失败则一次抖动就白丢整个文件的进度。
enum SendFileError {
    /// 连接没了：剩下的文件留在队首，重连后从这一份继续（对端按 .part 认续传）。
    Retryable(anyhow::Error),
    /// 对端拒绝、本地读不出、参数非法：重试也不会有不同的结果。
    Permanent(anyhow::Error),
}

fn classify_send_error(e: ClientError) -> SendFileError {
    match e {
        // 这三个都意味着「这条连接不能用了」，而不是「这个文件不能传」。
        ClientError::Transport(_)
        | ClientError::Closed
        | ClientError::Quic(_)
        | ClientError::Injected(_) => SendFileError::Retryable(e.into()),
        other => SendFileError::Permanent(other.into()),
    }
}

/// 把 --send-file / --send-dir / --send-glob 展开成一份待发清单。
///
/// 只在启动时展开一次：重连后要接着传的是**同一批文件**，重新扫描目录会让中途新建的文件混进来，把「续传」变成「换清单重来」。
/// 条目 = (本机路径, 相对目录, 是否来自目录展开)；第三项决定用 FileStart 还是 FileStartTree——目录展开的文件即使 dir 为空也必须走带目录的消息。
#[derive(Clone, Debug)]
struct UploadEntry {
    path: PathBuf,
    dir: String,
    tree: bool,
}

fn build_upload_plan(args: &Args) -> Vec<UploadEntry> {
    let mut plan: Vec<UploadEntry> = Vec::new();
    for path in args.send_file.clone() {
        plan.push(UploadEntry {
            path,
            dir: String::new(),
            tree: false,
        });
    }
    for dir in args.send_dir.clone() {
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        if let Err(e) = collect_dir_files(&dir, "", &mut files) {
            warn!(error = %e, dir = %dir.display(), "读取目录失败，跳过");
            continue;
        }
        info!(
            event = "send_dir",
            dir = %dir.display(),
            files = files.len(),
            "目录已展开"
        );
        plan.extend(files.into_iter().map(|(path, dir)| UploadEntry {
            path,
            dir,
            tree: true,
        }));
    }
    for pattern in args.send_glob.clone() {
        match expand_glob(&pattern) {
            Ok(files) => {
                info!(
                    event = "send_glob",
                    pattern,
                    files = files.len(),
                    "通配符已展开"
                );
                // 通配符保持"平铺 + 单文件语义"：用户点了一批文件重发时，
                // 期望的是再存一份，而不是被目录清单当成"已经收过"。
                for path in files {
                    plan.push(UploadEntry {
                        path,
                        dir: String::new(),
                        tree: false,
                    });
                }
            }
            Err(e) => warn!(error = %e, pattern, "通配符展开失败，跳过"),
        }
    }
    plan
}

/// 外壳拖入的单个文件上限：2 GiB。协议本身允许更大，但桌面交互里超大文件
/// 一传几十分钟、失败后重传成本极高，先在入口拒绝并给出明确原因。
const MAX_DRAG_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// 这个大小能不能通过拖放发送。单独成函数是为了能单测 2 GiB 边界，
/// 而不必真的造一个 2 GiB 文件。
fn upload_size_rejection(len: u64) -> Option<String> {
    if len > MAX_DRAG_FILE_BYTES {
        Some(format!(
            "文件 {:.1} GiB 超过 2 GiB 上限，请先压缩或分卷",
            len as f64 / (1024.0 * 1024.0 * 1024.0)
        ))
    } else {
        None
    }
}

/// 校验一个待发条目：必须是绝对路径、不是符号链接、是普通文件、且不超过上限。
fn check_upload_entry(entry: &UploadEntry) -> Result<u64, String> {
    if !entry.path.is_absolute() {
        return Err(format!("需要绝对路径：{}", entry.path.display()));
    }
    let meta = std::fs::symlink_metadata(&entry.path)
        .map_err(|e| format!("读不到 {}：{e}", entry.path.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("不跟随符号链接：{}", entry.path.display()));
    }
    if !meta.is_file() {
        return Err(format!("不是普通文件：{}", entry.path.display()));
    }
    if let Some(reason) = upload_size_rejection(meta.len()) {
        return Err(format!("{}：{}", entry.path.display(), reason));
    }
    Ok(meta.len())
}

/// 把一条 send_file / send_tree 请求展开成待发清单。
///
/// 目录递归走 hrafnspan_files::collect_files（已跳过符号链接并按名字排序），这里再逐个校验大小；单个超限文件只拒绝它自己。
type UploadExpansion = Result<(Vec<UploadEntry>, Vec<(PathBuf, String)>), String>;

fn expand_upload_request(raw: &str, tree: bool) -> UploadExpansion {
    let path = PathBuf::from(raw);
    if !path.is_absolute() {
        return Err(format!("需要绝对路径：{raw}"));
    }
    let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("读不到 {raw}：{e}"))?;
    if meta.file_type().is_symlink() {
        return Err(format!("不跟随符号链接：{raw}"));
    }
    if tree {
        if !meta.is_dir() {
            return Err(format!("send-tree 需要目录：{raw}"));
        }
        let mut files: Vec<(PathBuf, String)> = Vec::new();
        collect_dir_files(&path, "", &mut files).map_err(|e| format!("展开目录失败 {raw}：{e}"))?;
        let mut entries = Vec::with_capacity(files.len());
        let mut rejected = Vec::new();
        for (file, dir) in files {
            let entry = UploadEntry {
                path: file,
                dir,
                tree: true,
            };
            match check_upload_entry(&entry) {
                Ok(_) => entries.push(entry),
                Err(reason) => rejected.push((entry.path, reason)),
            }
        }
        Ok((entries, rejected))
    } else {
        if !meta.is_file() {
            return Err(format!(
                "send-file 需要普通文件（目录请用 send-tree）：{raw}"
            ));
        }
        let entry = UploadEntry {
            path,
            dir: String::new(),
            tree: false,
        };
        check_upload_entry(&entry)?;
        Ok((vec![entry], Vec::new()))
    }
}

/// 当前正在发送的文件：IPC 的 file_begin / file_progress / file_done 都以它为准。
struct ActiveUpload {
    transfer_id: u32,
    path: PathBuf,
    name: String,
    total: u64,
    started: std::time::Instant,
    last_emit: std::time::Instant,
    last_sent: u64,
    last_percent: u32,
    /// 用户已经取消：不再发进度，最终 FileResult 只用来释放“通道空闲”状态。
    canceled: bool,
}

fn file_begin_event(name: &str, total: u64) -> serde_json::Value {
    serde_json::json!({
        "event": "file_begin",
        "name": name,
        "total": total,
    })
}

fn file_progress_event(sent: u64, total: u64, kbps: u64) -> serde_json::Value {
    serde_json::json!({
        "event": "file_progress",
        "sent": sent,
        "total": total,
        "kbps": kbps,
    })
}

fn file_done_event(ok: bool, error: &str, path: &std::path::Path) -> serde_json::Value {
    serde_json::json!({
        "event": "file_done",
        "ok": ok,
        "error": error,
        "path": path.display().to_string(),
    })
}

fn emit_file_event(enabled: bool, event: &serde_json::Value) {
    if enabled {
        crate::ipc::status(&event.to_string());
    }
}

/// 开始队列里的下一份文件，返回 false 表示队列已经空了。
///
/// 单个文件失败不会结束会话：报一条 file_done ok=false，然后继续下一个；重试就是重新发一条 send-file/send-tree。
async fn start_next_upload(
    client: &mut Client,
    queue: &mut std::collections::VecDeque<UploadEntry>,
    active: &mut Option<ActiveUpload>,
    ipc_stdout: bool,
) -> bool {
    while let Some(entry) = queue.pop_front() {
        let size = match check_upload_entry(&entry) {
            Ok(size) => size,
            Err(reason) => {
                warn!(path = %entry.path.display(), error = %reason, "文件无法发送");
                emit_file_event(ipc_stdout, &file_done_event(false, &reason, &entry.path));
                continue;
            }
        };
        let started = std::time::Instant::now();
        let begin = if entry.tree || !entry.dir.is_empty() {
            client.begin_upload_tree(&entry.path, &entry.dir).await
        } else {
            client.begin_upload(&entry.path, "").await
        };
        match begin {
            Ok(transfer_id) => {
                let progress = client.upload_progress();
                let name = progress
                    .as_ref()
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| {
                        entry
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    });
                let total = progress.as_ref().map(|p| p.total).unwrap_or(size);
                emit_file_event(ipc_stdout, &file_begin_event(&name, total));
                // 先给一条 0%：大文件要等 200 ms 才有下一条，小文件可能在第一个
                // 进度周期之前就发完了；外壳至少能看到这一项已经开始。
                emit_file_event(ipc_stdout, &file_progress_event(0, total, 0));
                info!(
                    event = "file_upload_start",
                    transfer_id,
                    path = %entry.path.display(),
                    total,
                    remaining = queue.len(),
                    "开始发送文件（后台推进，画面不中断）"
                );
                *active = Some(ActiveUpload {
                    transfer_id,
                    path: entry.path,
                    name,
                    total,
                    started,
                    last_emit: started,
                    last_sent: 0,
                    last_percent: 0,
                    canceled: false,
                });
                return true;
            }
            Err(e) => {
                warn!(error = %e, path = %entry.path.display(), "文件发送失败");
                emit_file_event(
                    ipc_stdout,
                    &file_done_event(false, &e.to_string(), &entry.path),
                );
            }
        }
    }
    false
}

/// 是否该发下一条 file_progress：200 ms 到点，或百分比前进至少 5，或刚好发完。
fn progress_due(
    elapsed: Duration,
    sent: u64,
    total: u64,
    last_percent: u32,
    last_sent: u64,
    percent: u32,
) -> bool {
    elapsed >= Duration::from_millis(200)
        || percent >= last_percent.saturating_add(5)
        || (sent >= total && last_sent < total)
}

/// 每 200 ms 或每前进 5% 发一条 file_progress；kbps 按这一段的增量算。
fn pump_upload_events(client: &Client, active: &mut Option<ActiveUpload>, ipc_stdout: bool) {
    let Some(up) = active.as_mut() else {
        return;
    };
    if up.canceled {
        return;
    }
    let Some(progress) = client.upload_progress() else {
        return;
    };
    let now = std::time::Instant::now();
    let percent = progress.percent();
    let elapsed = now.duration_since(up.last_emit);
    if !progress_due(
        elapsed,
        progress.sent,
        progress.total,
        up.last_percent,
        up.last_sent,
        percent,
    ) {
        return;
    }
    let seconds = elapsed.as_secs_f64().max(0.001);
    let kbps = ((progress.sent.saturating_sub(up.last_sent) as f64 * 8.0) / seconds / 1000.0)
        .round() as u64;
    emit_file_event(
        ipc_stdout,
        &file_progress_event(progress.sent, progress.total, kbps),
    );
    up.last_emit = now;
    up.last_sent = progress.sent;
    up.last_percent = percent;
}

/// 展开结果为空时给外壳的失败原因。
///
/// 返回 None 表示本次请求已经逐文件报过失败——再补一条总失败会让外壳的计数变成两个互相矛盾的结论。
/// 抽成纯函数是为了能单测：enqueue_upload_request 本身要 Client，跑不起来。
fn empty_request_reason(tree: bool, rejected_count: usize) -> Option<&'static str> {
    if rejected_count > 0 {
        return None;
    }
    Some(if tree {
        "目录里没有可发送的文件（空目录，或只含符号链接/超限文件）"
    } else {
        "请求里没有可发送的文件"
    })
}

/// 外壳的一条拖放请求：展开、校验、入队；有空闲就立刻开始。
async fn enqueue_upload_request(
    raw: &str,
    tree: bool,
    client: &mut Client,
    queue: &mut std::collections::VecDeque<UploadEntry>,
    active: &mut Option<ActiveUpload>,
    ipc_stdout: bool,
) {
    let (entries, rejected) = match expand_upload_request(raw, tree) {
        Ok(v) => v,
        Err(reason) => {
            warn!(path = raw, error = %reason, "拖放的文件无法发送");
            emit_file_event(
                ipc_stdout,
                &file_done_event(false, &reason, std::path::Path::new(raw)),
            );
            return;
        }
    };
    let rejected_count = rejected.len();
    for (path, reason) in rejected {
        warn!(path = %path.display(), error = %reason, "目录里的文件被拒绝");
        emit_file_event(ipc_stdout, &file_done_event(false, &reason, &path));
    }
    if entries.is_empty() {
        // 空目录（或里面全是符号链接/超限文件）展开后一个待发项都没有：不补一条 file_done 的话外壳收不到任何事件，用户以为拖放没生效。
        // 已经有逐文件失败时就不再补，否则一次拖放会报出两条互相矛盾的结论。
        if let Some(reason) = empty_request_reason(tree, rejected_count) {
            warn!(path = raw, reason, "拖放请求里没有可发送的文件");
            emit_file_event(
                ipc_stdout,
                &file_done_event(false, reason, std::path::Path::new(raw)),
            );
        }
        return;
    }
    let added = entries.len();
    queue.extend(entries);
    if active.is_none() && !client.upload_active() {
        let _ = start_next_upload(client, queue, active, ipc_stdout).await;
    } else {
        info!(
            event = "file_upload_queued",
            files = added,
            pending = queue.len(),
            "已有传输在进行，本次请求进入队列"
        );
    }
}

/// 取消当前项：清空队列并立即报 file_done。协议没有发送端取消帧，
/// 所以这里只能保证“不再发新块、不再排队”，不能保证对端没有已落盘的部分。
fn cancel_active_upload(
    active: &mut Option<ActiveUpload>,
    queue: &mut std::collections::VecDeque<UploadEntry>,
    ipc_stdout: bool,
) -> bool {
    queue.clear();
    let Some(up) = active.as_mut() else {
        return false;
    };
    if up.canceled {
        return true;
    }
    up.canceled = true;
    let reason = "已取消当前发送（发送端没有取消帧，接收端可能已收到部分文件）";
    emit_file_event(ipc_stdout, &file_done_event(false, reason, &up.path));
    info!(
        event = "file_upload_cancel",
        path = %up.path.display(),
        "已取消当前文件发送并清空队列"
    );
    true
}

/// 通配符匹配：只支持 * 与 ?。
///
/// 不引入 glob crate 是有意的：这里只需要「目录里挑一批文件」，完整的 glob 语义只会带来额外依赖与更长的许可证清单。
fn wildcard_match(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    let (mut pi, mut ni) = (0usize, 0usize);
    // 记录最近一个 * 的位置：失配时回退到它后面再试，避免指数回溯。
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            pi += 1;
            mark = ni;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ni = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// 展开 --send-glob：只对最后一段做通配，前面的目录必须真实存在。
fn expand_glob(pattern: &str) -> Result<Vec<PathBuf>> {
    let path = std::path::Path::new(pattern);
    let Some(name_pattern) = path.file_name().and_then(|s| s.to_str()) else {
        anyhow::bail!("通配符至少要包含文件名部分: {pattern}");
    };
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let mut out: Vec<PathBuf> = Vec::new();
    for entry in
        std::fs::read_dir(&parent).with_context(|| format!("读取目录失败: {}", parent.display()))?
    {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if entry.file_type()?.is_file() && wildcard_match(name_pattern, &name) {
            out.push(entry.path());
        }
    }
    if out.is_empty() {
        anyhow::bail!("通配符没有匹配到文件: {pattern}");
    }
    out.sort();
    Ok(out)
}

/// 递归收集目录下的文件，产出 (绝对路径, 相对目录)。
///
/// 真正的遍历在 `hrafnspan_files::collect_files`：反向推送也要用同一套规则，两份实现迟早会分叉。
fn collect_dir_files(
    root: &std::path::Path,
    rel: &str,
    out: &mut Vec<(PathBuf, String)>,
) -> Result<()> {
    hrafnspan_files::collect_files(root, rel, out).map_err(|e| anyhow::anyhow!("{e}"))
}

/// 音频输出侧：抖动缓冲 + 播放线程 + 落点（声卡或 WAV）。
///
/// 独立线程是必须的：网络包成串到达（一次五个、然后 80 ms 不来），收到就写声卡会让设备缓冲区一会儿溢出一会儿欠载，听起来是断续的爆音；
/// 线程按 20 ms 的节奏从抖动缓冲取帧，声卡看到的是等间隔数据。
/// 统计跨线程共享用原子量而不是锁——读统计不该抢占播放节奏，一次锁竞争就是一次 20 ms 的音频抖动。
/// 连续外推（PLC）的上限：100 ms。再往后 Opus 的预测会明显失真。
const MAX_PLC_FRAMES: u32 = 5;
/// 采集线程与播放线程之间的队列深度：32 × 20 ms = 640 ms。
/// 再大只会让"断流时还在读旧数据"的时间变长，对抖动没有额外帮助。
const AUDIO_QUEUE: usize = 4;
/// 起播等待上限：只收到一两包也要在 200 ms 内出声，
/// 否则一段很短的提示音永远等不到攒满 60 ms 的缓冲。
const AUDIO_START_DEADLINE: Duration = Duration::from_millis(200);

#[derive(Default)]
struct AudioCounters {
    packets: AtomicU64,
    bytes: AtomicU64,
    lost: AtomicU64,
    concealed: AtomicU64,
    underruns: AtomicU64,
    /// 缺口里靠下一包的带内 FEC 恢复出来的帧数（是 concealed 的子集）。
    fec: AtomicU64,
    errors: AtomicU64,
    /// RMS 累计（×1000 的整数，避免原子浮点）：除以 packets 得到平均值。
    rms_milli_sum: AtomicU64,
}

/// AEC 抽头数：2048 ≈ 43 ms，覆盖声卡 + 扬声器 + 近场直达声的时延；比 1024 更稳，代价是每样本 2048 次乘加（48 kHz 立体声约 2 亿次/秒，单核几个百分点）。
const AEC_TAPS: usize = 2048;
/// 音量是百分比而不是线性增益：0 = 静音，100 = 原样。
const MAX_VOLUME: u8 = 100;

struct AudioOut {
    /// 回声参考：给上行 AEC 用。没有播放端就没有回声可消，所以它是 AudioOut 的一部分。
    echo_ref: EchoRef,
    /// 主循环把收到的包塞进来，播放线程按节奏取。
    tx: tokio::sync::mpsc::Sender<(u32, Vec<u8>)>,
    stop: std::sync::Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    counters: std::sync::Arc<AudioCounters>,
    /// 诊断用：每 (loss_every + 1) 个包故意丢一个，逼出丢包隐藏路径。
    loss_every: u32,
    seen: u64,
}

impl AudioOut {
    /// 按命令行参数准备输出端。返回 None 表示本次会话不需要声音。
    fn new(args: &Args, volume: std::sync::Arc<std::sync::atomic::AtomicU16>) -> Option<Self> {
        if args.audio.eq_ignore_ascii_case("off") {
            return None;
        }
        let sink: Box<dyn hrafnspan_audio::AudioSink> = match &args.audio_dump {
            Some(path) => match hrafnspan_audio::WavSink::create(path) {
                Ok(s) => {
                    info!(path = %path.display(), "声音写入 WAV（不经过声卡）");
                    Box::new(s)
                }
                Err(e) => {
                    warn!(error = %e, "无法创建 WAV，本次会话不播放声音");
                    return None;
                }
            },
            None => {
                #[cfg(windows)]
                {
                    match hrafnspan_audio::wasapi::RenderSink::new() {
                        Ok(s) => Box::new(s),
                        Err(e) => {
                            warn!(error = %e, "没有可用的播放设备，本次会话不播放声音");
                            return None;
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    warn!("当前平台没有播放实现，本次会话不播放声音");
                    return None;
                }
            }
        };
        let dec = match hrafnspan_audio::OpusAudioDecoder::new() {
            Ok(d) => d,
            Err(e) => {
                warn!(error = %e, "音频解码器初始化失败，本次会话不播放声音");
                return None;
            }
        };
        let backend = sink.backend();
        let (tx, rx) = tokio::sync::mpsc::channel::<(u32, Vec<u8>)>(AUDIO_QUEUE);
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let counters = std::sync::Arc::new(AudioCounters::default());
        let thread_stop = std::sync::Arc::clone(&stop);
        let thread_counters = std::sync::Arc::clone(&counters);
        let echo_ref: EchoRef = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::with_capacity(ECHO_REF_FRAMES),
        ));
        let thread_echo = std::sync::Arc::clone(&echo_ref);
        let thread_volume = std::sync::Arc::clone(&volume);
        // 设备已经打开成功，线程创建失败才需要退：把 sink 交回去会在 Drop 里刷 WAV 头，
        // 这里直接报错退出，反正没有播放线程这次会话也不该有声音。
        let thread = match std::thread::Builder::new()
            .name("audio-play".into())
            .spawn(move || {
                play_loop(
                    dec,
                    sink,
                    rx,
                    thread_stop,
                    thread_counters,
                    thread_echo,
                    thread_volume,
                )
            }) {
            Ok(t) => t,
            Err(e) => {
                warn!(error = %e, "启动播放线程失败，本次会话不播放声音");
                return None;
            }
        };
        info!(backend, "声音输出已就绪（抖动缓冲 60 ms）");
        Some(Self {
            echo_ref,
            tx,
            stop,
            thread: Some(thread),
            counters,
            loss_every: args.simulate_audio_loss,
            seen: 0,
        })
    }

    fn on_packet(&mut self, frame: &hrafnspan_proto::AudioFrame) {
        // 诊断开关：故意丢包（在入队之前丢弃，缓冲里自然出现缺口，触发 PLC）。
        if self.loss_every > 0 {
            self.seen += 1;
            if self.seen.is_multiple_of(self.loss_every as u64 + 1) {
                return;
            }
        }
        // 队列满就丢新包：语音宁可缺 20 ms，也不要为了塞进队列去阻塞视频循环。
        if self.tx.try_send((frame.seq, frame.data.clone())).is_err() {
            self.counters.lost.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn packets(&self) -> u64 {
        self.counters.packets.load(Ordering::Relaxed)
    }

    fn bytes(&self) -> u64 {
        self.counters.bytes.load(Ordering::Relaxed)
    }

    fn lost(&self) -> u64 {
        self.counters.lost.load(Ordering::Relaxed)
    }

    fn concealed(&self) -> u64 {
        self.counters.concealed.load(Ordering::Relaxed)
    }

    fn underruns(&self) -> u64 {
        self.counters.underruns.load(Ordering::Relaxed)
    }

    fn fec(&self) -> u64 {
        self.counters.fec.load(Ordering::Relaxed)
    }

    fn errors(&self) -> u64 {
        self.counters.errors.load(Ordering::Relaxed)
    }

    fn avg_rms(&self) -> f64 {
        let played = self.packets();
        if played == 0 {
            return 0.0;
        }
        let sum = self.counters.rms_milli_sum.load(Ordering::Relaxed) as f64;
        sum / 1000.0 / played as f64
    }
}

/// 播放线程：按 20 ms 的墙钟节奏出帧，缺口与欠载都补一帧，绝不空着。
///
/// 播放位置一旦不前进，后面所有包都会提前出声、并与画面脱节；宁可补一帧预测或静音，也要推进时间轴。
fn play_loop(
    mut dec: hrafnspan_audio::OpusAudioDecoder,
    mut sink: Box<dyn hrafnspan_audio::AudioSink>,
    mut rx: tokio::sync::mpsc::Receiver<(u32, Vec<u8>)>,
    stop: std::sync::Arc<AtomicBool>,
    counters: std::sync::Arc<AudioCounters>,
    echo_ref: EchoRef,
    volume: std::sync::Arc<std::sync::atomic::AtomicU16>,
) {
    let tick = Duration::from_millis(hrafnspan_audio::FRAME_MS as u64);
    let mut buffer = hrafnspan_audio::JitterBuffer::with_defaults();
    let mut first_packet: Option<std::time::Instant> = None;
    let mut next_at = std::time::Instant::now();
    let mut started = false;
    // 连续补帧计数：超过 MAX_PLC_FRAMES 后改用静音（Opus 外推太久会失真）。
    let mut conceal_run: u32 = 0;

    while !stop.load(Ordering::Relaxed) {
        while let Ok((seq, data)) = rx.try_recv() {
            if first_packet.is_none() {
                first_packet = Some(std::time::Instant::now());
            }
            counters
                .bytes
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            buffer.push(seq, data);
        }

        if !started {
            let waited = first_packet.map(|t| t.elapsed()).unwrap_or_default();
            if buffer.buffered() > 0 && (buffer.can_start() || waited >= AUDIO_START_DEADLINE) {
                buffer.start();
                started = true;
                next_at = std::time::Instant::now();
            } else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            }
        }

        let now = std::time::Instant::now();
        if now < next_at {
            std::thread::sleep(next_at - now);
            continue;
        }

        match buffer.pop() {
            Some(hrafnspan_audio::Popped {
                data: Some(data), ..
            }) => match dec.decode(&data) {
                Ok(pcm) => {
                    counters.packets.fetch_add(1, Ordering::Relaxed);
                    // 统计用原始电平：音量是我们自己调的，不该影响"收到的声音有多大"。
                    counters
                        .rms_milli_sum
                        .fetch_add((pcm.rms() * 1000.0) as u64, Ordering::Relaxed);
                    conceal_run = 0;
                    // 真正送去扬声器的内容才是回声来源：play_pcm 里写进参考环给上行 AEC。
                    // 必须用缩放后的样本，否则静音时 AEC 会拿满幅信号去抵消真实的静默。
                    play_pcm(&mut sink, &counters, &echo_ref, &volume, &pcm);
                }
                Err(_) => {
                    counters.errors.fetch_add(1, Ordering::Relaxed);
                    conceal_one(
                        &mut dec,
                        sink.as_mut(),
                        &counters,
                        &mut conceal_run,
                        &volume,
                    );
                }
            },
            Some(_) => {
                // 序号缺口：补一帧维持时间轴。
                counters.lost.fetch_add(1, Ordering::Relaxed);
                // 先试带内 FEC：下一包里有这一帧的冗余副本，恢复出来的就是真实波形。
                // 不能直接 PLC：libopus 在连续缺口后会把**后续真实帧**一起压低，而 FEC 恢复的帧音量完整。
                let recovered = match buffer.peek_next() {
                    Some(next) => match dec.decode_fec(next) {
                        Ok(pcm) => {
                            counters.fec.fetch_add(1, Ordering::Relaxed);
                            conceal_run = 0;
                            Some(pcm)
                        }
                        Err(_) => None,
                    },
                    None => None,
                };
                match recovered {
                    Some(pcm) => play_pcm(&mut sink, &counters, &echo_ref, &volume, &pcm),
                    None => {
                        conceal_one(
                            &mut dec,
                            sink.as_mut(),
                            &counters,
                            &mut conceal_run,
                            &volume,
                        );
                    }
                }
                counters.concealed.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                // 欠载（缓冲里的包已经放完，新包还没到）。
                counters.underruns.fetch_add(1, Ordering::Relaxed);
                conceal_one(
                    &mut dec,
                    sink.as_mut(),
                    &counters,
                    &mut conceal_run,
                    &volume,
                );
            }
        }

        next_at += tick;
        // 严重落后（系统休眠回来、或声卡卡了一大截）：重新对齐，别想着补几百帧。
        if std::time::Instant::now().duration_since(next_at) > Duration::from_millis(200) {
            next_at = std::time::Instant::now() + tick;
        }
    }
}

/// 把一帧"已经放给扬声器的 PCM"写进参考环，供上行 AEC 使用。
fn push_echo_reference(ring: &EchoRef, pcm: &hrafnspan_audio::PcmChunk) {
    let Ok(mut guard) = ring.lock() else {
        return;
    };
    if guard.len() >= ECHO_REF_FRAMES {
        guard.pop_front();
    }
    guard.push_back(pcm.clone());
}

/// 当前音量换算成线性增益（0.0..=1.0）。
fn current_gain(volume: &std::sync::atomic::AtomicU16) -> f32 {
    let level = volume.load(Ordering::Relaxed).min(u16::from(MAX_VOLUME));
    f32::from(level) / f32::from(MAX_VOLUME)
}

/// 取最近一帧参考并清空更旧的：AEC 只要「刚刚放出去的那一帧」，积压的旧帧对应几帧之前的回声，拿去对齐只会让时延估计越跑越偏。
fn take_echo_reference(ring: &EchoRef) -> Option<hrafnspan_audio::PcmChunk> {
    let mut guard = ring.lock().ok()?;
    let latest = guard.pop_back();
    guard.clear();
    latest
}

/// 把一帧 PCM 送去扬声器：音量缩放、回声参考、写失败计数都在这里统一处理。
///
/// 这里**不动 packets/rms 统计**：FEC 恢复出来的帧不是收到的包，混进去会让「WAV 帧数 = packets + concealed」这条时间轴校验失真。
fn play_pcm(
    sink: &mut Box<dyn hrafnspan_audio::AudioSink>,
    counters: &AudioCounters,
    echo_ref: &EchoRef,
    volume: &std::sync::atomic::AtomicU16,
    pcm: &hrafnspan_audio::PcmChunk,
) {
    let played = pcm.scaled(current_gain(volume));
    if sink.write(&played).is_err() {
        counters.errors.fetch_add(1, Ordering::Relaxed);
    }
    push_echo_reference(echo_ref, &played);
}

/// 补一帧：先试 Opus 的 PLC，连续外推太久就用静音占位（时间轴优先于内容）。
fn conceal_one(
    dec: &mut hrafnspan_audio::OpusAudioDecoder,
    sink: &mut dyn hrafnspan_audio::AudioSink,
    counters: &AudioCounters,
    conceal_run: &mut u32,
    volume: &std::sync::atomic::AtomicU16,
) {
    *conceal_run += 1;
    let pcm = if *conceal_run <= MAX_PLC_FRAMES {
        match dec.decode_plc() {
            Ok(pcm) => pcm,
            Err(_) => {
                counters.errors.fetch_add(1, Ordering::Relaxed);
                hrafnspan_audio::PcmChunk::new(vec![0i16; hrafnspan_audio::FRAME_INTERLEAVED])
            }
        }
    } else {
        hrafnspan_audio::PcmChunk::new(vec![0i16; hrafnspan_audio::FRAME_INTERLEAVED])
    };
    counters.concealed.fetch_add(1, Ordering::Relaxed);
    // 补出来的帧同样要过音量：静音时漏出 PLC 噪声是最容易被发现的低级 bug。
    let played = pcm.scaled(current_gain(volume));
    if sink.write(&played).is_err() {
        counters.errors.fetch_add(1, Ordering::Relaxed);
    }
}

impl AudioOut {
    /// 回声参考环：上行 AEC 用它对齐"本机刚刚放出去的声音"。
    fn echo_reference(&self) -> EchoRef {
        std::sync::Arc::clone(&self.echo_ref)
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        // 先让线程退出再读统计：线程可能正在写最后一帧，早读会少算。
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        // 会话可能从很多地方结束（达标、断线、外壳断开），收尾日志放在 Drop 里
        // 才能保证"每次有声音的会话都留下一条汇总"。
        if self.packets() > 0 || self.lost() > 0 || self.errors() > 0 {
            // 字段顺序刻意固定：验证脚本按 packets/bytes/lost/concealed/errors/avg_rms
            // 的顺序解析这一行，中间插字段会让无人值守断言假失败。
            info!(
                packets = self.packets(),
                bytes = self.bytes(),
                lost = self.lost(),
                concealed = self.concealed(),
                errors = self.errors(),
                avg_rms = (self.avg_rms() * 10.0).round() / 10.0,
                underruns = self.underruns(),
                fec = self.fec(),
                "音频会话结束"
            );
        }
    }
}

/// 上行语音的采集方式。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VoiceKind {
    /// 本机麦克风（真实通话）。
    Mic,
    /// 440 Hz 音调：锁屏或没有麦克风的机器上也能验证上行链路。
    Tone,
    /// 全静音：验证 DTX（静音时几乎不占上行带宽），不需要声卡也不需要麦克风。
    Silence,
}

/// 语音编码码率：语音只要听得清，24 kbps 足够，别跟画面抢带宽。
const VOICE_BITRATE_KBPS: u32 = 24;
/// 上行队列深度：16 × 20 ms = 320 ms。满了就丢新包（语音宁缺不旧）。
const VOICE_QUEUE: usize = 4;

impl VoiceKind {
    /// 三层返回值：None = 取值非法；Some(None) = 显式关闭；Some(Some(_)) = 开启。
    fn parse(raw: &str) -> Option<Option<Self>> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "" => Some(None),
            "mic" | "microphone" => Some(Some(Self::Mic)),
            "tone" | "test" => Some(Some(Self::Tone)),
            "silence" | "quiet" => Some(Some(Self::Silence)),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::Tone => "tone",
            Self::Silence => "silence",
        }
    }

    fn open(self) -> Result<Box<dyn hrafnspan_audio::AudioSource>, hrafnspan_audio::AudioError> {
        let kind = match self {
            Self::Mic => hrafnspan_audio::SourceKind::Mic,
            Self::Tone => hrafnspan_audio::SourceKind::Tone,
            Self::Silence => hrafnspan_audio::SourceKind::Silence,
        };
        hrafnspan_audio::create_source(kind)
    }
}

/// 上行语音：采集 → Opus 编码 → 通道，交给主循环按节奏发送。
///
/// 采集与编码必须在独立线程上：WASAPI 的取包是阻塞轮询，放进 async 任务会卡住整个会话；主循环只做 `try_recv` + 发送。
struct VoiceUp {
    rx: tokio::sync::mpsc::Receiver<hrafnspan_proto::AudioFrame>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    packets: u64,
    dropped: u64,
}

impl VoiceUp {
    fn spawn(
        kind: VoiceKind,
        loss_every: u32,
        echo_ref: Option<EchoRef>,
        aec_config: hrafnspan_audio::AecConfig,
    ) -> Result<Self, hrafnspan_audio::AudioError> {
        if loss_every > 0 {
            warn!(
                every = loss_every + 1,
                "诊断：故意丢弃部分上行语音包（验证抖动缓冲与补帧）"
            );
        }
        // 先在调用线程上打开设备：设备不存在要在会话开始就能报出来，
        // 不能等线程起来才失败（那样日志里只剩一句"线程退出了"）。
        let mut source = kind.open()?;
        let mut encoder = hrafnspan_audio::OpusAudioEncoder::new(VOICE_BITRATE_KBPS)?;
        // 麦克风走人声模型：Opus 会换一套心理声学参数（更抗丢包、对低频细节不敏感）。
        // 系统声音（loopback）在别处编码，不要跟着改。
        if kind == VoiceKind::Mic {
            encoder.set_voice()?;
        }
        let (tx, rx) = tokio::sync::mpsc::channel::<hrafnspan_proto::AudioFrame>(VOICE_QUEUE);
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("voice-up".into())
            .spawn(move || {
                use std::sync::atomic::Ordering;
                // AEC 只在有参考（也就是本机确实在放远端声音）时才有意义，
                // 否则等于拿静音当参考：滤波器学不到东西，还会白白吃 CPU。
                let mut aec = match (&echo_ref, kind) {
                    (Some(_), VoiceKind::Mic) => {
                        Some(hrafnspan_audio::EchoCanceller::new(aec_config))
                    }
                    _ => None,
                };
                let mut seq: u32 = 0;
                let clock = hrafnspan_common::SessionClock::new();
                while !flag.load(Ordering::Relaxed) {
                    let chunk = match source.next_chunk(20) {
                        Ok(Some(c)) => c,
                        // 超时不算错误：静音时也要继续转圈，否则一安静就断流。
                        Ok(None) => continue,
                        Err(e) => {
                            warn!(error = %e, "语音采集失败，上行语音停止");
                            break;
                        }
                    };
                    // 回声消除必须发生在编码之前：Opus 是有损的，编码完再减会留下量化残差。
                    let chunk = match (aec.as_mut(), echo_ref.as_ref()) {
                        (Some(canceller), Some(ring)) => match take_echo_reference(ring) {
                            Some(reference) => canceller.process(&reference, &chunk),
                            // 还没有参考（远端刚开始说话）：原样上行。
                            None => chunk,
                        },
                        _ => chunk,
                    };
                    let data = match encoder.encode(&chunk) {
                        Ok(d) => d,
                        Err(e) => {
                            debug!(error = %e, "语音编码失败，丢弃这一包");
                            continue;
                        }
                    };
                    // 序号必须照常推进：故意丢包要留下缺口，接收端才知道该补帧。
                    let skip = loss_every > 0 && seq.is_multiple_of(loss_every + 1);
                    let frame = hrafnspan_proto::AudioFrame {
                        seq,
                        capture_ts_us: clock.micros(),
                        data,
                    };
                    seq = seq.wrapping_add(1);
                    if skip {
                        continue;
                    }
                    // 满了就丢：语音要的是新鲜，攒着迟早越说越落后。
                    if tx.try_send(frame).is_err() && tx.is_closed() {
                        // 会话结束：跳出循环走统一收尾（统计要打出来，别用 return 绕过它）。
                        break;
                    }
                }
                // 所有出口都汇到这里打统计：延迟多少直接决定 AEC 能不能起作用，
                // 无论是会话正常结束还是采集出错，这份数字都是排障时最想要的一条。
                if let Some(canceller) = aec {
                    info!(
                        event = "aec_summary",
                        delay_ms = canceller.delay_millis(),
                        correlation = canceller.delay_correlation(),
                        // 自适应尾长是按残余回声自动伸缩的，结束时把最终抽头数与残余比例一起打出来：
                        // 排障时才能判断到底是房间太长还是双讲判定把它压住了。
                        tail_taps = canceller.tail_taps(),
                        residual = canceller.last_residual(),
                        "回声消除统计"
                    );
                }
            })
            .map_err(|e| hrafnspan_audio::AudioError::Io(format!("起语音线程失败: {e}")))?;
        Ok(Self {
            rx,
            stop,
            thread: Some(thread),
            packets: 0,
            dropped: 0,
        })
    }

    /// 取下一个待发包（不阻塞）。
    fn try_recv(&mut self) -> Option<hrafnspan_proto::AudioFrame> {
        self.rx.try_recv().ok()
    }
}

impl Drop for VoiceUp {
    fn drop(&mut self) {
        // 先立旗再等线程：线程每 20 ms 检查一次，最多等一个采集周期。
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        if self.packets > 0 || self.dropped > 0 {
            info!(
                event = "voice_up_end",
                packets = self.packets,
                dropped = self.dropped,
                "语音上行结束"
            );
        }
    }
}

/// 把模式表转成外壳读的 JSON。
///
/// 单独一个函数：这段结构是外壳解析的契约（ViewerBridge 的 displayModesJson），抽出来才能在测试里钉住字段名与单位。
fn display_modes_json(m: &hrafnspan_proto::DisplayModes) -> serde_json::Value {
    serde_json::Value::Array(
        m.outputs
            .iter()
            .map(|o| {
                serde_json::json!({
                    "index": o.index,
                    "width": o.current.width,
                    "height": o.current.height,
                    "refresh": o.current.refresh,
                    "current": o.current.describe(),
                    "modes": o
                        .modes
                        .iter()
                        .map(|e| serde_json::json!({
                            "width": e.width,
                            "height": e.height,
                            "refresh": e.refresh,
                            "label": e.describe(),
                        }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect(),
    )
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

enum SessionWork<T> {
    Network(T),
    Commands,
    Closed,
    Poll,
}

async fn wait_session_work<T>(
    network: impl std::future::Future<Output = T>,
    commands: &mut Option<tokio::sync::mpsc::Receiver<control::Command>>,
    deferred: &mut std::collections::VecDeque<control::Command>,
    poll: Duration,
) -> SessionWork<T> {
    if !deferred.is_empty() {
        return SessionWork::Commands;
    }
    if let Some(rx) = commands.as_mut() {
        tokio::select! {
            event = network => SessionWork::Network(event),
            command = rx.recv() => match command {
                Some(command) => { deferred.push_back(command); SessionWork::Commands }
                None => SessionWork::Closed,
            },
            _ = tokio::time::sleep(poll) => SessionWork::Poll,
        }
    } else {
        tokio::select! {
            event = network => SessionWork::Network(event),
            _ = tokio::time::sleep(poll) => SessionWork::Poll,
        }
    }
}

fn next_live_command(
    rx: &mut tokio::sync::mpsc::Receiver<control::Command>,
    deferred: &mut std::collections::VecDeque<control::Command>,
) -> Option<control::Command> {
    let mut command = deferred.pop_front().or_else(|| rx.try_recv().ok())?;
    if matches!(
        command,
        control::Command::Input {
            event: control::InputPayload::Move { .. }
        }
    ) {
        // Absolute positions supersede each other; never cross a click/key/wheel
        // boundary or discard relative movement used by games.
        for _ in 0..256 {
            let Some(next) = deferred.pop_front().or_else(|| rx.try_recv().ok()) else {
                break;
            };
            if matches!(
                next,
                control::Command::Input {
                    event: control::InputPayload::Move { .. }
                }
            ) {
                command = next;
            } else {
                deferred.push_front(next);
                break;
            }
        }
    }
    Some(command)
}

/// 跑一次会话，直到主动结束（达标/窗口关闭）或连接断开。
// 参数都是会话期间要持续读写的状态，拆成结构体只是把同一份耦合换个地方写。
#[allow(clippy::too_many_arguments)]
async fn run_session(
    client: &mut Client,
    args: &Args,
    quality: &mut (u8, u32),
    // 本段会话的连接路线（local/linkcode/account/relay/relay-turn）。
    // 每条 stats 都带上：外壳在整段会话里都能显示当前路线，不必自己记状态。
    route: &'static str,
    presenter: &mut PresenterSlot,
    tally: &mut SessionTally,
    clipboard: &ClipboardSlot,
    commands: &mut Option<tokio::sync::mpsc::Receiver<control::Command>>,
    deferred: &mut std::collections::VecDeque<control::Command>,
    recording: Recording,
    segments: &mut segments::Segments,
) -> SessionEnd {
    let _hi_res_timer = HighResTimerGuard::acquire();
    let _input_binding = args.fast_input.bind(client.input_sender());
    let mut last_report = std::time::Instant::now();
    let mut last_idle_poll = std::time::Instant::now() - CLIPBOARD_POLL;
    let mut last_present_pump = std::time::Instant::now();
    let mut sent_cursor = None;
    let mut last_dims = (0u32, 0u32);
    // 最近一帧的共享纹理句柄：周期状态行要带上它，外壳只在"换了句柄/尺寸"时
    // 重新打开纹理，逐帧只比较 seq，不能每帧都 OpenSharedResource1。
    let mut last_gpu: Option<hrafnspan_codec::GpuFrame> = None;
    // 被控端统计里的字节数是**累计值**，换算速率必须除以会话时长，否则会得到几千兆的假读数。
    let stats_started = std::time::Instant::now();
    // 被控端推来的显示器列表（空 = 还没收到或对端不支持）。
    let mut outputs: Vec<hrafnspan_proto::OutputDesc> = Vec::new();
    // 每块显示器的真实模式表（None = 还没收到或对端不支持）。
    // 单独存一份而不是并进 outputs：两者到达时机不同，模式表会随切换反复刷新。
    let mut display_modes: Option<hrafnspan_proto::DisplayModes> = None;
    // 最近一次模式切换的结果：界面要能显示「被拒绝：…」，而不是让按钮看起来没反应。
    let mut last_mode_result: Option<hrafnspan_proto::DisplayModeResult> = None;
    // 拉取：已发出请求但还没收到落盘结果的个数。被控端自己分配传输编号，
    // 控制端预知不了，只能按"我要了几个"来数，收到一个减一个。
    let mut pull_pending: usize = 0usize;
    // 攒下来的落盘路径：凑齐一批再写本机剪贴板，否则粘出来只有一部分文件。
    let mut pulled_paths: Vec<std::path::PathBuf> = Vec::new();
    // 这一批是不是"因为远端剪贴板有文件"才拉的。只有这种情况才回写本机剪贴板，
    // 显式 --pull 是用户要文件，不该顺手改掉他的剪贴板。
    let mut pull_from_clipboard = false;

    // 显式 --pull：连上后立刻点名要文件。前置条件缺一个就先说清楚，
    // 免得用户看到"没有任何反应"却不知道是权限还是落盘目录没给。
    if !args.pull.is_empty() {
        if args.recv_dir.is_none() {
            warn!("--pull 需要同时给 --recv-dir，否则拉回来的文件没有落盘位置");
        } else if !client.supports_pull() {
            warn!("被控端未允许拉取文件（需要在被控端加 --allow-pull on）");
        } else {
            match client.request_pull(args.pull.clone()).await {
                Ok(()) => {
                    pull_pending = args.pull.len();
                    info!(
                        event = "pull_request",
                        count = args.pull.len(),
                        "已请求被控端把文件推过来"
                    );
                }
                Err(e) => warn!(error = %e, "请求拉取失败"),
            }
        }
    }
    // 共享内存帧通道：首帧才建（那时才知道尺寸），尺寸变了自动重建。
    let display = args.ipc_stdout.then(display_queue::DisplayQueue::new);
    // 崩溃报告目录在会话开始时定下来：中途换目录没有意义，换会话才该换。
    let crash_dir = args
        .crash_dir
        .clone()
        .unwrap_or_else(|| hrafnspan_common::crash::received_dir("Hrafnspan"));

    // 码率自适应：只有被控端声明了能力、且用户没关掉时才启用。
    let mut bitrate = if args.adaptive_ok && client.supports_bitrate_control() {
        let mut ctl = BitrateController::new(BitratePolicy::for_max(args.max_kbps));
        // 帧预算按本会话帧率算：60 fps 下 20 ms 的编码耗时已经追不上了，
        // 30 fps 下还算宽裕。用固定 33 ms 会让高帧率场景根本发现不了过载。
        ctl.set_frame_budget_us((1_000_000 / args.fps.max(1) as u32).max(1));
        info!(
            max_kbps = args.max_kbps,
            fps = args.fps,
            encode_stats = client.supports_encoder_stats(),
            "码率自适应已启用（按丢帧、解码错误与编码耗时调整）"
        );
        Some(ctl)
    } else {
        None
    };
    let mut last_adapt = std::time::Instant::now();
    let mut frames_at_adapt = 0u64;
    // 上一次秒级报告里看到的接收积压（微秒）。必须借用那次报告的读数：client.stats() 取快照会推进窗口，再取一次时积压已被清零。
    let mut last_rx_backlog_us = 0u64;

    // 路径监视：Wi-Fi 换热点、拔网线这类「本机出口地址变了」的情况，QUIC 通路必然失效，而它自己的空闲超时要几十秒——用户看到的是画面卡住。
    // 每 2 秒采一次默认路由的源地址，一变就主动结束会话：外层重连循环立刻重新握手，打洞也会按新网络重新交换候选地址。
    let mut path_monitor = hrafnspan_punch::PathMonitor::new();
    // 会话一开始就立基线：否则"连上之后 2 秒内换网"会被当成首次采样而漏掉。
    path_monitor.update(hrafnspan_punch::local_path_addrs(
        &hrafnspan_punch::DEFAULT_PATH_PROBES,
    ));
    let mut last_path_check = std::time::Instant::now();
    // 迁移观察窗口：rebind 只是换了套接字，QUIC 的路径校验与对端 NAT 是否放行是另一回事。
    // 这里记「迁移时的帧数 + 观察截止时刻」：窗口内没有新帧就判定迁移失败，回退成完整重连。
    let mut migrate_deadline: Option<(std::time::Instant, u64)> = None;
    // --rebind-test：到点强制迁移一次，用来在不需要真换网的情况下验证迁移链路。
    let rebind_test_deadline = if args.rebind_test > 0 {
        Some(std::time::Instant::now() + Duration::from_secs(args.rebind_test))
    } else {
        None
    };
    let mut rebind_test_done = false;

    // FEC 自适应：只有被控端声明了能力（QUIC 会话）才启用。
    // 和码率共用同一个 1 秒窗口，但决策互相独立：码率决定"发多少"，FEC 决定"怎么抗丢"。
    let mut fec_ctl = if args.adaptive_ok && client.supports_fec_control() {
        info!("FEC 自适应已启用（按丢包率调整校验片强度）");
        Some(FecController::new(hrafnspan_client::FecPolicy::default()))
    } else {
        None
    };
    // 录制分段：当前片号（1 起，第 1 片就是 record_path 本身），换片时 +1。
    let mut segment_index: u32 = 1;
    // 回传的键鼠事件计数：鼠标移动每秒能上百条，只按 1/50 采样记日志。
    let mut input_sent: u64 = 0;
    let mut text_sent: u64 = 0;

    // 待发送文件队列：外壳可以连着拖好几个文件进来，但协议只有一条传输通道，
    // 所以排队串行发。丢了队列（比如只发到一半）比直接拒绝更糟心，这里不设上限。
    let mut upload_queue: std::collections::VecDeque<UploadEntry> =
        std::collections::VecDeque::new();
    // 当前正在发的那一份：IPC 的 begin/progress/done 都围着它转。
    let mut active_upload: Option<ActiveUpload> = None;

    // 本地音量：播放线程每秒读上百次，用原子量而不是锁；外壳可以在会话中途改。
    let volume_ctl = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(u16::from(
        args.volume.min(MAX_VOLUME),
    )));

    // 音频：只有被控端声明了 CAP_AUDIO 才准备输出端，否则建了也是白占声卡。
    let mut audio = if client.supports_audio() {
        AudioOut::new(args, std::sync::Arc::clone(&volume_ctl))
    } else {
        if !args.audio.eq_ignore_ascii_case("off") {
            warn!("被控端没有声明音频能力，本次会话没有声音");
        }
        None
    };

    // 上行语音：与被控端是否播放系统声音（CAP_AUDIO）无关，要单独协商 CAP_VOICE。
    // 先把流参数发过去，被控端据此建播放端；没声明能力就完全不碰麦克风。
    let mut voice = match VoiceKind::parse(&args.voice) {
        None => {
            warn!(value = %args.voice, "未知的 --voice 取值（off/mic/tone），按 off 处理");
            None
        }
        Some(None) => None,
        Some(Some(kind)) => {
            if !client.supports_voice() {
                warn!("被控端未声明语音能力（CAP_VOICE），本次会话不上行语音");
                None
            } else {
                // AEC 需要播放端：没有播放就没有回声，也就没有参考信号。
                let aec_enabled = args.aec.eq_ignore_ascii_case("on") || args.aec.is_empty();
                let echo_for_voice = audio.as_ref().map(AudioOut::echo_reference);
                let aec_on = aec_enabled && echo_for_voice.is_some() && kind == VoiceKind::Mic;
                if aec_enabled && echo_for_voice.is_none() {
                    info!("回声消除未启用：本次会话没有播放端（拿不到参考信号）");
                }
                if aec_on {
                    info!(
                        taps = AEC_TAPS,
                        taps_min = 256,
                        taps_max = 2048,
                        "回声消除已启用（NLMS + 自适应尾长 + 软双讲保护），避免扬声器声音被麦克风收回形成啸叫"
                    );
                }
                match VoiceUp::spawn(
                    kind,
                    args.simulate_voice_loss,
                    if aec_on { echo_for_voice } else { None },
                    hrafnspan_audio::AecConfig {
                        taps: AEC_TAPS,
                        max_delay_ms: args.aec_max_delay,
                        ..Default::default()
                    },
                ) {
                    Ok(v) => {
                        let format = hrafnspan_proto::AudioFormat::new(
                            hrafnspan_audio::SAMPLE_RATE,
                            hrafnspan_audio::CHANNELS,
                        );
                        if let Err(e) = client.send_voice_format(format).await {
                            warn!(error = %e, "发送语音参数失败，本次会话不上行语音");
                            None
                        } else {
                            info!(
                                event = "voice_up_start",
                                source = kind.name(),
                                "上行语音已启动"
                            );
                            Some(v)
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, source = kind.name(), "语音采集打不开，本次会话不上行语音");
                        None
                    }
                }
            }
        }
    };

    loop {
        if let Some(display) = &display {
            display.drain(client, segments);
        }
        // 200ms 超时不是错误：next_event 会一直等到下一帧，而剪贴板需要在"没有事件"
        // 的空档里被轮询，否则用户复制一段文字后要等到下一帧才会同步过去。
        let poll = if presenter.is_some() && args.interactive {
            Duration::from_millis(8)
        } else if args.ipc_cursor && client.cursor_animating() {
            Duration::from_millis(33)
        } else {
            CLIPBOARD_POLL
        };
        let maybe_event =
            match wait_session_work(client.next_event(), commands, deferred, poll).await {
                SessionWork::Network(Ok(event)) => Some(event),
                SessionWork::Network(Err(error)) => return SessionEnd::Lost(error.into()),
                SessionWork::Commands | SessionWork::Poll => None,
                SessionWork::Closed => return SessionEnd::Done,
            };
        // --rebind-test：到点强制迁移一次，与换网触发走完全同一条逻辑。
        if let Some(at) = rebind_test_deadline {
            if !rebind_test_done && std::time::Instant::now() >= at {
                rebind_test_done = true;
                match client.rebind_local() {
                    Ok(desc) => {
                        info!(
                            event = "quic_rebind",
                            transition = %desc,
                            "诊断：已强制把 QUIC 端点迁移到新套接字"
                        );
                        migrate_deadline =
                            Some((std::time::Instant::now() + MIGRATE_GRACE, tally.got));
                    }
                    Err(e) => warn!(error = %e, "诊断：强制迁移失败，会话继续用原套接字"),
                }
            }
        }

        // 迁移观察窗口：一收到新帧就算成功（不必等满窗口），到点还没有新帧才算失败。
        if let Some((deadline, frames_at)) = migrate_deadline {
            if tally.got > frames_at {
                migrate_deadline = None;
                info!(
                    event = "quic_migrated",
                    frames = tally.got - frames_at,
                    "迁移成功：新路径上已经收到画面"
                );
            } else if std::time::Instant::now() >= deadline {
                warn!(
                    event = "quic_migrate_failed",
                    frames_at, "迁移后没有恢复收帧，回退完整重连"
                );
                return SessionEnd::Lost(anyhow::anyhow!("QUIC 迁移后未恢复收帧"));
            }
        }
        // 换网检测：只在采样周期到点时采一次；变化就先试原地迁移，再退到重连。
        if last_path_check.elapsed() >= PATH_CHECK_INTERVAL {
            last_path_check = std::time::Instant::now();
            let current = hrafnspan_punch::local_path_addrs(&hrafnspan_punch::DEFAULT_PATH_PROBES);
            if let Some(change) = path_monitor.update(current) {
                let offline = change.went_offline();
                if args.reconnect {
                    // 先试"原地迁移"：QUIC 允许客户端换源地址而不重握手，成功的话
                    // 画面几乎不中断；失败再回退到完整重连（打洞路径通常要走后者）。
                    if client.can_migrate() {
                        match client.rebind_local() {
                            Ok(desc) => {
                                info!(
                                    event = "quic_migrate",
                                    transition = %desc,
                                    offline,
                                    path = %change.describe(),
                                    "换网：先尝试原地迁移 QUIC 端点"
                                );
                                migrate_deadline =
                                    Some((std::time::Instant::now() + MIGRATE_GRACE, tally.got));
                                continue;
                            }
                            Err(e) => warn!(error = %e, "换网：迁移套接字失败，改为重连"),
                        }
                    }
                    info!(
                        event = "path_change",
                        transition = %change.describe(),
                        offline,
                        "本机网络路径变化，结束本段会话并按新网络重新打洞"
                    );
                    return SessionEnd::Lost(anyhow::anyhow!(
                        "本机网络路径变化（{}），重建会话",
                        change.describe()
                    ));
                }
                // 用户显式关了重连（一次性截图/录制场景）：结束会话等于永久断开，
                // 所以只告警，把"要不要重来"留给用户。
                warn!(
                    event = "path_change",
                    transition = %change.describe(),
                    offline,
                    "本机网络路径变化，但 --reconnect off：本次会话可能随时中断"
                );
            }
        }
        if args.ipc_cursor {
            if let Some((x, y, visible, shape)) = client.cursor_snapshot() {
                let next = (x, y, visible, shape.map(|shape| shape.id));
                if sent_cursor != Some(next) {
                    let new_shape = shape
                        .filter(|shape| sent_cursor.and_then(|(_, _, _, id)| id) != Some(shape.id));
                    emit_file_event(
                        args.ipc_stdout,
                        &serde_json::json!({
                            "event": "cursor", "x": x, "y": y, "visible": visible, "shape": new_shape
                        }),
                    );
                    sent_cursor = Some(next);
                }
            } else if sent_cursor.take().is_some() {
                emit_file_event(
                    args.ipc_stdout,
                    &serde_json::json!({"event":"cursor","visible":false}),
                );
            }
        }
        if let Some(ev) = maybe_event {
            match ev {
                ClientEvent::CursorChanged => {}
                ClientEvent::Notice(n) => {
                    // 通告不是错误：画面可能暂停（锁屏/安全桌面），连接仍在，等它恢复
                    match n.level {
                        hrafnspan_proto::NoticeLevel::Info => info!(code = ?n.code, "{}", n.text),
                        hrafnspan_proto::NoticeLevel::Warn => warn!(code = ?n.code, "{}", n.text),
                        hrafnspan_proto::NoticeLevel::Error => {
                            warn!(code = ?n.code, "被控端错误通告：{}", n.text)
                        }
                    }
                }
                ClientEvent::SessionNotice(n) => {
                    // 锁屏不是错误：连接还在，只是采集读不到安全桌面。这里只记一条
                    // 可搜索的事件，具体的界面提示由外壳读状态行里的 remoteLocked 决定。
                    info!(
                        event = "session_notice",
                        locked = n.locked,
                        detail = %n.detail,
                        "被控端会话状态变化"
                    );
                }
                ClientEvent::OutputList(list) => {
                    // 外壳据此把「显示器」下拉换成真实编号 + 分辨率 + 主屏标记。
                    info!(
                        event = "output_list",
                        count = list.outputs.len(),
                        "收到被控端的显示器列表"
                    );
                    for o in &list.outputs {
                        debug!(output = %o.describe(), "可采集显示器");
                    }
                    outputs = list.outputs;
                }
                ClientEvent::Management { id, result } => {
                    emit_file_event(
                        args.ipc_stdout,
                        &serde_json::json!({"event":"management", "id": id, "result": result}),
                    );
                    if matches!(result, hrafnspan_proto::ManagementResult::PairingRevoked) {
                        return SessionEnd::Done;
                    }
                }
                ClientEvent::DisplayModes(m) => {
                    // 外壳的分辨率预设直接来自这张表：它必须是被控端枚举出的真实模式，
                    // 而不是控制端写死的一份"常见分辨率"。
                    info!(
                        event = "display_modes",
                        outputs = m.outputs.len(),
                        "收到被控端的显示器模式表"
                    );
                    for o in &m.outputs {
                        debug!(output = o.index, current = %o.current.describe(), count = o.modes.len(), "显示器模式");
                    }
                    display_modes = Some(m);
                }
                ClientEvent::DisplayModeResult(r) => {
                    // 被控端改完（或拒绝）都会回一条：失败时不能靠"等下一帧尺寸变了"来判断。
                    last_mode_result = Some(r.clone());
                    if r.ok {
                        info!(
                            event = "display_mode_result",
                            ok = true,
                            width = r.width,
                            height = r.height,
                            refresh = r.refresh,
                            message = %r.message,
                            "显示模式已切换"
                        );
                    } else {
                        warn!(
                            event = "display_mode_result",
                            ok = false,
                            width = r.width,
                            height = r.height,
                            message = %r.message,
                            "显示模式切换被拒绝"
                        );
                    }
                    if r.ok && client.supports_display_modes() {
                        // 模式变了，模式表里的 current 也变了：重新取一次，否则外壳会把
                        // 上一次的当前分辨率一直显示下去。
                        if let Err(e) = client.request_display_modes().await {
                            debug!(error = %e, "刷新显示器模式表失败");
                        }
                    }
                }
                ClientEvent::CrashReport(r) => {
                    // 控制端只负责把报告带到有人看的地方，不解析内容。
                    match save_crash_report(&crash_dir, &r) {
                        Ok(path) => info!(
                            event = "crash_report_saved",
                            file = %r.name,
                            bytes = r.data.len(),
                            to = %path.display(),
                            "收到被控端的崩溃报告"
                        ),
                        Err(e) => warn!(error = %e, file = %r.name, "保存崩溃报告失败"),
                    }
                }
                ClientEvent::Frame(f) => {
                    // 首帧不算"变化"：只是记录初始分辨率。
                    if last_dims.0 != 0 && last_dims != (f.width, f.height) {
                        info!(
                            event = "resolution_change",
                            width = f.width,
                            height = f.height,
                            "画面分辨率变化"
                        );
                    }
                    last_dims = (f.width, f.height);
                    // 这一帧最后交到哪里：窗口 BitBlt、共享内存，或根本没有呈现路径。
                    // 分开记是因为两条路的"解码完成 → 呈现"差一个数量级。
                    let mut presented: Option<(u64, u64)> = None;
                    // 共享内存拷贝单独计时：4K 一帧 BGRA 33 MB，这一次 memcpy 必须能从
                    // "呈现"里分出来，否则分不清该优化拷贝还是该优化上屏。
                    let sharemem_us = 0u64;
                    // 共享纹理（零拷贝第一段）：解码器在 GPU 内转好并导出 NT 句柄，这里只把元数据发出去；
                    // 外壳拿 pid+handle 去 DuplicateHandle + OpenSharedResource1 就能直接采样，不再读共享内存。
                    // 本进程的呈现仍走共享内存路径，两路并存便于逐字节比对。
                    if let Some(gpu) = f.gpu {
                        last_gpu = Some(gpu);
                        if args.ipc_stdout {
                            ipc::status(
                                &serde_json::json!({
                                    "gpu": {
                                        "pid": std::process::id(),
                                        "handle": gpu.handle,
                                        "width": gpu.width,
                                        "height": gpu.height,
                                        "format": gpu.format.as_str(),
                                        "seq": gpu.seq,
                                        // 同步协议：外壳按 sync 决定要不要加锁，按 key 加锁。
                                        // 降级（seq 门）时 key 为 null，外壳退回纯 seq 判据。
                                        "sync": gpu.sync.as_str(),
                                        "key": gpu.sync.acquire_key().unwrap_or(0),
                                    }
                                })
                                .to_string(),
                            );
                        }
                        // 前 6 帧 + 每 10 帧一条：既能看清 seq 递增与句柄复用（只有 2 块槽，句柄应在两个值之间来回），又不至于把 40 帧会话刷成噪音。
                        if tally.got < 6 || tally.got.is_multiple_of(10) {
                            info!(
                                event = "gpu_frame",
                                pid = std::process::id(),
                                handle = format!("0x{:x}", gpu.handle),
                                width = gpu.width,
                                height = gpu.height,
                                format = gpu.format.as_str(),
                                seq = gpu.seq,
                                "解码器已导出共享纹理帧（GPU 内 NV12→BGRA）"
                            );
                        }
                    } else if hrafnspan_codec::shared_texture_output_enabled() && tally.got == 0 {
                        // 开关打开但首帧没有句柄：解码器没走 DXGI 表面或共享纹理建失败，
                        // 两条链只有一条在跑，必须明确说出来，不能让人以为零拷贝生效了。
                        warn!(
                            event = "gpu_zerocopy",
                            "开关已打开但首帧未产出共享纹理，本次呈现仍走共享内存路径"
                        );
                    }
                    #[cfg(windows)]
                    if let Some(p) = presenter.as_mut() {
                        if !p.pump() {
                            info!("窗口已关闭，结束会话");
                            return SessionEnd::Done;
                        }
                        if let Err(e) = p.present(f.width, f.height, &f.bgra) {
                            return SessionEnd::Lost(anyhow::anyhow!(e));
                        }
                        // 窗口路径的交付点是 present 返回之后：GDI 双缓冲直接进屏幕，
                        // 不额外等垂直同步，所以这个数字就是真实的呈现延迟。
                        presented = client.on_frame_presented(PresentSink::Window);

                        // 交互模式：窗口攒下的键鼠事件按比例映射到远端桌面后合并回传。
                        // 放在呈现之后处理，保证用户看到的画面与操作位置一致。
                        last_present_pump = std::time::Instant::now();
                        if args.interactive {
                            let (cw, ch) = p.client_size();
                            let inputs = p.take_input();
                            if !inputs.is_empty() {
                                let mapped: Vec<InputEvent> = inputs
                                    .into_iter()
                                    .map(|wi| map_window_input(wi, cw, ch, f.width, f.height))
                                    .collect();
                                if let Err(e) = client.send_inputs(mapped).await {
                                    return SessionEnd::Lost(e.into());
                                }
                            }
                        }

                        // 无人值守验证：走同一条 send_input 路径，避免"测试路径和真实路径不同"
                        if args.test_input && p.frames() == 8 {
                            for ev in scripted_input(f.width, f.height) {
                                if let Err(e) = client.send_input(ev).await {
                                    return SessionEnd::Lost(e.into());
                                }
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            info!("已发送测试输入事件");
                        }
                        if args.present_frames > 0 && p.frames() >= args.present_frames {
                            if let Some(path) = &args.capture_window {
                                if let Err(e) = p.capture_client(path) {
                                    return SessionEnd::Lost(anyhow::anyhow!(e));
                                }
                                info!(path = %path.display(), "已保存窗口截图");
                            }
                            info!(frames = p.frames(), "已达到呈现帧数，退出");
                            return SessionEnd::Done;
                        }
                    }
                    // 无人值守验证：把「按着不放然后断线」做成确定性用例。只发按下不发抬起，随后照常按目标帧数退出，
                    // 断言的是被控端自己补发抬起（否则那台机器会一直按着 Ctrl 与左键）。
                    if args.input_hold && tally.got == 5 {
                        let held = [
                            InputEvent::MouseButtonDown {
                                button: 0,
                                x: (f.width / 2) as i32,
                                y: (f.height / 2) as i32,
                            },
                            InputEvent::KeyDown {
                                vk: 0x11,
                                scan: 0x1D,
                                extended: false,
                            },
                        ];
                        for ev in held {
                            if let Err(e) = client.send_input(ev).await {
                                return SessionEnd::Lost(e.into());
                            }
                        }
                        info!(
                            event = "input_hold_sent",
                            keys = 1,
                            buttons = 1,
                            "已按下不放（故意不发送抬起）"
                        );
                    }
                    if Some(tally.got as u32) == args.dump_frame {
                        if let Err(e) = write_bmp(&args.dump_path, f.width, f.height, &f.bgra) {
                            return SessionEnd::Lost(anyhow::anyhow!(e));
                        }
                        info!(path = %args.dump_path.display(), "已导出帧");
                        // 同一帧的共享纹理读回、存盘并与 CPU 路径逐字节比对：这是「GPU 与 CPU 转换结果一致」的直接证据，不能只靠句柄导出成功就宣称零拷贝链可用。
                        if let Some(gpu) = f.gpu {
                            if let Err(e) =
                                dump_shared_frame(&args.dump_path, f.width, f.height, &f.bgra, &gpu)
                            {
                                return SessionEnd::Lost(anyhow::anyhow!(e));
                            }
                        }
                    }
                    // 只收不显示（导帧、自动化）：交付点就是现在。单独记一档，
                    // 不要让它混进窗口/共享内存的统计里，否则两条真实路径的分位会被稀释。
                    if let Some((present_total_us, _)) = presented {
                        segments.on_presented(present_total_us, sharemem_us);
                    }
                    if let Some(display) = &display {
                        if let Some(token) = client.take_presentation() {
                            display.submit(f.width, f.height, f.bgra, token);
                        }
                    } else if presented.is_none() {
                        let _ = client.on_frame_presented(PresentSink::None);
                    }
                    tally.got += 1;
                    if args.frames > 0 && tally.got >= args.frames {
                        info!("已达到目标帧数，退出");
                        return SessionEnd::Done;
                    }
                }
                ClientEvent::AgentStats(s) => {
                    let stats_secs = stats_started.elapsed().as_secs_f64().max(0.1);
                    segments.on_agent_stats(s.capture_us_avg, s.encode_us_avg);
                    info!(
                        agent_sent = s.frames_sent,
                        agent_dropped = s.frames_dropped,
                        agent_mbps = (s.bytes_sent as f64 * 8.0 / 1e6 / stats_secs) as u32,
                        cap_us = s.capture_us_avg,
                        enc_us = s.encode_us_avg,
                        "被控端统计"
                    );
                }
                // 阶段变化不走事件流（见 ClientEvent 的注释），外壳由 state_hook 拿。
                ClientEvent::Ping(_) => {}
                ClientEvent::Kicked(k) => {
                    return SessionEnd::Kicked(k.retry_after_sec);
                }
                ClientEvent::Closed => {
                    info!("被控端关闭会话");
                    return SessionEnd::Lost(anyhow::anyhow!("被控端关闭了会话"));
                }
                ClientEvent::Clipboard(u) => {
                    // 远端复制的内容：写入本地剪贴板，并记为已知文本以避免回声。
                    // 先过收侧策略：写本地剪贴板是对端可控的副作用。
                    if !tally.policy.text {
                        tally.rejected.text += 1;
                        info!(
                            event = "clipboard_rejected",
                            kind = "text",
                            chars = u.text.chars().count(),
                            reason = "policy",
                            "按策略拒绝把远端剪贴板文本写进本机"
                        );
                    } else if let Some(clip) = clipboard.as_ref() {
                        match clip.lock() {
                            Ok(mut g) => {
                                let ClipboardShared { cb, state, .. } = &mut *g;
                                match state.apply_remote(cb.as_mut(), &u.text) {
                                    Ok(()) => info!(
                                        event = "clipboard",
                                        chars = u.text.chars().count(),
                                        "剪贴板已同步（来自被控端）"
                                    ),
                                    Err(e) => warn!(error = %e, "写入本地剪贴板失败"),
                                }
                            }
                            Err(_) => warn!("剪贴板状态锁失效，忽略本次更新"),
                        }
                    }
                }
                ClientEvent::ClipboardImage(img) => {
                    // 远端复制的图片：写进本地剪贴板；没开同步时至少记日志，便于排障。
                    let mut applied = false;
                    if !tally.policy.image {
                        tally.rejected.image += 1;
                        info!(
                            event = "clipboard_rejected",
                            kind = "image",
                            width = img.width,
                            height = img.height,
                            bytes = img.bgra.len(),
                            reason = "policy",
                            "按策略拒绝把远端剪贴板图片写进本机"
                        );
                    } else if let Some(clip) = clipboard.as_ref() {
                        match clip.lock() {
                            Ok(mut g) => {
                                let ClipboardShared { cb, state, .. } = &mut *g;
                                let image = hrafnspan_clipboard::ImageData {
                                    width: img.width,
                                    height: img.height,
                                    bgra: img.bgra.clone(),
                                };
                                match state.apply_remote_image(cb.as_mut(), &image) {
                                    Ok(()) => applied = true,
                                    Err(e) => warn!(error = %e, "写入本地剪贴板图片失败"),
                                }
                            }
                            Err(_) => warn!("剪贴板状态锁失效，忽略本次图片"),
                        }
                    }
                    // 指纹随日志落地：验证脚本用它证明"两端的字节一致"，
                    // 不再依赖第三次读系统剪贴板（那块板上随时可能被别的程序改写）。
                    let fingerprint = format!(
                        "{:016x}",
                        hrafnspan_clipboard::image_fingerprint(&hrafnspan_clipboard::ImageData {
                            width: img.width,
                            height: img.height,
                            bgra: img.bgra.clone(),
                        })
                    );
                    info!(
                        event = "clipboard_image",
                        width = img.width,
                        height = img.height,
                        bytes = img.bgra.len(),
                        fingerprint = %fingerprint,
                        applied,
                        "收到剪贴板图片（来自被控端）"
                    );
                }
                ClientEvent::FileWritten(w) => {
                    // 只记日志：真正要把路径写进剪贴板的是批次发送方（它知道这一批是什么）。
                    info!(
                        event = "file_written",
                        transfer_id = w.transfer_id,
                        path = %w.path,
                        "被控端已落盘（最终路径）"
                    );
                }
                ClientEvent::ClipboardFiles(c) => {
                    // 被控端剪贴板里有文件了。路径是**被控端机器上的**，本机打不开，
                    // 所以要么拉过来（--pull-clipboard-files on），要么只上报。
                    info!(
                        event = "clipboard_files_remote",
                        count = c.paths.len(),
                        "被控端剪贴板里有文件（来自被控端）"
                    );
                    // 同一台机器上自测时，我们自己写进剪贴板的落盘路径会被对端当成"它复制的文件"
                    // 报回来；这些路径本来就在本机 recv_dir 里，再拉一遍只会名字越滚越长。
                    let own_recv = args.recv_dir.as_ref().map(|dir| {
                        c.paths.iter().all(|p| {
                            let p = std::path::Path::new(p);
                            p.starts_with(dir)
                        })
                    });
                    if own_recv == Some(true) {
                        debug!("剪贴板里的路径都来自本机接收目录，忽略（避免自我拉取）");
                    } else if !tally.policy.files {
                        tally.rejected.files += 1;
                        info!(
                            event = "clipboard_rejected",
                            kind = "files",
                            count = c.paths.len(),
                            reason = "policy",
                            "按策略不拉取远端剪贴板里的文件"
                        );
                    } else if !args.pull_clipboard_ok {
                        debug!("--pull-clipboard-files off，只上报不拉取");
                    } else if args.recv_dir.is_none() {
                        warn!("远端剪贴板有文件，但没有 --recv-dir，无法拉取");
                    } else if !client.supports_pull() {
                        warn!("被控端未允许拉取文件（需要在被控端加 --allow-pull on）");
                    } else {
                        match client.request_pull(c.paths.clone()).await {
                            Ok(()) => {
                                pull_pending = pull_pending.saturating_add(c.paths.len());
                                if pull_pending == c.paths.len() {
                                    pull_from_clipboard = true;
                                }
                                info!(
                                    event = "pull_request",
                                    count = c.paths.len(),
                                    from_clipboard = true,
                                    "远端剪贴板有文件，正在拉取"
                                );
                            }
                            Err(e) => warn!(error = %e, "请求拉取失败"),
                        }
                    }
                }
                // 上传是后台推进的（client.begin_upload），结果回到主循环里来。
                // 走到这里对应用户在外壳里拖进来的文件，以及 --send-file 之后迟到的结果。
                ClientEvent::PullPlan(p) => {
                    // 目录拉取：对端先报数量，我们据此数收尾（单文件不走这条）。目录请求先按「一次传输」记账，
                    // 对端展开后再把这一笔换成真实文件数——直接加会把这次请求算两遍，收尾永远等不到 0。
                    pull_pending = pull_pending
                        .saturating_sub(1)
                        .saturating_add(p.files as usize);
                    info!(
                        event = "pull_plan",
                        path = %p.path,
                        files = p.files,
                        "被控端已展开目录，准备推送"
                    );
                }
                ClientEvent::FileResult(r) => {
                    // 编号 0 不是某次传输的答复，而是"整批拉取"的结论：
                    // ok=false 是拒绝理由（没开 --allow-pull、不是普通文件……）。
                    if r.transfer_id == 0 {
                        if r.ok {
                            info!(
                                event = "pull_batch_done",
                                files = r.written,
                                "被控端已完成整批推送"
                            );
                        } else {
                            warn!(
                                event = "pull_rejected",
                                error = %r.error,
                                "被控端拒绝了拉取请求"
                            );
                        }
                        continue;
                    }
                    if r.ok {
                        info!(
                            event = "file_send_ok",
                            transfer_id = r.transfer_id,
                            written = r.written,
                            "文件已送达被控端"
                        );
                    } else {
                        warn!(
                            event = "file_send_failed",
                            transfer_id = r.transfer_id,
                            written = r.written,
                            error = %r.error,
                            "被控端报告文件接收失败"
                        );
                    }
                    // 只处理当前这一份的答复；编号对不上说明是别的通道/历史传输。
                    let ours = active_upload
                        .as_ref()
                        .is_some_and(|u| u.transfer_id == r.transfer_id);
                    if ours {
                        let up = active_upload.take().expect("刚判断过存在");
                        // 取消时已经报过一条 file_done，不能在这里再报一条。
                        if !up.canceled {
                            if r.ok {
                                emit_file_event(
                                    args.ipc_stdout,
                                    &file_done_event(true, "", &up.path),
                                );
                            } else {
                                emit_file_event(
                                    args.ipc_stdout,
                                    &file_done_event(false, &r.error, &up.path),
                                );
                            }
                        }
                        info!(
                            event = "file_upload_done",
                            path = %up.path.display(),
                            name = %up.name,
                            total = up.total,
                            ok = r.ok,
                            written = r.written,
                            elapsed_ms = up.started.elapsed().as_millis() as u64,
                            canceled = up.canceled,
                            "文件发送结束"
                        );
                        // 队列里还有就接着发下一个：同一时刻只允许一个传输。
                        let _ = start_next_upload(
                            client,
                            &mut upload_queue,
                            &mut active_upload,
                            args.ipc_stdout,
                        )
                        .await;
                    } else if !upload_queue.is_empty() && active_upload.is_none() {
                        // 兜底：队列有货但当前没有活动项（例如上一条结果丢了）。
                        let _ = start_next_upload(
                            client,
                            &mut upload_queue,
                            &mut active_upload,
                            args.ipc_stdout,
                        )
                        .await;
                    }
                }
                ClientEvent::FileCancel(c) => {
                    info!(
                        event = "file_cancel_remote",
                        transfer_id = c.transfer_id,
                        reason = %c.reason,
                        "被控端取消了文件传输"
                    );
                    let ours = active_upload
                        .as_ref()
                        .is_some_and(|u| u.transfer_id == c.transfer_id);
                    if ours {
                        let up = active_upload.take().expect("刚判断过存在");
                        if !up.canceled {
                            emit_file_event(
                                args.ipc_stdout,
                                &file_done_event(false, &c.reason, &up.path),
                            );
                        }
                        let _ = start_next_upload(
                            client,
                            &mut upload_queue,
                            &mut active_upload,
                            args.ipc_stdout,
                        )
                        .await;
                    }
                }
                // 被控端主动推过来的文件（需要 --recv-dir）。
                // 落盘细节（路径、摘要校验）由 client 内部的 FileReceiver 处理，这里只做用户可见的日志。
                ClientEvent::FileReceived {
                    transfer_id,
                    path,
                    written,
                    ok,
                    error,
                } => {
                    if ok {
                        info!(
                            event = "file_received",
                            transfer_id,
                            path = %path,
                            written,
                            "已接收被控端推送的文件"
                        );
                        pulled_paths.push(std::path::PathBuf::from(&path));
                    } else {
                        warn!(
                            event = "file_received_failed",
                            path = %path,
                            written,
                            error = %error,
                            "接收被控端推送的文件失败"
                        );
                    }
                    // 这一批拉取收尾：数量对上了才动剪贴板，否则用户粘出来只有一部分文件。
                    // 多收到几份（对端分多次推）也不算错：夹到 0 就行。
                    pull_pending = pull_pending.saturating_sub(1);
                    if pull_pending == 0 && !pulled_paths.is_empty() {
                        let paths = std::mem::take(&mut pulled_paths);
                        info!(
                            event = "pull_done",
                            count = paths.len(),
                            from_clipboard = pull_from_clipboard,
                            "被控端已按请求推送完文件"
                        );
                        if pull_from_clipboard {
                            // 目录拉取会收到一堆子文件，剪贴板里该放的是这次拉取的**顶层目录**：
                            // 放散文件的话用户在资源管理器里粘贴出来就丢了目录结构。
                            let mut clip_paths: Vec<std::path::PathBuf> = Vec::new();
                            for p in &paths {
                                let entry = match args.recv_dir.as_ref().and_then(|dir| {
                                    p.strip_prefix(dir)
                                        .ok()
                                        .and_then(|rest| rest.components().next().map(|c| (dir, c)))
                                }) {
                                    Some((dir, first)) if p != &dir.join(first.as_os_str()) => {
                                        dir.join(first.as_os_str())
                                    }
                                    _ => p.clone(),
                                };
                                if !clip_paths.contains(&entry) {
                                    clip_paths.push(entry);
                                }
                            }
                            if let Some(clip) = clipboard.as_ref() {
                                match clip.lock() {
                                    Ok(mut g) => {
                                        let ClipboardShared { cb, state, .. } = &mut *g;
                                        match state.apply_remote_files(cb.as_mut(), &clip_paths) {
                                            Ok(()) => info!(
                                                event = "clipboard_files_local",
                                                count = clip_paths.len(),
                                                "拉取的文件已写入本机剪贴板"
                                            ),
                                            Err(e) => {
                                                warn!(error = %e, "写入本机剪贴板文件列表失败")
                                            }
                                        }
                                    }
                                    Err(_) => warn!("剪贴板状态锁失效，跳过写入文件列表"),
                                }
                            }
                        }
                        pull_from_clipboard = false;
                    }
                }
                ClientEvent::FileAccept(a) => {
                    // 断点续传的起点：上传已经由 client 内部接续，这里只记事实。
                    info!(
                        event = "file_accept",
                        transfer_id = a.transfer_id,
                        offset = a.offset,
                        "被控端已接受文件"
                    );
                }
                ClientEvent::AudioFormat(f) => {
                    // 参数不一致不是错误：解码器按固定 48 kHz 立体声建，
                    // 换了参数需要重新协商（当前只有一端实现，先记日志）。
                    let expected = (hrafnspan_audio::SAMPLE_RATE, hrafnspan_audio::CHANNELS);
                    if (f.sample_rate, f.channels) != expected {
                        warn!(
                            sample_rate = f.sample_rate,
                            channels = f.channels,
                            expected = ?expected,
                            "被控端音频参数与本地不一致，声音可能变调"
                        );
                    } else {
                        info!(
                            sample_rate = f.sample_rate,
                            channels = f.channels,
                            "音频流已开始"
                        );
                    }
                }
                ClientEvent::Audio(f) => {
                    if let Some(out) = audio.as_mut() {
                        out.on_packet(&f);
                    }
                }
            }
        }

        // 事件之间的空档：处理外壳送来的控制命令。
        #[cfg(windows)]
        if args.interactive
            && last_dims.0 > 0
            && last_dims.1 > 0
            && last_present_pump.elapsed() >= Duration::from_millis(8)
        {
            last_present_pump = std::time::Instant::now();
            if let Some(p) = presenter.as_mut() {
                if !p.pump() {
                    info!("窗口已关闭，结束会话");
                    return SessionEnd::Done;
                }
                let inputs = p.take_input();
                if !inputs.is_empty() {
                    let (cw, ch) = p.client_size();
                    let mapped: Vec<InputEvent> = inputs
                        .into_iter()
                        .map(|wi| map_window_input(wi, cw, ch, last_dims.0, last_dims.1))
                        .collect();
                    if let Err(e) = client.send_inputs(mapped).await {
                        return SessionEnd::Lost(e.into());
                    }
                }
            }
        }

        if let Some(rx) = commands.as_mut() {
            // A high-rate mouse must not starve video/audio and health checks.
            for _ in 0..64 {
                let Some(cmd) = next_live_command(rx, deferred) else {
                    break;
                };
                if !matches!(
                    &cmd,
                    control::Command::Input { .. } | control::Command::Text { .. }
                ) {
                    tracing::info!(event = "control_command", command = ?cmd, "收到控制命令");
                }
                match cmd {
                    control::Command::Input { event } => {
                        input_sent += 1;
                        if input_sent == 1 || input_sent.is_multiple_of(50) {
                            info!(
                                event = "input_sent",
                                count = input_sent,
                                kind = event.kind_name()
                            );
                        }
                        if let Err(error) = client.send_input(event.to_event()).await {
                            return SessionEnd::Lost(error.into());
                        }
                    }
                    // 实时会话里没有"播放进度/暂停/单步"这回事：这几条只对回放模式有意义。
                    control::Command::Seek { .. }
                    | control::Command::Pause { .. }
                    | control::Command::Step { .. } => {}
                    control::Command::SetBitrate { kbps } => {
                        let kbps = kbps.clamp(
                            hrafnspan_proto::MIN_BITRATE_KBPS,
                            hrafnspan_proto::MAX_BITRATE_KBPS,
                        );
                        quality.1 = kbps;
                        if args.adaptive_ok && client.supports_bitrate_control() {
                            let mut controller =
                                BitrateController::new(BitratePolicy::for_max(kbps));
                            controller.set_frame_budget_us(1_000_000 / u32::from(quality.0.max(1)));
                            bitrate = Some(controller);
                        }
                        if let Err(e) = client.set_bitrate_limit(kbps).await {
                            warn!(error = %e, "下发码率失败");
                        }
                    }
                    control::Command::SetFps { fps } => {
                        if client.supports_fps_control() {
                            quality.0 =
                                fps.clamp(hrafnspan_proto::MIN_FPS, hrafnspan_proto::MAX_FPS);
                            if let Some(controller) = bitrate.as_mut() {
                                controller.set_frame_budget_us(1_000_000 / u32::from(quality.0));
                            }
                            if let Err(e) = client.send_fps(fps).await {
                                warn!(error = %e, "下发帧率失败");
                            }
                        } else {
                            warn!(fps, "被控端未声明帧率调整能力，命令已忽略");
                        }
                    }
                    control::Command::Keyframe => {
                        if let Err(e) = client.request_keyframe().await {
                            warn!(error = %e, "请求关键帧失败");
                        }
                    }
                    control::Command::SetOutput { index } => {
                        if client.supports_output_select() {
                            match client.send_output(index).await {
                                Ok(()) => {
                                    // 换了屏，模式表里的「当前模式」就属于另一块屏了，必须重取。
                                    if client.supports_display_modes() {
                                        if let Err(e) = client.request_display_modes().await {
                                            debug!(error = %e, "切换显示器后刷新模式表失败");
                                        }
                                    }
                                }
                                Err(e) => warn!(error = %e, "切换显示器失败"),
                            }
                        } else {
                            warn!(index, "被控端未声明显示器切换能力，命令已忽略");
                        }
                    }
                    control::Command::Manage { request } => {
                        let id = request.id;
                        if let Err(error) = client.manage(request).await {
                            emit_file_event(
                                args.ipc_stdout,
                                &serde_json::json!({"event":"management", "id":id,
                                "result": hrafnspan_proto::ManagementResult::Error(error.to_string())}),
                            );
                        }
                    }
                    control::Command::DisplayModes => {
                        if client.supports_display_modes() {
                            if let Err(e) = client.request_display_modes().await {
                                warn!(error = %e, "请求显示器模式表失败");
                            }
                        } else {
                            warn!("被控端未声明显示器模式表能力，命令已忽略");
                        }
                    }
                    control::Command::SetDisplayMode {
                        output,
                        width,
                        height,
                        refresh_hz,
                        follow_controller,
                    } => {
                        if client.supports_display_modes() {
                            let result = if follow_controller {
                                client
                                    .follow_controller(output, width, height, refresh_hz)
                                    .await
                            } else {
                                client
                                    .send_output_mode(output, width, height, refresh_hz)
                                    .await
                            };
                            match result {
                                Ok(()) => info!(
                                    event = "set_display_mode",
                                    output, width, height, refresh_hz, "已下发显示模式切换"
                                ),
                                Err(e) => warn!(error = %e, "下发显示模式失败"),
                            }
                        } else {
                            warn!("被控端未声明显示器模式表能力，命令已忽略");
                        }
                    }
                    control::Command::SendFile { path } => {
                        // 不在主循环里等传输完成：begin_upload 只发 FileStart 并等到对端
                        // 的 FileAccept，之后的块由 next_event 每轮推进一批，画面照常更新。
                        enqueue_upload_request(
                            &path,
                            false,
                            client,
                            &mut upload_queue,
                            &mut active_upload,
                            args.ipc_stdout,
                        )
                        .await;
                    }
                    control::Command::SendTree { path } => {
                        enqueue_upload_request(
                            &path,
                            true,
                            client,
                            &mut upload_queue,
                            &mut active_upload,
                            args.ipc_stdout,
                        )
                        .await;
                    }
                    control::Command::CancelTransfer => {
                        if !cancel_active_upload(
                            &mut active_upload,
                            &mut upload_queue,
                            args.ipc_stdout,
                        ) {
                            debug!("取消传输：当前没有正在发送的文件");
                        }
                    }
                    control::Command::Text { text } => {
                        if !client.supports_text_input() {
                            warn!("被控端未声明文本注入能力，忽略本次输入");
                        } else if let Err(e) = client.send_text(text.clone()).await {
                            warn!(error = %e, "文本注入发送失败");
                        } else {
                            text_sent += 1;
                            info!(
                                event = "text_sent",
                                count = text_sent,
                                chars = text.chars().count(),
                                "文本已发送给被控端"
                            );
                        }
                    }
                    control::Command::Volume { level } => {
                        let level = level.min(MAX_VOLUME);
                        volume_ctl.store(u16::from(level), Ordering::Relaxed);
                        info!(event = "volume", level, "本地音量已调整");
                    }
                    control::Command::RecordStart { path } => {
                        if client.recording() {
                            warn!("已经在录制中，忽略本次开始录制命令");
                        } else {
                            // 起录点大概率落在 GOP 中间：先要一个 IDR，省得等下一个自然关键帧（默认 GOP 可能好几秒）。
                            // 录制器本身也会丢掉 IDR 之前的帧，这一句只是缩短「点了录制」到「文件里真的有画面」的空档。
                            if let Err(e) = client.request_keyframe().await {
                                warn!(error = %e, "请求关键帧失败，录制会等到下一个自然 IDR");
                            }
                            let target = path
                                .map(std::path::PathBuf::from)
                                .unwrap_or_else(default_record_path);
                            start_recording(client, recording.opts, &target);
                        }
                    }
                    control::Command::RecordStop => {
                        if client.recording() {
                            finalize_recording(client, recording.opts);
                            info!(event = "record_stopped", "已停止录制");
                        } else {
                            warn!("没有正在进行的录制，忽略停止录制命令");
                        }
                    }
                    control::Command::Disconnect => return SessionEnd::Suspended,
                    control::Command::Reconnect { codec } => {
                        match codec.as_deref().map(parse_codec).transpose() {
                            Ok(codec) => return SessionEnd::Restart(codec),
                            Err(error) => warn!(%error, "忽略无效的重连编码"),
                        }
                    }
                    control::Command::Stop => {
                        info!("收到断开命令，结束会话");
                        return SessionEnd::Done;
                    }
                }
            }
        }

        if last_idle_poll.elapsed() >= CLIPBOARD_POLL {
            last_idle_poll = std::time::Instant::now();
            // 文件上传进度：主循环 200 ms 一轮，正好满足 200–500 ms 一条的要求。
            pump_upload_events(client, &mut active_upload, args.ipc_stdout);

            // 事件之间的空档：本地剪贴板有变化就发过去。
            if let Some(clip) = clipboard.as_ref() {
                let text = match clip.lock() {
                    Ok(mut g) => {
                        let ClipboardShared { cb, state, .. } = &mut *g;
                        state.poll(cb.as_ref())
                    }
                    Err(_) => None,
                };
                if let Some(text) = text {
                    if let Err(e) = client.send_clipboard(text).await {
                        // 剪贴板是旁路功能：发不出去（比如超长文本）只该记一笔，
                        // 不能因为一行粘贴就把整条画面链路拆掉。
                        warn!(
                            event = "clipboard_send_skipped",
                            error = %e,
                            "剪贴板文本发送失败，跳过本次（不影响画面）"
                        );
                    }
                } else if client.supports_clipboard_image() {
                    // 文本没变化时才看图片：一次剪贴板只装一种内容，反过来会让刚复制的
                    // 文字被上一张图顶掉。
                    let image = match clip.lock() {
                        Ok(mut g) => {
                            let ClipboardShared {
                                cb, state, images, ..
                            } = &mut *g;
                            // 对端不支持图片时连读都不读：轮询要扫整幅像素，白扫一遍没意义。
                            if *images {
                                state.poll_image(cb.as_ref())
                            } else {
                                None
                            }
                        }
                        Err(_) => None,
                    };
                    // 这里刻意不把「本机复制的文件」发给被控端：路径只在发送方机器上有效，写进对端剪贴板也粘不出任何东西。
                    // 真正有用的是先把文件传过去（--send-file），再把**对端路径**写进对端剪贴板。
                    if let Some(image) = image {
                        let fingerprint =
                            format!("{:016x}", hrafnspan_clipboard::image_fingerprint(&image));
                        // 剪贴板里放一张 4K 截图很常见：3840x2160 的 BGRA 是 31.6 MiB，超过协议上限 12 MiB。
                        // 这时先按 2x2 盒式降采样缩到放得下再发，并把真实尺寸告诉对端。
                        let (send_w, send_h, send_px) = if image.bgra.len()
                            > hrafnspan_proto::MAX_CLIPBOARD_IMAGE_BYTES
                            || image.width > hrafnspan_proto::MAX_CLIPBOARD_IMAGE_DIM
                            || image.height > hrafnspan_proto::MAX_CLIPBOARD_IMAGE_DIM
                        {
                            let fitted = hrafnspan_clipboard::fit_image(
                                image.width,
                                image.height,
                                image.bgra,
                                hrafnspan_proto::MAX_CLIPBOARD_IMAGE_BYTES,
                                hrafnspan_proto::MAX_CLIPBOARD_IMAGE_DIM,
                            );
                            info!(
                                event = "clipboard_image_scaled",
                                from_width = image.width,
                                from_height = image.height,
                                width = fitted.0,
                                height = fitted.1,
                                "剪贴板图片超出协议上限，已降采样后再发"
                            );
                            fitted
                        } else {
                            (image.width, image.height, image.bgra)
                        };
                        let sent = client.send_clipboard_image(send_w, send_h, send_px).await;
                        match sent {
                            // 本机剪贴板里放整屏截图时会超过协议上限被拒收，直接 return Lost 会让画面刚建立就断、控制端只看到「反复重连」；图片同步失败必须降级为告警。
                            Err(e) => warn!(
                                event = "clipboard_image_skipped",
                                width = image.width,
                                height = image.height,
                                error = %e,
                                "剪贴板图片超出限制，跳过本次（不影响画面）"
                            ),
                            Ok(()) => info!(
                                event = "clipboard_image_sent",
                                width = send_w,
                                height = send_h,
                                fingerprint = %fingerprint,
                                "已发送剪贴板图片"
                            ),
                        }
                    }
                }
            }

            // 上行语音：每轮把攒下的包发出去。只 try_recv、不等包——
            // 语音晚一轮最多晚 200 ms，而画面和心跳一秒都不能停。
            if let Some(v) = voice.as_mut() {
                while let Some(f) = v.try_recv() {
                    match client.send_voice_frame(f).await {
                        Ok(()) => v.packets += 1,
                        Err(e) => {
                            v.dropped += 1;
                            if v.dropped <= 3 {
                                debug!(error = %e, "语音包发送失败");
                            }
                        }
                    }
                }
            }
        }

        // 平时 1 秒一次就够（统计是给人看的）；发文件时收紧到 200 ms，
        // 否则进度条一秒跳一格，看起来像卡住了。
        let report_interval = if client.upload_active() {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(1)
        };
        if last_report.elapsed() >= report_interval {
            let s = client.stats();
            last_rx_backlog_us = s.rx_backlog_us;
            let (lat_present, lat_e2e, lat_sink) = active_latency(&s.latency);
            // 六段拆解：被控端两段（采集/编码，只有均值）+ 本端四段。
            // capture/encode 发生在帧头 capture_ts 之前，不计入端到端。
            let shm = segments.sharemem.spread();
            let pres_net = segments.present.spread();
            let agent_seg = segments.agent;
            info!(
                fps = s.window_fps as u32,
                mbps = s.window_mbps as u32,
                frames = s.frames,
                gaps = s.gaps,
                decode_errors = s.decode_errors,
                jitter_us = s.jitter_us,
                decode_us = s.decode_us,
                // 被控端每秒上报的单帧采集/编码均值：4K 下这两段和本端解码是同一量级，
                // 只看端到端会把"编码跟不上"误判成"解码慢"。
                cap_us = agent_seg.capture_avg_us(),
                enc_us = agent_seg.encode_avg_us(),
                enc_max_us = agent_seg.encode_max_us,
                // 共享内存拷贝单列：它本来是 present 的一部分，4K 下能占到几毫秒。
                shm_p50_us = shm.p50_us,
                shm_p95_us = shm.p95_us,
                pres_net_p50_us = pres_net.p50_us,
                pres_net_p95_us = pres_net.p95_us,
                decoder = client.decoder_name(),
                rtt_us = s.rtt_us,
                // 往返的原始耗时与其中本机自己占用的部分：两者差得多，
                // 说明"晚读到 Pong"是因为我们在解码，而不是链路慢。
                rtt_raw_us = s.rtt_raw_us,
                rtt_local_us = s.rtt_local_us,
                rtt_tx_wait_us = s.rtt_tx_wait_us,
                // 端到端分段（微秒）：capture_ts → 到达 → 解码完成 → 呈现完成。
                // 只有两端同一台机器（回环）时这些数字才共用时钟，跨机只能当参考。
                clock_source = if s.latency.same_host {
                    "same-host"
                } else {
                    "cross-host(仅参考)"
                },
                e2e_sink = lat_sink,
                net_p50_us = s.latency.net.p50_us,
                net_p95_us = s.latency.net.p95_us,
                net_max_us = s.latency.net.max_us,
                dec_p50_us = s.latency.decode.p50_us,
                dec_p95_us = s.latency.decode.p95_us,
                pres_p50_us = lat_present.p50_us,
                pres_p95_us = lat_present.p95_us,
                e2e_p50_us = lat_e2e.p50_us,
                e2e_p95_us = lat_e2e.p95_us,
                e2e_max_us = lat_e2e.max_us,
                rx_backlog_us = s.rx_backlog_us,
                reorder_dropped = s.reorder_dropped,
                fec_recovered = s.fec_recovered,
                audio_packets = audio.as_ref().map(|a| a.packets()).unwrap_or(0),
                audio_lost = audio.as_ref().map(|a| a.lost()).unwrap_or(0),
                audio_concealed = audio.as_ref().map(|a| a.concealed()).unwrap_or(0),
                audio_underruns = audio.as_ref().map(|a| a.underruns()).unwrap_or(0),
                audio_rms = audio
                    .as_ref()
                    .map(|a| (a.avg_rms() * 10.0).round() / 10.0)
                    .unwrap_or(0.0),
                "接收统计"
            );
            if args.ipc_stdout {
                // 用 serde_json 而不是 format!：文件名里可能有引号、反斜杠、中文，
                // 手拼 JSON 会在这些字符上直接生成外壳解析不了的坏行。
                let mut status = serde_json::json!({
                    "state": "connected",
                    // 路线每行都带：直连/中继切换或掉线重连后外壳不会显示过期值。
                    "route": route,
                    "width": last_dims.0,
                    "peerHost": client.peer_ip().map(|ip| ip.to_string()).unwrap_or_default(),
                    "height": last_dims.1,
                    "receivedFrames": s.frames,
                    "decodedFrames": s.decoded,
                    "fps": s.window_fps as u32,
                    "encoderSettings": s.stream_settings.map(|report| serde_json::json!({
                        "requestedKbps": report.requested_kbps,
                        "appliedKbps": report.applied_kbps,
                        "requestedFps": report.requested_fps,
                        "appliedFps": report.applied_fps,
                    })),
                    "mbps": s.window_mbps as u32,
                    "gaps": s.gaps,
                    // 关键帧重排丢掉的已排队帧：它与 gaps 一起解释"收到多少、画出多少"。
                    "reorderDropped": s.reorder_dropped,
                    "decodeErrors": s.decode_errors,
                    // RTT 与 FEC 救回数给外壳显示用：用户看到的"延迟"必须是链路往返，
                    // 而不是编码耗时——两者差一个数量级，混起来会让用户误判网络状况。
                    "rttUs": s.rtt_us,
                    // 抖动给外壳显示：它是"这一秒里帧间隔偏差"的直接读数，比 FPS 更能说明卡顿。
                    "jitterUs": s.jitter_us,
                    // 每帧解码平均耗时：判断"到底是不是硬解在干活"的唯一可靠读数
                    // （4K 软解一帧十几毫秒，硬解 1–4 ms）。
                    "decodeUs": s.decode_us,
                    // 往返的原始耗时与本地占用：外壳不必猜"网络慢还是本机慢"。
                    "rttRawUs": s.rtt_raw_us,
                    "rttLocalUs": s.rtt_local_us,
                    // 端到端分段：外壳可以直接把这三段画成一条进度条。
                    // sameHost=false 时 net 段只是按时钟对齐后的参考值。
                    "latency": {
                        "sameHost": s.latency.same_host,
                        "clockOffsetUs": s.latency.clock_offset_us,
                        "sink": lat_sink,
                        "backlogUs": s.rx_backlog_us,
                        "net": spread_json(&s.latency.net),
                        "decode": spread_json(&s.latency.decode),
                        "present": spread_json(&lat_present),
                        // 共享内存拷贝（present 的子段）与扣掉它之后的呈现净耗时：
                        // 外壳据此显示"到底是拷贝慢还是上屏慢"。
                        "sharemem": spread_json(&shm),
                        "presentNet": spread_json(&pres_net),
                        "captureUs": agent_seg.capture_avg_us(),
                        "encodeUs": agent_seg.encode_avg_us(),
                        "e2e": spread_json(&lat_e2e),
                    },
                    "decoder": client.decoder_name(),
                    "fecRecovered": s.fec_recovered,
                    // 外壳要显示"正在录制"，这个状态必须来自真正的记录器，
                    // 而不是外壳自己记的按钮状态（录制可能因磁盘错误中途断掉）。
                    "recording": client.recording(),
                    // 锁屏时画面会冻结：外壳据此盖一层"远端已锁屏"的提示，
                    // 让用户知道该去那台机器解锁，而不是以为网络卡了。
                    "remoteLocked": client.remote_locked(),
                    "captureWaiting": client.last_notice().is_some_and(|n| n.code == hrafnspan_proto::NoticeCode::CaptureUnavailable),
                    // 被控端最近一条解释性通告（例如"画面已经 N 秒没有更新：显示器可能已关闭"）。
                    // 锁屏有专门的布尔字段，这条是给人看的文字；收到恢复通告后自动清空。
                    "notice": client
                        .last_notice()
                        .map(|n| serde_json::json!({
                            "level": match n.level {
                                hrafnspan_proto::NoticeLevel::Error => "error",
                                hrafnspan_proto::NoticeLevel::Warn => "warn",
                                hrafnspan_proto::NoticeLevel::Info => "info",
                            },
                            "text": n.text,
                        }))
                        .unwrap_or(serde_json::Value::Null),
                    // 显示器列表：空数组表示对端没推（老实现/合成源），外壳就退回默认 4 项。
                    "outputs": outputs
                        .iter()
                        .map(|o| serde_json::json!({
                            "index": o.index,
                            "label": o.describe(),
                        }))
                        .collect::<Vec<_>>(),
                    // 模式表：外壳的「当前模式」与分辨率预设都来自这里。
                    // null 表示对端没声明能力，界面就退回只显示分辨率文字。
                    "displayModes": display_modes.as_ref().map(display_modes_json),
                    // 最近一次切换结果：外壳要能显示「被拒绝：只能修改正在采集的显示器」。
                    // 共享纹理（零拷贝第一段）：null 表示这一秒没走 GPU 输出；外壳只在句柄/尺寸变化时重开纹理，逐帧只比较 seq。
                    "gpu": last_gpu
                        .map(|g| serde_json::json!({
                            "pid": std::process::id(),
                            "handle": g.handle,
                            "width": g.width,
                            "height": g.height,
                            "format": g.format.as_str(),
                            "seq": g.seq,
                            "sync": g.sync.as_str(),
                            "key": g.sync.acquire_key().unwrap_or(0),
                        }))
                        .unwrap_or(serde_json::Value::Null),
                    "displayModeResult": last_mode_result
                        .as_ref()
                        .map(|r| serde_json::json!({
                            "ok": r.ok,
                            "width": r.width,
                            "height": r.height,
                            "refresh": r.refresh,
                            "message": r.message,
                        }))
                        .unwrap_or(serde_json::Value::Null),
                });
                if let Some(up) = client.upload_progress() {
                    status["upload"] = serde_json::json!({
                        "name": up.name,
                        "sent": up.sent,
                        "total": up.total,
                        "percent": up.percent(),
                    });
                }
                ipc::status(&status.to_string());
            }
            last_report = std::time::Instant::now();
        }

        // 码率与 FEC 都用 1 秒窗口决策：窗口太短会被单帧抖动带偏，太长又跟不上网络变化。
        // 两者共用同一份统计，各算各的动作。
        if last_adapt.elapsed() >= Duration::from_secs(1) {
            last_adapt = std::time::Instant::now();
            let s = client.stats();
            let window_frames = tally.got.saturating_sub(frames_at_adapt);
            frames_at_adapt = tally.got;

            if let Some(ctl) = bitrate.as_mut() {
                // 编码耗时只存在于被控端：没有它就无法区分「链路慢」和「编码器追不上」，
                // 后者的正确动作是降码率而不是等丢包。
                let encode_us = client.encoder_stats().map(|(_, us)| us).unwrap_or(0);
                // 接收积压是真拥塞信号：帧在链路/缓冲里排队，而它不会被本端解码速度污染。
                ctl.observe_backlog(last_rx_backlog_us);
                if let Some(kbps) =
                    ctl.update(s.gaps, s.decode_errors, window_frames, s.rtt_us, encode_us)
                {
                    info!(
                        event = "bitrate_adapt",
                        from_kbps = ctl.previous_kbps(),
                        kbps,
                        rtt_us = s.rtt_us,
                        encode_us,
                        gaps = s.gaps,
                        decode_errors = s.decode_errors,
                        "调整目标码率"
                    );
                    if let Err(e) = client.send_bitrate(kbps).await {
                        warn!(error = %e, "下发新码率失败");
                    }
                }
            }

            // 录制分段：按录制器自己的字节计数判断，不按文件长度（写入带缓冲，长度滞后）。
            // 检查周期 1 秒，所以单片最多超出上限约 1 秒的码流——目的是「文件别太大」，不是精确切在某个字节上。
            if recording.opts.segment_bytes > 0 {
                let reached = client
                    .recording_bytes()
                    .is_some_and(|bytes| bytes >= recording.opts.segment_bytes);
                if let (true, Some(base)) = (reached, recording.base.as_ref()) {
                    info!(
                        event = "record_segment",
                        index = segment_index,
                        "单片达到上限，换下一个文件"
                    );
                    finalize_recording(client, recording.opts);
                    segment_index = segment_index.saturating_add(1);
                    let next = segment_path(base, segment_index);
                    start_recording(client, recording.opts, &next);
                    let (removed, freed) = prune_recordings(base, recording.opts.max_total_bytes);
                    if removed > 0 {
                        info!(
                            event = "record_quota",
                            removed,
                            freed_bytes = freed,
                            "录制总量超配额，已删除最旧的片"
                        );
                    }
                }
            }

            if let Some(ctl) = fec_ctl.as_mut() {
                if let Some(group) = ctl.update(
                    s.gaps,
                    s.decode_errors,
                    window_frames,
                    s.fec_recovered,
                    s.avg_frame_bytes,
                ) {
                    info!(
                        event = "fec_adapt",
                        from_group = ctl.previous_group(),
                        group,
                        gaps = s.gaps,
                        decode_errors = s.decode_errors,
                        recovered = s.fec_recovered,
                        avg_frame_bytes = s.avg_frame_bytes,
                        "调整 FEC 强度（0 = 关闭）"
                    );
                    if let Err(e) = client.send_fec(group).await {
                        warn!(error = %e, "下发 FEC 强度失败");
                    }
                }
            }
        }
    }
}

/// 哪些连接期错误重试也没用：版本/协议不兼容、鉴权失败、编解码器不可用。
/// 把收到的崩溃报告落到本地目录。
///
/// 文件名只取最后一段（协议已经拒绝路径分隔符，这里再防一层），
/// 同名时追加序号而不是覆盖：两次崩溃可能是不同进程、不同问题。
fn save_crash_report(
    dir: &std::path::Path,
    report: &hrafnspan_proto::CrashReport,
) -> Result<std::path::PathBuf> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("创建崩溃报告目录失败: {}", dir.display()))?;
    let name = std::path::Path::new(&report.name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("crash-report.log");
    let mut path = dir.join(name);
    if path.exists() {
        let stem = std::path::Path::new(name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("crash-report");
        for i in 1..1000 {
            let candidate = dir.join(format!("{stem}-{i}.log"));
            if !candidate.exists() {
                path = candidate;
                break;
            }
        }
    }
    std::fs::write(&path, &report.data)
        .with_context(|| format!("写崩溃报告失败: {}", path.display()))?;
    Ok(path)
}

fn fatal_connect_error(e: &hrafnspan_client::ClientError) -> bool {
    // TLS 错误一律不重连：指纹不符不会因为多试几次就变对，
    // 反复重连只会把"证书变了"这条关键信息淹没在日志里。
    e.is_auth_error()
        || matches!(
            e,
            hrafnspan_client::ClientError::Tls(_)
                | hrafnspan_client::ClientError::Quic(_)
                | hrafnspan_client::ClientError::Proto(_)
                | hrafnspan_client::ClientError::Protocol(_)
                | hrafnspan_client::ClientError::Codec(_)
        )
}

/// 一次连接尝试的失败原因。
///
/// 账号模式的 Fatal/Retry 是「会合阶段」的结论（重试还是同一个结果 vs 过一会儿可能就好），硬塞进 ClientError 的某个不相关变体会让日志与退出行为都变得莫名其妙。
enum ConnectError {
    Client(ClientError),
    /// 重试没有意义（凭据错、设备离线、对端身份不符）。
    Fatal(String),
    /// 过一会儿再试（等应答超时、候选地址都连不上）。
    Retry(String),
}

impl ConnectError {
    fn is_fatal(&self) -> bool {
        match self {
            Self::Client(err) => fatal_connect_error(err),
            Self::Fatal(_) => true,
            Self::Retry(_) => false,
        }
    }
}

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Client(err) => write!(f, "{err}"),
            Self::Fatal(message) | Self::Retry(message) => write!(f, "{message}"),
        }
    }
}

impl From<ClientError> for ConnectError {
    fn from(err: ClientError) -> Self {
        Self::Client(err)
    }
}

/// 扫描局域网并打印结果。
///
/// 把解码后的一帧裁到索引声明的尺寸。
///
/// H.264 的输出按宏块（16 像素）对齐：360 会解成 368；不裁的话画面底部多出一条编码填充，鼠标坐标按比例映射还会整体偏一点。
fn crop_decoded_to(
    frame: hrafnspan_codec::DecodedFrame,
    want_w: u32,
    want_h: u32,
) -> hrafnspan_codec::DecodedFrame {
    let w = want_w.min(frame.width);
    let h = want_h.min(frame.height);
    if w == frame.width && h == frame.height {
        return frame;
    }
    let mut out = vec![0u8; (w * h * 4) as usize];
    let src_stride = (frame.width * 4) as usize;
    let dst_stride = (w * 4) as usize;
    for y in 0..h as usize {
        let src = y * src_stride;
        let dst = y * dst_stride;
        out[dst..dst + dst_stride].copy_from_slice(&frame.bgra[src..src + dst_stride]);
    }
    // 裁剪后几何与共享纹理不再对应，GPU 表述丢弃（外壳不能拿错尺寸的纹理贴图）。
    hrafnspan_codec::DecodedFrame::cpu(w, h, out)
}

/// 回放音频的一项：录像里的 Opus 压缩包，或 MP4 里已解好的 PCM 块。
enum PlayItem {
    Opus(Vec<u8>),
    Pcm(hrafnspan_audio::PcmChunk),
}

/// 回放的音轨：录像的 Opus 包，或 MP4 解出来的 PCM 块。
///
/// 两种来源共享「按时间戳取下一项」的接口，回放主循环就不必分叉：拖动、暂停、跳转这些逻辑只和时间戳有关，和压缩格式无关。
enum AudioTrack {
    Opus(hrafnspan_record::AudioRecording),
    Pcm(hrafnspan_record::MovieAudio),
}

impl AudioTrack {
    /// 第一个时间戳 >= ts_us 的位置（拖动/跳转后从这里接着放）。
    fn at_or_after(&self, ts_us: u64) -> usize {
        match self {
            Self::Opus(a) => a
                .index
                .segments
                .iter()
                .position(|e| e.dts_ms.saturating_mul(1000) >= ts_us)
                .unwrap_or_else(|| a.packets()),
            Self::Pcm(a) => a
                .chunks
                .iter()
                .position(|(ts, _)| *ts >= ts_us)
                .unwrap_or(a.chunks.len()),
        }
    }

    /// 第 i 项的绝对时间戳与要投递的内容。
    fn next(&self, i: usize) -> Option<(u64, PlayItem)> {
        match self {
            Self::Opus(a) => a.packet(i).map(|(e, bytes)| {
                (
                    e.dts_ms.saturating_mul(1000),
                    PlayItem::Opus(bytes.to_vec()),
                )
            }),
            Self::Pcm(a) => a.chunks.get(i).map(|(ts, samples)| {
                (
                    *ts,
                    PlayItem::Pcm(hrafnspan_audio::PcmChunk {
                        sample_rate: a.sample_rate,
                        channels: a.channels,
                        samples: samples.clone(),
                    }),
                )
            }),
        }
    }
}

/// 回放时的音频投递：主循环负责判断「该轮到哪个包了」，线程负责「等到点再写声卡」。
///
/// 单独一条线程是必须的：声卡写入是阻塞的（缓冲区满就等），放在播放主循环里会把视频节拍一起拖慢。
struct PlayAudio {
    tx: Option<std::sync::mpsc::Sender<(u64, PlayItem)>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl PlayAudio {
    fn start(dump: Option<std::path::PathBuf>) -> PlayAudio {
        let (tx, rx) = std::sync::mpsc::channel::<(u64, PlayItem)>();
        let thread = std::thread::Builder::new()
            .name("play-audio".into())
            .spawn(move || playback_audio_loop(rx, dump))
            .ok();
        PlayAudio {
            tx: Some(tx),
            thread,
        }
    }

    /// `due_us` 是相对"线程第一条包"的微秒偏移。
    fn push(&self, due_us: u64, item: PlayItem) {
        if let Some(tx) = &self.tx {
            let _ = tx.send((due_us, item));
        }
    }

    fn stop(&mut self) {
        // 关掉发送端，线程的 recv 会返回 Err 自然退出；join 保证日志落在播放结束之前。
        self.tx.take();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// 音频线程主体：按时到点、解码、写声卡（或 WAV）。
fn playback_audio_loop(
    rx: std::sync::mpsc::Receiver<(u64, PlayItem)>,
    dump: Option<std::path::PathBuf>,
) {
    // Opus 解码器按需创建：只播 MP4（音频已是 PCM）时根本用不到它。
    let mut dec: Option<hrafnspan_audio::OpusAudioDecoder> = None;
    let mut sink: Option<Box<dyn hrafnspan_audio::AudioSink>> = match &dump {
        Some(path) => match hrafnspan_audio::WavSink::create(path) {
            Ok(s) => {
                info!(path = %path.display(), "回放声音写入 WAV（不经过声卡）");
                Some(Box::new(s))
            }
            Err(e) => {
                warn!(error = %e, "无法创建 WAV，本次回放没有声音");
                None
            }
        },
        None => {
            #[cfg(windows)]
            {
                match hrafnspan_audio::wasapi::RenderSink::new() {
                    Ok(s) => Some(Box::new(s)),
                    Err(e) => {
                        warn!(error = %e, "没有可用的播放设备，本次回放没有声音");
                        None
                    }
                }
            }
            #[cfg(not(windows))]
            {
                None
            }
        }
    };
    let start = std::time::Instant::now();
    let mut packets: u64 = 0;
    let mut errors: u64 = 0;
    while let Ok((due_us, item)) = rx.recv() {
        let target = start + std::time::Duration::from_micros(due_us);
        let now = std::time::Instant::now();
        if target > now {
            std::thread::sleep(target - now);
        }
        let chunk = match item {
            // MP4 音轨在解复用时就已经是 PCM，直接写声卡。
            PlayItem::Pcm(chunk) => chunk,
            PlayItem::Opus(data) => {
                if dec.is_none() {
                    match hrafnspan_audio::OpusAudioDecoder::new() {
                        Ok(d) => dec = Some(d),
                        Err(e) => {
                            warn!(error = %e, "回放音频解码器创建失败，本次回放只有画面");
                            return;
                        }
                    }
                }
                match dec.as_mut().map(|d| d.decode(&data)) {
                    Some(Ok(chunk)) => chunk,
                    Some(Err(e)) => {
                        errors += 1;
                        if errors == 1 {
                            warn!(error = %e, "回放音频解码失败（后续同类错误不再重复打印）");
                        }
                        continue;
                    }
                    None => continue,
                }
            }
        };
        packets += 1;
        if let Some(s) = sink.as_mut() {
            if let Err(e) = s.write(&chunk) {
                errors += 1;
                if errors == 1 {
                    warn!(error = %e, "回放音频写声卡失败");
                }
            }
        }
    }
    info!(packets, errors, "回放音频结束");
}

/// 回放一份录像：解码本地基本流，按采集时间戳的节奏把画帧推给外壳。
///
/// 用采集时间戳而不是本机时钟：录像里两帧之间的间隔来自当场采集的时刻，那才是用户当时看到的流畅度；按「解码现在几点」播会把卡顿抹平。
async fn run_playback(path: std::path::PathBuf, args: &Args) -> Result<()> {
    // 可播的是两种东西：录制过程留下的"码流 + sidecar 索引"，或导出好的 MP4。
    // MP4 走系统解复用器，解出来的帧与索引录像同构，后续回放逻辑完全一致。
    let is_mp4 = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"));
    let (rec, movie_audio) = if is_mp4 {
        let (rec, audio) = hrafnspan_record::open_mp4_recording(&path)
            .with_context(|| format!("打开 MP4 失败: {}", path.display()))?;
        (rec, audio)
    } else {
        let (rec, recovered) = hrafnspan_record::Recording::open_recovering(&path)
            .with_context(|| format!("打开录像失败: {}", path.display()))?;
        if recovered {
            info!(
                stream = %path.display(),
                frames = rec.index.segments.len(),
                "录像索引缺失，已按 journal 自动重建 event=\"record_index_recovered\""
            );
        }
        (rec, None)
    };
    let (width, height) = (rec.index.width, rec.index.height);
    let total = rec.index.segments.len();
    // 时间轴原点：录像里的 ts 取自会话时钟，不一定从 0 开始；对外暴露的进度一律相对首帧。
    let first_ts = rec.frame(0).map(|(e, _)| e.ts_us).unwrap_or(0);
    info!(
        stream = %rec.stream_path.display(),
        format = if is_mp4 { "mp4" } else { "stream+index" },
        frames = total,
        duration_ms = rec.duration_ms(),
        width,
        height,
        "开始回放录像"
    );
    let cfg = hrafnspan_codec::EncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_kbps: 0,
    };
    let mut dec = hrafnspan_codec::create_decoder(hrafnspan_proto::CodecId::H264AnnexB, cfg)
        .context("创建解码器失败")?;
    let mut shm = ipcshm::FrameShm::new();

    // 音轨是可选的：没录到声音（--audio off 或全程静音）就没有 .opus/.audio.json。
    let audio: Option<AudioTrack> = match movie_audio {
        Some(track) => {
            info!(
                sample_rate = track.sample_rate,
                channels = track.channels,
                chunks = track.chunks.len(),
                duration_ms = track.duration_ms(),
                "MP4 音轨已解成 PCM（回放直接写声卡，不再过 Opus 解码器）"
            );
            Some(AudioTrack::Pcm(track))
        }
        None => hrafnspan_record::AudioRecording::open_for(&rec.stream_path)?.map(|a| {
            info!(
                packets = a.packets(),
                duration_ms = a.index.duration_ms,
                gaps = a.index.gaps,
                "回放带音轨"
            );
            AudioTrack::Opus(a)
        }),
    };
    // 光标轨迹是可选旁路：老录像没有这个文件，回放里就没有光标。
    let cursor_track = if args.play_cursor.eq_ignore_ascii_case("off") {
        None
    } else {
        hrafnspan_record::load_cursor(&hrafnspan_record::cursor_path(&rec.stream_path))
            .context("读取光标轨迹失败")?
    };
    if let Some(t) = cursor_track.as_ref() {
        info!(
            shapes = t.shapes(),
            samples = t.samples(),
            "回放带光标轨迹（按时间戳合成到画面）"
        );
    }
    let mut cursor_drawn: u64 = 0;
    let mut audio_cursor: usize = 0;
    let mut play_audio = audio
        .as_ref()
        .map(|_| PlayAudio::start(args.audio_dump.clone()));

    // 回放控制：拖动、暂停、单步都写进同一块状态，播放循环每轮看一眼。
    // 共用一块状态而不是各开一条通道：它们都要求「在帧之间生效」，分开处理会让「暂停 + 单步」这种组合乱序。
    #[derive(Default)]
    struct PlayCtl {
        seek: Option<u64>,
        pause: Option<bool>,
        step: i32,
    }
    let ctl = std::sync::Arc::new(std::sync::Mutex::new(PlayCtl::default()));
    if args.ipc_stdin {
        let mut cmds = control::spawn_reader();
        let shared = std::sync::Arc::clone(&ctl);
        tokio::spawn(async move {
            while let Some(cmd) = cmds.recv().await {
                let Ok(mut g) = shared.lock() else { continue };
                match cmd {
                    control::Command::Seek { ms } => g.seek = Some(ms),
                    control::Command::Pause { on } => g.pause = Some(on),
                    control::Command::Step { delta } => g.step += delta,
                    // 其他命令（发文件/断开等）在回放模式下没有意义，忽略。
                    _ => {}
                }
            }
        });
    }

    // 起播位置：给了 --play-from-ms 就退到它之前最近的关键帧。
    // 起播位置分两个：want 是用户想看的那一帧，index 是解码起点（必须退到关键帧）。
    let (mut index, want_start) = if args.play_from_ms > 0 {
        let want = rec.index_for_time_us(first_ts + args.play_from_ms.saturating_mul(1000));
        (rec.keyframe_at_or_before(want).unwrap_or(0), want)
    } else {
        (0, 0)
    };
    let mut shown: u64 = 0;
    let mut base_ts = rec.frame(index).map(|(e, _)| e.ts_us).unwrap_or(0);
    let mut clock: Option<std::time::Instant> = None;
    let speed = if args.play_speed > 0.0 {
        args.play_speed
    } else {
        1.0
    };
    // 已呈现到第几帧（单步要以它为准，而不是以解码游标为准：一个访问单元可能解出多帧）。
    let mut presented: Option<usize> = None;
    // 正在往哪一帧跳。向后单步必须先退到关键帧再把中间帧解掉，所以"跳"是一个跨帧的状态。
    let mut jump_to: Option<usize> = if args.play_paused {
        Some(want_start)
    } else {
        None
    };
    let mut paused = args.play_paused;
    // 音频时间轴的零点：PlayAudio 的线程把第一条包当作 t0，所以推给它的 due 必须相对首包。
    let mut audio_base_us: Option<u64> = None;

    while index < total {
        // 1) 取命令。暂停 + 单步组合时，step 会先把 paused 置真。
        let (seek, pause_req, step_req) = match ctl.lock() {
            Ok(mut g) => (g.seek.take(), g.pause.take(), std::mem::take(&mut g.step)),
            Err(_) => (None, None, 0),
        };
        if let Some(on) = pause_req {
            paused = on;
            if !on {
                // 继续播：把节拍基准挪到"现在"，否则会把暂停期间的时间也算成落后。
                base_ts = presented
                    .and_then(|i| rec.frame(i))
                    .map(|(e, _)| e.ts_us)
                    .unwrap_or(base_ts);
                clock = None;
            }
        }
        if step_req != 0 {
            paused = true;
            let base = presented.unwrap_or(index) as i64;
            let target = (base + step_req as i64).clamp(0, total as i64 - 1) as usize;
            if Some(target) != presented {
                jump_to = Some(target);
            }
        }
        if let Some(ms) = seek {
            // want 是用户要的帧；解码得从它之前最近的关键帧开始，但呈现只到 want。
            let want = rec.index_for_time_us(first_ts + ms.saturating_mul(1000));
            index = rec.keyframe_at_or_before(want).unwrap_or(0);
            base_ts = rec.frame(index).map(|(e, _)| e.ts_us).unwrap_or(0);
            clock = None;
            jump_to = Some(want);
            presented = None;
            // 音频不能接着播：拖动后从新位置重新起一条线程，队列里留着的旧包会串音。
            if let Some(pa) = play_audio.as_mut() {
                pa.stop();
            }
            if let Some(a) = audio.as_ref() {
                let want_us = first_ts + ms.saturating_mul(1000);
                audio_cursor = a.at_or_after(want_us);
                play_audio = Some(PlayAudio::start(args.audio_dump.clone()));
                audio_base_us = None;
            }
            info!(ms, index, "回放跳转");
        }

        // 2) 暂停且没有待跳目标：什么都不解，等下一步命令。
        //    这里必须让出执行权，否则会把这个核跑满。
        if paused && jump_to.is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            continue;
        }

        // 3) 跳转：向后跳要先退到关键帧（H.264 不能从 P 帧起解）。
        let jumping = jump_to.is_some();
        if let Some(target) = jump_to {
            if target < index {
                index = rec.keyframe_at_or_before(target).unwrap_or(0);
                clock = None;
            }
        }
        if index >= total {
            break;
        }
        let Some((entry, bytes)) = rec.frame(index) else {
            break;
        };
        // 顺序播放才按时间轴等；跳转与单步要立刻出帧。
        if !jumping {
            let due = std::time::Duration::from_micros(
                ((entry.ts_us.saturating_sub(base_ts) as f64) / speed).max(0.0) as u64,
            );
            let start = *clock.get_or_insert_with(std::time::Instant::now);
            let now = std::time::Instant::now();
            if due > now.duration_since(start) {
                tokio::time::sleep(due - now.duration_since(start)).await;
            }
        }
        let ts_us = entry.ts_us;
        // 音频与画面共用一条时间轴：画面走到哪儿，音频就补到那一包。
        // 暂停或跳转时一律不推：否则会把跳过去的这段声音一口气塞进声卡。
        if !paused && !jumping {
            if let (Some(a), Some(pa)) = (audio.as_ref(), play_audio.as_ref()) {
                // 音频包的 dts 与视频 ts 都取自同一条会话时钟（绝对值），这里不能减 base_ts，
                // 否则拖动/单步之后 base_ts 变了，声音会整体错位。
                let pos_us = ts_us;
                while let Some((due_us, item)) = a.next(audio_cursor) {
                    if due_us > pos_us {
                        break;
                    }
                    let base = *audio_base_us.get_or_insert(due_us);
                    pa.push(due_us.saturating_sub(base), item);
                    audio_cursor += 1;
                }
            }
        }
        // 跳转途中只呈现目标帧；顺序播放每帧都呈现。
        let show_this = jump_to.is_none_or(|t| index >= t);
        match dec.decode(bytes) {
            // 一个访问单元可能解出多帧（重排），全部按顺序推给外壳。
            Ok(frames) => {
                for frame in frames {
                    if !show_this {
                        continue;
                    }
                    let mut frame = crop_decoded_to(frame, width, height);
                    // 光标按"这一帧的时间戳"查，而不是按解码顺序：单步/跳转时
                    // 顺序会前后乱跳，用顺序查会让光标落在错误的位置上。
                    if let Some(track) = cursor_track.as_ref() {
                        if let Some(sample) = track.at(ts_us) {
                            if let Some(shape) = track.shape(sample.shape) {
                                hrafnspan_codec::blend_cursor(
                                    &mut frame, shape, sample.x, sample.y,
                                );
                                cursor_drawn += 1;
                            }
                        }
                    }
                    if args.ipc_stdout {
                        ipc::publish_frame(&mut shm, frame.width, frame.height, &frame.bgra);
                        let position_ms = ts_us.saturating_sub(first_ts) / 1000;
                        let report = serde_json::json!({
                            "state": if paused { "paused" } else { "playing" },
                            "positionMs": position_ms,
                            "durationMs": rec.duration_ms(),
                            "frames": shown,
                            "totalFrames": total,
                            "speed": speed,
                            "paused": paused,
                            "width": width,
                            "height": height,
                        });
                        ipc::status(&report.to_string());
                    }
                    shown += 1;
                    if args.frames > 0 && shown >= args.frames {
                        break;
                    }
                }
                if show_this && jump_to.is_some() {
                    // 跳转落地：把时间轴基准挪到这一帧，后续顺序播放从这里接着算。
                    presented = Some(index);
                    if jump_to == Some(index) {
                        jump_to = None;
                        base_ts = ts_us;
                        clock = None;
                        // 声音跟着走：重开线程，从当前位置之后的第一包起。
                        if let (Some(a), Some(_)) = (audio.as_ref(), play_audio.as_ref()) {
                            if let Some(pa) = play_audio.as_mut() {
                                pa.stop();
                            }
                            audio_cursor = a.at_or_after(ts_us);
                            play_audio = Some(PlayAudio::start(args.audio_dump.clone()));
                            audio_base_us = None;
                        }
                    }
                } else if show_this {
                    presented = Some(index);
                }
            }
            Err(e) => {
                // 单帧解不出来不该终止回放：录像可能正好断在关键帧之前。
                warn!(error = %e, index, "回放时解码失败，跳过该帧");
                if jump_to.is_some() && index >= jump_to.unwrap_or(0) {
                    // 目标帧坏了也别卡死：跳转照样结束，接着往下走。
                    jump_to = None;
                    base_ts = ts_us;
                    clock = None;
                }
            }
        }
        if args.frames > 0 && shown >= args.frames {
            break;
        }
        index += 1;
    }

    if let Some(pa) = play_audio.as_mut() {
        pa.stop();
    }
    // 两个数字都打：验证脚本靠 "frames=" 判断回放完整，光标旁路靠 cursor_frames 判断画了。
    info!(
        frames = shown,
        total,
        cursor_frames = cursor_drawn,
        "回放结束"
    );
    if args.ipc_stdout {
        let report = serde_json::json!({
            "state": "finished",
            "frames": shown,
            "totalFrames": total,
            "durationMs": rec.duration_ms(),
        });
        ipc::status(&report.to_string());
    }
    Ok(())
}

/// 连接前「打算走哪条」：只有命令行知道的优先级。
///
/// 与 session_route 分开：一条是意图、一条是事实；意图要在连接开始就打出来，否则用户看到接口一直没消息，不知道是在等账号信令还是卡在直连。
fn planned_route(args: &Args, account: bool, turn_configured: bool) -> &'static str {
    if args.punch_only || args.offline_offer.is_some() {
        return "punch";
    }
    if args.relay.is_some() {
        return if turn_configured {
            "relay-turn"
        } else {
            "relay"
        };
    }
    if account {
        // 账号模式默认先走信令候选，连接码只在候选失败后才轮到。
        return "account";
    }
    if args.link_code.is_some() {
        return "linkcode";
    }
    "local"
}

/// 连接成功后「实际走了哪条」（写进 IPC 状态行与日志）。
///
/// 中继只能由命令行参数判断（ClientConfig 里地址与中继语义上没区别），所以不能只看 Route：--relay 时哪怕候选是账号给的，媒体仍在走中继。
fn session_route(args: &Args, route: rendezvous::Route, turn_configured: bool) -> &'static str {
    if args.punch_only || args.offline_offer.is_some() {
        return "punch";
    }
    if args.relay.is_some() {
        return if turn_configured {
            "relay-turn"
        } else {
            "relay"
        };
    }
    rendezvous::RouteKind::from(route).as_str()
}

const PRESENCE_LOOKUP_COOLDOWN: Duration = Duration::from_secs(30);

struct PresenceFallback {
    server: String,
    identity: std::sync::Arc<hrafnspan_auth::ClientIdentity>,
    target: [u8; 16],
    last_lookup: std::sync::Mutex<Option<(std::time::Instant, Vec<String>)>>,
}

impl PresenceFallback {
    fn prepare(
        args: &Args,
        config: &mut ClientConfig,
        identity_path: &std::path::Path,
    ) -> Result<Option<Self>> {
        let (server, target) = match (&args.presence, &args.presence_device) {
            (None, None) => return Ok(None),
            (Some(server), Some(target)) => (server, target),
            _ => anyhow::bail!("设备地址服务需要同时提供 --presence 和 --presence-device"),
        };
        if args.account_base.is_some() || args.link_code.is_some() || config.relay.is_some() {
            anyhow::bail!("设备地址服务用于已配对设备的直连重连");
        }
        if config.transport == hrafnspan_client::Transport::Tcp
            && config.tls == hrafnspan_client::TlsMode::Off
        {
            anyhow::bail!("设备地址服务需要 TLS");
        }
        let server = account_cli::normalize_base(server).map_err(anyhow::Error::msg)?;
        let target = account_cli::parse_device_id(target).map_err(anyhow::Error::msg)?;
        let identity = hrafnspan_auth::ClientIdentity::from_bytes(
            &std::fs::read(identity_path).context("先使用旧地址完成一次加密配对")?,
        )
        .context("读取已配对的控制端身份失败")?;
        let certificate = hrafnspan_client::Client::saved_certificate(config)
            .context("旧地址没有保存证书，请先完成一次加密配对")?;
        config.trusted_peer = Some(hrafnspan_client::TrustedPeer {
            device_id: target,
            certificate,
        });
        // 这个入口只用于免码重连，任何候选都不能触发首次配对。
        config.pair_code = None;
        Ok(Some(Self {
            server,
            identity: std::sync::Arc::new(identity),
            target,
            last_lookup: std::sync::Mutex::new(None),
        }))
    }

    async fn plan(&self, cached: &str) -> rendezvous::Plan {
        let cached_endpoints = self.last_lookup.lock().ok().and_then(|guard| {
            guard
                .as_ref()
                .filter(|(at, _)| at.elapsed() < PRESENCE_LOOKUP_COOLDOWN)
                .map(|(_, eps)| eps.clone())
        });
        let raw_endpoints = if let Some(eps) = cached_endpoints {
            eps
        } else {
            let server = self.server.clone();
            let identity = std::sync::Arc::clone(&self.identity);
            let target = self.target;
            let lookup = tokio::task::spawn_blocking(move || {
                hrafnspan_signal::presence::PresenceClient::with_timeout(
                    &server,
                    Duration::from_secs(2),
                )
                .lookup(identity.as_ref(), &target)
            })
            .await;
            match lookup {
                Ok(Ok(ack)) => {
                    if let Ok(mut guard) = self.last_lookup.lock() {
                        *guard = Some((std::time::Instant::now(), ack.endpoints.clone()));
                    }
                    ack.endpoints
                }
                Ok(Err(err)) => {
                    if let Ok(mut guard) = self.last_lookup.lock() {
                        *guard = Some((std::time::Instant::now(), Vec::new()));
                    }
                    warn!(
                        event = "presence_lookup_failed",
                        reason = err.reason(),
                        "未能取得已配对设备的最新地址"
                    );
                    Vec::new()
                }
                Err(err) => {
                    warn!(event = "presence_lookup_failed", error = %err, "设备地址查询任务失败");
                    Vec::new()
                }
            }
        };
        let mut plan = rendezvous::Plan::new();
        if !raw_endpoints.is_empty() {
            // 同一个旧地址已经失败过，这一轮只尝试新候选。
            let cached = cached.parse::<std::net::SocketAddr>().ok();
            let endpoints = raw_endpoints
                .into_iter()
                .filter(|endpoint| {
                    endpoint
                        .parse::<std::net::SocketAddr>()
                        .is_ok_and(|addr| Some(addr) != cached)
                })
                .collect::<Vec<_>>();
            rendezvous::push_presence(&mut plan, &endpoints);
        }
        plan.finish()
    }
}

/// 连接码连上后的 TOFU 记账：第一次见到就记住，之后只核对。
///
/// 清单与身份文件、TLS pin 放同一目录，换机器时一起搬走；读不到/写不了都不影响本次连接。
fn record_linkcode_trust(identity_path: &std::path::Path, fingerprint: [u8; 8], used_addr: &str) {
    info!(
        event = "linkcode_connected",
        addr = %used_addr,
        fingerprint = %hrafnspan_linkcode::short_fingerprint(&fingerprint),
        "连接码已核验，对端身份一致"
    );
    let trust_path = identity_path
        .parent()
        .map(|dir| dir.join("devices.json"))
        .unwrap_or_else(|| PathBuf::from("devices.json"));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    match hrafnspan_linkcode::TrustStore::load(&trust_path) {
        Ok(mut store) => {
            if let Some(old) = store.previous_device_at(used_addr, &fingerprint) {
                warn!(
                    event = "trust_address_changed",
                    addr = %used_addr,
                    previous = %old.name,
                    previous_fingerprint = %old.fingerprint,
                    "该地址以前是另一台设备，已按连接码里的指纹重新信任"
                );
            }
            let is_new = store.remember(&fingerprint, "", used_addr, now);
            if let Err(err) = store.save() {
                warn!(event = "trust_save_failed", error = %err, "设备清单落盘失败（本次连接不受影响）");
            } else if is_new {
                info!(
                    event = "trust_new_device",
                    fingerprint = %hrafnspan_linkcode::short_fingerprint(&fingerprint),
                    addr = %used_addr,
                    "首次连接的设备已记住"
                );
            }
        }
        Err(err) => {
            warn!(event = "trust_load_failed", error = %err, "设备清单读取失败（本次连接继续）")
        }
    }
}

/// 注册/找回密码的统一入口：不用身份文件，只打一行 JSON。
///
/// 与账号连接模式完全分离：这些请求不写 cookie、不建会话（服务端注册接口本来就不下发会话）。
fn run_auth_cli(args: &Args) -> serde_json::Value {
    let Some(server) = args.server.clone().or_else(|| args.account_base.clone()) else {
        return serde_json::json!({"ok": false, "error": "missing_server",
            "message": "需要 --server <url>"});
    };
    let base = match account_cli::normalize_base(&server) {
        Ok(base) => base,
        Err(message) => {
            return serde_json::json!({"ok": false, "error": "invalid_server", "message": message})
        }
    };
    if args.account_auth_config {
        return match hrafnspan_signal::SignalClient::auth_config(&base) {
            Ok(config) => serde_json::json!({
                "ok": true,
                "registration": config.registration,
                "inviteCodes": config.invite_codes,
                "emailVerificationRequired": config.email_verification_required,
            }),
            Err(err) => auth_error_json(&err),
        };
    }
    let Some(email) = args.email.clone().or_else(|| args.account_email.clone()) else {
        return serde_json::json!({"ok": false, "error": "missing_email",
            "message": "需要 --email <邮箱>"});
    };
    if args.account_password_request {
        return match hrafnspan_signal::SignalClient::request_password_reset(&base, &email) {
            Ok(()) => serde_json::json!({"ok": true}),
            Err(err) => auth_error_json(&err),
        };
    }
    if args.account_register_email_code {
        return match hrafnspan_signal::SignalClient::request_registration_email_code(
            &base,
            &email,
            args.invite_code.as_deref(),
        ) {
            Ok(reply) => serde_json::json!({
                "ok": true,
                "challengeId": reply.challenge_id,
                "expiresInSeconds": reply.expires_in_seconds,
            }),
            Err(err) => auth_error_json(&err),
        };
    }
    let Some(password) = args
        .password
        .clone()
        .or_else(|| args.account_password.clone())
    else {
        return serde_json::json!({"ok": false, "error": "missing_password",
            "message": "需要 --password <密码>"});
    };
    match hrafnspan_signal::SignalClient::register_with(
        &base,
        &email,
        &password,
        args.invite_code.as_deref(),
        args.email_challenge.as_deref(),
        args.email_code.as_deref(),
    ) {
        Ok(user) => serde_json::json!({
            "ok": true,
            "user": {"id": user.id, "email": user.email},
        }),
        Err(err) => auth_error_json(&err),
    }
}

fn auth_error_json(err: &hrafnspan_signal::SignalError) -> serde_json::Value {
    let mut value = serde_json::json!({
        "ok": false,
        "error": err.code(),
        "message": err.to_string(),
    });
    if let Some(seconds) = err.retry_after_seconds() {
        value["retryAfterSeconds"] = serde_json::json!(seconds);
    }
    value
}

fn finish_auth_cli(value: serde_json::Value) -> Result<()> {
    use std::io::Write as _;
    println!("{value}");
    let _ = std::io::stdout().flush();
    if value.get("ok").and_then(|ok| ok.as_bool()) != Some(true) {
        std::process::exit(1);
    }
    Ok(())
}

/// --account-login / --account-devices / --account-device-table / --account-device-addr：账号 CLI 的统一入口。
///
/// 四条命令都只打一行 JSON（stdout），日志走 stderr；失败退出码 1。参数别名在这里归一：--server/--email/--password/--totp 优先，旧的 --account-* 仍可用。
fn run_account_cli(args: &Args) -> account_cli::CliReply {
    let modes = [
        args.account_login,
        args.account_devices,
        args.account_device_table,
        args.account_device_addr,
        args.account_revoke_device,
    ];
    if modes.iter().filter(|enabled| **enabled).count() > 1 {
        return account_cli::CliReply::failure("账号 CLI 一次只接受一项操作");
    }
    let Some(identity) = args.identity.clone() else {
        return account_cli::CliReply::failure(
            "账号 CLI 需要 --identity <file>（会话与身份放在同一目录）",
        );
    };
    if args.account_device_table {
        return account_cli::CliReply::Table(account_cli::device_table(
            &account_cli::DevicesRequest {
                base: args.server.clone(),
                identity,
            },
        ));
    }
    if args.account_revoke_device {
        return account_cli::CliReply::Devices(account_cli::revoke_device(
            &account_cli::DeviceAddressRequest {
                base: args.server.clone(),
                identity,
                ids: args.device_id.clone(),
            },
        ));
    }
    if args.account_device_addr {
        return account_cli::CliReply::Addresses(account_cli::device_addresses(
            &account_cli::DeviceAddressRequest {
                base: args.server.clone(),
                identity,
                ids: args.device_id.clone(),
            },
        ));
    }
    if !args.account_login {
        return account_cli::CliReply::Devices(account_cli::devices(
            &account_cli::DevicesRequest {
                base: args.server.clone(),
                identity,
            },
        ));
    }
    let Some(server) = args.server.clone().or_else(|| args.account_base.clone()) else {
        return account_cli::CliReply::failure("--account-login 需要 --server <url>");
    };
    let Some(email) = args.email.clone().or_else(|| args.account_email.clone()) else {
        return account_cli::CliReply::failure("--account-login 需要 --email <登录邮箱>");
    };
    let Some(password) = args
        .password
        .clone()
        .or_else(|| args.account_password.clone())
    else {
        return account_cli::CliReply::failure("--account-login 需要 --password <登录密码>");
    };
    let totp = args.totp.clone().or_else(|| args.account_totp.clone());
    account_cli::CliReply::Devices(account_cli::login(&account_cli::LoginRequest {
        base: server,
        email,
        password,
        totp,
        identity,
    }))
}

/// 账号 CLI 的输出与退出码：stdout 恰好一行 JSON，成功 0 / 失败 1。
///
/// 不用 anyhow 的 Err 退出：那会往 stderr 再打一段，而外壳只需要「一行 JSON + 退出码」这一种判断方式。
fn finish_account_cli(reply: account_cli::CliReply) -> Result<()> {
    use std::io::Write as _;
    let line = reply.to_json_line();
    println!("{line}");
    let _ = std::io::stdout().flush();
    if !reply.is_ok() {
        std::process::exit(1);
    }
    Ok(())
}

/// --presence-lookup 的统一入口：参数校验在这里，网络与签名在 account_cli 里。
///
/// 与账号 CLI 的四个开关互斥：混着给时没有「既查 presence 又拉设备表」的合理语义，静默挑一个执行只会让人以为参数生效了。
fn run_presence_cli(args: &Args) -> account_cli::CliReply {
    if args.account_login
        || args.account_devices
        || args.account_device_table
        || args.account_device_addr
        || args.account_revoke_device
    {
        return account_cli::CliReply::failure(
            "--presence-lookup 不能与 --account-login/--account-devices/--account-device-table/--account-device-addr 混用",
        );
    }
    let Some(server) = args.presence.clone() else {
        return account_cli::CliReply::failure("--presence-lookup 需要 --presence <url>");
    };
    let Some(device_id) = args.presence_device.clone() else {
        return account_cli::CliReply::failure(
            "--presence-lookup 需要 --presence-device <32 位十六进制设备 id>",
        );
    };
    let identity = args.identity.clone().unwrap_or_else(default_identity_path);
    account_cli::CliReply::Presence(account_cli::presence_lookup(
        &account_cli::PresenceLookupRequest {
            server,
            identity,
            device_id,
        },
    ))
}

/// --list-account-devices：登录后拉设备列表，每行一台 JSON 打到 stdout 就退出。
///
/// 不走 IPC 帧通道、不做会话：这是外壳点「选设备」时调用的一次性查询；日志仍走 stderr，stdout 只有 JSON 行。
fn run_list_account_devices(args: &Args) -> Result<()> {
    let base = args
        .account_base
        .clone()
        .context("--list-account-devices 需要 --account-base")?;
    let email = args
        .account_email
        .clone()
        .context("--list-account-devices 需要 --account-email")?;
    let password = args
        .account_password
        .clone()
        .context("--list-account-devices 需要 --account-password")?;
    let client = hrafnspan_signal::SignalClient::login(
        &base,
        &email,
        &password,
        args.account_totp.as_deref(),
    )
    .map_err(|err| {
        anyhow::anyhow!(
            "登录信令服务器失败：{}（{}）",
            hrafnspan_signal::account::hint(&err),
            err
        )
    })?;
    let devices = hrafnspan_signal::account::list_devices(&client).map_err(|err| {
        anyhow::anyhow!(
            "拉取设备列表失败：{}（{}）",
            hrafnspan_signal::account::hint(&err),
            err
        )
    })?;
    for device in &devices {
        println!("{}", device.to_json_line());
    }
    info!(
        event = "account_devices",
        route = "account",
        count = devices.len(),
        "已列出账号下的设备"
    );
    Ok(())
}

fn run_discover(timeout_secs: u64, json: bool, mdns: bool) -> Result<()> {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    let found = hrafnspan_discovery::scan(timeout).map_err(|e| anyhow::anyhow!("{e}"))?;
    let broadcast = found.len();
    // mDNS 只是补充：注册失败/组播被挡不该让整次扫描失败，所以错误降级成告警。
    let mut found = found;
    if mdns {
        match hrafnspan_discovery::mdns::browse(timeout) {
            Ok(more) => {
                let mut seen: std::collections::HashSet<String> =
                    found.iter().map(|a| a.connect_addr()).collect();
                for a in more {
                    if seen.insert(a.connect_addr()) {
                        found.push(a);
                    }
                }
            }
            Err(e) => warn!(error = %e, "mDNS 扫描失败，只用广播结果"),
        }
    }
    info!(
        broadcast,
        total = found.len(),
        "局域网扫描结束（广播{}）",
        if mdns { " + mDNS" } else { "" }
    );
    for a in &found {
        if json {
            let line = serde_json::json!({
                "name": a.beacon.name,
                "addr": a.connect_addr(),
            });
            println!("{line}");
        } else {
            println!("{}\t{}", a.beacon.name, a.connect_addr());
        }
    }
    Ok(())
}

/// 把共享纹理读回、存成 BMP，并与 CPU 路径的 BGRA 逐字节比对。
///
/// 读回用独立的 D3D11 设备（`SharedTextureReader`），也就是外壳（`OpenSharedResource1`）将来走的同一条 API——同一帧、同一套 BT.709 有限范围系数，差别只在转换发生在显卡还是 CPU。
/// 结论既写日志也落成 `<dump>.gpu.bmp`，便于事后用看图工具复核。
#[cfg(windows)]
fn dump_shared_frame(
    path: &std::path::Path,
    width: u32,
    height: u32,
    bgra: &[u8],
    gpu: &hrafnspan_codec::GpuFrame,
) -> Result<()> {
    let actual = hrafnspan_codec::shared_texture::read_shared_texture_bgra(
        gpu.handle, gpu.width, gpu.height,
    )?;
    let gpu_path = path.with_extension("gpu.bmp");
    write_bmp(&gpu_path, gpu.width, gpu.height, &actual)?;
    // 两边几何本来就该一致（解码器按可见尺寸建槽、CPU 路径按 out_w/out_h 裁剪），
    // 仍取 min 是为了真有偏差时给出数字而不是直接 panic。
    let diff = hrafnspan_codec::shared_texture::compare_bgra(
        bgra,
        width as usize * 4,
        &actual,
        gpu.width as usize * 4,
        width.min(gpu.width),
        height.min(gpu.height),
    );
    info!(
        event = "gpu_pixel_compare",
        path = %gpu_path.display(),
        width = width.min(gpu.width),
        height = height.min(gpu.height),
        identical = diff.identical,
        mean_abs_diff = diff.mean_abs_diff(),
        max_abs_diff = diff.max_abs_diff,
        mismatched_pixels = diff.mismatched_pixels,
        compared_pixels = diff.compared_pixels,
        "共享纹理读回与 CPU 路径逐字节比对"
    );
    Ok(())
}

/// 非 Windows 没有共享纹理，这个函数不会被调用（`f.gpu` 恒为 None）。
#[cfg(not(windows))]
fn dump_shared_frame(
    _path: &std::path::Path,
    _width: u32,
    _height: u32,
    _bgra: &[u8],
    _gpu: &hrafnspan_codec::GpuFrame,
) -> Result<()> {
    Ok(())
}

/// GPU 零拷贝启动自检。
///
/// 探针成立只说明「跨设备共享纹理」本机可用，真正切到共享纹理还要过 `set_shared_texture_output`：只有探针全绿才打开解码器侧输出，否则整体回退并把原因写进同一行日志。
/// 外壳的消费链是第二段，因此即使探针通过，本进程呈现仍走共享内存（`fallback="shm-bgra"`），只是解码器另外导出句柄供验证。
#[cfg(windows)]
fn gpu_zerocopy_startup(requested: bool) {
    if !requested {
        tracing::debug!(
            event = "gpu_zerocopy",
            enabled = false,
            path = "shm-bgra",
            "GPU 零拷贝未启用，走共享内存 BGRA 路径"
        );
        return;
    }
    match hrafnspan_codec::shared_texture::shared_texture_probe() {
        Ok(p) => {
            let ready = p.shared_handle && p.same_device_ok && p.cross_device_ok && p.pixels_match;
            // 探针只证明「句柄能被另一块设备打开」；解码器真正导出句柄要等第一帧，
            // 所以这里只打开开关，成功与否由解码器日志（event=gpu_zerocopy_producer）回答。
            hrafnspan_codec::set_shared_texture_output(ready);
            tracing::warn!(
                event = "gpu_zerocopy",
                requested = true,
                probe_ok = ready,
                adapter = %p.adapter,
                luid = %p.luid,
                shared_handle = p.shared_handle,
                same_device_open = p.same_device_ok,
                cross_device_open = p.cross_device_ok,
                pixels_match = p.pixels_match,
                decode_shared_texture = ready,
                fallback = "shm-bgra",
                "共享纹理探针已跑；解码器已切到共享纹理输出，外壳消费链（第二段）未接入，本次呈现仍走共享内存路径"
            );
        }
        Err(e) => {
            // 探针失败就整体回退：不开解码器侧输出，画面只有一条链。
            hrafnspan_codec::set_shared_texture_output(false);
            tracing::warn!(
                event = "gpu_zerocopy",
                requested = true,
                probe_ok = false,
                error = %e,
                fallback = "shm-bgra",
                "共享纹理探针失败，回退共享内存路径"
            );
        }
    }
}

/// 非 Windows 没有 D3D11 共享纹理，开关打开也只是明确回退。
#[cfg(not(windows))]
fn gpu_zerocopy_startup(requested: bool) {
    if requested {
        tracing::warn!(
            event = "gpu_zerocopy",
            requested = true,
            probe_ok = false,
            fallback = "shm-bgra",
            "当前平台没有 D3D11 共享纹理，回退共享内存路径"
        );
    }
}

/// 一次性 STUN 探测：打印本机在该 STUN 上看到的公网映射后退出。
///
/// 不复用会话里的打洞路径：设置页只要「我现在从哪个 IP 出去」一个事实，建会话会读身份文件、起编解码器，代价与收益不对等。
fn run_probe_stun(server: &str, physical_only: bool) -> Result<()> {
    // 探测必须和会话走同一条出口：开了「仅使用物理网络设备」却让探测从 TUN
    // 出去，设置页会显示代理出口地址，用户照它填手填 IP 就永远打不通。
    let iface = if physical_only {
        hrafnspan_punch::physical_iface()
    } else {
        None
    };
    let socket = match iface {
        Some(iface) => {
            println!("iface={} ip={}", iface.name, iface.ip);
            hrafnspan_punch::bind_socket_family_on(
                0,
                hrafnspan_punch::AddrFamily::V4,
                Some(iface.ip),
            )
        }
        None => {
            if physical_only {
                println!("iface=none（未找到物理网卡，退回默认路由）");
            }
            hrafnspan_punch::bind_socket(0)
        }
    }
    .map_err(|e| anyhow::anyhow!("绑定探测套接字失败: {e}"))?;
    match hrafnspan_punch::stun_reflexive_host(&socket, server, Duration::from_secs(3)) {
        Ok(addr) => {
            println!("mapped={addr}");
            Ok(())
        }
        // 探测失败不当作致命错误：外壳要的是可读的原因，不是退出码。
        Err(e) => {
            println!("error={e}");
            Ok(())
        }
    }
}

fn build_punch_config(
    args: &Args,
    relay_token: Option<String>,
) -> Result<Option<hrafnspan_relay::PunchConfig>> {
    let extra = parse_punch_extra(args.punch_extra.as_deref())?;
    let punch = match (&args.relay, &args.stun) {
        (Some(_), Some(stun)) => {
            let mut cfg = hrafnspan_relay::PunchConfig::with_stun(stun);
            if let Some(alt) = args.stun_alt.clone() {
                cfg = cfg.with_stun_alt(alt);
            }
            cfg.extra = extra.clone();
            cfg.physical_only = args.physical_only;
            cfg.relay_token = relay_token.clone();
            Some(cfg)
        }
        (None, _) if args.account_session || args.account_base.is_some() => {
            let mut cfg = hrafnspan_relay::PunchConfig::with_stun(
                args.stun
                    .as_deref()
                    .unwrap_or(hrafnspan_punch::invitation::ACCOUNT_STUN),
            );
            cfg.stun_alt = args.stun_alt.clone();
            cfg.extra = extra.clone();
            cfg.physical_only = args.physical_only;
            Some(cfg)
        }
        (None, Some(_)) if args.offline_offer.is_some() => None,
        (None, Some(_)) => anyhow::bail!("--stun 只在账号、中继模式或离线配对时使用"),
        _ => None,
    };
    if punch.is_none() && !extra.is_empty() && args.offline_offer.is_none() {
        warn!(
            event = "punch_extra_unused",
            count = extra.len(),
            "填了打洞地址但没有本机中继 + STUN，这些地址不参与打洞"
        );
    }
    Ok(punch)
}

/// 解析 --punch-extra：逗号分隔的额外出口 IP，只写 IP。
///
/// 端口由本会话 STUN 观测和同族映射补齐，手填端口会被拒绝。
/// 候选总上限为 8，自动候选占 2 条，因此手填最多 6 条。
fn parse_punch_extra(raw: Option<&str>) -> Result<Vec<hrafnspan_punch::ExtraEgress>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    // 解析口径与外壳设置页、安卓设置页共用一份（hrafnspan_punch::parse_extra_list），
    // 免得三个入口对「同一 IP 两种 NAT 标注」「最多几条」各有各的答案。
    hrafnspan_punch::parse_extra_list(raw)
        .map_err(|e| anyhow::anyhow!("--punch-extra 条目无效: {e}"))
}

#[cfg(test)]
mod punch_extra_tests {
    use super::parse_punch_extra;

    #[test]
    fn empties_are_fine() {
        assert!(parse_punch_extra(None).unwrap().is_empty());
        assert!(parse_punch_extra(Some("  ,  ")).unwrap().is_empty());
    }

    #[test]
    fn trims_and_dedups() {
        let got = parse_punch_extra(Some(" 203.0.113.5 , 203.0.113.5, 203.0.113.6 ")).unwrap();
        assert_eq!(got.len(), 2, "重复地址不该占两条配额");
        assert_eq!(got[0].ip.to_string(), "203.0.113.5");
        assert_eq!(got[0].nat, hrafnspan_punch::NatKind::Auto);
    }

    #[test]
    fn accepts_ipv6_literals() {
        let got = parse_punch_extra(Some("2001:db8::1,[2001:db8::2]")).unwrap();
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|e| e.ip.is_ipv6()));
    }

    #[test]
    fn rejects_ports_with_a_reason() {
        // 用户按老习惯写 ip:port 时要明确告诉他端口不用填，而不是报「格式错」。
        let err = parse_punch_extra(Some("203.0.113.5:40000"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("只填 IP"), "没解释清楚为什么要去掉端口: {err}");
    }

    #[test]
    fn rejects_more_than_six() {
        // 7 条 = 自动候选 2 条 + 手填 7 条 > 8，整行会被对端拒掉，所以必须在这里就拦住。
        let raw = "1.1.1.1,1.1.1.2,1.1.1.3,1.1.1.4,1.1.1.5,1.1.1.6,1.1.1.7";
        let err = parse_punch_extra(Some(raw)).unwrap_err().to_string();
        assert!(err.contains("最多 6 条"), "{err}");
    }

    #[test]
    fn accepts_nat_tags_per_entry() {
        let got = parse_punch_extra(Some("203.0.113.5#nat4, 203.0.113.6, 203.0.113.7#2")).unwrap();
        assert_eq!(got.len(), 3);
        assert_eq!(got[0].nat, hrafnspan_punch::NatKind::Symmetric);
        assert_eq!(got[1].nat, hrafnspan_punch::NatKind::Auto);
        assert_eq!(got[2].nat, hrafnspan_punch::NatKind::AddrRestricted);
    }

    #[test]
    fn rejects_unknown_nat_tag() {
        let err = parse_punch_extra(Some("203.0.113.5#nat9"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("未知的 NAT 类型"), "{err}");
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    init_logging();
    install_panic_hook("Hrafnspan");
    let mut args = Args::parse();
    if args.offline_offer.is_some() {
        args.transport = "quic".into();
        // Reconnect through the authenticated retained endpoint; the exchange
        // file is created only once and is never replayed as a new invitation.
    }
    // 零拷贝开关先自检再谈路径：探针不成立就直接整体回退，绝不让画面走半条链。
    let gpu_zerocopy = args.gpu_zerocopy
        || matches!(
            std::env::var("HRAFNSPAN_GPU_ZEROCOPY").ok().as_deref(),
            Some("1" | "on" | "true" | "ON" | "TRUE")
        );
    gpu_zerocopy_startup(gpu_zerocopy);
    args.adaptive_ok = parse_switch("--adaptive", &args.adaptive)?;
    if !args.adaptive_ok {
        info!(max_kbps = args.max_kbps, "码率自适应已关闭，使用固定码率");
    }
    // 出口探测先于一切：外壳设置页只要一行结果，不建会话、不读身份文件。
    if let Some(server) = args.probe_stun.clone() {
        return run_probe_stun(&server, args.physical_only);
    }
    // 扫描模式先于一切：不需要身份文件、不需要连接，拿到结果就退出。
    if args.discover {
        return run_discover(
            args.discover_timeout,
            args.discover_json,
            args.discover_mdns,
        );
    }
    // 身份信息最先：只读/生成本地文件，不建会话、不联网。
    if args.identity_info {
        let identity = args.identity.clone().unwrap_or_else(default_identity_path);
        return finish_account_cli(account_cli::CliReply::Identity(account_cli::identity_info(
            &account_cli::IdentityInfoRequest { identity },
        )));
    }
    // presence 查询与账号 CLI 同级：都是控制面，一行 JSON 就退出。
    if args.presence_lookup {
        let reply = run_presence_cli(&args);
        return finish_account_cli(reply);
    }
    // 注册/找回密码同样是控制面：不用身份文件，也不建会话。
    if args.account_auth_config
        || args.account_register
        || args.account_register_email_code
        || args.account_password_request
    {
        return finish_auth_cli(run_auth_cli(&args));
    }
    // 账号 CLI 先于回放/连接：只做控制面，出结果就退出（stdout 恰好一行 JSON）。
    if args.account_login
        || args.account_devices
        || args.account_device_table
        || args.account_device_addr
        || args.account_revoke_device
    {
        let reply = run_account_cli(&args);
        return finish_account_cli(reply);
    }
    // 回放同理：不建连接、不读身份文件，只解码本地文件。
    if args.list_account_devices {
        // 只查设备列表就退出：不建会话、不发帧，stdout 只有 JSON 行。
        return run_list_account_devices(&args);
    }

    if let Some(path) = args.play.clone() {
        return run_playback(path, &args).await;
    }
    let codec = parse_codec(&args.codec)?;
    let clipboard_enabled = parse_switch("--clipboard", &args.clipboard)?;
    let remote_files_to_clipboard =
        parse_switch("--remote-clipboard-files", &args.remote_clipboard_files)?;
    let pull_clipboard_files = parse_switch("--pull-clipboard-files", &args.pull_clipboard_files)?;
    args.pull_clipboard_ok = pull_clipboard_files;
    // 收侧策略：三个开关合成一份，后面每个写入点都只看这一份，不再各自解析。
    let accept_clipboard = parse_switch("--accept-clipboard", &args.accept_clipboard)?;
    let accept_clipboard_image =
        parse_switch("--accept-clipboard-image", &args.accept_clipboard_image)?;
    let accept_clipboard_files =
        parse_switch("--accept-clipboard-files", &args.accept_clipboard_files)?;
    args.clipboard_policy = ClipboardPolicy::from_switches(
        accept_clipboard,
        accept_clipboard_image,
        accept_clipboard_files,
    );
    if args.clipboard_policy.is_restrictive() {
        info!(
            policy = %args.clipboard_policy.describe(),
            "收侧剪贴板策略：远端不能写进被拒绝的那几类内容"
        );
    }
    let tls_mode = hrafnspan_client::TlsMode::parse(&args.tls).map_err(|e| anyhow::anyhow!(e))?;
    let transport = if args.punch_only || args.transport == "auto" {
        hrafnspan_client::Transport::Tcp
    } else {
        hrafnspan_client::Transport::parse(&args.transport).map_err(|e| anyhow::anyhow!(e))?
    };
    // 拥塞控制只有 QUIC 能选：TCP 的那一套在内核里，应用程序插不进去。
    let cc = hrafnspan_client::Congestion::parse(&args.cc)
        .ok_or_else(|| anyhow::anyhow!("--cc 只能是 bbr / cubic / reno，收到 {}", args.cc))?;
    if transport == hrafnspan_client::Transport::Quic {
        info!(
            cc = cc.as_str(),
            "使用 QUIC 传输（视频走 datagram，控制面走可靠流）"
        );
    } else if tls_mode == hrafnspan_client::TlsMode::Off {
        warn!("TLS 已关闭（--tls off），画面与输入在网络上明文可见");
    }

    // 中继只承载 TCP：两端都是主动连出的字节管道，QUIC 的 UDP 打洞语义在这里没有意义。
    let relay_token = resolve_relay_token(args.relay_token.clone())?;
    let relay = match (&args.relay, &args.room) {
        (Some(addr), Some(room)) => {
            if transport == hrafnspan_client::Transport::Quic {
                anyhow::bail!("--relay 只承载 TCP + TLS；请去掉 --transport quic");
            }
            hrafnspan_relay::validate_room(room)
                .map_err(|e| anyhow::anyhow!("--room 非法: {e}"))?;
            info!(relay = %addr, %room, "经中继连接（端到端 TLS 仍生效）");
            Some(hrafnspan_client::RelayEndpoint {
                addr: addr.clone(),
                room: room.clone(),
                token: relay_token.clone(),
            })
        }
        (Some(_), None) => anyhow::bail!("--relay 需要同时给出 --room（两端必须一致）"),
        // 账号模式允许只给 --room：服务端下发 vps 中继后自动回退时用它覆盖默认房间。
        (None, Some(room)) if args.account_base.is_some() => {
            hrafnspan_relay::validate_room(room)
                .map_err(|e| anyhow::anyhow!("--room 非法: {e}"))?;
            info!(%room, "账号模式下将用该房间名尝试服务端下发的中继");
            None
        }
        (None, Some(_)) => anyhow::bail!("--room 只在中继模式下使用，请同时给出 --relay"),
        (None, None) => None,
    };

    let identity_path = args.identity.clone().unwrap_or_else(default_identity_path);

    let mut cfg = ClientConfig {
        session_broker: args.session_broker || args.connect.starts_with("session://"),
        session_selector: args.windows_session.map(|id| {
            hrafnspan_client::SessionSelectionHook::new(move |rows| async move {
                rows.into_iter()
                    .find(|row| row.selectable && row.target.id == id)
                    .map(|row| row.target)
                    .ok_or_else(|| ClientError::Protocol("指定的 Windows 会话当前不可用".into()))
            })
        }),
        connect: args.connect.clone(),
        codec,
        fps: args.fps,
        max_kbps: args.max_kbps,
        client_name: "hrafnspan-viewer".into(),
        pair_code: args.pair_code.clone(),
        identity_path: Some(identity_path.clone()),
        clipboard: clipboard_enabled,
        // 语音在连上之后才决定是否真的启动（要看对端有没有声明能力），
        // 这里只告诉 client 要不要在 Hello 里带上 CAP_VOICE。
        voice: matches!(VoiceKind::parse(&args.voice), Some(Some(_))),
        tls: if args.session_broker || args.connect.starts_with("session://") {
            hrafnspan_client::TlsMode::Require
        } else {
            tls_mode
        },
        // 指纹固定放在身份文件旁边：同一台控制端换网络/换地址也共用同一份信任记录。
        pin_dir: Some(
            identity_path
                .parent()
                .map(|p| p.join("tls-pins"))
                .unwrap_or_else(|| PathBuf::from("tls-pins")),
        ),
        trusted_peer: None,
        prefer_quic: args.transport == "auto" && !args.punch_only,
        transport,
        relay,
        relay_fallback: None,
        // Account UDP must use the same network settings as relay/offline traversal.
        punch: build_punch_config(&args, relay_token.clone())?,
        // 打洞 dev：安装级稳定值（与 ipv6 缓存同一层目录）；同一台机器上两条会话必须同 dev，否则中继配对后也认不出来（会假打通）。
        punch_dev: hrafnspan_common::load_or_create_install_id("Hrafnspan"),
        punch_only: args.punch_only,
        simulate_datagram_loss: args.simulate_datagram_loss,
        recv_dir: args.recv_dir.clone(),
        crash_reports: !args.no_crash_reports,
        cc,
        // --decoder 留作对照开关：怀疑硬解花屏/掉帧时，用同一段码流跑软解对比。
        decoder: match hrafnspan_codec::DecoderBackend::parse(&args.decoder) {
            Some(b) => b,
            None => anyhow::bail!(
                "--decoder 只能是 auto / hardware / software，收到 {}",
                args.decoder
            ),
        },
        // 会话阶段：外壳靠这条事件显示「正在解析地址 / 握手 / 等首帧」，
        // 而不是一个不带信息的转圈。没有 IPC 通道时（直接命令行跑）只打日志。
        state_hook: {
            // 用 SessionStateHook::new 而不是裸 Arc：后者是元组结构体，
            // 传 Arc<闭包> 不会自动 unsize 成 Arc<dyn Fn>（编译期会报类型不匹配）。
            let hook =
                hrafnspan_client::SessionStateHook::new(|st: hrafnspan_client::SessionState| {
                    crate::ipc::status(
                        &serde_json::json!({
                            "state": "session_stage",
                            "stage": st.stage.as_str(),
                            // 换腿时 client 会给一句自己的说明（"正在切换到中继"），优先用它。
                            "stage_text": st.detail(),
                            "stage_code": st.stage.code(),
                            "elapsed_ms": st.elapsed_ms,
                        })
                        .to_string(),
                    );
                });
            if args.ipc_stdout {
                Some(hook)
            } else {
                None
            }
        },
    };

    if args.revoke_pairing {
        let result = async {
            let target = args
                .revoke_device
                .as_deref()
                .context("撤销配对缺少原设备身份")?;
            let device_id = account_cli::parse_device_id(target).map_err(anyhow::Error::msg)?;
            let certificate =
                Client::saved_certificate(&cfg).context("缺少已保存的设备证书，已保留记录")?;
            cfg.trusted_peer = Some(hrafnspan_client::TrustedPeer {
                device_id,
                certificate,
            });
            Client::revoke_saved_pairing(&cfg).await?;
            Ok::<(), anyhow::Error>(())
        }
        .await;
        let result = match result {
            Ok(()) => hrafnspan_proto::ManagementResult::PairingRevoked,
            Err(error) => hrafnspan_proto::ManagementResult::Error(error.to_string()),
        };
        emit_file_event(
            args.ipc_stdout,
            &serde_json::json!({"event":"management","id":args.revoke_request_id,"result":result}),
        );
        return Ok(());
    }

    // ---- 账号模式（信令服务器会合） ----
    //
    // 登录与目标设备解析放在循环之前：凭据错、设备不存在/离线这类事必须当场说清楚，而不是让用户对着一个每 8 秒重试一次的黑窗口。失败原因一律中文。
    let presence = PresenceFallback::prepare(&args, &mut cfg, &identity_path)?;
    let account = match if args.account_session {
        let target = args
            .account_target
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("--account-session 需要同时给出 --account-target <设备 id 或名字>")
            })?;
        Some(
            account::Account::from_saved(&identity_path, target, relay_token.clone())
                .map_err(|err| anyhow::anyhow!("账号会话恢复失败：{}", err.message()))?,
        )
    } else {
        parse_account_args(&args)?
            .map(|mut account_cfg| {
                account_cfg.relay_token = relay_token.clone();
                account::Account::login(&account_cfg, &identity_path)
            })
            .transpose()
            .map_err(|err| anyhow::anyhow!("账号会合失败：{}", err.message()))?
    } {
        Some(acct) => {
            info!(
                event = "account_ready",
                route = "account",
                device_id = %acct.device_id(),
                peer_device_id = %acct.target_id(),
                name = %acct.target_name(),
                "账号模式就绪，准备建会话"
            );
            info!(
                event = "relay_directory_ready",
                route = "account",
                relays = acct.relay_count(),
                "服务端中继目录已就绪（本次会话的中继与短期 token 在会话应答里下发）"
            );
            Some(acct)
        }
        None => None,
    };

    #[cfg(windows)]
    let mut presenter: PresenterSlot = if args.present {
        let make = if args.interactive {
            present::Presenter::new_interactive
        } else {
            present::Presenter::new
        };
        let mut p = make(640, 360, "Hrafnspan 主控端").map_err(|e| anyhow::anyhow!(e))?;
        p.set_fast(!args.present_sharp);
        Some(p)
    } else {
        None
    };
    #[cfg(not(windows))]
    let presenter: PresenterSlot = {
        if args.present {
            anyhow::bail!("当前平台没有呈现实现");
        }
        None
    };
    if args.interactive && !args.present {
        warn!("--interactive 需要 --present 才有窗口接收键鼠，本次不会有输入回传");
    }

    // 补发开关：命令行解析一次，每段会话都套用（重连不该悄悄改变它）。
    let retransmit_enabled = match args.retransmit.as_str() {
        "on" | "" => true,
        "off" => {
            warn!("诊断：已关闭缺帧补发（缺口会留在画面上，用于观察自适应与 FEC）");
            false
        }
        other => anyhow::bail!("--retransmit 只能是 on / off，收到 {other}"),
    };
    // 光标叠加：命令行解析一次，每段会话都套用（重连不该悄悄改变呈现行为）。
    let cursor_overlay = match args.cursor.as_str() {
        "on" | "" => true,
        "off" => false,
        other => anyhow::bail!("--cursor 只能是 on / off，收到 {other}"),
    };
    // 录制收尾后的 MP4 导出：默认开（用户拿到的是能拖进度条的文件），--record-mp4 off 可关。
    let record_audio = match args.record_audio.as_str() {
        "on" | "" => true,
        "off" => false,
        other => anyhow::bail!("--record-audio 只能是 on / off，收到 {other}"),
    };

    let record_mp4 = match args.record_mp4.as_str() {
        "on" | "" => true,
        "off" => false,
        other => anyhow::bail!("--record-mp4 只能是 on / off，收到 {other}"),
    };
    // 早失败：非法取值在会话开始前就报出来，而不是等到麦克风打开后才发现。
    match args.aec.as_str() {
        "on" | "" | "off" => {}
        other => anyhow::bail!("--aec 只能是 on / off，收到 {other}"),
    }
    // 录制选项打包成一个 Copy 结构：start_recording / finalize_recording 都要用，
    // 传两个 bool 参数会让本来就长的函数签名更难读。
    let record = RecordOptions {
        audio: record_audio,
        mp4: record_mp4,
        segment_bytes: args.record_segment_mb.saturating_mul(1024 * 1024),
        max_total_bytes: args.record_max_total_mb.saturating_mul(1024 * 1024),
    };
    // 帧数与收侧剪贴板策略跨会话累计：拒绝计数要在循环退出后打一行总计。
    let mut tally = SessionTally {
        got: 0,
        policy: args.clipboard_policy,
        rejected: ClipboardRejected::default(),
    };
    let mut attempt: u32 = 0;
    // 第几段会话（重连会 +1）：录制文件名靠它区分，避免第二段覆盖第一段。
    let mut session_index: u32 = 0;
    // 最后一次会话的统计：会话可能重连多次，只留最后一段，避免把不同会话的数字相加
    // （中间的丢帧/缺口属于已结束的连接，混进汇总会让排障方向完全错）。
    let mut last_stats: Option<hrafnspan_client::StatsSnapshot> = None;
    // 六段计时的控制端样本。每次会话开始清零：它描述的是"这一段连接"。
    let mut segments = segments::Segments::default();
    // 断线重连时接过来的录制器（视频 + 音频 + 落点），见 CarriedRecording。
    let mut carried: Option<CarriedRecording> = None;
    // 待发文件队列跨会话保留：连接断了就停在队首，重连后由对端的 .part 认续传。
    let mut upload_plan: Vec<UploadEntry> = build_upload_plan(&args);
    // 跨会话累计：重连不该把前半段的数字抹掉，否则排障时看着像"只收了三十帧"。
    // 顺序 = frames, bytes, gaps, decode_errors, fec_recovered, cursor_updates。
    let mut totals: [u64; 6] = [0; 6];
    let mut sessions: u32 = 0;
    // 控制命令通道在会话之间复用：外壳可以在断开重连期间继续发命令。
    let selection = hrafnspan_client::SessionSelectionHub::default();
    if let Some(target) = &args.windows_session_target {
        anyhow::ensure!(target.len() <= 512, "已保存会话信息过长");
        selection.prefer(serde_json::from_str(target).context("已保存会话信息无效")?);
    }
    if args.windows_session.is_none() && args.ipc_stdin && args.ipc_stdout {
        cfg.session_selector = Some(selection.selector(|update| {
            ipc::status(&serde_json::json!({"windowsSessions":update}).to_string());
        }));
    }
    let mut commands = if args.ipc_stdin {
        info!("已启用 stdin 控制通道（每行一条 JSON 命令）");
        Some(control::spawn_reader_with_routes(
            Some(selection),
            args.fast_input.clone(),
        ))
    } else {
        None
    };

    let mut deferred_commands = std::collections::VecDeque::new();

    // 解码器接续插槽：断线重连时如果尺寸没变，就接着用上一段的解码器。
    // 插槽建在循环外，生命周期跨所有重连。
    let decoder_slot = hrafnspan_client::DecoderSlot::new();
    let mut offline_route: Option<hrafnspan_client::offline::RetainedRoute> = None;

    // 单个候选的尝试上限：局域网握手足够，又不会让一个被防火墙静默丢弃的地址把整轮连接拖到十几秒；每个连接尝试都重新展开候选（换网后第一个常已不在）。
    //
    // 可配：--connect-attempt-ms 优先，其次 HRAFNSPAN_CONNECT_ATTEMPT_MS，最后是 3000ms。
    let attempt_timeout = match args.connect_attempt_ms {
        Some(ms) => Duration::from_millis(ms.clamp(200, 15_000)),
        None => hrafnspan_client::race::attempt_timeout_from_env(3_000),
    };

    // 连接码内部多个候选的并发形态：CLI 显式给了就覆盖，否则读环境变量。
    // 与手机端共用 hrafnspan_client::race::RacePolicy，默认值只有一份，不会出现「桌面默认并行、手机默认串行」这种各长一套的漂移。
    let race_policy = {
        let mut policy = hrafnspan_client::race::RacePolicy::from_env();
        if let Some(text) = args.connect_race.as_deref() {
            match hrafnspan_client::race::RaceMode::parse(text) {
                Some(mode) => policy.mode = mode,
                None => {
                    anyhow::bail!("--connect-race 只能是 stagger / parallel / serial，收到: {text}")
                }
            }
        }
        if let Some(n) = args.connect_race_max {
            policy.max_parallel = n.clamp(1, 8);
        }
        if let Some(ms) = args.connect_stagger_ms {
            policy.stagger = Duration::from_millis(ms.min(5_000));
        }
        info!(
            event = "connect_race_policy",
            mode = policy.mode.as_str(),
            max_parallel = policy.max_parallel,
            stagger_ms = policy.stagger.as_millis() as u64,
            attempt_timeout_ms = attempt_timeout.as_millis() as u64,
            "候选竞速策略（连接码内部并行，路线之间仍按优先级串行）"
        );
        policy
    };

    // 账号下发了 TURN 就按 relay-turn 报路线；媒体路径尚未实现，所以先把配置说清楚。
    let turn_configured = account
        .as_ref()
        .and_then(|acct| acct.relay_config())
        .map(|config| config.mode() == "turn")
        .unwrap_or(false);
    if let Some(config) = account.as_ref().and_then(|acct| acct.relay_config()) {
        account::warn_relay_not_used(config, args.relay.is_some());
    }

    loop {
        args.fps = cfg.fps;
        args.max_kbps = cfg.max_kbps;
        // 连接一开始就报"打算走哪条"：外壳不必等到连上才知道在等哪条路。
        let intent = planned_route(&args, account.is_some(), turn_configured);
        info!(
            event = "session_connect_begin",
            route = intent,
            "开始连接（计划路线）"
        );
        if args.ipc_stdout {
            ipc::status(&serde_json::json!({"state":"connecting","route":intent}).to_string());
        }

        // 三条入口都归到 Planned：连上之后要告诉外壳"实际走了哪条"，
        // 直连也得有答案，否则 IPC 里的 route 会在最常见的场景里缺席。
        let planned: Result<rendezvous::Planned, ConnectError> = if let Some(path) =
            args.offline_offer.as_ref()
        {
            let result = if let Some(route) = &offline_route {
                route.connect(&cfg, None).await
            } else {
                async {
                    let offer = hrafnspan_linkcode::offline::Exchange::read_file(
                        path,
                        hrafnspan_proto::linkcode::now_unix(),
                    )
                    .map_err(|e| ClientError::LinkCode(e.to_string()))?;
                    let bind = if args.physical_only {
                        Some(
                            hrafnspan_punch::physical_iface()
                                .ok_or_else(|| ClientError::NoRoute("找不到可用物理网卡".into()))?
                                .ip,
                        )
                    } else {
                        None
                    };
                    let extra = parse_punch_extra(args.punch_extra.as_deref())
                        .map_err(|error| ClientError::Protocol(error.to_string()))?;
                    let prepared = hrafnspan_client::offline::prepare_with_egress(
                        &cfg,
                        &offer.encode(),
                        args.stun.as_deref().unwrap(),
                        bind,
                        &extra,
                        args.stun_alt.as_deref(),
                    )
                    .await?;
                    prepared.write_return(args.offline_return.as_deref().unwrap())?;
                    if args.ipc_stdout {
                        ipc::status(
                            &serde_json::json!({"offlineReturn":prepared.return_code()})
                                .to_string(),
                        );
                    }
                    info!(
                        event = "offline_return_ready",
                        "回传码已准备，请交给被控端，正在等待双向打洞"
                    );
                    prepared.connect(Duration::from_secs(120)).await
                }
                .await
            };
            match result {
                Ok(client) => {
                    offline_route = client.retained_quic_route();
                    let target = client.connected_target();
                    let fingerprint = client.peer_fingerprint();
                    Ok(rendezvous::Planned {
                        client,
                        route: rendezvous::Route::LinkCode,
                        target,
                        fingerprint,
                    })
                }
                Err(error) if offline_route.is_none() => {
                    Err(ConnectError::Fatal(error.to_string()))
                }
                Err(error) => Err(ConnectError::Client(error)),
            }
        } else if let Some(acct) = &account {
            // 账号模式：建会话拿候选，再按计划拨；给了 --link-code 时它是兜底。
            match acct
                .establish(
                    &cfg,
                    &decoder_slot,
                    args.link_code.as_deref(),
                    args.room.as_deref(),
                    attempt_timeout,
                    &race_policy,
                )
                .await
            {
                Ok(planned) => Ok(planned),
                Err(err) => match err {
                    account::EstablishError::Fatal(message) => {
                        warn!(event = "account_failed", error = %message, "账号会合失败（重试无意义）");
                        Err(ConnectError::Fatal(message))
                    }
                    account::EstablishError::Retry(message) => {
                        warn!(event = "account_retry", error = %message, "账号会合未成功，稍后重试");
                        Err(ConnectError::Retry(message))
                    }
                },
            }
        } else {
            // 非账号模式也走计划：--link-code 是一条候选，直连地址是另一条。
            // 直连地址归类 Cached（RouteKind 里它与局域网发现同属 local）。
            let mut plan = rendezvous::Plan::new();
            match &args.link_code {
                Some(text) => plan.push(rendezvous::Route::LinkCode, text.as_str()),
                None => plan.push(rendezvous::Route::Cached, cfg.connect.as_str()),
            }
            let plan = plan.finish();
            let direct = rendezvous::connect_planned_with_policy(
                &cfg,
                &plan,
                attempt_timeout,
                &decoder_slot,
                &race_policy,
            )
            .await;
            let planned = match (direct, &presence) {
                (Err(primary), Some(presence)) => {
                    let plan = presence.plan(&cfg.connect).await;
                    if plan.is_empty() {
                        Err(primary)
                    } else {
                        if args.ipc_stdout {
                            ipc::status(
                                &serde_json::json!({"state":"connecting","route":"presence"})
                                    .to_string(),
                            );
                        }
                        rendezvous::connect_planned_with_policy(
                            &cfg,
                            &plan,
                            attempt_timeout,
                            &decoder_slot,
                            &race_policy,
                        )
                        .await
                    }
                }
                (direct, _) => direct,
            };
            planned.map_err(ConnectError::Client)
        };

        match planned {
            Ok(planned) => {
                let mut client = planned.client;
                cfg.session_broker = client.uses_session_broker();
                if cfg.session_broker {
                    cfg.tls = hrafnspan_client::TlsMode::Require;
                }
                // 直连重连由外层 rendezvous 循环负责：在 next_event 里内联拨号会被 UI 每 200ms 的轮询取消，高延迟网络下永远拨不完。
                client.set_direct_relink_enabled(false);
                let route = session_route(&args, planned.route, turn_configured);
                info!(
                    event = "session_route",
                    route,
                    media_route = client.route(),
                    target = %planned.target,
                    "本次会话实际生效的连接路线"
                );
                // 连接码的 TOFU 记账放在这里而不是拨号闭包里：账号失败→连接码兜底时
                // 闭包那套写法走不到，两边记账就会不一致。
                if let Some(fingerprint) = planned.fingerprint {
                    record_linkcode_trust(&identity_path, fingerprint, &planned.target);
                }
                attempt = 0;
                info!(decoder = client.decoder_name(), route = route, "会话就绪");
                client.set_cursor_overlay(cursor_overlay);
                if args.ipc_cursor {
                    client.enable_cursor_events();
                    emit_file_event(
                        args.ipc_stdout,
                        &serde_json::json!({"event":"cursor","visible":false}),
                    );
                }
                // 诊断开关：关掉补发，缺口才会真的留在画面上。
                client.set_retransmit_enabled(retransmit_enabled);
                if let Some(kbps) = args.file_rate_kbps {
                    client.set_upload_rate(Some(kbps));
                    info!(kbps, "文件上传已限速");
                }
                if let Some(limit) = args.simulate_upload_drop {
                    // 只在第一段会话生效：诊断开关本来就是为了造一次断链。
                    if sessions == 0 {
                        warn!(
                            bytes = limit,
                            "诊断：上传到该字节数后会主动断开一次（用于验证续传）"
                        );
                        client.set_upload_drop_after(Some(limit));
                    }
                }

                // 剪贴板需要双方都声明能力：对端没声明就干脆不建，省掉无用的轮询线程。
                let clipboard: ClipboardSlot = if clipboard_enabled && client.supports_clipboard() {
                    match hrafnspan_clipboard::create() {
                        Ok(cb) => {
                            info!(backend = cb.name(), "剪贴板同步已就绪");
                            Some(std::sync::Arc::new(std::sync::Mutex::new(
                                ClipboardShared {
                                    cb,
                                    state: hrafnspan_clipboard::SyncState::new(),
                                    images: client.supports_clipboard_image(),
                                },
                            )))
                        }
                        Err(e) => {
                            warn!(error = %e, "剪贴板不可用，本次会话不做剪贴板同步");
                            None
                        }
                    }
                } else {
                    if clipboard_enabled {
                        warn!("被控端未声明剪贴板能力，本次会话不同步剪贴板");
                    }
                    None
                };
                if args.ipc_stdout {
                    // 连上时就带 route：外壳靠它决定「直连/中继/打洞」角标，后面每条 stats 都会重复这个字段，掉线重连也不会漏。
                    // 同时带 deviceName（HelloAck.device_name）：外壳拿它当设备卡片标题，才分得清 192.168.1.7 是哪台机器；旧版被控端不填时是空串，外壳回落显示地址。
                    let presence_id = if matches!(route, "local" | "linkcode")
                        && client.peer_device_id().len() == 16
                        && client.peer_caps() & hrafnspan_proto::message::CAP_NO_AUTH == 0
                        && (cfg.tls != hrafnspan_client::TlsMode::Off
                            || cfg.transport == hrafnspan_client::Transport::Quic)
                    {
                        let mut connected = cfg.clone();
                        connected.connect = planned.target.clone();
                        hrafnspan_client::Client::saved_certificate(&connected).map(|_| {
                            client
                                .peer_device_id()
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        })
                    } else {
                        None
                    };
                    let verified_account_peer = account.is_some()
                        && matches!(
                            planned.route,
                            rendezvous::Route::Account | rendezvous::Route::Relay
                        );
                    let account_display_id = (verified_account_peer
                        && client.peer_device_id().len() == 16
                        && client.peer_caps() & hrafnspan_proto::message::CAP_NO_AUTH == 0)
                        .then(|| {
                            client
                                .peer_device_id()
                                .iter()
                                .map(|byte| format!("{byte:02x}"))
                                .collect::<String>()
                        });
                    let report = serde_json::json!({
                        "state": "connected",
                        "route": route,
                        "deviceName": client.peer_device_name(),
                        "address": planned.target,
                        "transport": if client.transport() == hrafnspan_client::Transport::Quic { "quic" } else { "tcp" },
                        "peerSessionId": client.peer_session_id(),
                        "windowsSession": client.selected_windows_session(),
                        "presenceDeviceId": presence_id,
                        "displayProfileDeviceId": account_display_id.as_ref().or(presence_id.as_ref()),
                    });
                    ipc::status(&report.to_string());
                }

                // 切换显示器要在推流之前：晚一点发也能切，但会先浪费一个解码器实例。
                if let Some(index) = args.output {
                    if client.supports_output_select() {
                        if let Err(e) = client.send_output(index).await {
                            warn!(error = %e, "切换显示器失败");
                        } else {
                            info!(index, "已请求切换采集显示器");
                        }
                    } else {
                        warn!(index, "被控端未声明显示器切换能力，忽略 --output");
                    }
                }

                // 改显示模式也要在推流前：改完采集分辨率会变，先发就能少白等一次重建。
                if let Some(raw) = args.display_mode.as_deref() {
                    if client.supports_display_mode() {
                        match parse_display_mode(raw) {
                            Ok((w, h, refresh)) => {
                                if let Err(e) = client.send_display_mode(w, h, refresh).await {
                                    warn!(error = %e, "请求修改显示模式失败");
                                } else {
                                    info!(
                                        width = w,
                                        height = h,
                                        refresh,
                                        "已请求被控端切换显示模式"
                                    );
                                }
                            }
                            Err(e) => warn!(error = %e, "显示模式参数不合法，忽略 --display-mode"),
                        }
                    } else {
                        warn!(
                            "被控端未声明改显示模式能力（--display-mode off，或采集的是物理屏，改物理屏会让桌面复制失效），忽略 --display-mode"
                        );
                    }
                }

                // 模式表在推流前就要拿到：外壳一打开画质抽屉就要显示真实模式，
                // 等用户点开才请求会先闪一段「加载中」。
                if client.supports_display_modes() {
                    if let Err(e) = client.request_display_modes().await {
                        warn!(error = %e, "请求显示器模式表失败");
                    }
                }

                // 录制在推流真正开始前就挂上：文件传输期间到达的帧也算会话内容。
                // 重连后换一个文件名，否则第二段会话会把第一段覆盖掉（断线前后的画面都很重要）。
                let mut session_record_path: Option<PathBuf> = None;
                if let Some(base) = args.record.clone() {
                    if let Some(carried) = carried.take() {
                        // 上一段是被网络掐断的：录制器直接接回来，文件与索引都不断开。
                        client.adopt_recording(carried.video);
                        if let Some(a) = carried.audio {
                            client.adopt_audio_recording(a);
                        }
                        info!(
                            event = "record_resume",
                            path = %carried.path.display(),
                            session = session_index,
                            "断线重连：继续写同一个录像文件"
                        );
                        session_record_path = Some(carried.path);
                    } else {
                        let path = if session_index == 0 {
                            base.clone()
                        } else {
                            numbered_path(&base, session_index)
                        };
                        start_recording(&mut client, record, &path);
                        // 这一段会话的录制起点交给 run_session：分段时按它在同目录下派生 .pN。
                        session_record_path = Some(path);
                    }
                }
                session_index = session_index.saturating_add(1);

                if let Some(text) = args.send_text.clone() {
                    if client.supports_text_input() {
                        if let Err(e) = client.send_text(text.clone()).await {
                            warn!(error = %e, "文本注入发送失败");
                        } else {
                            info!(
                                event = "text_sent",
                                chars = text.chars().count(),
                                "已发送文本"
                            );
                        }
                    } else {
                        warn!("被控端未声明文本注入能力，忽略 --send-text");
                    }
                }

                // 发文件放在推流主循环之前：传输期间到达的帧本来也没人看，
                // 先把手头的活干完，进入主循环时画面才是连续的。
                let mut interrupted_upload: Option<anyhow::Error> = None;
                if !upload_plan.is_empty() {
                    if !client.supports_file_transfer() {
                        warn!("被控端未声明文件传输能力，跳过发送文件");
                    } else {
                        let total = upload_plan.len();
                        let mut failed = 0u32;
                        // 对端的最终落盘路径：可能因为重名被改名，所以我们不自己拼，
                        // 而是从被控端回报的 FileWritten 里查（协议侧保证紧随 FileResult）。
                        let mut remote_paths: Vec<String> = Vec::new();
                        // 只从队首推进：连接一断就整队留着，重连后从这一份接着传。
                        while let Some(entry) = upload_plan.first().cloned() {
                            let path = entry.path.clone();
                            match send_one_file(&mut client, &entry.path, &entry.dir, entry.tree)
                                .await
                            {
                                Ok(transfer_id) => {
                                    upload_plan.remove(0);
                                    match client.written_path(transfer_id) {
                                        Some(remote) => remote_paths.push(remote.to_string()),
                                        None => debug!(
                                            transfer_id,
                                            "被控端没有回报落盘路径（未声明 CAP_FILE_WRITTEN）"
                                        ),
                                    }
                                }
                                Err(SendFileError::Permanent(e)) => {
                                    upload_plan.remove(0);
                                    failed += 1;
                                    warn!(error = %e, path = %path.display(), "文件发送失败");
                                }
                                Err(SendFileError::Retryable(e)) => {
                                    // 连接没了：这份文件连 .part 一起留着，重连后从 offset 续传。
                                    info!(
                                        event = "file_send_interrupted",
                                        remaining = upload_plan.len(),
                                        error = %e,
                                        "连接中断，剩余文件等重连后续传"
                                    );
                                    interrupted_upload = Some(e);
                                    break;
                                }
                            }
                        }
                        info!(
                            event = "file_send_batch",
                            total,
                            failed,
                            remaining = upload_plan.len(),
                            "批量文件发送结束"
                        );
                        // 把刚送过去的文件写进对端剪贴板：远端用户可以直接在资源管理器里粘贴。
                        // 前提是两边都支持，而且用户没有关掉这个行为（有人不希望远端剪贴板被动）。
                        if remote_files_to_clipboard && !remote_paths.is_empty() {
                            if client.supports_clipboard_files() {
                                match client.send_clipboard_files(remote_paths.clone()).await {
                                    Ok(()) => info!(
                                        event = "clipboard_files_sent",
                                        count = remote_paths.len(),
                                        "已把刚送达的文件写进对端剪贴板"
                                    ),
                                    Err(e) => warn!(error = %e, "写对端剪贴板失败"),
                                }
                            } else {
                                warn!("被控端未声明剪贴板文件能力，跳过写入对端剪贴板");
                            }
                        }
                    }
                }

                // 本段会话开始时的收帧数：下面用它判断「这段真的通了吗」。
                let got_at_segment = tally.got;
                let mut quality = (cfg.fps, cfg.max_kbps);
                let end = match interrupted_upload {
                    // 上传时连接就断了：直接按「连接中断」收场，别进主循环白跑一轮。
                    Some(e) => SessionEnd::Lost(e),
                    None => {
                        segments.clear();
                        run_session(
                            &mut client,
                            &args,
                            &mut quality,
                            route,
                            &mut presenter,
                            &mut tally,
                            &clipboard,
                            &mut commands,
                            &mut deferred_commands,
                            Recording {
                                opts: record,
                                base: session_record_path.clone(),
                            },
                            &mut segments,
                        )
                        .await
                    }
                };
                cfg.fps = quality.0;
                cfg.max_kbps = quality.1;
                args.fps = quality.0;
                args.max_kbps = quality.1;
                // 连接是被掐断的、而且还会重连：录制不停，把录制器带到下一段会话。
                // 只有「这段会话真的结束」时才收尾写索引 / 导出 MP4。
                let resume_next = matches!(end, SessionEnd::Lost(_))
                    && args.reconnect
                    && !(args.frames > 0 && tally.got >= args.frames)
                    && client.recording();
                if resume_next {
                    if let (Some(video), Some(path)) =
                        (client.take_recording(), session_record_path.clone())
                    {
                        let audio = client.take_audio_recording();
                        info!(
                            event = "record_carry",
                            path = %path.display(),
                            "连接中断但录制继续：重连后写同一个文件"
                        );
                        carried = Some(CarriedRecording { video, audio, path });
                    } else {
                        finalize_recording(&mut client, record);
                    }
                } else {
                    finalize_recording(&mut client, record);
                }
                // 先把解码器交还插槽再挂断：重连时能省掉一次初始化（尺寸没变的话）。
                client.park_decoder();
                client.shutdown().await;
                let s = client.stats();
                sessions = sessions.saturating_add(1);
                totals[0] = totals[0].saturating_add(s.frames);
                totals[1] = totals[1].saturating_add(s.bytes);
                totals[2] = totals[2].saturating_add(s.gaps);
                totals[3] = totals[3].saturating_add(s.decode_errors);
                totals[4] = totals[4].saturating_add(s.fec_recovered);
                totals[5] = totals[5].saturating_add(s.cursor_updates);
                last_stats = Some(s);
                // 这一段真的收到了帧 = 链路通过，连续失败计数归零；只有「连上了却一帧都没来」才继续累计，
                // 否则被控端半死半活时计数永远攒不满，又退回成无限重连。
                if tally.got > got_at_segment {
                    attempt = 0;
                }
                info!(
                    total_frames = s.frames,
                    total_bytes = s.bytes,
                    avg_frame_bytes = s.avg_frame_bytes,
                    gaps = s.gaps,
                    reorder_dropped = s.reorder_dropped,
                    decode_errors = s.decode_errors,
                    "会话结束"
                );
                // 收侧策略真的拦下了东西才打这一行：没开策略的会话不该多出噪声。
                if tally.rejected.total() > 0 {
                    info!(
                        event = "clipboard_rejected_total",
                        text = tally.rejected.text,
                        image = tally.rejected.image,
                        files = tally.rejected.files,
                        "收侧策略拒绝了远端剪贴板写入"
                    );
                }
                if args.ipc_stdout {
                    let report = serde_json::json!({
                        "state": "disconnected",
                        "route": route,
                    });
                    ipc::status(&report.to_string());
                }
                match end {
                    SessionEnd::Suspended => {
                        if wait_or_stop(&mut commands, None, &mut cfg).await {
                            break;
                        }
                        attempt = 0;
                        continue;
                    }
                    SessionEnd::Restart(codec) => {
                        if let Some(codec) = codec {
                            cfg.codec = codec;
                        }
                        match settle_restart(&mut commands, &mut cfg, &mut deferred_commands).await
                        {
                            RestartAction::Stop => break,
                            RestartAction::Suspend => {
                                if wait_or_stop(&mut commands, None, &mut cfg).await {
                                    break;
                                }
                            }
                            RestartAction::Connect => {}
                        }
                        attempt = 0;
                        continue;
                    }
                    SessionEnd::Done => break,
                    SessionEnd::Lost(e) => warn!(error = %e, "连接中断"),
                    SessionEnd::Kicked(after) => {
                        warn!(
                            retry_after_sec = after,
                            "被控端结束了本次会话（本机面板要求断开），不再自动重连"
                        );
                        if args.ipc_stdout {
                            let report = serde_json::json!({
                                "state": "error",
                                "route": route,
                                "message": if after > 0 {
                                    format!("被控端断开了本次会话，建议 {after} 秒后再试")
                                } else {
                                    "被控端断开了本次会话".to_string()
                                },
                            });
                            ipc::status(&report.to_string());
                        }
                        break;
                    }
                }
            }
            Err(e) => {
                // 中继回退已经在 account::establish 里真实尝试过：成功时本轮根本走不到这里，
                // 失败原因由它拼进 message（"…；中继：<原因>"），这里不再重复诊断。
                let message = e.to_string();
                if e.is_fatal() {
                    warn!(error = %e, "连接失败（该错误重试无意义）");
                    // 致命错误必须把原因交给外壳：配对码错误 / 设备被拒绝这些情况，
                    // 没有文字说明时用户只会看到画面一直黑着，无从判断该改什么。
                    if args.ipc_stdout {
                        // 失败时路线仍是账号（中继只是它的回退），原因在 message 里。
                        let report = serde_json::json!({
                            "state": "error",
                            "route": intent,
                            "message": message,
                        });
                        ipc::status(&report.to_string());
                    }
                    return Err(anyhow::anyhow!("{e}"));
                }
                warn!(error = %e, "连接失败");
                if args.ipc_stdout {
                    // 还会重连时只报告"仍在尝试"；不会再试（--reconnect false）则必须
                    // 把原因交出去，否则外壳只能看到一条永远 connecting 的状态。
                    let report = if args.reconnect {
                        serde_json::json!({
                            "state": "connecting",
                            "route": intent,
                        })
                    } else {
                        serde_json::json!({
                            "state": "error",
                            "route": intent,
                            "message": message,
                        })
                    };
                    ipc::status(&report.to_string());
                }
            }
        }

        if !args.reconnect {
            break;
        }
        if args.frames > 0 && tally.got >= args.frames {
            break;
        }
        let delay = backoff_ms(attempt, args.reconnect_max_ms);
        attempt = attempt.saturating_add(1);
        if reconnect_give_up(attempt, args.reconnect_max_attempts) {
            // 放弃必须留下能自证的一行：否则「对方没了」和「我们自己卡住」在脚本里长得一样，
            // 只能靠 90 秒超时收场——2026-11-28 的两个用例就是这么误判的。
            warn!(
                event = "reconnect_give_up",
                attempts = attempt,
                max_attempts = args.reconnect_max_attempts,
                "连续重连失败达到上限，放弃重连并正常退出"
            );
            if args.ipc_stdout {
                ipc::status(
                    &serde_json::json!({
                        "state": "error",
                        "route": intent,
                        "message": "与被控端的连接连续中断，已放弃重连",
                    })
                    .to_string(),
                );
            }
            break;
        }
        info!(delay_ms = delay, attempt, "准备重连");
        if wait_or_stop(&mut commands, Some(delay), &mut cfg).await {
            break;
        }
    }

    // 最后一次重连失败 / 用户主动停：手里还攥着录制器，必须收尾，
    // 否则文件没有索引，MP4 也导不出来。
    if let Some(left) = carried.take() {
        finalize_parts(left.video, left.audio, record);
    }

    if let Some(path) = &args.stats_json {
        if let Some(s) = last_stats {
            // frames/bytes/gaps 等是**跨会话累计**（重连不清零）；jitter/rtt/segments 只描述**最后一段会话**。
            // segments 六段：capture/encode 被控端每秒上报的单帧均值（在帧头 capture_ts 之前）、net capture_ts→到达、decode 到达→解码完成、sharemem 写命名共享内存的那一次拷贝、present 净呈现开销、e2e = net+decode+present。
            let shm = segments.sharemem.spread();
            let pres_net = segments.present.spread();
            let pres_total = segments.present_total.spread();
            let (_, lat_e2e, lat_sink) = active_latency(&s.latency);
            let agent = segments.agent;
            let report = serde_json::json!({
                "version": 2,
                "sessions": sessions,
                "frames": totals[0],
                "bytes": totals[1],
                "avg_frame_bytes": totals[1].checked_div(totals[0]).unwrap_or(0),
                "gaps": totals[2],
                "decode_errors": totals[3],
                "jitter_us": s.jitter_us,
                "rtt_us": s.rtt_us,
                "fec_recovered": totals[4],
                "cursor_updates": totals[5],
                "segments": {
                    "sink": lat_sink,
                    // 被控端两段只有每秒均值，没有逐帧样本：分位字段不适用。
                    "capture": {
                        "avg_us": agent.capture_avg_us(),
                        "last_us": agent.capture_us,
                        "max_us": agent.capture_max_us,
                        "reports": agent.reports,
                    },
                    "encode": {
                        "avg_us": agent.encode_avg_us(),
                        "last_us": agent.encode_us,
                        "max_us": agent.encode_max_us,
                        "reports": agent.reports,
                    },
                    "net": spread_json(&s.latency.net),
                    "decode": spread_json(&s.latency.decode),
                    "sharemem": spread_json(&shm),
                    "present": spread_json(&pres_net),
                    // 含拷贝的呈现总量：和每秒日志里的 pres_p50/p95 同口径。
                    "present_total": spread_json(&pres_total),
                    "e2e": spread_json(&lat_e2e),
                },
            });
            if let Err(e) = std::fs::write(path, report.to_string()) {
                warn!(error = %e, path = %path.display(), "统计报告写入失败");
            } else {
                info!(path = %path.display(), "统计报告已写入");
            }
        } else {
            warn!("本次没有建立过会话，未写统计报告");
        }
    }

    info!(event = "exit", "主循环结束，准备退出进程");
    // 一次会话都没建立起来就「正常返回」会让调用方以为成功：配对码错（--reconnect false 时不再重试）会因此变成退出码 0，脚本据此判定「错码居然通过鉴权」。所以这里必须报错退出。
    if sessions == 0 {
        anyhow::bail!("本次没有成功建立会话");
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn mouse_command_wakes_a_session_without_video() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut commands = Some(rx);
        let mut deferred = std::collections::VecDeque::new();
        tx.try_send(control::Command::Input {
            event: control::InputPayload::Move { x: 8, y: 9 },
        })
        .unwrap();
        let work = tokio::time::timeout(
            Duration::from_millis(100),
            wait_session_work(
                std::future::pending::<()>(),
                &mut commands,
                &mut deferred,
                Duration::from_secs(60),
            ),
        )
        .await
        .expect("input must not wait for a video frame or polling timeout");
        assert!(matches!(work, SessionWork::Commands));
        assert_eq!(deferred.len(), 1);
    }

    #[test]
    fn drag_coalesces_positions_without_crossing_button_edges() {
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let mut deferred = std::collections::VecDeque::new();
        for x in 0..50 {
            tx.try_send(control::Command::Input {
                event: control::InputPayload::Move { x, y: 0 },
            })
            .unwrap();
        }
        tx.try_send(control::Command::Input {
            event: control::InputPayload::Down {
                button: 0,
                x: 49,
                y: 0,
            },
        })
        .unwrap();
        tx.try_send(control::Command::Input {
            event: control::InputPayload::Move { x: 60, y: 0 },
        })
        .unwrap();
        tx.try_send(control::Command::Input {
            event: control::InputPayload::Up {
                button: 0,
                x: 60,
                y: 0,
            },
        })
        .unwrap();
        assert!(matches!(
            next_live_command(&mut rx, &mut deferred),
            Some(control::Command::Input {
                event: control::InputPayload::Move { x: 49, .. }
            })
        ));
        assert!(matches!(
            next_live_command(&mut rx, &mut deferred),
            Some(control::Command::Input {
                event: control::InputPayload::Down { .. }
            })
        ));
        assert!(matches!(
            next_live_command(&mut rx, &mut deferred),
            Some(control::Command::Input {
                event: control::InputPayload::Move { x: 60, .. }
            })
        ));
        assert!(matches!(
            next_live_command(&mut rx, &mut deferred),
            Some(control::Command::Input {
                event: control::InputPayload::Up { .. }
            })
        ));
    }

    #[tokio::test]
    async fn closed_input_channel_does_not_spin() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        drop(tx);
        let work = wait_session_work(
            std::future::pending::<()>(),
            &mut Some(rx),
            &mut std::collections::VecDeque::new(),
            Duration::from_secs(60),
        )
        .await;
        assert!(matches!(work, SessionWork::Closed));
    }

    use super::*;

    /// 候选全连不上是可重试的（先起控制端、后起被控端），协议/鉴权错误才是致命的。
    #[test]
    fn all_candidates_failed_is_retryable() {
        use hrafnspan_client::ClientError;
        assert!(!fatal_connect_error(&ClientError::NoRoute(
            "所有候选都没连上（共 1 条）：cached:127.0.0.1:9708：拒绝连接".to_string()
        )));
        assert!(fatal_connect_error(&ClientError::Protocol(
            "对端身份不符".to_string()
        )));
        assert!(fatal_connect_error(&ClientError::Auth(
            "配对码错误".to_string()
        )));
    }

    /// 连续失败到上限就放弃，0 表示不限：边界必须钉住。
    /// 没有这条，「被控端静默消失」会退回成无限重连，脚本只能靠 90 秒超时判 FAIL。
    #[test]
    fn reconnect_gives_up_at_the_limit() {
        // 还没到上限：继续重试。
        assert!(!reconnect_give_up(1, 10));
        assert!(!reconnect_give_up(9, 10));
        assert!(reconnect_give_up(10, 10));
        assert!(reconnect_give_up(11, 10));
        // 0 = 不限（旧行为：一直重试到用户停）。
        assert!(!reconnect_give_up(0, 0));
        assert!(!reconnect_give_up(u32::MAX, 0));
        // 上限 1 = 第一次失败就放弃。
        assert!(!reconnect_give_up(0, 1));
        assert!(reconnect_give_up(1, 1));
    }

    /// 外壳按 `{"cmd": ...}` 下发命令；未知命令只记日志、不报错，
    /// 所以字段名或命令名一旦写错就是**静默失效**。这条契约必须用测试钉住。
    #[tokio::test]
    async fn restart_coalesces_codec_changes_and_latest_quality() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut commands = Some(rx);
        let mut cfg = ClientConfig::default();
        for codec in ["hevc", "h264", "hevc"] {
            tx.try_send(control::Command::Reconnect {
                codec: Some(codec.into()),
            })
            .unwrap();
        }
        tx.try_send(control::Command::SetBitrate { kbps: 2500 })
            .unwrap();
        tx.try_send(control::Command::SetFps { fps: 24 }).unwrap();
        let mut deferred = std::collections::VecDeque::new();
        tx.try_send(control::Command::DisplayModes).unwrap();
        tx.try_send(control::Command::Volume { level: 50 }).unwrap();
        assert_eq!(
            settle_restart(&mut commands, &mut cfg, &mut deferred).await,
            RestartAction::Connect
        );
        assert_eq!(cfg.codec, CodecId::H265AnnexB);
        assert_eq!(cfg.max_kbps, 2500);
        assert_eq!(cfg.fps, 24);
        assert!(commands.as_mut().unwrap().try_recv().is_err());
        assert!(matches!(
            deferred.pop_front(),
            Some(control::Command::DisplayModes)
        ));
        assert!(matches!(
            deferred.pop_front(),
            Some(control::Command::Volume { level: 50 })
        ));
    }

    #[tokio::test]
    async fn restart_honors_stop_disconnect_and_closed_pipe() {
        for (command, expected) in [
            (Some(control::Command::Stop), RestartAction::Stop),
            (Some(control::Command::Disconnect), RestartAction::Suspend),
            (None, RestartAction::Stop),
        ] {
            let (tx, rx) = tokio::sync::mpsc::channel(64);
            if let Some(command) = command {
                tx.try_send(command).unwrap();
            }
            drop(tx);
            assert_eq!(
                settle_restart(
                    &mut Some(rx),
                    &mut ClientConfig::default(),
                    &mut std::collections::VecDeque::new()
                )
                .await,
                expected
            );
        }
    }

    #[tokio::test]
    async fn reconnect_command_changes_codec_and_interrupts_backoff() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let command: control::Command =
            serde_json::from_str(r#"{"cmd":"reconnect","codec":"h265"}"#).unwrap();
        tx.try_send(command).unwrap();
        let mut commands = Some(rx);
        let mut cfg = ClientConfig::default();
        let stopped = tokio::time::timeout(
            Duration::from_secs(1),
            wait_or_stop(&mut commands, Some(60_000), &mut cfg),
        )
        .await
        .expect("manual reconnect must interrupt backoff");
        assert!(!stopped);
        assert_eq!(cfg.codec, CodecId::H265AnnexB);
    }

    #[tokio::test]
    async fn reconnect_without_codec_preserves_codec_and_invalid_codec_allows_stop() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        tx.try_send(serde_json::from_str(r#"{"cmd":"reconnect"}"#).unwrap())
            .unwrap();
        let mut commands = Some(rx);
        let mut cfg = ClientConfig {
            codec: CodecId::H265AnnexB,
            ..ClientConfig::default()
        };
        assert!(!wait_or_stop(&mut commands, Some(60_000), &mut cfg).await);
        assert_eq!(cfg.codec, CodecId::H265AnnexB);
        tx.try_send(control::Command::Reconnect {
            codec: Some("invalid".into()),
        })
        .unwrap();
        tx.try_send(control::Command::Stop).unwrap();
        assert!(wait_or_stop(&mut commands, Some(60_000), &mut cfg).await);
        assert_eq!(cfg.codec, CodecId::H265AnnexB);
    }

    #[tokio::test]
    async fn suspended_session_waits_for_resume_and_applies_quality() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        let mut commands = Some(rx);
        let mut cfg = ClientConfig::default();
        let mut waiting = Box::pin(wait_or_stop(&mut commands, None, &mut cfg));
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut waiting)
                .await
                .is_err()
        );
        tx.try_send(control::Command::SetFps { fps: 30 }).unwrap();
        tx.try_send(control::Command::SetBitrate { kbps: 4000 })
            .unwrap();
        tx.try_send(control::Command::Reconnect { codec: None })
            .unwrap();
        assert!(!waiting.await);
        assert_eq!(cfg.fps, 30);
        assert_eq!(cfg.max_kbps, 4000);
    }

    #[tokio::test]
    async fn suspended_session_stops_when_its_command_pipe_closes() {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        drop(tx);
        let mut commands = Some(rx);
        assert!(wait_or_stop(&mut commands, None, &mut ClientConfig::default()).await);
    }

    #[test]
    fn display_mode_commands_parse_from_shell_json() {
        let request: control::Command =
            serde_json::from_str(r#"{"cmd":"display_modes"}"#).expect("display_modes 必须能被解析");
        assert!(matches!(request, control::Command::DisplayModes));

        let set: control::Command = serde_json::from_str(
            r#"{"cmd":"set_display_mode","output":1,"width":1280,"height":720,"refresh_hz":60}"#,
        )
        .expect("set_display_mode 必须能被解析");
        match set {
            control::Command::SetDisplayMode {
                output,
                width,
                height,
                refresh_hz,
                follow_controller: false,
            } => assert_eq!((output, width, height, refresh_hz), (1, 1280, 720, 60)),
            other => panic!("期望 SetDisplayMode，实际 {other:?}"),
        }
    }

    /// 状态行是外壳唯一的真实数据源：字段名改了界面就会显示 0，必须钉住。
    #[test]
    fn display_modes_json_keeps_the_real_fields() {
        let m = hrafnspan_proto::DisplayModes::new(vec![hrafnspan_proto::OutputModes::new(
            2,
            hrafnspan_proto::DisplayModeEntry::new(1280, 720, 60),
            vec![hrafnspan_proto::DisplayModeEntry::new(1280, 720, 60)],
        )]);
        let v = display_modes_json(&m);
        assert_eq!(v[0]["index"], 2);
        assert_eq!(v[0]["current"], "1280x720@60");
        assert_eq!(v[0]["modes"][0]["label"], "1280x720@60");
        assert_eq!(v[0]["modes"][0]["refresh"], 60);
    }

    /// 状态行里模式表的最终形状：外壳（ViewerBridge）按这个结构解析，改字段名就是破坏契约。
    #[test]
    fn display_modes_json_fits_the_status_shape() {
        let m = hrafnspan_proto::DisplayModes::new(vec![hrafnspan_proto::OutputModes::new(
            0,
            hrafnspan_proto::DisplayModeEntry::new(1280, 720, 60),
            vec![hrafnspan_proto::DisplayModeEntry::new(1280, 720, 60)],
        )]);
        let status = serde_json::json!({
            "jitterUs": 4200u64,
            "displayModes": display_modes_json(&m),
        });
        assert_eq!(status["jitterUs"], 4200);
        assert_eq!(status["displayModes"][0]["current"], "1280x720@60");
        assert_eq!(
            status["displayModes"][0]["modes"][0]["label"],
            "1280x720@60"
        );
    }

    #[test]
    fn wildcard_matches_common_patterns() {
        assert!(wildcard_match("*.log", "a.log"));
        assert!(wildcard_match("*.log", ".log"));
        assert!(!wildcard_match("*.log", "a.txt"));
        assert!(wildcard_match("a?c.txt", "abc.txt"));
        assert!(!wildcard_match("a?c.txt", "ac.txt"));
        assert!(wildcard_match("*", "anything"));
        assert!(wildcard_match("report-*", "report-2026-11.pdf"));
        assert!(!wildcard_match("report-*", "summary-2026.pdf"));
        // * 要能吃住中间的任意字符
        assert!(wildcard_match("a*b*c", "aXXbYYc"));
        assert!(!wildcard_match("a*b*c", "aXXbYY"));
    }

    #[test]
    fn segment_names_do_not_collide_with_session_numbering() {
        let base = std::path::Path::new("dir/rec.h264");
        // 第 1 片就是 base 本身；之后是 .p2 / .p3，与"第 N 段会话"的 -2 分开命名空间。
        assert_eq!(
            segment_path(base, 2),
            std::path::PathBuf::from("dir/rec.p2.h264")
        );
        assert_eq!(
            segment_path(base, 3),
            std::path::PathBuf::from("dir/rec.p3.h264")
        );
        assert_ne!(segment_path(base, 2), numbered_path(base, 1));
    }

    #[test]
    fn prune_removes_oldest_and_keeps_newest() {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-prune-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let base = dir.join("rec.h264");
        // 三片各 10 字节，外加一个"别人的文件"（名字不同，绝不能被删）。
        for (name, at) in [("rec.h264", 1u64), ("rec.p2.h264", 2), ("rec.p3.h264", 3)] {
            let path = dir.join(name);
            std::fs::write(&path, vec![0u8; 10]).expect("写文件");
            // 修改时间决定删除顺序，必须真的拉开（同一秒内的 mtime 排序不稳定）。
            let when = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(at * 60);
            set_modified(&path, when);
        }
        std::fs::write(dir.join("other.h264"), vec![0u8; 10]).expect("写别人的文件");

        // 配额 20 字节：三片共 30 字节，删掉最旧的一片正好降到 20（不再超过配额）。
        let (removed, freed) = prune_recordings(&base, 20);
        assert_eq!(removed, 1, "只该删最旧的一片");
        assert_eq!(freed, 10);
        assert!(!dir.join("rec.h264").exists(), "最旧的一片应当被删掉");
        assert!(dir.join("rec.p2.h264").exists());
        assert!(dir.join("rec.p3.h264").exists(), "正在写的最新一片永不删除");
        assert!(
            dir.join("other.h264").exists(),
            "不属于本家族的文件必须原样保留"
        );

        // 配额 0 = 不清理。
        assert_eq!(prune_recordings(&base, 0), (0, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 设文件修改时间（Windows 用 SetFileTime 太重，这里用 filetime 的等价手段：
    /// std 没有 API，借助 OpenOptions + 时间戳只能到整秒——测试里用旧时间即可）。
    fn set_modified(path: &std::path::Path, when: std::time::SystemTime) {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .expect("打开文件");
        file.set_modified(when).expect("设置修改时间");
    }
    #[test]
    fn wildcard_treats_separator_like_any_char() {
        // * 不区分路径分隔符，所以调用方只把单个文件名交给它（见 expand_glob）；
        // 若把整条路径传进来，*.log 会把子目录里的日志也算进来。
        assert!(wildcard_match("*.log", "sub/a.log"));
    }
    fn upload_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "hrafnspan-upload-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    #[test]
    fn upload_commands_parse_json_and_plain_text() {
        let json = control::Command::parse(r#"{"cmd":"send_tree","path":"C:\\资料 夹\\项目"}"#)
            .expect("非空行")
            .expect("合法 JSON");
        match json {
            control::Command::SendTree { path } => {
                assert_eq!(path, r"C:\资料 夹\项目");
            }
            other => panic!("期望 SendTree，实际 {other:?}"),
        }

        // 纯文本：路径取前缀之后的整段，空格不能被截断。
        let plain = control::Command::parse(r"send-file C:\my dir\中文 名.txt")
            .expect("非空行")
            .expect("合法命令");
        match plain {
            control::Command::SendFile { path } => {
                assert_eq!(path, r"C:\my dir\中文 名.txt");
            }
            other => panic!("期望 SendFile，实际 {other:?}"),
        }
        let tree = control::Command::parse(r"send-tree D:\照片 集")
            .expect("非空行")
            .expect("合法命令");
        assert!(matches!(tree, control::Command::SendTree { .. }));
        let cancel = control::Command::parse("cancel-transfer")
            .expect("非空行")
            .expect("合法命令");
        assert!(matches!(cancel, control::Command::CancelTransfer));

        // JSON 拼错不能静默当成未知命令丢掉：要返回 Err 供日志使用。
        assert!(control::Command::parse(r#"{"cmd":"send_tree"}"#)
            .expect("非空行")
            .is_err());
    }

    #[test]
    fn upload_progress_throttle_is_200ms_or_5_percent() {
        let base = std::time::Instant::now();
        // 不到 200 ms、百分比也只走了 2 个点：先攒着，不刷屏。
        assert!(!progress_due(Duration::from_millis(199), 2, 100, 0, 0, 2));
        assert!(progress_due(Duration::from_millis(200), 2, 100, 0, 0, 2));
        // 时间没到但百分比跳了 5 个点：也要报，否则慢速链路会显得卡住。
        assert!(progress_due(Duration::from_millis(20), 55, 100, 50, 50, 55));
        assert!(!progress_due(
            Duration::from_millis(20),
            52,
            100,
            50,
            50,
            52
        ));
        // 最后一块必须报 100%。
        assert!(progress_due(
            Duration::from_millis(10),
            100,
            100,
            99,
            99,
            100
        ));
        let _ = base;
    }

    #[test]
    fn upload_events_have_the_documented_shape() {
        let begin = file_begin_event("报告 final.pdf", 4096);
        assert_eq!(begin["event"], "file_begin");
        assert_eq!(begin["name"], "报告 final.pdf");
        assert_eq!(begin["total"], 4096);

        let progress = file_progress_event(2048, 4096, 800);
        assert_eq!(progress["event"], "file_progress");
        assert_eq!(progress["sent"], 2048);
        assert_eq!(progress["total"], 4096);
        assert_eq!(progress["kbps"], 800);

        let done = file_done_event(true, "", std::path::Path::new(r"C:\a b\x.txt"));
        assert_eq!(done["event"], "file_done");
        assert_eq!(done["ok"], true);
        assert_eq!(done["error"], "");
        assert_eq!(done["path"], r"C:\a b\x.txt");
    }

    #[test]
    fn upload_request_rejects_bad_paths_and_oversize() {
        assert_eq!(upload_size_rejection(2 * 1024 * 1024 * 1024), None);
        let over = upload_size_rejection(2 * 1024 * 1024 * 1024 + 1).expect("必须拒绝");
        assert!(over.contains("2 GiB"), "{over}");

        let relative = expand_upload_request("relative.txt", false).unwrap_err();
        assert!(relative.contains("绝对路径"), "{relative}");
        let missing =
            expand_upload_request(r"C:\definitely-missing-upload-x.txt", false).unwrap_err();
        assert!(missing.contains("读不到"), "{missing}");

        let dir = upload_temp_dir("reject-dir");
        let as_file = expand_upload_request(&dir.display().to_string(), false).unwrap_err();
        assert!(as_file.contains("需要普通文件"), "{as_file}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn upload_tree_keeps_relative_dirs_and_names_with_spaces() {
        let root = upload_temp_dir("tree");
        std::fs::create_dir_all(root.join("子目录")).expect("建子目录");
        std::fs::write(root.join("a.txt"), b"a").expect("写 a");
        std::fs::write(root.join("子目录").join("中文 名.txt"), b"b").expect("写中文文件");

        let (entries, rejected) =
            expand_upload_request(&root.display().to_string(), true).expect("目录应能展开");
        assert!(rejected.is_empty(), "没有超限文件");
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.tree));
        assert!(
            entries
                .iter()
                .any(|e| e.dir == "子目录" && e.path.ends_with("中文 名.txt")),
            "相对目录必须保留：{:?}",
            entries.iter().map(|e| &e.dir).collect::<Vec<_>>()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn upload_tree_skips_symlinks() {
        let root = upload_temp_dir("symlink");
        std::fs::write(root.join("real.txt"), b"real").expect("写文件");
        std::os::unix::fs::symlink(root.join("real.txt"), root.join("link.txt"))
            .expect("建符号链接");
        let (entries, _) =
            expand_upload_request(&root.display().to_string(), true).expect("目录应能展开");
        assert_eq!(entries.len(), 1, "符号链接必须跳过");
        assert!(entries[0].path.ends_with("real.txt"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn empty_tree_request_reports_reason() {
        // 拖一个空目录进来：展开后 0 个文件、0 个逐文件失败，也必须给出「目录为空」的 file_done 原因，否则外壳一根事件都收不到。
        let root = upload_temp_dir("empty-tree");
        let (entries, rejected) =
            expand_upload_request(&root.display().to_string(), true).expect("空目录应能展开");
        assert!(entries.is_empty(), "空目录没有待发文件");
        assert!(rejected.is_empty(), "空目录没有逐文件失败");
        let reason = empty_request_reason(true, rejected.len()).expect("必须给出失败原因");
        assert!(reason.contains("目录"), "原因要说明是目录为空：{reason}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejected_files_suppress_extra_failure_event() {
        // 目录里的文件都被拒时已经逐条报过 file_done，不能再补一条总失败：
        // 否则外壳会显示"1 个失败 + 1 个失败"这种自相矛盾的计数。
        assert!(empty_request_reason(true, 2).is_none());
        assert!(empty_request_reason(true, 0).is_some());
        assert!(empty_request_reason(false, 0).is_some());
    }

    #[test]
    fn cancel_clears_queue_and_reports_once() {
        let mut active = Some(ActiveUpload {
            transfer_id: 7,
            path: PathBuf::from(r"C:\x\big.bin"),
            name: "big.bin".to_string(),
            total: 10,
            started: std::time::Instant::now(),
            last_emit: std::time::Instant::now(),
            last_sent: 1,
            last_percent: 10,
            canceled: false,
        });
        let mut queue = std::collections::VecDeque::from(vec![UploadEntry {
            path: PathBuf::from(r"C:\x\next.bin"),
            dir: String::new(),
            tree: false,
        }]);
        assert!(cancel_active_upload(&mut active, &mut queue, false));
        assert!(queue.is_empty(), "取消当前项要清空后续队列");
        assert!(active.as_ref().expect("仍占着通道").canceled);
        // 再取消一次是幂等的：不会再报一条 file_done。
        assert!(cancel_active_upload(&mut active, &mut queue, false));
        let event = file_done_event(
            false,
            "已取消当前发送（发送端没有取消帧，接收端可能已收到部分文件）",
            std::path::Path::new(r"C:\x\big.bin"),
        );
        assert_eq!(event["ok"], false);
        assert!(event["error"].as_str().unwrap().contains("已取消"));
    }
}
#[cfg(test)]
mod clipboard_policy_tests {
    use super::{ClipboardPolicy, ClipboardRejected};

    #[test]
    fn default_accepts_everything() {
        // 默认值必须与引入策略之前的行为完全一致，否则升级会悄悄改变用户的使用习惯。
        let p = ClipboardPolicy::default();
        assert!(p.text && p.image && p.files);
        assert!(!p.is_restrictive());
    }

    #[test]
    fn master_switch_off_rejects_all_three() {
        let p = ClipboardPolicy::from_switches(false, true, true);
        assert!(!p.text && !p.image && !p.files);
        assert!(p.is_restrictive());
    }

    #[test]
    fn per_kind_switches_only_touch_their_own_kind() {
        let p = ClipboardPolicy::from_switches(true, false, true);
        assert!(p.text);
        assert!(!p.image);
        assert!(p.files);
        assert!(p.is_restrictive());

        let q = ClipboardPolicy::from_switches(true, true, false);
        assert!(q.text && q.image);
        assert!(!q.files);
    }

    #[test]
    fn reject_counters_add_up() {
        let mut r = ClipboardRejected::default();
        assert_eq!(r.total(), 0);
        r.text += 2;
        r.image += 1;
        assert_eq!(r.total(), 3);
    }

    #[test]
    fn describe_lists_all_three_kinds() {
        let d = ClipboardPolicy::from_switches(true, false, true).describe();
        assert_eq!(d, "text=true image=false files=true");
    }
}

#[cfg(test)]
mod account_punch_settings_tests {
    use super::*;
    #[test]
    fn account_settings_reach_udp_preparation() {
        let args = Args::try_parse_from([
            "viewer",
            "--account-session",
            "--account-target",
            "device",
            "--stun",
            "stun.example.com:3478",
            "--stun-alt",
            "alternate.example.com:3478",
            "--physical-only",
            "--punch-extra",
            "203.0.113.5#nat3",
        ])
        .unwrap();
        let cfg = build_punch_config(&args, None).unwrap().unwrap();
        assert_eq!(cfg.stun.as_deref(), Some("stun.example.com:3478"));
        assert_eq!(cfg.stun_alt.as_deref(), Some("alternate.example.com:3478"));
        assert!(cfg.physical_only);
        assert_eq!(cfg.extra.len(), 1);
    }
    #[test]
    fn account_physical_only_works_without_explicit_stun() {
        let args = Args::try_parse_from([
            "viewer",
            "--account-session",
            "--account-target",
            "device",
            "--physical-only",
        ])
        .unwrap();
        let cfg = build_punch_config(&args, None).unwrap().unwrap();
        assert!(cfg.physical_only);
        assert_eq!(
            cfg.stun.as_deref(),
            Some(hrafnspan_punch::invitation::ACCOUNT_STUN)
        );
    }
    #[test]
    fn plain_direct_connection_still_rejects_irrelevant_stun() {
        let args = Args::try_parse_from([
            "viewer",
            "--connect",
            "127.0.0.1:9500",
            "--stun",
            "example.com:3478",
        ])
        .unwrap();
        assert!(build_punch_config(&args, None).is_err());
    }
}
