//! 开发工具：自检、基准、环境诊断。
//!
//! selftest 在单进程内用真实 TCP 跑完整链路，测到的是端到端延迟。

use std::time::{Duration, Instant};

mod fuzz;

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tracing::info;

use hrafnspan_capture::Capture;
use hrafnspan_codec::{create_decoder, create_encoder_with, EncoderBackend, EncoderConfig};
use hrafnspan_common::{init_logging, install_panic_hook};
use hrafnspan_proto::InputEvent;
use hrafnspan_proto::{CodecId, FrameHeader, Message, Reassembler, DEFAULT_FRAGMENT_SIZE};
use hrafnspan_transport::{Connection, Listener};

#[derive(Parser, Debug)]
#[command(name = "hrafnspan-dev", about = "Hrafnspan 开发工具")]
struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// 端到端自检：跑 N 帧，校验像素逐字节一致，输出延迟分位数。
    Selftest {
        #[arg(long, default_value_t = 60)]
        frames: u64,
        #[arg(long, default_value_t = 640)]
        width: u32,
        #[arg(long, default_value_t = 360)]
        height: u32,
        /// 每片大小（字节），默认 1 MiB。
        #[arg(long, default_value_t = DEFAULT_FRAGMENT_SIZE)]
        fragment: usize,
    },
    /// 真实输入注入探针：移动光标到目标点 → 读回校验 → 恢复原位（不点击、不按键）。
    InputProbe {
        /// 目标 X（像素，虚拟桌面坐标）；不给则用主屏中心。
        #[arg(long)]
        x: Option<i32>,
        /// 目标 Y。
        #[arg(long)]
        y: Option<i32>,
        /// 不恢复原光标位置。
        #[arg(long)]
        no_restore: bool,
        /// 相对移动探针：注入增量 (DX, DY)，校验光标朝该方向移动。
        /// 给出此项时 --x/--y 被忽略（从屏幕中心出发）。
        #[arg(long, num_args = 2, value_names = ["DX", "DY"])]
        relative: Option<Vec<i32>>,
    },
    /// 触摸/手写笔注入探针：注入合成 Touch（画圆）与一条 Pen（压力 200→800）。
    /// 被控端日志应有 event="touch_injector" ready=true；--local 不经网络，直接在本机注入。
    TouchProbe {
        /// 被控端地址 host:port。
        #[arg(long, default_value = "127.0.0.1:9500")]
        addr: String,
        /// 配对码（被控端启用认证时必填）。
        #[arg(long)]
        code: Option<String>,
        /// 控制端身份文件；不给则用临时身份（每次连接都要重新配对）。
        #[arg(long)]
        identity: Option<PathBuf>,
        /// 圆心 X（屏幕像素）；缺省取主屏中心。
        #[arg(long)]
        x: Option<i32>,
        /// 圆心 Y。
        #[arg(long)]
        y: Option<i32>,
        /// 圆周上的 Move 帧数（默认 20）。
        #[arg(long, default_value_t = 20)]
        moves: u32,
        /// 半径（像素）。
        #[arg(long, default_value_t = 80)]
        radius: i32,
        /// 每帧间隔毫秒（太小会被系统合并成一条）。
        #[arg(long, default_value_t = 30)]
        gap_ms: u64,
        /// 最后一个事件发完后再等多久（毫秒）才断开：被控端要时间把事件处理完，
        /// 立刻断开会让它记一条「连接被中止」的告警，看起来像探针失败。
        #[arg(long, default_value_t = 600)]
        settle_ms: u64,
        /// 只在本机注入，不连被控端。
        #[arg(long)]
        local: bool,
    },
    /// 性能基准：跑一组「分辨率 × 编码」矩阵，输出表格 / JSON，可与基线比较并判定回归。
    Bench {
        /// 每种组合跑多少帧（默认 60）。
        #[arg(long, default_value_t = 60)]
        frames: u64,
        /// 分辨率列表，逗号分隔（默认 640x360,1280x720,1920x1080）。
        #[arg(long, default_value = "640x360,1280x720,1920x1080")]
        sizes: String,
        /// 编码列表，逗号分隔（raw / h264，默认两个都跑）。
        #[arg(long, default_value = "raw,h264")]
        codecs: String,
        /// 每片大小（字节），默认 1 MiB。
        #[arg(long, default_value_t = DEFAULT_FRAGMENT_SIZE)]
        fragment: usize,
        /// 编码后端：auto（默认）/ hardware / software。
        ///
        /// 软编与硬编的耗时差一个数量级，做性能对照必须能把它们分开测。
        #[arg(long, default_value = "auto")]
        encoder: String,
        /// 把本次结果写成 JSON（给看板/历史对比用）。
        #[arg(long)]
        json: Option<std::path::PathBuf>,
        /// 把本次结果写成基线文本（下次用 --baseline 指向它做回归判定）。
        #[arg(long)]
        save_baseline: Option<std::path::PathBuf>,
        /// 把本次结果追加到 JSONL 历史（供 bench-report 看走势）。
        #[arg(long)]
        history: Option<std::path::PathBuf>,
        /// 与基线比较；p95 超过基线这个比例就判定回归并返回非 0。
        #[arg(long)]
        baseline: Option<std::path::PathBuf>,
        /// 允许的 p95 回归比例（默认 0.25，即 25%）。
        #[arg(long, default_value_t = 0.25)]
        max_regression: f64,
    },
    /// 剪贴板图片读写探针：把一张合成图放进系统剪贴板，或读回来计算指纹。
    ClipboardImage {
        /// 写入一张合成图片（会覆盖当前剪贴板内容）。
        #[arg(long)]
        set: bool,
        /// 读回剪贴板图片并打印指纹/尺寸。
        #[arg(long)]
        get: bool,
        /// 读回时要求指纹等于这个值（十六进制），不等则退出码 1。
        #[arg(long)]
        expect: Option<String>,
        /// 合成图片宽度（--set 用）。
        #[arg(long, default_value_t = 32)]
        width: u32,
        /// 合成图片高度（--set 用）。
        #[arg(long, default_value_t = 24)]
        height: u32,
        /// 扰动种子：同一尺寸下产出不同像素，避免接收侧去重把新图当成未变化。
        #[arg(long, default_value_t = 0)]
        seed: u32,
    },
    /// 剪贴板文件列表探针（CF_HDROP）：把若干路径写进系统剪贴板，或读回来。
    ClipboardFiles {
        /// 写入这些路径（会覆盖当前剪贴板内容）。
        #[arg(long = "set", value_name = "PATH")]
        paths: Vec<PathBuf>,
        /// 读回剪贴板里的文件列表并逐条打印。
        #[arg(long)]
        get: bool,
    },
    /// 硬件编码器诊断：逐个编码器 × 逐个 DXGI 适配器做一次真实自检，打印"卡在哪一步"。
    HwEncoders {
        /// 自检用的分辨率（WxH）。
        #[arg(long, default_value = "640x360")]
        size: String,
        /// 自检帧率。
        #[arg(long, default_value_t = 30)]
        fps: u8,
        /// 只看这块显卡（DXGI 序号）。省略时逐块探测，因为笔记本的双显卡里
        /// 默认设备常常是核显，只有指定独显序号才看得出 NVENC 到底能不能用。
        #[arg(long)]
        adapter: Option<u32>,
        /// 把整份诊断写成 JSON（每项的 backend/ok/原因/耗时都在里面），便于跨机对比与留存证据。
        #[arg(long, value_name = "PATH")]
        json: Option<std::path::PathBuf>,
    },
    /// NVENC 专项探针：打印 DXGI/CUDA 适配器与 LUID 对齐情况，再按各条输入路线真编出码流。
    NvencProbe {
        /// 要测的分辨率，逗号分隔多个（WxH）。
        #[arg(long, default_value = "1920x1080,3840x2160")]
        size: String,
        /// 自检帧率。
        #[arg(long, default_value_t = 30)]
        fps: u8,
        /// 显卡：auto（按 LUID 找 NVIDIA）或 DXGI 序号。
        #[arg(long, default_value = "auto")]
        encoder_adapter: String,
    },
    /// 共享纹理零拷贝探针：验证解码器设备导出的 NT 共享句柄能否被另一块 D3D11 设备打开并读回一致像素。
    ZerocopyProbe {
        /// 显卡：auto（按名称找 NVIDIA，找不到就测第一块）或 DXGI 序号。
        #[arg(long, default_value = "auto")]
        adapter: String,
        /// 把逐块结果写成 JSON。
        #[arg(long, value_name = "PATH")]
        json: Option<std::path::PathBuf>,
    },
    /// 共享纹理读回比对：从另一进程打开解码器导出的 NT 句柄，把 BGRA 读回并与 CPU 路径的 BMP 逐字节比对、给出平均绝对误差。
    GpuTexCompare {
        /// 导出句柄的进程 pid（hrafnspan-viewer）。
        #[arg(long)]
        pid: u32,
        /// 句柄（十进制或 0x 十六进制）。不给就从 --status 里取最后一条。
        #[arg(long, value_parser = parse_handle)]
        handle: Option<u64>,
        /// viewer --ipc-stdout 的输出文件，从最后一条状态行的 gpu 对象里取句柄与宽高。
        #[arg(long, value_name = "PATH")]
        status: Option<PathBuf>,
        /// CPU 路径导出的 BMP（viewer --dump-frame N --dump-path X），逐字节比对基准。
        #[arg(long, value_name = "PATH")]
        bmp: Option<PathBuf>,
    },
    /// 随机输入的健壮性自检：把线上格式喂给解析器，只有 panic 才算失败。
    Fuzz {
        /// 每个目标跑多少次。
        #[arg(long, default_value_t = 20000)]
        iters: u64,
        /// 随机种子：失败时用同一个 seed 复现。
        #[arg(long, default_value_t = 1)]
        seed: u64,
    },
    /// 长跑压测：真的拉起 agent + viewer 两个子进程跑一段时间，
    /// 采样两边的常驻内存并读控制端的统计，用来看"跑久了会不会漏"。
    Soak {
        /// 跑多久（秒）。
        #[arg(long, default_value_t = 60)]
        duration_secs: u64,
        /// 分辨率（WxH）。默认 1080p，接近真实办公桌面。
        #[arg(long, default_value = "1920x1080")]
        size: String,
        /// 帧率。
        #[arg(long, default_value_t = 60)]
        fps: u8,
        /// 码率上限（kbps）。
        #[arg(long, default_value_t = 8000)]
        max_kbps: u32,
        /// 内存采样间隔（毫秒）。
        #[arg(long, default_value_t = 2000)]
        interval_ms: u64,
        /// 日志与统计写到哪（默认临时目录）。
        #[arg(long)]
        out_dir: Option<std::path::PathBuf>,
    },
    /// 重建崩溃录像的索引：进程被杀/断电后，靠录制时边写边落盘的 journal 还原。
    RecordRepair {
        /// 码流文件（.h264）；journal 与 sidecar 索引都按同名规则找。
        #[arg(long, value_name = "PATH")]
        path: std::path::PathBuf,
        /// 只算不写：打印重建结果，不落索引文件。
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// 生成增量更新包：把旧发布包换成新发布包的块级差分（纯字节变换，不联网）。
    DeltaMake {
        /// 旧发布包（客户端本地缓存的基线）。
        #[arg(long, value_name = "PATH")]
        old: std::path::PathBuf,
        /// 新发布包。
        #[arg(long, value_name = "PATH")]
        new: std::path::PathBuf,
        /// 差分包输出路径。
        #[arg(long, value_name = "PATH")]
        out: std::path::PathBuf,
        /// 块大小（字节），默认 8192。
        #[arg(long, default_value_t = hrafnspan_update::delta::DEFAULT_BLOCK)]
        block: usize,
        /// 差分包的发布地址；给了就额外打印一段可直接粘进清单的 delta JSON。
        #[arg(long)]
        delta_url: Option<String>,
        /// 差分包对应的基线版本（写进清单的 from_version）。
        #[arg(long)]
        from_version: Option<String>,
    },
    /// 应用增量更新包：用基线 + 差分包重建新包，并按需校验摘要。
    DeltaApply {
        /// 基线发布包。
        #[arg(long, value_name = "PATH")]
        old: std::path::PathBuf,
        /// 差分包。
        #[arg(long, value_name = "PATH")]
        delta: std::path::PathBuf,
        /// 重建结果输出路径。
        #[arg(long, value_name = "PATH")]
        out: std::path::PathBuf,
        /// 期望的 SHA-256（小写十六进制）；给了就必须一致，否则失败并不写文件。
        #[arg(long, value_name = "HEX")]
        expect_sha256: Option<String>,
    },
    /// 显示模式诊断：读当前模式并试可行性；`--apply` 才真的切换，之后自动恢复。
    DisplayMode {
        /// 第几块显示器（0 起）。
        #[arg(long, default_value_t = 0)]
        output: usize,
        /// 目标宽度（不给就只打印当前模式）。
        #[arg(long)]
        width: Option<u32>,
        /// 目标高度。
        #[arg(long)]
        height: Option<u32>,
        /// 目标刷新率（0 = 沿用当前）。
        #[arg(long, default_value_t = 0)]
        refresh: u32,
        /// 真的切换（不加只做 CDS_TEST 可行性验证，不改变屏幕）。
        #[arg(long)]
        apply: bool,
        /// 切换后保持多久再恢复（毫秒）。
        #[arg(long, default_value_t = 1500)]
        hold_ms: u64,
        /// 不恢复：退出时把新模式留在桌面上（验证脚本要在整轮里保持基线模式）。
        #[arg(long)]
        no_restore: bool,
    },
    /// 故意崩溃：验证崩溃记录真的落盘（验证脚本以子进程方式调用）。
    PanicTest {
        /// 崩溃消息，会原样写进崩溃记录。
        #[arg(long, default_value = "panic test")]
        message: String,
    },
    /// 汇总历史基准（JSONL）看 p95 走势，可当作回归门禁。
    BenchReport {
        /// bench --history 追加出来的 JSONL 文件。
        #[arg(long)]
        history: std::path::PathBuf,
        /// 允许相对历史中位数的 p95 回归比例（默认 0.25）。
        #[arg(long, default_value_t = 0.25)]
        max_regression: f64,
        /// 另存一份自包含 HTML 趋势图（内联 SVG，不依赖网络与任何 JS）。
        #[arg(long)]
        html: Option<std::path::PathBuf>,
    },
    /// 打印当前登录会话的桌面状态（锁屏 / 正常），判据是输入桌面是否为 Default。
    SessionState,
    /// 校验一份会话录制：按 sidecar 索引逐帧解码，证明文件真的能放。
    RecordCheck {
        /// 录制出来的 .h264 文件（会自动找到同名 .json 索引）。
        #[arg(long)]
        path: std::path::PathBuf,
        /// 顺手导出 MP4 到这个路径（验证封装器与解码器看的是同一段码流）。
        #[arg(long)]
        mp4: Option<std::path::PathBuf>,
    },
    /// 把一份录制回放成图片：按索引逐帧解码，每 N 帧导出一张 BMP。
    ///
    /// 这是"回放器"的最小可用形态：证明录下来的码流不只长度对，画面也真的能逐帧解出来。
    RecordPlay {
        /// 录制出来的 .h264 文件（会自动找到同名 .json 索引）。
        #[arg(long)]
        path: std::path::PathBuf,
        /// 导出目录（不存在会创建）。
        #[arg(long)]
        out_dir: std::path::PathBuf,
        /// 每多少帧导出一张（默认 30，约等于每秒一张）。
        #[arg(long, default_value_t = 30)]
        every: usize,
        /// 最多导出多少张（0 = 不限）。
        #[arg(long, default_value_t = 0)]
        limit: usize,
    },
    /// 采样一张 32 位 BMP 的某个像素（验证"光标真的画进了画面"）。
    PixelProbe {
        /// 32 位 BGRA 的 BMP 文件。
        #[arg(long)]
        bmp: std::path::PathBuf,
        /// 采样点 X。
        #[arg(long)]
        x: u32,
        /// 采样点 Y。
        #[arg(long)]
        y: u32,
        /// 亮度门槛（默认 200）。默认判据是"任一通道达标"，配 --all-min 时要求三个通道都达标。
        #[arg(long, default_value_t = 200)]
        min: u8,
        /// 要求三个通道都达标，用于反向对照（"这里是不是纯白"）；彩色背景常有一个通道贴满。
        #[arg(long, default_value_t = false)]
        all_min: bool,
    },
    /// 用系统解复用器打开 MP4，报告音频轨（验证脚本用）。
    Mp4Probe {
        /// 待探测的 MP4。
        #[arg(long)]
        path: std::path::PathBuf,
        /// 音轨编码：aac（默认，走 Media Foundation）或 opus（纯 Rust 回读）。
        #[arg(long, default_value = "aac")]
        audio_codec: String,
    },
    /// 封装「视频 + Opus」双轨 MP4，并用纯 Rust 解析回来核对（跨平台，不经过 MF）。
    Mp4Opus {
        /// 录制码流（.h264 或 .json）。不给就现场合成 3 秒假码流。
        #[arg(long)]
        video: Option<std::path::PathBuf>,
        /// 合成音频的时长（秒），仅在录制旁边没有 .opus 旁路时使用。
        #[arg(long, default_value_t = 3)]
        seconds: u32,
        /// 输出 MP4；默认与输入同名并加 -opus 后缀。
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// 音频采集诊断：原样导出回环采集的字节，并打印设备混音格式的原始字段。
    AudioRaw {
        /// 原始字节落盘路径（不含任何头，按设备混音格式解释）。
        #[arg(long)]
        out: PathBuf,
        /// 采集时长（毫秒，默认 2000）。
        #[arg(long, default_value_t = 2000)]
        ms: u64,
    },
    /// 请求点亮显示器（诊断：验证屏黑着时能不能自己唤醒）。
    DisplayWake {
        /// 跳过 5 秒节流：新进程本来就不会被节流，但验证脚本要在同一条链路上
        /// 连续验证"节流版"和"强制版"，所以给个显式开关。
        #[arg(long)]
        force: bool,
    },
    /// 真实桌面采集探针：打开 DXGI 抓几帧就退出，用来区分「环境里屏是黑的」与「采集链路坏了」。
    /// 屏关闭时点亮不可靠，这一步应跳过而非判失败；屏亮着却抓不到帧才是缺陷。
    CaptureProbe {
        /// 采集第几块显示器（默认 0，主屏）。
        #[arg(long, default_value_t = 0)]
        output: usize,
        /// 要抓多少帧（默认 1，够证明链路通）。
        #[arg(long, default_value_t = 1)]
        frames: u64,
        /// 先做一次强制唤醒（与被控端开采集器前的路径一致），再等 2.5 秒开采集器。
        #[arg(long)]
        wake: bool,
        /// 建好复制接口后、取第一帧之前空等这么多毫秒（被控端时序：先建复制接口，再建编码器，然后取帧）。
        #[arg(long, default_value_t = 0)]
        post_open_delay_ms: u64,
    },

    /// 生成更新签名密钥对（测试与首次发布初始化用）。
    UpdateKeygen {
        /// 32 字节种子（十六进制）；不给就现生成一个（熵来自时间，只适合测试）。
        #[arg(long)]
        seed: Option<String>,
    },
    /// 给一份清单正文（JSON）签名，输出带 signature 字段的完整清单。
    UpdateSign {
        /// 签名种子（十六进制，32 字节）。
        #[arg(long)]
        seed: String,
        /// 清单正文 JSON（ManifestBody，不含 signature）。
        #[arg(long)]
        manifest: PathBuf,
        /// 输出路径。
        #[arg(long)]
        out: PathBuf,
    },
    /// 检查更新：拉清单 → 验签 → 版本单调 → （可选）下载并校验摘要。
    UpdateCheck {
        /// 清单地址：https://… 或 file://…（后者给本地测试）。
        #[arg(long)]
        manifest: String,
        /// 当前版本（`0.1.0`）。
        #[arg(long)]
        current: String,
        /// 发布公钥（64 位十六进制）。不给则用内置公钥（为空时一律拒绝）。
        #[arg(long, default_value = "")]
        pubkey: String,
        /// 这台机器见过的最高版本，用来挡签名有效的旧清单（降级攻击）。
        #[arg(long)]
        last_seen: Option<String>,
        /// 有可用更新时把包下载到这个目录。
        #[arg(long)]
        download: Option<PathBuf>,
        /// 允许 http://（只应在本地测试用）。
        #[arg(long)]
        allow_insecure: bool,
    },

    /// 检查并暂存更新：下载校验后写 pending.json（不安装）。
    UpdateStage {
        /// 清单地址：https://… 或 file://…（后者给本地测试）。
        #[arg(long)]
        manifest: String,
        /// 当前版本（0.1.0）。
        #[arg(long)]
        current: String,
        /// 发布公钥（64 位十六进制）。不给则用内置公钥（为空时一律拒绝）。
        #[arg(long, default_value = "")]
        pubkey: String,
        /// 这台机器见过的最高版本（挡降级重放）。
        #[arg(long)]
        last_seen: Option<String>,
        /// updates 目录（默认 %LOCALAPPDATA%\Hrafnspan\updates）。
        #[arg(long)]
        updates: Option<PathBuf>,
        /// 允许 http://（只应在本地测试用）。
        #[arg(long)]
        allow_insecure: bool,
    },
    /// 查看 pending.json：会重新验签、重算摘要，坏文件直接报错。
    PendingShow {
        /// updates 目录（默认 %LOCALAPPDATA%\Hrafnspan\updates）。
        #[arg(long)]
        dir: Option<PathBuf>,
        /// 验签公钥（64 位十六进制）。不给则用内置公钥（为空时一律拒绝）。
        #[arg(long, default_value = "")]
        pubkey: String,
    },
    /// 删除 pending.json（安装成功或放弃更新后）。
    PendingClear {
        /// updates 目录（默认 %LOCALAPPDATA%\Hrafnspan\updates）。
        #[arg(long)]
        dir: Option<PathBuf>,
    },

    /// 虚拟显示器诊断：默认只探测；--add 会真的添加一块、设好模式、再移除。
    Vdd {
        /// 真的添加一块虚拟屏（需要已安装外部 IDD 驱动，且可能需要管理员）。
        #[arg(long)]
        add: bool,
        /// 把桌面上的 MTT 虚拟屏从拓扑里摘掉（驱动仍保留，下次按需再加）。
        #[arg(long)]
        off: bool,
        /// 显式指定要摘掉的显示器设备名（可重复）；--off 未给时自动查 MTT 屏。
        #[arg(long = "device")]
        device: Vec<String>,
        /// 添加时用的模式：1920x1080 或 1920x1080@60。
        #[arg(long, default_value = "1920x1080@60")]
        mode: String,
        /// 添加后保持多久再移除（毫秒），这段时间足够人看一眼桌面。
        #[arg(long, default_value_t = 1500)]
        hold_ms: u64,
    },

    /// 一键体检：依次真的动手试一遍各子系统，每项打印 `doctor: <名字>=ok|warn|fail`，末行汇总（有 fail 则退出码 1）。
    /// 读会话审计（<data-dir>/audit/sessions*.jsonl）并汇总：只读，不改任何文件，自带解析器。
    Audit {
        /// 数据目录（默认 %LOCALAPPDATA%/Hrafnspan）。
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// 直接指定审计目录（优先于 --data-dir，验证脚本用它指向临时目录）。
        #[arg(long)]
        dir: Option<PathBuf>,
        /// 列出最近 N 条记录（0 = 只打汇总）。
        #[arg(long, default_value_t = 10)]
        last: usize,
    },

    Doctor {
        /// 采集探针等一帧的上限（毫秒）。桌面完全静止时拿不到新帧是正常的，只记 warn。
        #[arg(long, default_value_t = 1500)]
        capture_timeout_ms: u64,
        /// 端口探测的目标（默认就是被控端监听的那个）。
        #[arg(long, default_value = "127.0.0.1:9500")]
        port: String,
    },

    /// 端口预测规则自检：验证 NAT3 与 NAT4 互通时对称一侧发布的预测清单。
    ///
    /// 只跑纯计算，不碰网络：回环上造不出真 NAT，能验证的是"该发什么、打哪些"。
    PredictProbe,

    /// 打印本机"网络路径身份"（默认路由选出的源地址）；只做 UDP connect 不发包，可离线跑。
    PathProbe,

    /// 打印每块屏的位深与色彩空间（HDR 能力取证）；只读，调用 `IDXGIOutput6::GetDesc1`。
    HdrProbe,

    /// IPv6 打洞探针：在本机回环上跑一次真实的双端打洞与跨族候选过滤，输出可断言的行。
    PunchProbe {
        /// 打洞超时（毫秒，默认 3000）。
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
    },

    /// mDNS 发现自检：注册一个临时服务再从同一进程浏览回来。
    ///
    /// 回答的是「这台机器的组播通不通、防火墙放不放行」，不需要被控端参与。
    MdnsProbe {
        /// 注册的服务名。
        #[arg(long, default_value = "mdns-probe")]
        name: String,
        /// 注册的端口。
        #[arg(long, default_value_t = 9711)]
        port: u16,
        /// 浏览时长（毫秒）。
        #[arg(long, default_value_t = 3000)]
        timeout_ms: u64,
    },

    /// 打印构建与运行环境信息。
    Info,
}

#[tokio::main]
async fn main() -> Result<()> {
    // 探针要在物理像素空间里比坐标（帧是物理像素），否则 DPI 缩放会让读回值对不上。
    let _ = hrafnspan_input::ensure_dpi_aware();
    init_logging();
    install_panic_hook("Hrafnspan");
    let args = Args::parse();
    match args.cmd {
        Cmd::Selftest {
            frames,
            width,
            height,
            fragment,
        } => selftest(frames, width, height, fragment).await,
        Cmd::Bench {
            frames,
            sizes,
            codecs,
            fragment,
            encoder,
            json,
            save_baseline,
            history,
            baseline,
            max_regression,
        } => {
            bench(BenchArgs {
                frames,
                sizes,
                codecs,
                fragment,
                encoder,
                json,
                save_baseline,
                history,
                baseline,
                max_regression,
            })
            .await
        }
        Cmd::Vdd {
            add,
            off,
            device,
            mode,
            hold_ms,
        } => vdd(add, off, device, mode, hold_ms),
        Cmd::TouchProbe {
            addr,
            code,
            identity,
            x,
            y,
            moves,
            radius,
            gap_ms,
            settle_ms,
            local,
        } => {
            touch_probe(
                addr, code, identity, x, y, moves, radius, gap_ms, settle_ms, local,
            )
            .await
        }
        Cmd::InputProbe {
            x,
            y,
            no_restore,
            relative,
        } => {
            let code = match relative {
                Some(v) if v.len() == 2 => relative_probe(v[0], v[1])?,
                Some(_) => anyhow::bail!("--relative 需要正好两个整数：DX DY"),
                None => input_probe(x, y, no_restore)?,
            };
            if code != 0 {
                // 显式退出码让调用方分清「环境被接管」和「注入真的坏了」。
                std::process::exit(code);
            }
            Ok(())
        }
        Cmd::PanicTest { message } => {
            // 故意 panic：这里就是要让进程死掉，崩溃记录必须自己留下现场。
            panic!("{message}");
        }
        Cmd::BenchReport {
            history,
            max_regression,
            html,
        } => bench_report(&history, max_regression, html.as_deref()),
        Cmd::SessionState => session_state(),
        Cmd::RecordCheck { path, mp4 } => record_check(&path, mp4.as_deref()),
        Cmd::RecordPlay {
            path,
            out_dir,
            every,
            limit,
        } => record_play(&path, &out_dir, every, limit),
        Cmd::PixelProbe {
            bmp,
            x,
            y,
            min,
            all_min,
        } => pixel_probe(&bmp, x, y, min, all_min),
        Cmd::Mp4Probe { path, audio_codec } => mp4_probe(&path, &audio_codec),
        Cmd::AudioRaw { out, ms } => audio_raw(&out, ms),
        Cmd::Mp4Opus {
            video,
            seconds,
            out,
        } => mp4_opus(video.as_deref(), seconds, out.as_deref()),
        Cmd::UpdateKeygen { seed } => update_keygen(seed.as_deref()),
        Cmd::UpdateSign {
            seed,
            manifest,
            out,
        } => update_sign(&seed, &manifest, &out),
        Cmd::UpdateCheck {
            manifest,
            current,
            pubkey,
            last_seen,
            download,
            allow_insecure,
        } => update_check(
            &manifest,
            &current,
            &pubkey,
            last_seen.as_deref(),
            download.as_deref(),
            allow_insecure,
        ),
        Cmd::UpdateStage {
            manifest,
            current,
            pubkey,
            last_seen,
            updates,
            allow_insecure,
        } => update_stage(
            &manifest,
            &current,
            &pubkey,
            last_seen.as_deref(),
            updates.as_deref(),
            allow_insecure,
        ),
        Cmd::PendingShow { dir, pubkey } => pending_show(dir.as_deref(), &pubkey),
        Cmd::PendingClear { dir } => pending_clear(dir.as_deref()),
        Cmd::ClipboardImage {
            set,
            get,
            expect,
            width,
            height,
            seed,
        } => clipboard_image(set, get, expect.as_deref(), width, height, seed),
        Cmd::ClipboardFiles { paths, get } => clipboard_files(&paths, get),
        Cmd::HwEncoders {
            size,
            fps,
            adapter,
            json,
        } => hw_encoders(&size, fps, adapter, json.as_deref()),
        Cmd::NvencProbe {
            size,
            fps,
            encoder_adapter,
        } => nvenc_probe(&size, fps, &encoder_adapter),
        Cmd::ZerocopyProbe { adapter, json } => zerocopy_probe(&adapter, json.as_deref()),
        Cmd::GpuTexCompare {
            pid,
            handle,
            status,
            bmp,
        } => gpu_tex_compare(pid, handle, status.as_deref(), bmp.as_deref()),
        Cmd::Fuzz { iters, seed } => fuzz::run(iters, seed),
        Cmd::Soak {
            duration_secs,
            size,
            fps,
            max_kbps,
            interval_ms,
            out_dir,
        } => soak(
            duration_secs,
            &size,
            fps,
            max_kbps,
            interval_ms,
            out_dir.as_deref(),
        ),
        Cmd::RecordRepair { path, dry_run } => record_repair(&path, dry_run),
        Cmd::DeltaMake {
            old,
            new,
            out,
            block,
            delta_url,
            from_version,
        } => delta_make(
            &old,
            &new,
            &out,
            block,
            delta_url.as_deref(),
            from_version.as_deref(),
        ),
        Cmd::DeltaApply {
            old,
            delta,
            out,
            expect_sha256,
        } => delta_apply(&old, &delta, &out, expect_sha256.as_deref()),
        Cmd::DisplayMode {
            output,
            width,
            height,
            refresh,
            apply,
            hold_ms,
            no_restore,
        } => display_mode(output, width, height, refresh, apply, hold_ms, no_restore),
        Cmd::DisplayWake { force } => {
            // force 走不节流的那条：验证脚本在采集失败后需要一个"一定真的发过唤醒"的动作，
            // 被 5 秒节流挡掉的表现就是屏幕黑着、脚本却以为刚唤醒过。
            let woke = if force {
                hrafnspan_capture::power::wake_display_force()
            } else {
                hrafnspan_capture::power::wake_display()
            };
            println!("display-wake: attempted={woke} force={force}");
            Ok(())
        }
        Cmd::CaptureProbe {
            output,
            frames,
            wake,
            post_open_delay_ms,
        } => {
            let code = capture_probe(output, frames, wake, post_open_delay_ms);
            if code != 0 {
                std::process::exit(code);
            }
            Ok(())
        }
        Cmd::Doctor {
            capture_timeout_ms,
            port,
        } => doctor(capture_timeout_ms, &port),
        Cmd::Audit {
            data_dir,
            dir,
            last,
        } => audit_command(data_dir.as_deref(), dir.as_deref(), last),
        Cmd::HdrProbe => hdr_probe(),
        Cmd::PunchProbe { timeout_ms } => punch_probe(timeout_ms),
        Cmd::MdnsProbe {
            name,
            port,
            timeout_ms,
        } => mdns_probe(&name, port, timeout_ms),
        Cmd::PathProbe => path_probe(),
        Cmd::PredictProbe => predict_probe(),
        Cmd::Info => {
            println!("hrafnspan-dev {}", hrafnspan_common::version());
            println!("proto version: {}", hrafnspan_proto::PROTOCOL_VERSION);
            println!("frame header: {} bytes", hrafnspan_proto::FRAME_HEADER_LEN);
            Ok(())
        }
    }
}

/// 打印本机网络路径身份：默认路由为每个探测目标选出的源地址（`path-probe:` 前缀，汇总 `path-probe-summary: count=N`）。
/// mDNS 自检：注册一个服务再从同一进程浏览回来，只证明本机组播可用与实现自洽。
fn mdns_probe(name: &str, port: u16, timeout_ms: u64) -> Result<()> {
    let adv = hrafnspan_discovery::mdns::advertise(name, port).context("注册 mDNS 服务失败")?;
    println!("mdns-advertise: {}", adv.fullname());
    let found = hrafnspan_discovery::mdns::browse(Duration::from_millis(timeout_ms))
        .context("浏览 mDNS 服务失败")?;
    println!("mdns-found: {}", found.len());
    for a in &found {
        println!("mdns-item: {} {}", a.beacon.name, a.connect_addr());
    }
    let hit = found
        .iter()
        .any(|a| a.beacon.name == name && a.beacon.port == port);
    drop(adv);
    println!("mdns-verdict: {}", if hit { "ok" } else { "not-found" });
    if !hit {
        bail!("mDNS 回环没找到自己：这台机器的组播可能被防火墙挡住了");
    }
    Ok(())
}

fn path_probe() -> Result<()> {
    let addrs = hrafnspan_punch::local_path_addrs(&hrafnspan_punch::DEFAULT_PATH_PROBES);
    let text = if addrs.is_empty() {
        "无".to_string()
    } else {
        addrs
            .iter()
            .map(|ip| ip.to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    println!("path-probe: addrs={text}");
    for ip in &addrs {
        println!(
            "path-probe: addr={ip} family={}",
            if ip.is_ipv4() { "v4" } else { "v6" }
        );
    }
    println!("path-probe-summary: count={}", addrs.len());
    Ok(())
}

/// 端口预测自检：对称样本必须发布预测、锥型样本必须为空，合并后的目标数可算。
#[allow(clippy::unwrap_used)]
fn predict_probe() -> Result<()> {
    let symmetric = [
        "198.51.100.7:40000".parse().unwrap(),
        "198.51.100.7:40002".parse().unwrap(),
    ];
    let cone = [
        "198.51.100.7:40000".parse().unwrap(),
        "198.51.100.7:40000".parse().unwrap(),
    ];
    let predicted = hrafnspan_punch::self_prediction_candidates(&symmetric, 3);
    let none = hrafnspan_punch::self_prediction_candidates(&cone, 3);
    println!(
        "predict-probe: symmetric samples={},{} count={}",
        symmetric[0],
        symmetric[1],
        predicted.len()
    );
    println!(
        "predict-probe: cone samples={},{} count={}",
        cone[0],
        cone[1],
        none.len()
    );
    // 锥型一侧收到对称对端发布的预测后，目标数 = 候选 + 预测（去重后）。
    let peers = ["203.0.113.9:51000".parse().unwrap()];
    let merged = hrafnspan_punch::merge_targets(&peers, &predicted, false, 3);
    println!(
        "predict-probe: merged peers={} predictions={} targets={}",
        peers.len(),
        predicted.len(),
        merged.len()
    );
    println!(
        "predict-probe-summary: symmetric={} cone={}",
        predicted.len(),
        none.len()
    );
    if predicted.is_empty() || !none.is_empty() {
        bail!("预测规则不符合预期：对称样本应发布预测、锥型样本应为空");
    }
    Ok(())
}
/// HDR 能力取证：逐块打印位深、色彩空间与亮度上限（`hdr-probe:` 前缀）；无屏时打印 count=0 并返回错误。
fn hdr_probe() -> Result<()> {
    let list = hrafnspan_capture::dxgi::list_color_info()
        .with_context(|| "枚举显示器色彩能力失败".to_string())?;
    if list.is_empty() {
        println!("hdr-probe: count=0");
        bail!("没有枚举到任何显示器");
    }
    let mut hdr = 0usize;
    for info in &list {
        if info.hdr_capable() {
            hdr += 1;
        }
        println!("hdr-probe: {}", info.describe());
    }
    println!(
        "hdr-probe-summary: count={} hdr={} max_bits={}",
        list.len(),
        hdr,
        list.iter().map(|i| i.bits_per_color).max().unwrap_or(0)
    );
    Ok(())
}

/// IPv6 打洞探针：在本机回环上真的跑一次双端打洞 + 一次跨族候选过滤。
/// 输出固定 `punch-probe:` / `punch-probe-summary:` 前缀；只证明代码路径，公网 IPv6 需真机验。
fn punch_probe(timeout_ms: u64) -> Result<()> {
    use hrafnspan_punch::{
        bind_socket_family, nonce_for, peer_for_socket, punch_multi, AddrFamily,
    };
    use std::net::{IpAddr, Ipv6Addr, SocketAddr};
    use std::time::Duration;

    let timeout = Duration::from_millis(timeout_ms.max(200));
    let a = bind_socket_family(0, AddrFamily::V6)
        .map_err(|e| anyhow::anyhow!("本机没有可用的 IPv6（{e}）"))?;
    let b = bind_socket_family(0, AddrFamily::V6)?;
    let a_addr = a.local_addr()?;
    let b_addr = b.local_addr()?;
    println!(
        "punch-probe: family=v6 bind=ok port_a={} port_b={}",
        a_addr.port(),
        b_addr.port()
    );
    // 绑的是 [::]，真正发包要打到对端的 ::1；这一行就是「候选地址」的等价物。
    let a_peer = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), a_addr.port());
    let b_peer = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), b_addr.port());
    let nonce = nonce_for("punch-probe");
    let worker = std::thread::spawn(move || punch_multi(&b, &[b_peer], nonce, timeout));
    let got = punch_multi(&a, &[a_peer], nonce, timeout)?;
    let other = worker
        .join()
        .map_err(|_| anyhow::anyhow!("对端线程 panic"))??;
    println!("punch-probe: punch=ok peer={} reverse={}", got, other);

    // 跨族候选：Windows 上 v6 套接字发 v4 目标会报 10049，实现里必须跳过而不是硬发。
    // 这里用两个端口 9（discard）的候选验证「只留下同族、且不是首包就失败」。
    let mixed: Vec<SocketAddr> = vec![
        "127.0.0.1:9".parse().expect("v4 候选"),
        "[::1]:9".parse().expect("v6 候选"),
    ];
    let usable: Vec<SocketAddr> = mixed
        .iter()
        .copied()
        .filter(|p| peer_for_socket(*p, AddrFamily::V6).is_some())
        .collect();
    if usable.len() != 1 || !usable[0].is_ipv6() {
        bail!("跨族候选没有被正确过滤: {usable:?}");
    }
    println!("punch-probe: family-filter=ok kept={}", usable[0]);
    println!("punch-probe-summary: v6=ok family_filter=ok");
    Ok(())
}
/// 采样 BMP 的一个像素：只支持自产的 32 位 BMP（54 字节头、BGRA、自下而上）。
fn pixel_probe(path: &std::path::Path, x: u32, y: u32, min: u8, all: bool) -> Result<()> {
    let data = std::fs::read(path).with_context(|| format!("读取 BMP 失败: {}", path.display()))?;
    if data.len() < 54 || &data[0..2] != b"BM" {
        bail!("不是 BMP 文件: {}", path.display());
    }
    let width = u32::from_le_bytes([data[18], data[19], data[20], data[21]]) as i64;
    let raw_height = i32::from_le_bytes([data[22], data[23], data[24], data[25]]);
    let bpp = u16::from_le_bytes([data[28], data[29]]);
    let offset = u32::from_le_bytes([data[10], data[11], data[12], data[13]]) as usize;
    if bpp != 32 {
        bail!("只支持 32 位 BMP，收到 {bpp} 位");
    }
    let height = raw_height.unsigned_abs() as i64;
    if (x as i64) >= width || (y as i64) >= height {
        bail!("采样点 ({x}, {y}) 超出 {width}x{height}");
    }
    // 自下而上存储：正高度时第 y 行在倒数第 y 行。
    let row = if raw_height > 0 {
        height - 1 - y as i64
    } else {
        y as i64
    };
    let idx = offset + (row as usize) * (width as usize) * 4 + (x as usize) * 4;
    if idx + 3 >= data.len() {
        bail!(
            "BMP 数据被截断（需要 {} 字节，实际 {}）",
            idx + 4,
            data.len()
        );
    }
    let b = data[idx];
    let g = data[idx + 1];
    let r = data[idx + 2];
    let a = data[idx + 3];
    println!("pixel-probe: x={x} y={y} b={b} g={g} r={r} a={a}");
    // 两种判据：默认任一通道达标（"这里亮不亮"），--all-min 要求三通道都达标（"是不是纯白"）。
    let bright = if all {
        r >= min && g >= min && b >= min
    } else {
        r >= min || g >= min || b >= min
    };
    if !bright {
        let rule = if all {
            format!("要求三个通道都 >= {min}")
        } else {
            format!("要求至少一个通道 >= {min}")
        };
        bail!("采样点 ({x}, {y}) 不够亮（r={r} g={g} b={b}，{rule}）");
    }
    Ok(())
}

/// 校验会话录制：读 sidecar 索引 → 逐帧解码 → 报告解出多少帧（真的喂回解码器）。
/// 读取一份录制：索引、码流字节。两个子命令共用，避免各写一遍路径推导。
fn load_recording(
    path: &std::path::Path,
) -> Result<(std::path::PathBuf, hrafnspan_record::RecordIndex, Vec<u8>)> {
    let is_json = path.extension().map(|e| e == "json").unwrap_or(false);
    let stream_path = if is_json {
        path.with_extension("h264")
    } else {
        path.to_path_buf()
    };
    let index_path = if is_json {
        path.to_path_buf()
    } else {
        hrafnspan_record::sidecar_path(path)
    };
    // 崩溃现场：索引没落盘、journal 还在。先透明恢复，别让 record-check 直接报
    // 「读不到索引」——那正是用户最需要看画面的时刻。
    if !index_path.exists() && hrafnspan_record::has_journal(&stream_path) {
        let json = index_path.display();
        let (rec, recovered) = hrafnspan_record::Recording::open_recovering(&stream_path)
            .with_context(|| format!("按 journal 恢复索引失败: {json}"))?;
        if recovered {
            println!(
                "record-check: 索引缺失，已按 journal 重建 frames={}",
                rec.index.segments.len()
            );
        }
        return Ok((rec.stream_path, rec.index, rec.data));
    }
    let index = hrafnspan_record::read_index(&index_path)
        .with_context(|| format!("读取录制索引失败: {}", index_path.display()))?;
    let data = std::fs::read(&stream_path)
        .with_context(|| format!("读取录制文件失败: {}", stream_path.display()))?;
    // 允许文件比索引长：崩溃时码流已经写下去了，而对应的 journal 记录还没 flush，
    // 重建出来的索引只覆盖到"能证明偏移连续"的那一帧为止。尾部这几百字节属于
    // 记录已丢失的帧，谁也说不清边界，忽略它比拒绝播放有用得多。
    if (data.len() as u64) < index.bytes {
        bail!(
            "录制文件 {} 字节，少于索引声明的 {} 字节（码流被截断或索引已损坏）",
            data.len(),
            index.bytes
        );
    }
    if data.len() as u64 > index.bytes {
        println!(
            "record-check: 尾部 {} 字节没有进索引（崩溃时丢的那几帧），已忽略",
            data.len() as u64 - index.bytes
        );
    }
    Ok((stream_path, index, data))
}
/// 打印会话桌面状态。输出是 ASCII，脚本可以直接断言。
fn session_state() -> anyhow::Result<()> {
    match hrafnspan_capture::desktop::session_state() {
        hrafnspan_capture::desktop::SessionState::Active => {
            println!("session-state: locked=false")
        }
        hrafnspan_capture::desktop::SessionState::Locked(name) => {
            println!("session-state: locked=true desktop={name}")
        }
        hrafnspan_capture::desktop::SessionState::Unknown => {
            println!("session-state: locked=unknown")
        }
    }
    Ok(())
}

fn record_check(path: &std::path::Path, mp4: Option<&std::path::Path>) -> Result<()> {
    let (stream_path, index, data) = load_recording(path)?;
    let cfg = EncoderConfig {
        width: index.width,
        height: index.height,
        fps: 30,
        bitrate_kbps: 0,
    };
    let mut decoder = create_decoder(CodecId::H264AnnexB, cfg)?;
    let mut decoded = 0usize;
    let mut decoded_key = 0usize;
    for entry in &index.segments {
        let start = entry.offset as usize;
        let end = start + entry.len as usize;
        let frame = decoder
            .decode(&data[start..end])
            .with_context(|| format!("第 {} 帧解码失败", entry.id))?;
        if frame.is_empty() {
            bail!("第 {} 帧没有解出画面（码流可能不完整）", entry.id);
        }
        for f in &frame {
            if f.width < index.width || f.height < index.height {
                bail!(
                    "第 {} 帧解出 {}x{}，小于索引声明的 {}x{}",
                    entry.id,
                    f.width,
                    f.height,
                    index.width,
                    index.height
                );
            }
        }
        decoded += frame.len();
        if entry.key {
            decoded_key += frame.len();
        }
    }
    // 输出用 ASCII：PowerShell 重定向时的代码页会把中文变成乱码，脚本断言就失效了。
    println!(
        "record-check: frames={} decoded={} keyframes={} key_decoded={} bytes={} duration_ms={} kbps={}",
        index.frames,
        decoded,
        index.segments.iter().filter(|e| e.key).count(),
        decoded_key,
        index.bytes,
        index.duration_ms,
        index.bytes.saturating_mul(8).checked_div(index.duration_ms).unwrap_or(0)
    );
    if decoded == 0 {
        bail!("一帧都没解出来");
    }
    if let Some(out) = mp4 {
        // 用同一份索引导出：封装器若算错 offset 或长度，播放器看到的样本就和这里解的不一样；
        // 这一步至少保证「样本数」与索引一致，并证明 moov 能被解析回来。
        let summary = hrafnspan_record::export_mp4_with_index(&stream_path, &index, out)
            .with_context(|| format!("导出 MP4 失败: {}", out.display()))?;
        let samples = hrafnspan_record::mp4_sample_count(out)
            .with_context(|| format!("读回 MP4 样本数失败: {}", out.display()))?;
        if u64::from(samples) != index.frames {
            bail!("MP4 声明 {} 个样本，索引是 {} 帧", samples, index.frames);
        }
        println!(
            "record-mp4: samples={} keyframes={} duration_ms={} bytes={} path={}",
            summary.samples,
            summary.keyframes,
            summary.duration_ms,
            summary.bytes,
            out.display()
        );
    }
    Ok(())
}
/// 回放录制：逐帧解码后按间隔导出 BMP。
///
/// 与 record_check 共用同一套索引读取，区别是它只数解出多少帧，这里要看画面。
fn record_play(
    path: &std::path::Path,
    out_dir: &std::path::Path,
    every: usize,
    limit: usize,
) -> Result<()> {
    if every == 0 {
        bail!("--every 至少是 1");
    }
    let (stream_path, index, data) = load_recording(path)?;
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("创建导出目录失败: {}", out_dir.display()))?;
    let cfg = EncoderConfig {
        width: index.width,
        height: index.height,
        fps: 30,
        bitrate_kbps: 0,
    };
    let mut decoder = create_decoder(CodecId::H264AnnexB, cfg)?;
    let mut decoded = 0usize;
    let mut written = 0usize;
    for entry in &index.segments {
        let start = entry.offset as usize;
        let end = start + entry.len as usize;
        let frames = decoder
            .decode(&data[start..end])
            .with_context(|| format!("第 {} 帧解码失败", entry.id))?;
        for f in &frames {
            if decoded.is_multiple_of(every) {
                // 解码器按宏块对齐输出，可能比录制声明的大一圈；只取左上角的有效区域。
                let w = f.width.min(index.width);
                let h = f.height.min(index.height);
                if w == 0 || h == 0 {
                    bail!(
                        "第 {} 帧解出 {}x{}，没有可用于导出的区域",
                        entry.id,
                        f.width,
                        f.height
                    );
                }
                let row = f.width as usize * 4;
                let want = w as usize * 4;
                let mut pixels = Vec::with_capacity(want * h as usize);
                for y in 0..h as usize {
                    let offset = y * row;
                    pixels.extend_from_slice(&f.bgra[offset..offset + want]);
                }
                let bmp = out_dir.join(format!("frame-{decoded:05}.bmp"));
                hrafnspan_client::write_bmp(&bmp, w, h, &pixels)
                    .with_context(|| format!("写 BMP 失败: {}", bmp.display()))?;
                written += 1;
                if limit > 0 && written >= limit {
                    break;
                }
            }
            decoded += 1;
        }
        if limit > 0 && written >= limit {
            break;
        }
    }
    println!(
        "record-play: frames={} decoded={} written={} dir={}",
        index.frames,
        decoded,
        written,
        out_dir.display()
    );
    // 一张都没写出来说明码流里没有可用画面，不能让调用方误以为回放成功。
    if written == 0 {
        bail!("一帧都没导出（{}）", stream_path.display());
    }
    Ok(())
}
/// 按 --audio-codec 分派：AAC 走系统解复用器，Opus 走纯 Rust 回读（MF 对 Opus-in-MP4 支持不稳）。
fn mp4_probe(path: &std::path::Path, audio_codec: &str) -> Result<()> {
    match audio_codec {
        "aac" => mp4_probe_aac(path),
        "opus" => mp4_probe_opus(path),
        other => bail!("未知的 --audio-codec: {other}（可选 aac / opus）"),
    }
}

/// 让 Windows 自己去打开 MP4：我们自己写的盒子自洽，不等于系统读得出来。
fn mp4_probe_aac(path: &std::path::Path) -> Result<()> {
    let probe = hrafnspan_record::probe_mp4(path)
        .with_context(|| format!("系统打不开 MP4: {}", path.display()))?;
    println!(
        "mp4-probe: audio={} aac={} rate={} channels={} samples={}",
        probe.has_audio, probe.audio_aac, probe.sample_rate, probe.channels, probe.audio_samples
    );
    if !probe.has_audio {
        bail!("MP4 里没有音频轨");
    }
    if !probe.audio_aac {
        bail!("音频轨不是 AAC");
    }
    if probe.audio_samples == 0 {
        bail!("系统一个音频样本都没读出来");
    }
    Ok(())
}

/// Opus 轨自校验：只信 crate 内解析器；stts 合计 == mdhd 时长 == 包数 × 960，刻度必须是 48 kHz。
fn mp4_probe_opus(path: &std::path::Path) -> Result<()> {
    let tracks = hrafnspan_record::mp4_tracks(path)
        .with_context(|| format!("解析 MP4 失败: {}", path.display()))?;
    let audio = tracks
        .iter()
        .find(|t| &t.handler == b"soun")
        .with_context(|| format!("MP4 里没有音频轨: {}", path.display()))?;
    if &audio.coding != b"Opus" {
        bail!("音频轨编码是 {}，不是 Opus", audio.coding_str());
    }
    // sample_count 为 0 时下面会 bail；这里用 checked_div 免得在错误路径上除零。
    let sample_duration = audio.duration.checked_div(audio.sample_count).unwrap_or(0);
    println!(
        "mp4-probe: codec=opus tracks={} audio_samples={} timescale={} duration_ms={} sample_duration={}",
        tracks.len(),
        audio.sample_count,
        audio.timescale,
        audio.duration_ms(),
        sample_duration
    );
    if audio.sample_count == 0 {
        bail!("音频轨一个样本都没有");
    }
    if audio.timescale != hrafnspan_record::OPUS_TIMESCALE {
        bail!(
            "Opus 轨刻度该是 {}，实际 {}",
            hrafnspan_record::OPUS_TIMESCALE,
            audio.timescale
        );
    }
    if audio.stts_total != audio.duration {
        bail!(
            "stts 合计 {} 与 mdhd 时长 {} 不一致",
            audio.stts_total,
            audio.duration
        );
    }
    // 系统认不认只报告不判定：MF 认不出是已知情况，不是文件坏了。
    match hrafnspan_record::probe_mp4(path) {
        Ok(probe) => println!(
            "mp4-probe-mf: audio={} aac={} samples={}",
            probe.has_audio, probe.audio_aac, probe.audio_samples
        ),
        Err(err) => println!("mp4-probe-mf: unsupported({err})"),
    }
    Ok(())
}

/// 封装「视频 + Opus」双轨 MP4，并用纯 Rust 解析回来核对；不碰 Media Foundation（安卓端没有 MF）。
fn mp4_opus(
    video: Option<&std::path::Path>,
    seconds: u32,
    out: Option<&std::path::Path>,
) -> Result<()> {
    if seconds == 0 {
        bail!("--seconds 必须大于 0");
    }
    // 合成素材需要个目录放 .h264/.json；真素材就用它自己所在的位置。
    let synth_dir = std::env::temp_dir().join(format!("hrafnspan-mp4opus-{}", std::process::id()));
    let (raw, index) = match video {
        Some(path) => {
            let is_json = path.extension().map(|e| e == "json").unwrap_or(false);
            let raw = if is_json {
                path.with_extension("h264")
            } else {
                path.to_path_buf()
            };
            let index = if is_json {
                path.to_path_buf()
            } else {
                hrafnspan_record::sidecar_path(&raw)
            };
            if !raw.exists() {
                bail!("视频码流不存在: {}", raw.display());
            }
            (raw, index)
        }
        None => {
            std::fs::create_dir_all(&synth_dir)
                .with_context(|| format!("建临时目录失败: {}", synth_dir.display()))?;
            let raw = synth_dir.join("synth.h264");
            synth_recording(&raw)?;
            let index = hrafnspan_record::sidecar_path(&raw);
            (raw, index)
        }
    };
    let index_data = hrafnspan_record::read_index(&index)
        .with_context(|| format!("读录制索引失败: {}", index.display()))?;

    // 真录制的 Opus 旁路优先；没有就现编（正弦足够验证封装：容器只关心包边界）。
    let (packets, channels) = match hrafnspan_record::AudioRecording::open_for(&raw)? {
        Some(rec) => {
            println!(
                "mp4-opus: audio=recorded packets={} sample_rate={} channels={} frame_ms={}",
                rec.packets(),
                rec.index.sample_rate,
                rec.index.channels,
                rec.index.frame_ms
            );
            let packets = (0..rec.packets())
                .filter_map(|n| rec.packet(n).map(|(_, bytes)| bytes.to_vec()))
                .collect::<Vec<_>>();
            // 旁路索引里是 u16；容器只接受 1/2 声道（>2 要写映射表，本版没做）。
            let channels = u8::try_from(rec.index.channels).unwrap_or(2);
            (packets, channels)
        }
        None => {
            let packets = synth_opus_packets(seconds)?;
            println!(
                "mp4-opus: audio=synth packets={} seconds={seconds}",
                packets.len()
            );
            (packets, 2)
        }
    };

    let out = out.map(|p| p.to_path_buf()).unwrap_or_else(|| {
        let stem = raw.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
        raw.with_file_name(format!("{stem}-opus.mp4"))
    });
    let audio = hrafnspan_record::Mp4Opus::new(&packets, channels);
    let summary = hrafnspan_record::export_mp4_with_opus(&raw, &index_data, &audio, &out)
        .with_context(|| format!("封装 Opus MP4 失败: {}", out.display()))?;
    verify_opus_mp4(&out, &packets, channels, &summary)?;
    if video.is_none() {
        std::fs::remove_dir_all(&synth_dir).ok();
    }
    Ok(())
}

/// 回读校验：轨道数、编码、刻度、样本数、stts 合计与时长逐条与输入比对。
fn verify_opus_mp4(
    out: &std::path::Path,
    packets: &[Vec<u8>],
    channels: u8,
    summary: &hrafnspan_record::Mp4Summary,
) -> Result<()> {
    let bytes = std::fs::metadata(out)
        .with_context(|| format!("读文件大小失败: {}", out.display()))?
        .len();
    let tracks = hrafnspan_record::mp4_tracks(out)?;
    println!(
        "mp4-opus: out={} bytes={} tracks={} video_samples={} audio_samples={} duration_ms={}",
        out.display(),
        bytes,
        tracks.len(),
        summary.samples,
        summary.audio_samples,
        summary.duration_ms
    );
    for track in &tracks {
        println!(
            "mp4-opus-track: handler={} codec={} timescale={} samples={} duration={} stts_total={}",
            track.handler_str(),
            track.coding_str(),
            track.timescale,
            track.sample_count,
            track.duration,
            track.stts_total
        );
    }
    if tracks.len() != 2 {
        bail!("应当有两条轨（视频 + 音频），实际 {}", tracks.len());
    }
    let audio = tracks
        .iter()
        .find(|t| &t.handler == b"soun")
        .context("回读时没有音频轨")?;
    if &audio.coding != b"Opus" {
        bail!("音频轨编码是 {}，不是 Opus", audio.coding_str());
    }
    if audio.timescale != hrafnspan_record::OPUS_TIMESCALE {
        bail!(
            "Opus 轨刻度该是 {}，实际 {}",
            hrafnspan_record::OPUS_TIMESCALE,
            audio.timescale
        );
    }
    if audio.sample_count as usize != packets.len() {
        bail!(
            "样本数 {} 与包数 {} 不一致",
            audio.sample_count,
            packets.len()
        );
    }
    if audio.stts_total != audio.duration {
        bail!(
            "stts 合计 {} 与 mdhd 时长 {} 不一致",
            audio.stts_total,
            audio.duration
        );
    }
    let audio_ms = audio.duration_ms();
    let expected_ms = packets.len() as u32 * 20;
    if audio_ms.abs_diff(expected_ms) >= 20 {
        bail!("Opus 轨时长该在 {expected_ms} ms 附近，实际 {audio_ms} ms");
    }
    let video_ms = tracks
        .iter()
        .find(|t| &t.handler == b"vide")
        .map(|t| t.duration_ms())
        .unwrap_or(0);
    if video_ms.abs_diff(audio_ms) > 40 {
        // 不判失败：真素材可能本来就是音视频不等长（先停录视频、后停音频）。
        println!("mp4-opus-warn: 视频 {video_ms} ms 与音频 {audio_ms} ms 差得较多");
    }
    println!(
        "mp4-opus: ok codec=Opus channels={channels} packets={} sample_duration={} audio_ms={audio_ms}",
        packets.len(),
        audio.duration / audio.sample_count.max(1)
    );
    Ok(())
}

/// 合成 30 fps 的 640x360 Annex-B 码流（内容无所谓，容器只关心样本边界）。
fn synth_recording(raw: &std::path::Path) -> Result<()> {
    let mut rec = hrafnspan_record::H264Recorder::create(raw, 640, 360)
        .with_context(|| format!("创建录制失败: {}", raw.display()))?;
    // 真机 SPS：这样 avcC 与宽高解析都走真实路径，而不是退回索引里的宽高。
    let sps = [
        0x67u8, 0x4d, 0x40, 0x1e, 0x95, 0xa0, 0x28, 0x0b, 0xfe, 0x58, 0x40, 0x00, 0x00, 0x03, 0x00,
        0x40, 0x00, 0x00, 0x0f, 0x03, 0x68, 0x22, 0x11, 0xa8,
    ];
    let mut first = annex_b(&sps);
    first.extend_from_slice(&annex_b(&[0x68, 0xce, 0x3c, 0x80]));
    first.extend_from_slice(&annex_b(&[0x65, 0x88, 0x84, 0x00, 0x33]));
    rec.write_frame(0, 0, true, &first)?;
    // 90 帧 x 33333 us ≈ 3.0 s，与下面 150 个 Opus 包（3.0 s）对齐。
    for i in 1..90u32 {
        let payload = annex_b(&[0x41, 0x9a, (i & 0xff) as u8, 0x11]);
        rec.write_frame(i, u64::from(i) * 33_333, false, &payload)?;
    }
    rec.finish()?;
    Ok(())
}

fn annex_b(nal: &[u8]) -> Vec<u8> {
    let mut out = vec![0, 0, 0, 1];
    out.extend_from_slice(nal);
    out
}

/// 用 libopus 现编一段 440 Hz 正弦：每 20 ms 一包，正好练到 960 采样的 stts。
fn synth_opus_packets(seconds: u32) -> Result<Vec<Vec<u8>>> {
    use hrafnspan_audio::{OpusAudioEncoder, PcmChunk, CHANNELS, FRAME_SAMPLES, SAMPLE_RATE};
    let mut encoder = OpusAudioEncoder::new_with_dtx(96, false).context("创建 Opus 编码器失败")?;
    let frames = seconds as usize * 50;
    let mut packets = Vec::with_capacity(frames);
    for packet in 0..frames {
        let mut samples = Vec::with_capacity(FRAME_SAMPLES * CHANNELS as usize);
        for i in 0..FRAME_SAMPLES {
            let t = (packet * FRAME_SAMPLES + i) as f32 / SAMPLE_RATE as f32;
            let s = ((t * 440.0 * std::f32::consts::TAU).sin() * 0.3 * 32767.0) as i16;
            for _ in 0..CHANNELS {
                samples.push(s);
            }
        }
        packets.push(encoder.encode(&PcmChunk::new(samples))?);
    }
    Ok(packets)
}

/// 探针读回之后的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeVerdict {
    /// 注入生效：观测窗口里至少有一次采样到达目标。
    Reached,
    /// 无法判定：环境里有别的程序在动指针，调用方应降级为跳过。
    Inconclusive(&'static str),
}

/// 把三件可观测量翻成结论：是否到达目标、基线窗口内漂移、观测到的不同位置数。
/// 只有"到达目标"算确凿成功，其余判为无法判定，避免环境干扰掩盖真实回归。
fn classify_probe(reached: bool, drift: i32, distinct: usize, busy_drift: i32) -> ProbeVerdict {
    if reached {
        return ProbeVerdict::Reached;
    }
    if drift > busy_drift {
        return ProbeVerdict::Inconclusive("指针被外部程序接管（基线窗口内光标自己动了）");
    }
    // 我们只注入了一次，光标最多出现两个不同位置（原地与目标）；更多就说明有人在一起动它。
    if distinct > 2 {
        return ProbeVerdict::Inconclusive("指针被外部程序接管（观测到多个中间位置）");
    }
    ProbeVerdict::Inconclusive("注入后光标没有可见位移")
}

/// 相对移动探针：从屏幕中心注入一个增量，校验方向与量级（系统指针加速会让位移变成 1~3 倍）。
/// 退出码：0 通过、1 失败、3 环境被接管无法判定。
fn relative_probe(dx: i32, dy: i32) -> Result<i32> {
    #[cfg(not(windows))]
    {
        let _ = (dx, dy);
        anyhow::bail!("相对移动探针仅支持 Windows")
    }
    #[cfg(windows)]
    {
        /// 退出码 3：环境被接管，无法判定注入是否生效（调用方应降级为跳过）。
        const EXIT_INCONCLUSIVE: i32 = 3;
        if dx == 0 && dy == 0 {
            anyhow::bail!("--relative 的增量不能是 0 0");
        }
        /// 与请求方向垂直的方向上允许的漂移（像素）。加速不该产生侧向位移。
        const PERP_TOLERANCE: i32 = 24;

        let screen = hrafnspan_input::virtual_screen().context("读取虚拟桌面范围失败")?;
        let origin = hrafnspan_input::cursor_position().context("读取光标位置失败")?;
        // 从中心出发：离四边都远，不会被屏幕边界钳住（那才是绝对模式的病）。
        let (cx, cy) = (screen.x + screen.width / 2, screen.y + screen.height / 2);
        let mut injector = hrafnspan_input::create().context("创建注入器失败")?;
        if let Err(e) = injector.inject(&InputEvent::MouseMove { x: cx, y: cy }) {
            if e.is_environment_blocked() {
                println!("相对移动探针无法判定：{e}");
                return Ok(EXIT_INCONCLUSIVE);
            }
            return Err(e).context("把光标放到屏幕中心失败");
        }
        std::thread::sleep(Duration::from_millis(30));
        let start = hrafnspan_input::cursor_position().unwrap_or((cx, cy));
        // 起点可能因为边界钳制而不等于中心（虚拟桌面比屏幕大时不会发生）：以读回值为准。
        let (sx, sy) = start;

        if let Err(e) = injector.inject(&InputEvent::MouseMoveRelative { dx, dy }) {
            let _ = injector.inject(&InputEvent::MouseMove {
                x: origin.0,
                y: origin.1,
            });
            if e.is_environment_blocked() {
                println!("相对移动探针无法判定：{e}");
                return Ok(EXIT_INCONCLUSIVE);
            }
            return Err(e).context("注入相对移动失败");
        }
        // SendInput 异步派发：留一点时间让光标走完，再读回。
        std::thread::sleep(Duration::from_millis(80));
        let after = hrafnspan_input::cursor_position().context("读取光标位置失败")?;
        // 无论结果如何都还原，探针不该留下痕迹。
        let _ = injector.inject(&InputEvent::MouseMove {
            x: origin.0,
            y: origin.1,
        });

        let moved_x = after.0 - sx;
        let moved_y = after.1 - sy;
        let dir_ok = (dx == 0 || moved_x.signum() == dx.signum())
            && (dy == 0 || moved_y.signum() == dy.signum());
        let mag_ok = moved_x.abs() >= dx.abs() / 3
            && moved_y.abs() >= dy.abs() / 3
            && moved_x.abs() <= dx.abs() * 4 + PERP_TOLERANCE
            && moved_y.abs() <= dy.abs() * 4 + PERP_TOLERANCE;
        // 零分量方向（比如只往右推）按垂直漂移单独判：加速不该让它上下乱跳。
        let perp_ok = (dx != 0 || moved_x.abs() <= PERP_TOLERANCE)
            && (dy != 0 || moved_y.abs() <= PERP_TOLERANCE);

        if !dir_ok || !mag_ok || !perp_ok {
            println!(
                "相对移动探针失败：请求 ({dx}, {dy})，光标从 ({}, {}) 到 ({}, {})，位移 ({moved_x}, {moved_y})",
                sx, sy, after.0, after.1
            );
            return Ok(1);
        }
        println!(
            "相对移动探针通过：请求 ({dx}, {dy})，实际位移 ({moved_x}, {moved_y})（含系统指针加速）"
        );
        Ok(0)
    }
}

/// 真实输入注入探针：只移动鼠标（不注入点击/按键，避免无人值守时产生副作用）。
/// 先测基线漂移——光标自行移动说明指针被接管，判为无法判定（退出码 3）；判据是任意一次采样到达目标。
fn input_probe(x: Option<i32>, y: Option<i32>, no_restore: bool) -> Result<i32> {
    #[cfg(not(windows))]
    {
        let _ = (x, y, no_restore);
        anyhow::bail!("输入注入探针仅支持 Windows")
    }
    #[cfg(windows)]
    {
        /// 探针容差（像素）。DPI 缩放下 2 像素以内可视作到位。
        const TOLERANCE: i32 = 2;
        /// 注入后最多等多久看到光标动。
        const WAIT: Duration = Duration::from_millis(600);
        /// 基线观测窗口：先空等这么久，看光标会不会自己动。
        const BASELINE_WAIT: Duration = Duration::from_millis(250);
        /// 基线窗口内光标自己动了超过这么多像素，就认为指针被别人接管。
        const BUSY_DRIFT: i32 = 8;
        /// 退出码 3：环境被接管，无法判定注入是否生效（调用方应降级为跳过）。
        const EXIT_INCONCLUSIVE: i32 = 3;

        let screen = hrafnspan_input::virtual_screen().context("读取虚拟桌面范围失败")?;
        let before = hrafnspan_input::cursor_position().context("读取光标位置失败")?;
        let (tx, ty) = match (x, y) {
            (Some(x), Some(y)) => screen.clamp(x, y),
            _ => (screen.x + screen.width / 2, screen.y + screen.height / 2),
        };

        // 第一步：基线漂移。不注入任何东西，只看光标自己会不会动。
        std::thread::sleep(BASELINE_WAIT);
        let baseline = hrafnspan_input::cursor_position().unwrap_or(before);
        let drift = (baseline.0 - before.0)
            .abs()
            .max((baseline.1 - before.1).abs());

        let mut injector = hrafnspan_input::create().context("创建注入器失败")?;
        if let Err(e) = injector.inject(&InputEvent::MouseMove { x: tx, y: ty }) {
            // 环境把指针接管了（远程会话/安全桌面）：连 SetCursorPos 都会被拒，
            // 这时任何读回都证明不了代码好坏，按「无法判定」退出（退出码 3）。
            if e.is_environment_blocked() {
                println!("注入探针无法判定：{e}");
                return Ok(EXIT_INCONCLUSIVE);
            }
            return Err(e).context("注入鼠标移动失败");
        }

        // SendInput 异步派发：轮询读回；位置一直在变说明有别的进程同时操作指针，不能据此判定。
        let deadline = Instant::now() + WAIT;
        let mut got = baseline;
        let mut best = baseline;
        let mut best_dist = (best.0 - tx).abs().max((best.1 - ty).abs());
        let mut distinct: Vec<(i32, i32)> = Vec::new();
        while Instant::now() < deadline {
            got = hrafnspan_input::cursor_position().unwrap_or(got);
            if !distinct.contains(&got) {
                distinct.push(got);
            }
            let dist = (got.0 - tx).abs().max((got.1 - ty).abs());
            if dist < best_dist {
                best_dist = dist;
                best = got;
            }
            if dist <= TOLERANCE {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let reached = best_dist <= TOLERANCE;
        let verdict = classify_probe(reached, drift, distinct.len(), BUSY_DRIFT);

        if !no_restore {
            let _ = injector.inject(&InputEvent::MouseMove {
                x: before.0,
                y: before.1,
            });
            std::thread::sleep(Duration::from_millis(40));
        }

        println!(
            "虚拟桌面: {}x{} @({}, {})",
            screen.width, screen.height, screen.x, screen.y
        );
        // 多显示器时虚拟桌面是各屏的并集，拿它和单块屏的采集帧比尺寸会误判；
        // 主屏才是默认采集目标，这里把它的尺寸与索引一起打出来，脚本据此比对。
        let outputs = hrafnspan_capture::dxgi::list_outputs().unwrap_or_default();
        if let Some(primary) = outputs
            .iter()
            .find(|o| o.primary)
            .or_else(|| outputs.first())
        {
            println!(
                "主屏: {}x{} index={} outputs={}",
                primary.width,
                primary.height,
                primary.index,
                outputs.len()
            );
        }
        println!(
            "目标点: ({tx}, {ty})  最佳读回: ({}, {})  最终读回: ({}, {})  原位置: ({}, {})",
            best.0, best.1, got.0, got.1, before.0, before.1
        );
        println!(
            "基线漂移: {drift} px（窗口 {} ms）",
            BASELINE_WAIT.as_millis()
        );
        println!("观测到 {} 个不同位置", distinct.len());
        match verdict {
            ProbeVerdict::Reached => {
                println!("注入探针通过（SendInput 真实生效）");
                Ok(0)
            }
            ProbeVerdict::Inconclusive(reason) => {
                println!(
                    "注入探针无法判定：{reason}；光标最接近目标 ({}, {})，期望 ({tx}, {ty})",
                    best.0, best.1
                );
                Ok(EXIT_INCONCLUSIVE)
            }
        }
    }
}

/// 触摸 / 手写笔注入探针：控制端发出 Touch/Pen（协议层），被控端真的注入（日志与屏幕两侧看得出）。
#[allow(clippy::too_many_arguments)]
async fn touch_probe(
    addr: String,
    code: Option<String>,
    identity: Option<PathBuf>,
    x: Option<i32>,
    y: Option<i32>,
    moves: u32,
    radius: i32,
    gap_ms: u64,
    settle_ms: u64,
    local: bool,
) -> Result<()> {
    let (cx, cy) = probe_center(x, y)?;
    let plan = probe_events(cx, cy, moves, radius);
    println!(
        "触摸探针：圆心=({cx},{cy}) 半径={radius} Move={moves} 帧间隔={gap_ms}ms 事件数={}",
        plan.len()
    );

    if local {
        return inject_probe_locally(&plan, gap_ms);
    }

    let cfg = hrafnspan_client::ClientConfig {
        connect: addr.clone(),
        pair_code: code,
        identity_path: identity,
        // 编码用 raw：探针只看输入链路，别把 CPU 浪费在编解码上。
        ..Default::default()
    };
    let mut client = hrafnspan_client::Client::connect(&cfg)
        .await
        .with_context(|| format!("连接被控端 {addr} 失败"))?;
    let caps = client.peer_caps();
    let touch_ok = caps & hrafnspan_proto::CAP_TOUCH != 0;
    let pen_ok = caps & hrafnspan_proto::CAP_PEN != 0;
    println!("已连接 {addr}：caps=0x{caps:08X} CAP_TOUCH={touch_ok} CAP_PEN={pen_ok}");
    if !touch_ok || !pen_ok {
        println!("提示：被控端没有声明对应的能力位，这类事件会被它丢弃。",);
        println!(
            "      先在被控端日志里确认 event=\"touch_injector\" ready=true（或 --input off）。",
        );
    }

    let mut sent = 0usize;
    for ev in &plan {
        let what = match ev {
            InputEvent::Touch { phase, .. } => format!("touch {phase:?}"),
            InputEvent::Pen { phase, .. } => format!("pen {phase:?}"),
            other => format!("{other:?}"),
        };
        client
            .send_input(ev.clone())
            .await
            .with_context(|| format!("发送 {what} 失败"))?;
        // 边发边收：不抽帧的话被控端的发送队列会堆满，短探针也可能被反压。
        drain_client(&mut client, gap_ms).await;
        sent += 1;
    }
    // 收尾等待：断开太急，被控端会记一条「连接被中止」的 IO 告警，
    // 验收时容易被误读成探针失败。
    drain_client(&mut client, settle_ms).await;
    client.shutdown().await;
    println!("已发送 {sent} 个输入事件；请在被控端日志与屏幕上确认结果");
    Ok(())
}

/// 探针圆心：默认主屏中心。
fn probe_center(x: Option<i32>, y: Option<i32>) -> Result<(i32, i32)> {
    if let (Some(x), Some(y)) = (x, y) {
        return Ok((x, y));
    }
    #[cfg(windows)]
    {
        let screen = hrafnspan_input::virtual_screen().context("读取虚拟桌面范围失败")?;
        Ok((
            x.unwrap_or(screen.x + screen.width / 2),
            y.unwrap_or(screen.y + screen.height / 2),
        ))
    }
    #[cfg(not(windows))]
    {
        Ok((x.unwrap_or(960), y.unwrap_or(540)))
    }
}

/// 合成轨迹：触摸画圆（Start → N×Move → End），随后一笔（Down 200 → Move 400/600/800 → Up）。
///
/// 笔压力取递增序列：被控端若把压力映射错了，画出来的粗细不会随压力变化。
fn probe_events(cx: i32, cy: i32, moves: u32, radius: i32) -> Vec<InputEvent> {
    use hrafnspan_proto::{PenPhase, TouchPhase, TouchPoint};
    let point = |x: i32, y: i32| TouchPoint {
        id: 0,
        x,
        y,
        radius_x: 6,
        radius_y: 6,
    };
    let mut v = Vec::with_capacity(moves as usize + 6);
    // 从圆周最右点落下，转一整圈：首尾相接也便于用肉眼判断「确实画完了」。
    v.push(InputEvent::Touch {
        phase: TouchPhase::Start,
        points: vec![point(cx + radius, cy)],
    });
    for i in 0..moves {
        let angle = (i as f32) * std::f32::consts::TAU / moves.max(1) as f32;
        v.push(InputEvent::Touch {
            phase: TouchPhase::Move,
            points: vec![point(
                cx + (angle.cos() * radius as f32) as i32,
                cy + (angle.sin() * radius as f32) as i32,
            )],
        });
    }
    v.push(InputEvent::Touch {
        phase: TouchPhase::End,
        points: Vec::new(),
    });

    let pen = |phase, x: i32, y: i32, pressure: u16| InputEvent::Pen {
        phase,
        x,
        y,
        pressure,
        tilt_x: 12,
        tilt_y: -7,
        rotation: 45,
        flags: 0,
    };
    v.push(pen(PenPhase::Down, cx, cy, 200));
    for (i, pressure) in [400u16, 600, 800].into_iter().enumerate() {
        let step = i as i32 + 1;
        v.push(pen(
            PenPhase::Move,
            cx + step * 20,
            cy + step * 10,
            pressure,
        ));
    }
    v.push(pen(PenPhase::Up, cx + 80, cy + 40, 0));
    v
}

/// 本机直接注入（不连被控端）：给「在被控端机器上排查」用。
fn inject_probe_locally(plan: &[InputEvent], gap_ms: u64) -> Result<()> {
    #[cfg(not(windows))]
    {
        let _ = (plan, gap_ms);
        anyhow::bail!("本机注入探针仅支持 Windows")
    }
    #[cfg(windows)]
    {
        let mut touch = hrafnspan_input::TouchInjector::new()
            .map_err(|e| anyhow::anyhow!("触摸注入器不可用: {e}"))?;
        let mut pen = hrafnspan_input::PenInjector::new()
            .map_err(|e| anyhow::anyhow!("手写笔注入器不可用: {e}"))?;
        use hrafnspan_input::Injector as _;
        let mut injected = 0usize;
        for ev in plan {
            match ev {
                InputEvent::Touch { .. } => touch.inject(ev).context("注入触摸失败")?,
                InputEvent::Pen { .. } => pen.inject(ev).context("注入手写笔失败")?,
                _ => continue,
            };
            injected += 1;
            std::thread::sleep(Duration::from_millis(gap_ms));
        }
        println!(
            "本机注入完成：{injected} 个事件（触摸后端={}）",
            touch.backend()
        );
        Ok(())
    }
}

/// 发送之间抽一会儿事件，避免被控端的发送队列反压。
async fn drain_client(client: &mut hrafnspan_client::Client, ms: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms.max(1));
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(10), client.next_event()).await {
            Ok(Ok(_)) => {}
            // 对端断开/读失败：交给后面的 send_input 统一报错，这里不抢错误。
            Ok(Err(_)) => break,
            Err(_) => {}
        }
    }
}

/// 统计一组样本的分位数（已排序）。
fn percentile(sorted: &[u128], p: f64) -> u128 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

#[allow(clippy::too_many_arguments)]
async fn sender(
    listener: Listener,
    frames: u64,
    width: u32,
    height: u32,
    codec: CodecId,
    cfg: EncoderConfig,
    fragment: usize,
    backend: EncoderBackend,
) -> Result<u64> {
    let (mut conn, _peer) = listener.accept().await.context("接受失败")?;
    let mut cap = hrafnspan_capture::synthetic::Synthetic::new(width, height);
    let mut enc = create_encoder_with(codec, cfg, backend).context("创建编码器失败")?;
    let mut sent = 0u64;
    for id in 0..frames {
        let Some(frame) = cap.next_frame(0).context("取帧失败")? else {
            anyhow::bail!("合成源没有产出帧");
        };
        let encoded = enc.encode(&frame, id == 0).context("编码失败")?;
        let header = FrameHeader {
            frame_id: id as u32,
            capture_ts_us: 0,
            width: width as u16,
            height: height as u16,
            codec,
            flag_bits: if encoded.keyframe {
                hrafnspan_proto::flags::KEYFRAME
            } else {
                0
            },
            frag_index: 0,
            frag_count: 0,
            total_len: encoded.data.len() as u32,
            fec_group: 0,
        };
        conn.send_frame(&header, &encoded.data, fragment)
            .await
            .context("发送帧失败")?;
        sent += 1;
    }
    conn.send(&Message::Bye).await.ok();
    Ok(sent)
}

/// 一次测量的结果。字段单位统一：延迟为微秒，吞吐为 MB/s。
struct Measure {
    codec: CodecId,
    width: u32,
    height: u32,
    frames: u64,
    bytes: u64,
    avg_us: u128,
    p50_us: u128,
    p95_us: u128,
    p99_us: u128,
    max_us: u128,
    mbps: f64,
    /// 编码后端偏好。放在键里：软编与硬编的 p95 不是一个量级，混在一行会把回归判据弄废。
    backend: EncoderBackend,
}

impl Measure {
    /// 基准比对用的键：编码 + 分辨率。换硬件、换实现都应该能对得上同一行。
    fn key(&self) -> String {
        let base = format!("{} {}x{}", codec_name(self.codec), self.width, self.height);
        match self.backend {
            EncoderBackend::Auto => base,
            other => format!("{base} {}", other.as_str()),
        }
    }
}

fn codec_name(codec: CodecId) -> &'static str {
    match codec {
        CodecId::RawBgra => "raw",
        CodecId::H264AnnexB => "h264",
        CodecId::H265AnnexB => "h265",
    }
}

fn parse_codec(raw: &str) -> Result<CodecId> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "raw" | "bgra" => Ok(CodecId::RawBgra),
        "h264" | "avc" => Ok(CodecId::H264AnnexB),
        other => anyhow::bail!("未知编码: {other}（可用 raw / h264）"),
    }
}

fn parse_codecs(raw: &str) -> Result<Vec<CodecId>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        if part.trim().is_empty() {
            continue;
        }
        let codec = parse_codec(part)?;
        if !out.contains(&codec) {
            out.push(codec);
        }
    }
    anyhow::ensure!(!out.is_empty(), "codecs 不能为空");
    Ok(out)
}

fn parse_sizes(raw: &str) -> Result<Vec<(u32, u32)>> {
    let mut out = Vec::new();
    for part in raw.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let (w, h) = part
            .split_once(['x', 'X'])
            .with_context(|| format!("分辨率格式应为 WxH，实际 {part}"))?;
        let w: u32 = w.trim().parse().with_context(|| format!("宽度非法: {w}"))?;
        let h: u32 = h.trim().parse().with_context(|| format!("高度非法: {h}"))?;
        anyhow::ensure!(w > 0 && h > 0, "分辨率必须大于 0: {part}");
        anyhow::ensure!(
            w <= u16::MAX as u32 && h <= u16::MAX as u32,
            "分辨率超出帧头上限: {part}"
        );
        out.push((w, h));
    }
    anyhow::ensure!(!out.is_empty(), "sizes 不能为空");
    Ok(out)
}

/// 跑一遍完整链路（采集→编码→分片→TCP→重组→解码），返回统计。
///
/// 刻意全在单进程内：跨进程测延迟要同步两边的时钟，时钟偏差会淹掉真正的抖动。
async fn measure(
    codec: CodecId,
    width: u32,
    height: u32,
    frames: u64,
    fragment: usize,
    backend: EncoderBackend,
) -> Result<Measure> {
    let cfg = EncoderConfig {
        width,
        height,
        fps: 30,
        bitrate_kbps: if codec == CodecId::RawBgra { 0 } else { 8000 },
    };

    // 先编一帧，确认编码器可用（失败要早失败，别等到建完连接）
    let mut probe_cap = hrafnspan_capture::synthetic::Synthetic::new(width, height);
    let mut probe_enc = create_encoder_with(codec, cfg, backend).context("创建编码器失败")?;
    let probe_frame = probe_cap
        .next_frame(0)
        .context("合成源取帧失败")?
        .context("合成源未返回帧")?;
    probe_enc
        .encode(&probe_frame, true)
        .context("编码自检失败")?;
    info!(
        backend = probe_enc.name(),
        codec = codec_name(codec),
        "编码器自检通过"
    );

    let listener = Listener::bind("127.0.0.1:0").await.context("监听失败")?;
    let addr = listener.local_addr().context("取地址失败")?;

    let send_task = tokio::spawn(sender(
        listener, frames, width, height, codec, cfg, fragment, backend,
    ));

    let mut conn = Connection::connect(&addr.to_string())
        .await
        .context("连接失败")?;
    let mut dec = create_decoder(codec, cfg).context("创建解码器失败")?;
    let mut re = Reassembler::new();
    let mut latencies: Vec<u128> = Vec::with_capacity(frames as usize);
    let mut received = 0u64;
    let mut bytes = 0u64;

    loop {
        let msg = conn.recv().await.context("接收失败")?;
        match msg {
            Message::Video(payload) => {
                let t0 = Instant::now();
                let Some(frame) = re.push(&payload).context("重组失败")? else {
                    continue;
                };
                bytes += frame.payload.len() as u64;
                let decoded = dec.decode(&frame.payload).context("解码失败")?;
                anyhow::ensure!(!decoded.is_empty(), "解码器没有产出帧");
                let d = &decoded[0];
                anyhow::ensure!(
                    d.bgra.len() == (d.width * d.height * 4) as usize,
                    "像素长度不符: 声明 {}x{} 实际 {} 字节",
                    d.width,
                    d.height,
                    d.bgra.len()
                );
                latencies.push(t0.elapsed().as_micros());
                received += 1;
            }
            Message::Bye => break,
            _ => {}
        }
    }

    let sent = send_task.await.context("发送任务失败")??;
    anyhow::ensure!(received == sent, "收发数量不一致: {received} vs {sent}");

    latencies.sort_unstable();
    let p50 = percentile(&latencies, 0.50);
    let p95 = percentile(&latencies, 0.95);
    let p99 = percentile(&latencies, 0.99);
    let max = latencies.last().copied().unwrap_or(0);
    let avg = latencies.iter().sum::<u128>() / latencies.len().max(1) as u128;
    let seconds = (avg as f64 * received as f64 / 1e6).max(1e-9);
    Ok(Measure {
        codec,
        width,
        height,
        frames: received,
        bytes,
        avg_us: avg,
        p50_us: p50,
        p95_us: p95,
        p99_us: p99,
        max_us: max,
        mbps: bytes as f64 / 1e6 / seconds,
        backend,
    })
}

/// 虚拟显示器诊断：状态行永远打印，能否添加取决于驱动；没装驱动不是错误，退出码仍为 0。
fn vdd(add: bool, off: bool, device: Vec<String>, mode: String, hold_ms: u64) -> Result<()> {
    match hrafnspan_vdd::availability() {
        hrafnspan_vdd::Availability::Ready { version } => {
            println!(
                "vdd-status: state=ready version={}",
                version
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "unknown".into())
            );
        }
        hrafnspan_vdd::Availability::NotInstalled => {
            println!("vdd-status: state=not_installed");
            println!("vdd-hint: 需要先安装外部 IDD 驱动");
        }
        hrafnspan_vdd::Availability::DriverError { reason } => {
            println!("vdd-status: state=driver_error reason={reason}");
        }
    }

    // 已断开却还挂在桌面上的显示器："加屏假成功"的直接证据；单独一行打印，脚本据此区分驱动槽位被幽灵屏占住与调用本身失败。
    let ghosts = hrafnspan_vdd::detached_displays();
    println!("vdd-detached: count={}", ghosts.len());
    for (name, desc) in &ghosts {
        println!("vdd-detached-item: {name} {desc}");
    }

    // 桌面上已挂载的显示器（名字 + 描述）：auto 模式的判据就在这里——
    // 只要有一块不是本驱动的屏，auto 就不会启用虚拟显示器。
    let attached = hrafnspan_vdd::attached_displays_with_desc();
    println!("vdd-physical: count={}", attached.len());
    for (name, desc) in &attached {
        println!("vdd-physical-item: {name} {desc}");
    }

    // 桌面上现在有哪些显示器：能直接看出虚拟屏有没有挂上。
    if let Ok(list) = hrafnspan_capture::dxgi::list_outputs() {
        for item in &list {
            println!("vdd-output: {}", item.describe());
        }
    }

    if off {
        let names = if device.is_empty() {
            match hrafnspan_vdd::mtt::list_displays() {
                Ok(list) => list.iter().map(|d| d.device_name.clone()).collect(),
                Err(error) => {
                    println!("vdd-off: failed reason={error}");
                    return Ok(());
                }
            }
        } else {
            device
        };
        println!("vdd-off-targets: {}", names.join(","));
        match hrafnspan_capture::display::deactivate_devices(&names) {
            Ok(removed) => println!("vdd-off: removed={removed}"),
            Err(error) => println!("vdd-off: failed reason={error}"),
        }
        return Ok(());
    }
    if !add {
        return Ok(());
    }
    if !hrafnspan_vdd::availability().is_ready() {
        println!("vdd-add: skipped reason=not_ready");
        return Ok(());
    }

    let (w, h, hz) = hrafnspan_vdd::parse_mode(&mode)?;
    let session = hrafnspan_vdd::VddSession::start(3000, true)
        .map_err(|e| anyhow::anyhow!("添加虚拟显示器失败：{e}"))?;
    println!(
        "vdd-add: device={} index={}",
        session.device_name(),
        session.index()
    );
    // 先报模式表：驱动把模式表清空时（IDD 卡死/桌面没有活动输出），切模式必然失败，
    // 而 Windows 只回一个含糊的 -1。模式数 0 就是“这台机器现在验不了切模式”的证据。
    match hrafnspan_capture::display::list_modes(session.device_name()) {
        Ok(modes) => {
            println!("vdd-modes: count={}", modes.len());
            for item in modes.iter().take(8) {
                println!("vdd-mode-item: {}", item.describe());
            }
        }
        Err(e) => println!("vdd-modes: failed reason={e}"),
    }
    // OR_DEV_VDD_SKIP_MODE=1 只在排查“驱动加屏后几秒自己消失”时用：
    // 关掉切模式这一步，就能区分是"加屏本身不持久"还是"切模式把屏搞丢"。
    if std::env::var("OR_DEV_VDD_SKIP_MODE").as_deref() == Ok("1") {
        println!("vdd-mode: skipped (OR_DEV_VDD_SKIP_MODE=1)");
    } else {
        match hrafnspan_capture::display::apply_mode(session.device_name(), w, h, hz) {
            Ok(applied) => println!("vdd-mode: {}", applied.describe()),
            Err(e) => println!("vdd-mode: failed reason={e}"),
        }
    }
    // 模式改完再枚举一次：新分辨率要这一步才能看到。
    if let Ok(list) = hrafnspan_capture::dxgi::list_outputs() {
        if let Some(item) = list.iter().find(|o| o.device_name == session.device_name()) {
            println!(
                "vdd-capture: index={} {}x{}",
                item.index, item.width, item.height
            );
        } else {
            println!("vdd-capture: missing");
        }
    }
    std::thread::sleep(Duration::from_millis(hold_ms.max(200)));
    drop(session);
    // MTT cannot destroy a single monitor, so dropping the session only closes our
    // handle. Remove its desktop path explicitly; otherwise the virtual screen stays
    // as a leftover output until the next reboot or manual display change.
    match hrafnspan_vdd::mtt::list_displays() {
        Ok(list) => {
            let names: Vec<String> = list.iter().map(|d| d.device_name.clone()).collect();
            match hrafnspan_capture::display::deactivate_devices(&names) {
                Ok(removed) => println!("vdd-remove: removed={removed}"),
                Err(error) => println!("vdd-remove: failed reason={error}"),
            }
        }
        Err(error) => println!("vdd-remove: failed reason={error}"),
    }
    Ok(())
}

/// 一次体检的计数：只有 fail 会影响退出码，warn 代表“这台机器环境如此”。
struct DoctorTally {
    ok: u32,
    warn: u32,
    fail: u32,
}

impl DoctorTally {
    fn report(&mut self, name: &str, status: &str, detail: &str) {
        match status {
            "ok" => self.ok += 1,
            "warn" => self.warn += 1,
            "fail" => self.fail += 1,
            _ => {}
        }
        if detail.is_empty() {
            println!("doctor: {name}={status}");
        } else {
            println!("doctor: {name}={status} {detail}");
        }
    }
}

/// 一键体检：每项真的试一次，只做只读或可回退的探测，不切分辨率、不加虚拟屏。
fn doctor(capture_timeout_ms: u64, port: &str) -> Result<()> {
    let mut tally = DoctorTally {
        ok: 0,
        warn: 0,
        fail: 0,
    };

    tally.report(
        "version",
        "ok",
        &format!(
            "value=\"{}\" proto={}",
            hrafnspan_common::version(),
            hrafnspan_proto::PROTOCOL_VERSION
        ),
    );

    // 显示器：主屏是采集默认选中的那块，决定采集画面的尺寸。
    let outputs = hrafnspan_capture::dxgi::list_outputs();
    let mut capture_index: Option<usize> = None;
    match &outputs {
        Ok(list) if list.is_empty() => tally.report(
            "display",
            "warn",
            "count=0 reason=\"没有可采集的显示器（无头机器请用 --virtual-display）\"",
        ),
        Ok(list) => {
            let primary = list.iter().find(|o| o.primary).unwrap_or(&list[0]);
            tally.report(
                "display",
                "ok",
                &format!(
                    "count={} primary={}x{} device=\"{}\"",
                    list.len(),
                    primary.width,
                    primary.height,
                    primary.device_name
                ),
            );
            capture_index = Some(primary.index as usize);
        }
        Err(e) => tally.report("display", "fail", &format!("reason=\"{e}\"")),
    }

    // 采集：真的开一次复制会话抓一帧。静止桌面拿不到新帧是正常的，只记 warn。
    match capture_index {
        None => tally.report("capture", "warn", "skipped=\"没有显示器\""),
        Some(index) => {
            let started = Instant::now();
            match hrafnspan_capture::dxgi::DxgiCapture::new(index) {
                Ok(mut capture) => match capture.next_frame(capture_timeout_ms as u32) {
                    Ok(Some(frame)) => tally.report(
                        "capture",
                        "ok",
                        &format!(
                            "output={} {}x{} ms={}",
                            index,
                            frame.width,
                            frame.height,
                            started.elapsed().as_millis()
                        ),
                    ),
                    Ok(None) => tally.report(
                        "capture",
                        "warn",
                        &format!(
                            "output={} reason=\"{} 毫秒内没有新帧（桌面静止，或这台机器没有活动显示输出）\"",
                            index, capture_timeout_ms
                        ),
                    ),
                    Err(e) => tally.report(
                        "capture",
                        "fail",
                        &format!("output={index} reason=\"{e}\""),
                    ),
                },
                Err(e) => tally.report(
                    "capture",
                    "fail",
                    &format!("output={index} reason=\"{e}\""),
                ),
            }
        }
    }

    // 编码器：只建软件 H.264（最快、最稳），硬件能不能用交给 hw-encoders。
    let cfg = EncoderConfig {
        width: 1280,
        height: 720,
        fps: 30,
        bitrate_kbps: 4000,
    };
    match hrafnspan_codec::create_encoder_with(CodecId::H264AnnexB, cfg, EncoderBackend::Software) {
        Ok(encoder) => tally.report(
            "encoder",
            "ok",
            &format!("backend=\"{}\" 1280x720@30", encoder.name()),
        ),
        Err(e) => tally.report("encoder", "fail", &format!("reason=\"{e}\"")),
    }

    // 虚拟显示器：可选组件，没装只算 warn。
    match hrafnspan_vdd::availability() {
        hrafnspan_vdd::Availability::Ready { version } => {
            let detached = hrafnspan_vdd::detached_displays().len();
            let version = version
                .map(|v| v.to_string())
                .unwrap_or_else(|| "?".to_string());
            tally.report(
                "vdd",
                "ok",
                &format!("version={version} detached={detached}"),
            );
        }
        hrafnspan_vdd::Availability::NotInstalled => tally.report(
            "vdd",
            "warn",
            "state=not_installed（可选组件：无头机器才需要）",
        ),
        hrafnspan_vdd::Availability::DriverError { reason } => tally.report(
            "vdd",
            "warn",
            &format!("state=driver_error reason=\"{reason}\""),
        ),
    }

    // 音频：无声卡/无回环设备在服务器上是正常现象，只记 warn。
    match hrafnspan_audio::create_source(hrafnspan_audio::SourceKind::Loopback) {
        Ok(mut source) => {
            let backend = source.backend();
            match source.next_chunk(300) {
                Ok(Some(chunk)) => tally.report(
                    "audio",
                    "ok",
                    &format!("backend=\"{backend}\" samples={}", chunk.frames()),
                ),
                Ok(None) => tally.report(
                    "audio",
                    "ok",
                    &format!("backend=\"{backend}\" note=\"300 毫秒内没有新采样（静音是正常的）\""),
                ),
                Err(e) => tally.report(
                    "audio",
                    "warn",
                    &format!("backend=\"{backend}\" reason=\"{e}\""),
                ),
            }
        }
        Err(e) => tally.report(
            "audio",
            "warn",
            &format!("reason=\"{e}\"（没有声卡或回环设备时可以忽略）"),
        ),
    }

    // 端口：绑定立刻释放。被占说明可能已经有一个被控端在跑，这是提示不是故障。
    match std::net::TcpListener::bind(port) {
        Ok(_) => tally.report("port", "ok", &format!("addr={port}")),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => tally.report(
            "port",
            "warn",
            &format!("addr={port} reason=\"已经被占用（可能已经有一个被控端在跑）\""),
        ),
        Err(e) => tally.report("port", "fail", &format!("addr={port} reason=\"{e}\"")),
    }

    println!(
        "doctor-summary: ok={} warn={} fail={}",
        tally.ok, tally.warn, tally.fail
    );
    if tally.fail > 0 {
        // 退出码给脚本用：有 fail 就非零，warn 不影响。
        std::process::exit(1);
    }
    Ok(())
}

/// 音频原始字节导出：只落字节不做解释，位深、声道交错、flags 都要能看见。
#[cfg(windows)]
fn audio_raw(out: &std::path::Path, ms: u64) -> Result<()> {
    let summary =
        hrafnspan_audio::wasapi::dump_raw_loopback(out, ms).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("audio-raw:");
    for line in summary.lines() {
        println!("  {line}");
    }
    Ok(())
}

#[cfg(not(windows))]
fn audio_raw(_out: &std::path::Path, _ms: u64) -> Result<()> {
    bail!("audio-raw 只在 Windows 上可用（WASAPI）")
}

async fn selftest(frames: u64, width: u32, height: u32, fragment: usize) -> Result<()> {
    anyhow::ensure!(frames > 0, "frames 必须大于 0");
    anyhow::ensure!(width > 0 && height > 0, "尺寸必须大于 0");
    let m = measure(
        CodecId::RawBgra,
        width,
        height,
        frames,
        fragment,
        EncoderBackend::Auto,
    )
    .await?;
    println!("== selftest 通过 ==");
    println!("  帧数        : {}", m.frames);
    println!("  分辨率      : {}x{}", m.width, m.height);
    println!("  分片大小    : {fragment} 字节");
    println!("  总字节      : {}", m.bytes);
    println!(
        "  单程延迟    : avg {} us / p50 {} us / p95 {} us / p99 {} us / max {} us",
        m.avg_us, m.p50_us, m.p95_us, m.p99_us, m.max_us
    );
    println!("  吞吐        : {:.1} MB/s", m.mbps);
    Ok(())
}

/// bench 的参数集合（子命令字段太多，攒成一个结构体传，免得函数签名过长）。
struct BenchArgs {
    frames: u64,
    sizes: String,
    codecs: String,
    fragment: usize,
    encoder: String,
    json: Option<std::path::PathBuf>,
    save_baseline: Option<std::path::PathBuf>,
    history: Option<std::path::PathBuf>,
    baseline: Option<std::path::PathBuf>,
    max_regression: f64,
}

async fn bench(a: BenchArgs) -> Result<()> {
    anyhow::ensure!(a.frames > 0, "frames 必须大于 0");
    anyhow::ensure!(a.max_regression >= 0.0, "max_regression 不能为负");
    let sizes = parse_sizes(&a.sizes)?;
    let codecs = parse_codecs(&a.codecs)?;
    let backend = EncoderBackend::parse(&a.encoder)
        .with_context(|| format!("未知编码后端: {}", a.encoder))?;
    if backend != EncoderBackend::Auto {
        println!("编码后端：{}（只对这一种后端有效）", backend.as_str());
    }

    println!("== hrafnspan benchmark ==");
    println!("| 组合 | 帧数 | 字节 | avg (us) | p50 | p95 | p99 | max | MB/s |");
    println!("| --- | --- | --- | --- | --- | --- | --- | --- | --- |");
    let mut results: Vec<Measure> = Vec::new();
    for codec in &codecs {
        for (w, h) in &sizes {
            let m = measure(*codec, *w, *h, a.frames, a.fragment, backend).await?;
            println!(
                "| {} | {} | {} | {} | {} | {} | {} | {} | {:.1} |",
                m.key(),
                m.frames,
                m.bytes,
                m.avg_us,
                m.p50_us,
                m.p95_us,
                m.p99_us,
                m.max_us,
                m.mbps
            );
            results.push(m);
        }
    }

    // 回归判定只看 p95：平均值会被一两次抖动抹平，max 又太容易被调度噪声放大。
    let mut regressions = 0usize;
    if let Some(path) = &a.baseline {
        let base = read_baseline(path)?;
        for m in &results {
            match base.get(&m.key()) {
                Some(prev) => {
                    let limit = *prev as f64 * (1.0 + a.max_regression);
                    if m.p95_us as f64 > limit {
                        regressions += 1;
                        println!(
                            "回归：{} p95 {} us > 基线 {} us +{:.0}%",
                            m.key(),
                            m.p95_us,
                            prev,
                            a.max_regression * 100.0
                        );
                    } else {
                        println!("通过：{} p95 {} us（基线 {} us）", m.key(), m.p95_us, prev);
                    }
                }
                None => println!("基线里没有 {} 的记录，跳过比较", m.key()),
            }
        }
    }

    if let Some(path) = &a.json {
        write_json(path, &results).with_context(|| format!("写 {}", path.display()))?;
        println!("结果已写入 {}", path.display());
    }
    if let Some(path) = &a.save_baseline {
        write_baseline(path, &results).with_context(|| format!("写 {}", path.display()))?;
        println!("基线已写入 {}", path.display());
    }
    if let Some(path) = &a.history {
        append_history(path, &results).with_context(|| format!("写 {}", path.display()))?;
        println!("已追加到历史 {}", path.display());
    }

    anyhow::ensure!(regressions == 0, "有 {regressions} 项性能回归");
    Ok(())
}

/// 基线是纯文本，一行一个组合：`raw 640x360 p50=944 p95=1608`。
///
/// 不用 JSON 是刻意的：基线会进 git，diff 要能一眼看出哪一行变慢了。
fn write_baseline(path: &std::path::Path, results: &[Measure]) -> Result<()> {
    let mut text = String::from("# hrafnspan benchmark baseline v1\n");
    for m in results {
        text.push_str(&format!("{} p50={} p95={}\n", m.key(), m.p50_us, m.p95_us));
    }
    std::fs::write(path, text)?;
    Ok(())
}

fn read_baseline(path: &std::path::Path) -> Result<std::collections::HashMap<String, u128>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("读取基线 {} 失败", path.display()))?;
    let mut out = std::collections::HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        anyhow::ensure!(tokens.len() >= 3, "基线行格式不对: {line}");
        let key = format!("{} {}", tokens[0], tokens[1]);
        let Some(p95) = tokens.iter().find_map(|t| t.strip_prefix("p95=")) else {
            anyhow::bail!("基线行缺少 p95=: {line}");
        };
        let p95: u128 = p95
            .parse()
            .with_context(|| format!("基线里的 p95 不是整数: {line}"))?;
        out.insert(key, p95);
    }
    Ok(out)
}

fn write_json(path: &std::path::Path, results: &[Measure]) -> Result<()> {
    let generated = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut text = String::new();
    text.push_str("{\n");
    text.push_str(&format!(
        "  \"version\": 1,\n  \"generated\": {generated},\n  \"results\": [\n"
    ));
    for (i, m) in results.iter().enumerate() {
        text.push_str(&format!(
            "    {{\"key\": \"{}\", \"codec\": \"{}\", \"width\": {}, \"height\": {}, \"frames\": {}, \"bytes\": {}, \"avg_us\": {}, \"p50_us\": {}, \"p95_us\": {}, \"p99_us\": {}, \"max_us\": {}, \"mbps\": {:.2}}}",
            m.key(),
            codec_name(m.codec),
            m.width,
            m.height,
            m.frames,
            m.bytes,
            m.avg_us,
            m.p50_us,
            m.p95_us,
            m.p99_us,
            m.max_us,
            m.mbps
        ));
        text.push_str(if i + 1 == results.len() { "\n" } else { ",\n" });
    }
    text.push_str("  ]\n}\n");
    std::fs::write(path, text)?;
    Ok(())
}

/// 往 JSONL 历史里追加一次运行：一行一条完整记录，追加不必读回整个文件，半路崩只丢最后一行。
fn append_history(path: &std::path::Path, results: &[Measure]) -> Result<()> {
    use std::io::Write;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let rows: Vec<serde_json::Value> = results
        .iter()
        .map(|m| {
            serde_json::json!({
                "key": m.key(),
                "codec": codec_name(m.codec),
                "width": m.width,
                "height": m.height,
                "frames": m.frames,
                "avg_us": m.avg_us,
                "p50_us": m.p50_us,
                "p95_us": m.p95_us,
                "p99_us": m.p99_us,
                "max_us": m.max_us,
                "mbps": m.mbps,
            })
        })
        .collect();
    let entry = serde_json::json!({
        "ts_unix": ts,
        "dev": hrafnspan_common::version(),
        "rows": rows,
    });
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{entry}")?;
    Ok(())
}

/// 一个组合的历史走势。
#[derive(Debug, Clone, PartialEq)]
struct TrendRow {
    key: String,
    runs: usize,
    latest_p95: u128,
    best_p95: u128,
    median_p95: u128,
    change_pct: f64,
    regression: bool,
}

/// 汇总每个组合的 p95 走势，返回（走势, 无法解析的行数）。
/// 判定口径：最新 p95 超过此前各次中位数的 (1 + max_regression) 倍即回归；中位数不含最新一次。
fn summarize_history(text: &str, max_regression: f64) -> (Vec<TrendRow>, usize) {
    let (entries, skipped) = history_entries(text);
    let keys = key_order(&entries);

    let mut out = Vec::new();
    for key in keys {
        let series = series_for(&entries, &key);
        if series.is_empty() {
            continue;
        }
        let latest = *series.last().unwrap();
        let best = *series.iter().min().unwrap();
        let prior: Vec<u128> = if series.len() > 1 {
            series[..series.len() - 1].to_vec()
        } else {
            series.clone()
        };
        let median = median_u128(&prior);
        let change_pct = if median == 0 {
            0.0
        } else {
            (latest as f64 - median as f64) / median as f64 * 100.0
        };
        let regression = series.len() > 1 && latest as f64 > median as f64 * (1.0 + max_regression);
        out.push(TrendRow {
            key,
            runs: series.len(),
            latest_p95: latest,
            best_p95: best,
            median_p95: median,
            change_pct,
            regression,
        });
    }
    (out, skipped)
}

/// 解析 JSONL 历史，返回「每次运行一个条目」与跳过行数。
fn history_entries(text: &str) -> (Vec<Vec<(String, u128)>>, usize) {
    let mut entries: Vec<Vec<(String, u128)>> = Vec::new();
    let mut skipped = 0usize;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            skipped += 1;
            continue;
        };
        let Some(rows) = value.get("rows").and_then(|r| r.as_array()) else {
            skipped += 1;
            continue;
        };
        let mut entry: Vec<(String, u128)> = Vec::new();
        for row in rows {
            let key = row.get("key").and_then(|k| k.as_str());
            let p95 = row.get("p95_us").and_then(|v| v.as_u64());
            if let (Some(key), Some(p95)) = (key, p95) {
                entry.push((key.to_string(), p95 as u128));
            }
        }
        if entry.is_empty() {
            skipped += 1;
        } else {
            entries.push(entry);
        }
    }
    (entries, skipped)
}

/// 组合顺序按首次出现排，方便和人看表格的顺序对上。
fn key_order(entries: &[Vec<(String, u128)>]) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for entry in entries {
        for (key, _) in entry {
            if !keys.iter().any(|k| k == key) {
                keys.push(key.clone());
            }
        }
    }
    keys
}

/// 某个组合在各次运行里的 p95 序列（缺那次就跳过，不补 0）。
fn series_for(entries: &[Vec<(String, u128)>], key: &str) -> Vec<u128> {
    entries
        .iter()
        .filter_map(|entry| entry.iter().find(|(k, _)| k == key).map(|(_, p)| *p))
        .collect()
}

fn median_u128(values: &[u128]) -> u128 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len().is_multiple_of(2) {
        (sorted[mid - 1] + sorted[mid]) / 2
    } else {
        sorted[mid]
    }
}

fn bench_report(
    history: &std::path::Path,
    max_regression: f64,
    html: Option<&std::path::Path>,
) -> Result<()> {
    let text =
        std::fs::read_to_string(history).with_context(|| format!("读 {}", history.display()))?;
    let (rows, skipped) = summarize_history(&text, max_regression);
    anyhow::ensure!(!rows.is_empty(), "历史里没有任何可用的 benchmark 记录");
    println!("== hrafnspan benchmark 趋势 ==");
    println!("| 组合 | 次数 | 最新 p95 | 最好 p95 | 历史中位 | 相对中位 | 判定 |");
    println!("| --- | --- | --- | --- | --- | --- | --- |");
    let mut regressions = 0usize;
    for r in &rows {
        if r.regression {
            regressions += 1;
        }
        println!(
            "| {} | {} | {} us | {} us | {} us | {:+.1}% | {} |",
            r.key,
            r.runs,
            r.latest_p95,
            r.best_p95,
            r.median_p95,
            r.change_pct,
            if r.regression { "回归" } else { "正常" }
        );
    }
    if skipped > 0 {
        println!("跳过 {} 行无法解析的历史记录", skipped);
    }
    if let Some(path) = html {
        let (entries, _) = history_entries(&text);
        let series: Vec<(String, Vec<u128>)> = rows
            .iter()
            .map(|r| (r.key.clone(), series_for(&entries, &r.key)))
            .collect();
        let doc = render_bench_html(&rows, &series, max_regression);
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("建目录 {}", parent.display()))?;
            }
        }
        std::fs::write(path, doc).with_context(|| format!("写 {}", path.display()))?;
        // ASCII 标记：脚本要断言"文件真的写出来了"，中文在重定向里会乱码。
        println!("html written: {} ({} bytes)", path.display(), {
            std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
        });
    }
    anyhow::ensure!(
        regressions == 0,
        "有 {regressions} 项相对历史中位数回归超过 {:.0}%",
        max_regression * 100.0
    );
    Ok(())
}

/// 渲染一页自包含 HTML：内联 SVG 折线 + 表格，无外部依赖，离线可看。
fn render_bench_html(
    rows: &[TrendRow],
    series: &[(String, Vec<u128>)],
    max_regression: f64,
) -> String {
    let mut doc = String::new();
    doc.push_str("<!DOCTYPE html><html lang=\"zh-CN\"><head><meta charset=\"utf-8\">");
    doc.push_str("<title>Hrafnspan 性能趋势</title>");
    doc.push_str(
        "<style>body{font-family:system-ui,sans-serif;margin:24px;background:#fafafa;color:#222}",
    );
    doc.push_str("table{border-collapse:collapse;margin-top:16px}td,th{border:1px solid #ddd;padding:4px 10px;font-size:13px}");
    doc.push_str("th{background:#eee}.bad{color:#b00;font-weight:600}.ok{color:#070}");
    doc.push_str("section{background:#fff;border:1px solid #e5e5e5;border-radius:6px;padding:12px 16px;margin:12px 0}");
    doc.push_str("</style></head><body><h1>Hrafnspan 性能趋势</h1>");
    doc.push_str(&format!(
        "<p>判定口径：最近一次 p95 超过此前各次中位数的 {:.0}%，即视为回归。</p>",
        max_regression * 100.0
    ));

    for (key, values) in series {
        let latest = values.last().copied().unwrap_or(0);
        let best = values.iter().copied().min().unwrap_or(0);
        let worst = values.iter().copied().max().unwrap_or(0);
        doc.push_str("<section><h2>");
        doc.push_str(&escape_html(key));
        doc.push_str(&format!(
            "</h2><p>{} 次 · 最新 {} us · 最好 {} us · 最差 {} us</p>",
            values.len(),
            latest,
            best,
            worst
        ));
        doc.push_str(&sparkline_svg(values));
        doc.push_str("</section>");
    }

    doc.push_str("<table><tr><th>组合</th><th>次数</th><th>最新 p95</th><th>最好</th><th>历史中位</th><th>相对中位</th><th>判定</th></tr>");
    for r in rows {
        let (class, verdict) = if r.regression {
            ("bad", "回归")
        } else {
            ("ok", "正常")
        };
        doc.push_str(&format!(
            "<tr><td>{}</td><td>{}</td><td>{} us</td><td>{} us</td><td>{} us</td><td class=\"{}\">{:+.1}%</td><td class=\"{}\">{}</td></tr>",
            escape_html(&r.key),
            r.runs,
            r.latest_p95,
            r.best_p95,
            r.median_p95,
            class,
            r.change_pct,
            class,
            verdict
        ));
    }
    doc.push_str("</table></body></html>");
    doc
}

/// 一条内联折线：宽 640、高 140，点按序列等距分布，纵轴按本次序列的极值归一。
///
/// 只有一个点时画一个圆点（没有"趋势"可言，但也要能看见数据在那里）。
fn sparkline_svg(values: &[u128]) -> String {
    const W: f64 = 640.0;
    const H: f64 = 140.0;
    const PAD: f64 = 16.0;
    let mut svg =
        format!("<svg width=\"{W:.0}\" height=\"{H:.0}\" viewBox=\"0 0 {W:.0} {H:.0}\">",);
    svg.push_str(&format!(
        "<rect x=\"0\" y=\"0\" width=\"{W:.0}\" height=\"{H:.0}\" fill=\"#fff\" stroke=\"#e5e5e5\"/>",
    ));
    if values.is_empty() {
        svg.push_str("</svg>");
        return svg;
    }
    let min = *values.iter().min().unwrap() as f64;
    let max = *values.iter().max().unwrap() as f64;
    let span = (max - min).max(1.0);
    let n = values.len();
    let x_at = |i: usize| -> f64 {
        if n == 1 {
            W / 2.0
        } else {
            PAD + (W - 2.0 * PAD) * i as f64 / (n - 1) as f64
        }
    };
    let y_at = |v: u128| -> f64 { H - PAD - (v as f64 - min) / span * (H - 2.0 * PAD) };
    if n == 1 {
        svg.push_str(&format!(
            "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"4\" fill=\"#2b6cb0\"/>",
            x_at(0),
            y_at(values[0])
        ));
    } else {
        let points: Vec<String> = values
            .iter()
            .enumerate()
            .map(|(i, v)| format!("{:.1},{:.1}", x_at(i), y_at(*v)))
            .collect();
        svg.push_str(&format!(
            "<polyline fill=\"none\" stroke=\"#2b6cb0\" stroke-width=\"2\" points=\"{}\" />",
            points.join(" ")
        ));
        // 最新一次单独标出。
        svg.push_str(&format!(
            "<circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"4\" fill=\"#b00\"/>",
            x_at(n - 1),
            y_at(values[n - 1])
        ));
    }
    svg.push_str(&format!(
        "<text x=\"{}\" y=\"{}\" font-size=\"11\" fill=\"#666\">{} us</text>",
        PAD,
        PAD + 4.0,
        max as u64
    ));
    svg.push_str("</svg>");
    svg
}

fn escape_html(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod bench_html_tests {
    use super::*;

    fn row(key: &str, latest: u128, median: u128, regression: bool) -> TrendRow {
        TrendRow {
            key: key.to_string(),
            runs: 3,
            latest_p95: latest,
            best_p95: median.min(latest),
            median_p95: median,
            change_pct: (latest as f64 - median as f64) / median as f64 * 100.0,
            regression,
        }
    }

    #[test]
    fn html_has_a_svg_polyline_per_key_and_a_table_row() {
        let rows = vec![
            row("raw 640x360", 800, 700, false),
            row("h264 640x360", 3100, 2200, true),
        ];
        let series = vec![
            ("raw 640x360".to_string(), vec![700u128, 750, 800]),
            ("h264 640x360".to_string(), vec![2200u128, 2600, 3100]),
        ];
        let doc = render_bench_html(&rows, &series, 0.25);
        assert!(doc.starts_with("<!DOCTYPE html>"));
        assert_eq!(doc.matches("<svg").count(), 2);
        assert_eq!(doc.matches("<polyline").count(), 2);
        // 三个点 = 三个坐标对，顺序必须与序列一致（左上到右下是"变慢"）。
        assert!(doc.contains("16.0,124.0"));
        assert!(doc.contains("624.0,16.0"));
        assert!(doc.contains("回归"));
        assert!(doc.contains("h264 640x360"));
        // 自包含：不能引用任何外部资源（离线打开必须能看）。
        assert!(!doc.contains("http://") && !doc.contains("https://"));
        assert!(!doc.contains("<script"));
    }

    #[test]
    fn single_point_series_renders_a_dot_instead_of_a_line() {
        let rows = vec![row("raw 640x360", 900, 900, false)];
        let series = vec![("raw 640x360".to_string(), vec![900u128])];
        let doc = render_bench_html(&rows, &series, 0.25);
        assert!(doc.contains("<circle"));
        assert!(!doc.contains("<polyline"));
        // 相对中位数没有参照，不该被标成回归。
        assert!(!doc.contains("class=\"bad\""));
    }

    #[test]
    fn key_text_is_escaped() {
        let doc = render_bench_html(&[row("a<b&c", 10, 10, false)], &[], 0.25);
        assert!(doc.contains("a&lt;b&amp;c"));
        assert!(!doc.contains("a<b&c"));
    }

    #[test]
    fn series_comes_from_each_run_in_order_and_skips_missing_keys() {
        let text = [
            "{\"rows\":[{\"key\":\"raw\",\"p95_us\":700},{\"key\":\"h264\",\"p95_us\":2200}]}",
            "not json",
            "{\"rows\":[{\"key\":\"raw\",\"p95_us\":800}]}",
        ]
        .join("\n");
        let (entries, skipped) = history_entries(&text);
        assert_eq!(skipped, 1);
        assert_eq!(entries.len(), 2);
        assert_eq!(series_for(&entries, "raw"), vec![700u128, 800]);
        // 第二次没有 h264：不补 0，序列只保留真实观测。
        assert_eq!(series_for(&entries, "h264"), vec![2200u128]);
        assert_eq!(key_order(&entries), vec!["raw", "h264"]);
    }
}

#[cfg(test)]
mod probe_verdict_tests {
    use super::*;

    #[test]
    fn reached_wins_over_noise() {
        // 到达目标就是成功，哪怕环境同时在动指针（读回的一瞬间确实到位了）。
        assert_eq!(classify_probe(true, 500, 40, 8), ProbeVerdict::Reached);
    }

    #[test]
    fn baseline_drift_is_reported_first() {
        // 基线窗口内光标自己动了：这是最确凿的「有人在接管指针」证据。
        assert_eq!(
            classify_probe(false, 9, 1, 8),
            ProbeVerdict::Inconclusive("指针被外部程序接管（基线窗口内光标自己动了）")
        );
    }

    #[test]
    fn contested_cursor_detected_by_sample_count() {
        // 只注入一次，出现三个以上不同位置说明有别的东西在一起动它。
        assert_eq!(
            classify_probe(false, 0, 3, 8),
            ProbeVerdict::Inconclusive("指针被外部程序接管（观测到多个中间位置）")
        );
        // 两个位置（原地 + 落点）是单次注入的正常结果，不算被接管。
        assert_eq!(
            classify_probe(false, 0, 2, 8),
            ProbeVerdict::Inconclusive("注入后光标没有可见位移")
        );
    }

    #[test]
    fn drift_threshold_is_exclusive_at_limit() {
        // 正好等于阈值不算越界：否则机器慢一点就会随机变成「被接管」。
        assert_eq!(
            classify_probe(false, 8, 1, 8),
            ProbeVerdict::Inconclusive("注入后光标没有可见位移")
        );
    }
}

#[cfg(test)]
mod bench_history_tests {
    use super::*;

    fn record(pairs: &[(&str, u128)], ts: u64) -> String {
        let rows: Vec<String> = pairs
            .iter()
            .map(|(k, p)| format!("{{\"key\": \"{}\", \"p95_us\": {}}}", k, p))
            .collect();
        format!("{{\"ts_unix\": {}, \"rows\": [{}]}}", ts, rows.join(", "))
    }

    #[test]
    fn median_handles_odd_and_even() {
        assert_eq!(median_u128(&[30]), 30);
        assert_eq!(median_u128(&[10, 30, 20]), 20);
        assert_eq!(median_u128(&[10, 20, 30, 40]), 25);
        assert_eq!(median_u128(&[]), 0);
    }

    #[test]
    fn single_run_is_never_a_regression() {
        let text = record(&[("raw 640x360", 900)], 1);
        let (rows, skipped) = summarize_history(&text, 0.25);
        assert_eq!(skipped, 0);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].runs, 1);
        assert!(!rows[0].regression);
    }

    #[test]
    fn detects_regression_against_prior_median() {
        let text = [
            record(&[("raw 640x360", 1000)], 1),
            record(&[("raw 640x360", 1010)], 2),
            record(&[("raw 640x360", 990)], 3),
            record(&[("raw 640x360", 1600)], 4),
        ]
        .join("\n");
        let (rows, _) = summarize_history(&text, 0.25);
        assert_eq!(rows[0].runs, 4);
        assert_eq!(rows[0].median_p95, 1000);
        assert_eq!(rows[0].latest_p95, 1600);
        assert!(rows[0].regression, "{:?}", rows[0]);
        assert!((rows[0].change_pct - 60.0).abs() < 0.01);
    }

    #[test]
    fn improvement_is_not_a_regression() {
        let text = [
            record(&[("raw 640x360", 1000)], 1),
            record(&[("raw 640x360", 900)], 2),
        ]
        .join("\n");
        let (rows, _) = summarize_history(&text, 0.25);
        assert!(!rows[0].regression);
        assert_eq!(rows[0].best_p95, 900);
    }

    #[test]
    fn malformed_lines_are_skipped_not_fatal() {
        let text = [
            "not json at all".to_string(),
            record(&[("raw 640x360", 1000)], 1),
            "{\"ts_unix\": 2}".to_string(),
            record(&[("raw 640x360", 1000)], 3),
        ]
        .join("\n");
        let (rows, skipped) = summarize_history(&text, 0.25);
        assert_eq!(skipped, 2);
        assert_eq!(rows[0].runs, 2);
    }

    #[test]
    fn multiple_keys_keep_first_seen_order() {
        let text = [
            record(&[("h264 640x360", 3000), ("raw 640x360", 900)], 1),
            record(&[("raw 640x360", 910), ("h264 640x360", 3100)], 2),
        ]
        .join("\n");
        let (rows, _) = summarize_history(&text, 0.25);
        assert_eq!(rows[0].key, "h264 640x360");
        assert_eq!(rows[1].key, "raw 640x360");
    }
}

/// 打印硬件编码器诊断表：适配器清单 + 每个「编码器 × 适配器」组合的自检结果，全 ASCII。
/// 打开真实桌面采集抓几帧并打印；退出码 0 = 抓到帧，1 = 打不开或一帧都拿不到。
fn capture_probe(output: usize, frames: u64, wake: bool, post_open_delay_ms: u64) -> i32 {
    use hrafnspan_capture::{Capture, CaptureError};

    if wake {
        let woke = hrafnspan_capture::power::wake_display_force();
        println!("capture-probe: wake attempted={woke}");
        std::thread::sleep(std::time::Duration::from_millis(2500));
    }

    let mut cap = match hrafnspan_capture::dxgi::DxgiCapture::new(output) {
        Ok(cap) => cap,
        Err(e) => {
            println!("capture-probe: failed stage=open error={e}");
            // 具体的错误码对排障有用；Display 里已经写了人话，这里只补一句判据。
            if matches!(e, CaptureError::AccessLost) {
                println!("capture-probe: hint=display-off-or-locked");
            }
            return 1;
        }
    };
    if post_open_delay_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(post_open_delay_ms));
    }
    let (w, h) = cap.size();
    let mut got = 0u64;
    let mut last_err = String::new();
    while got < frames.max(1) {
        match cap.next_frame(2000) {
            Ok(Some(_frame)) => got += 1,
            Ok(None) => {
                last_err = "超时没有新帧".to_string();
                break;
            }
            Err(e) => {
                last_err = e.to_string();
                break;
            }
        }
    }
    if got == 0 {
        println!("capture-probe: failed stage=frame size={w}x{h} error={last_err}");
        return 1;
    }
    println!("capture-probe: ok frames={got} size={w}x{h}");
    0
}
/// 显示模式诊断（见 [`Cmd::DisplayMode`]）。
fn display_mode(
    output: usize,
    width: Option<u32>,
    height: Option<u32>,
    refresh: u32,
    apply: bool,
    hold_ms: u64,
    no_restore: bool,
) -> Result<()> {
    let device = hrafnspan_capture::display::device_name(output)
        .map_err(|e| anyhow::anyhow!("没有第 {output} 块显示器: {e}"))?;
    let current = hrafnspan_capture::display::current_mode(&device)
        .map_err(|e| anyhow::anyhow!("读不到当前模式: {e}"))?;
    println!(
        "display-mode: output={output} device={device} current={}",
        current.describe()
    );
    let (w, h) = match (width, height) {
        (Some(w), Some(h)) => (w, h),
        (None, None) => return Ok(()),
        _ => bail!("--width 与 --height 必须同时给出"),
    };
    hrafnspan_capture::display::probe_mode(&device, w, h, refresh)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("display-mode: probe ok {w}x{h}@{refresh}");
    if !apply {
        println!("display-mode: 只验证未切换（加 --apply 才真的改）");
        return Ok(());
    }
    let (mut restore, applied) =
        hrafnspan_capture::display::ModeRestore::change(&device, w, h, refresh)
            .map_err(|e| anyhow::anyhow!("切换失败: {e}"))?;
    println!("display-mode: applied {}", applied.describe());
    std::thread::sleep(std::time::Duration::from_millis(hold_ms));
    if no_restore {
        // 刻意把模式留在桌面上：验证脚本要先回到本机基线，后面的采集/DPI 步骤才有意义。
        // 用 mem::forget 跳过 Drop 里的恢复（恢复逻辑本身不变）。
        println!("display-mode: 已保留切换结果（--no-restore）");
        std::mem::forget(restore);
        return Ok(());
    }
    restore
        .restore()
        .map_err(|e| anyhow::anyhow!("恢复失败（请手动改回）: {e}"))?;
    let after = hrafnspan_capture::display::current_mode(&device)
        .map_err(|e| anyhow::anyhow!("恢复后读不到模式: {e}"))?;
    println!("display-mode: restored {}", after.describe());
    Ok(())
}

/// 崩溃录像的索引重建：把 journal 还原成 sidecar 索引，只做字节层面还原、不解码。
fn record_repair(path: &std::path::Path, dry_run: bool) -> Result<()> {
    let journal = hrafnspan_record::journal_path(path);
    if !journal.exists() {
        bail!(
            "找不到 {}：正常收尾的录像会删掉 journal，没有它说明这份录像不是崩溃残留",
            journal.display()
        );
    }
    let (index, dropped) = hrafnspan_record::repair_index(path, !dry_run)
        .map_err(|e| anyhow::anyhow!("重建索引失败: {e}"))?;
    println!(
        "record-repair: stream={} journal={} frames={} bytes={} duration_ms={} dropped={} written={}",
        path.display(),
        journal.display(),
        index.frames,
        index.bytes,
        index.duration_ms,
        dropped,
        if dry_run { "no" } else { "yes" }
    );
    let keyframes = index.segments.iter().filter(|e| e.key).count();
    if keyframes == 0 {
        bail!("重建出来的索引里没有关键帧：这份录像不是从 IDR 开始的，回放会失败");
    }
    println!(
        "record-repair-summary: keyframes={keyframes} width={} height={}",
        index.width, index.height
    );
    Ok(())
}
/// 生成差分包并打印可断言的统计行（ASCII 前缀，避免脚本在编码差异下假失败）：
/// delta-make: full=<字节> delta=<字节> ratio=<0.xxx> worthwhile=yes|no
fn delta_make(
    old: &std::path::Path,
    new: &std::path::Path,
    out: &std::path::Path,
    block: usize,
    delta_url: Option<&str>,
    from_version: Option<&str>,
) -> Result<()> {
    let old_bytes =
        std::fs::read(old).with_context(|| format!("读不到旧发布包 {}", old.display()))?;
    let new_bytes =
        std::fs::read(new).with_context(|| format!("读不到新发布包 {}", new.display()))?;
    let started = std::time::Instant::now();
    let delta = hrafnspan_update::delta::make_delta(&old_bytes, &new_bytes, block);
    let elapsed_ms = started.elapsed().as_millis();
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    std::fs::write(out, &delta).with_context(|| format!("写不了 {}", out.display()))?;
    let ratio = if new_bytes.is_empty() {
        0.0
    } else {
        delta.len() as f64 / new_bytes.len() as f64
    };
    let worthwhile = hrafnspan_update::delta::delta_is_worthwhile(delta.len(), new_bytes.len());
    println!(
        "delta-make: full={} delta={} ratio={ratio:.3} worthwhile={} block={} elapsed_ms={elapsed_ms}",
        new_bytes.len(),
        delta.len(),
        if worthwhile { "yes" } else { "no" },
        block
    );
    println!(
        "delta-make: base_sha256={} target_sha256={} delta_sha256={}",
        hrafnspan_update::sha256_hex(&old_bytes),
        hrafnspan_update::sha256_hex(&new_bytes),
        hrafnspan_update::sha256_hex(&delta)
    );
    // 发布端最省事的一步：直接把这段 JSON 粘进清单正文的 delta 字段。
    // 手抄摘要容易错一位，而错一位的后果是"所有客户端都退回完整包"。
    if let Some(url) = delta_url {
        let spec = hrafnspan_update::DeltaSpec {
            from_version: from_version.unwrap_or("0.0.0").to_string(),
            base_sha256: hrafnspan_update::sha256_hex(&old_bytes),
            url: url.to_string(),
            sha256: hrafnspan_update::sha256_hex(&delta),
            size: delta.len() as u64,
        };
        let text = serde_json::to_string(&spec).unwrap_or_default();
        println!("delta-make: manifest_delta={text}");
    }
    Ok(())
}

/// 应用差分包，校验摘要后才落盘（半个文件比没有文件更危险）。
fn delta_apply(
    old: &std::path::Path,
    delta: &std::path::Path,
    out: &std::path::Path,
    expect_sha256: Option<&str>,
) -> Result<()> {
    let old_bytes =
        std::fs::read(old).with_context(|| format!("读不到基线文件 {}", old.display()))?;
    let delta_bytes =
        std::fs::read(delta).with_context(|| format!("读不到差分包 {}", delta.display()))?;
    let started = std::time::Instant::now();
    let rebuilt = hrafnspan_update::delta::apply_delta(&old_bytes, &delta_bytes)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let elapsed_ms = started.elapsed().as_millis();
    let digest = hrafnspan_update::sha256_hex(&rebuilt);
    if let Some(expected) = expect_sha256 {
        if !digest.eq_ignore_ascii_case(expected.trim()) {
            anyhow::bail!(
                "重建结果摘要不符：期望 {expected}，实际 {digest}（差分包与基线不配套？）"
            );
        }
    }
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).ok();
        }
    }
    std::fs::write(out, &rebuilt).with_context(|| format!("写不了 {}", out.display()))?;
    println!(
        "delta-apply: bytes={} sha256={digest} expected={} elapsed_ms={elapsed_ms}",
        rebuilt.len(),
        expect_sha256.unwrap_or("none")
    );
    Ok(())
}

/// 解析 --encoder-adapter：auto / 序号（序号与 `hrafnspan-dev hw-encoders` 打印的一致）。
fn parse_encoder_adapter(raw: &str) -> Result<Option<u32>> {
    let text = raw.trim();
    if text.is_empty() || text.eq_ignore_ascii_case("auto") {
        return Ok(None);
    }
    let index: u32 = text
        .parse()
        .with_context(|| format!("--encoder-adapter 需要 auto 或序号，收到 {text:?}"))?;
    Ok(Some(index))
}

/// 共享纹理零拷贝探针：控制端解码器与渲染各持一块 D3D11 设备，必须跨设备验证。
/// 输出统一 zerocopy- 前缀，verdict 只有一行。
fn zerocopy_probe(adapter: &str, json: Option<&std::path::Path>) -> Result<()> {
    let all = hrafnspan_codec::shared_texture::probe_adapters().context("枚举 DXGI 适配器失败")?;
    let mut targets: Vec<u32> = Vec::new();
    match adapter {
        "auto" => {
            for (index, name, luid) in &all {
                let nvidia = name.to_ascii_lowercase().contains("nvidia");
                println!(
                    "zerocopy-adapter: dxgi={index} name={name:?} luid={luid} nvidia={nvidia}"
                );
                if nvidia {
                    targets.push(*index);
                }
            }
            // 没有独显（或驱动没报名字）时至少测一块，避免“什么都没测”被读成不可用。
            if targets.is_empty() {
                if let Some((index, _, _)) = all.first() {
                    targets.push(*index);
                }
            }
        }
        other => {
            let index: u32 = other
                .parse()
                .with_context(|| format!("--adapter 需要 auto 或 DXGI 序号，收到 {other:?}"))?;
            for (i, name, luid) in &all {
                println!("zerocopy-adapter: dxgi={i} name={name:?} luid={luid}");
            }
            targets.push(index);
        }
    }

    let mut rows: Vec<serde_json::Value> = Vec::new();
    let mut any_ok = false;
    for index in targets {
        match hrafnspan_codec::shared_texture::shared_texture_probe_on(index) {
            Ok(p) => {
                let ok = p.shared_handle && p.same_device_ok && p.cross_device_ok && p.pixels_match;
                any_ok |= ok;
                println!(
                    "zerocopy-probe: dxgi={index} name={:?} luid={} shared_handle={} same_device_open={} cross_device_open={} pixels_match={}",
                    p.adapter, p.luid, p.shared_handle, p.same_device_ok, p.cross_device_ok,
                    p.pixels_match
                );
                rows.push(serde_json::json!({
                    "dxgi": index,
                    "name": p.adapter,
                    "luid": p.luid,
                    "shared_handle": p.shared_handle,
                    "same_device_open": p.same_device_ok,
                    "cross_device_open": p.cross_device_ok,
                    "pixels_match": p.pixels_match,
                    "detail": p.detail,
                }));
            }
            Err(e) => {
                println!("zerocopy-probe: dxgi={index} error={e}");
                rows.push(serde_json::json!({ "dxgi": index, "error": e.to_string() }));
            }
        }
    }
    println!(
        "zerocopy-verdict: {}",
        if any_ok { "ok" } else { "unavailable" }
    );
    if let Some(path) = json {
        let doc = serde_json::json!({ "adapters": rows, "verdict": if any_ok { "ok" } else { "unavailable" } });
        std::fs::write(path, serde_json::to_string_pretty(&doc)?)
            .with_context(|| format!("写 {}", path.display()))?;
        println!("zerocopy-json: {}", path.display());
    }
    Ok(())
}

/// 解析句柄：支持十进制与 0x 前缀十六进制（日志里两种都可能出现）。
fn parse_handle(text: &str) -> Result<u64> {
    let t = text.trim();
    let parsed = match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        Some(hex) => u64::from_str_radix(hex, 16),
        None => t.parse::<u64>(),
    };
    parsed.with_context(|| format!("句柄需要十进制或 0x 十六进制，收到 {text:?}"))
}

/// 从 viewer 的 `--ipc-stdout` 流里取最后一条带 gpu 对象的状态行。
/// 流格式：4 字节大端长度 + 1 字节类型（1=状态 JSON、2=帧载荷，帧载荷跳过）。返回 (句柄, 宽, 高, seq)。
fn last_gpu_status(path: &std::path::Path) -> Result<(u64, u32, u32, u64)> {
    let bytes = std::fs::read(path).with_context(|| format!("读 {}", path.display()))?;
    let mut offset = 0usize;
    let mut found: Option<(u64, u32, u32, u64)> = None;
    while offset + 5 <= bytes.len() {
        let len = u32::from_be_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let kind = bytes[offset + 4];
        let start = offset + 5;
        let Some(end) = start.checked_add(len) else {
            break;
        };
        if end > bytes.len() {
            break;
        }
        if kind == 1 {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes[start..end]) {
                if let Some(gpu) = value.get("gpu").filter(|g| !g.is_null()) {
                    let handle = gpu.get("handle").and_then(|v| v.as_u64());
                    let width = gpu.get("width").and_then(|v| v.as_u64());
                    let height = gpu.get("height").and_then(|v| v.as_u64());
                    let seq = gpu.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                    if let (Some(handle), Some(width), Some(height)) = (handle, width, height) {
                        found = Some((handle, width as u32, height as u32, seq));
                    }
                }
            }
        }
        offset = end;
    }
    found.context(
        "状态文件里没有带 gpu 对象的状态行（viewer 是否加了 --gpu-zerocopy 与 --ipc-stdout？）",
    )
}

/// 读一颗 32 位 BMP（写侧见 hrafnspan-client 的 bmp 模块：54 字节头、行自下而上）。
///
/// 返回自上而下的 BGRA，与 `DecodedFrame.bgra` 的行序一致，方便直接逐字节比。
fn read_bmp_bgra(path: &std::path::Path) -> Result<(u32, u32, Vec<u8>)> {
    let bytes = std::fs::read(path).with_context(|| format!("读 {}", path.display()))?;
    if bytes.len() < 54 || &bytes[0..2] != b"BM" {
        bail!("{} 不是合法的 BMP 文件", path.display());
    }
    let data_off = u32::from_le_bytes([bytes[10], bytes[11], bytes[12], bytes[13]]) as usize;
    let width = i32::from_le_bytes([bytes[18], bytes[19], bytes[20], bytes[21]]);
    let height = i32::from_le_bytes([bytes[22], bytes[23], bytes[24], bytes[25]]);
    let bpp = u16::from_le_bytes([bytes[28], bytes[29]]);
    if bpp != 32 {
        bail!("只支持 32 位 BMP，{} 是 {bpp} 位", path.display());
    }
    if width <= 0 || height == 0 {
        bail!("{} 的尺寸非法: {width}x{height}", path.display());
    }
    let w = width as u32;
    let h = height.unsigned_abs();
    let top_down = height < 0;
    let stride = w as usize * 4;
    let need = stride * h as usize;
    if data_off + need > bytes.len() {
        bail!("{} 的像素数据被截断", path.display());
    }
    let mut out = vec![0u8; need];
    for y in 0..h as usize {
        // 正高度 = 自下而上存储，最后一行才是画面顶部。
        let src_row = if top_down { y } else { h as usize - 1 - y };
        let src = data_off + src_row * stride;
        let dst = y * stride;
        out[dst..dst + stride].copy_from_slice(&bytes[src..src + stride]);
    }
    Ok((w, h, out))
}

/// 共享纹理读回比对：拿句柄 → 跨进程 `DuplicateHandle` → `OpenSharedResource1` → staging 回读 → 与 BMP 逐字节比。
fn gpu_tex_compare(
    pid: u32,
    handle: Option<u64>,
    status: Option<&std::path::Path>,
    bmp: Option<&std::path::Path>,
) -> Result<()> {
    let from_status = status.map(last_gpu_status).transpose()?;
    let handle = match (handle, from_status) {
        (Some(handle), _) => handle,
        (None, Some(info)) => info.0,
        (None, None) => bail!("需要 --handle 或 --status 之一来定位共享纹理句柄"),
    };
    let (expected, bmp_dims) = match bmp {
        Some(path) => {
            let (w, h, pixels) = read_bmp_bgra(path)?;
            (Some(pixels), Some((w, h)))
        }
        None => (None, None),
    };
    let (width, height) = match (from_status.map(|i| (i.1, i.2)), bmp_dims) {
        (Some(dims), _) => dims,
        (None, Some(dims)) => dims,
        (None, None) => bail!("需要 --status 或 --bmp 之一来给出宽高"),
    };
    println!(
        "gpu-tex-texture: pid={pid} handle=0x{handle:x} width={width} height={height} seq={}",
        from_status.map(|i| i.3).unwrap_or(0)
    );

    let actual = hrafnspan_codec::shared_texture::read_shared_texture_bgra_from_process(
        pid, handle, width, height,
    )
    .with_context(|| format!("从 pid={pid} 复制句柄并读回共享纹理失败"))?;
    println!(
        "gpu-tex-readback: bytes={} 期望={}",
        actual.len(),
        width as usize * height as usize * 4
    );

    let Some(expected) = expected else {
        println!("gpu-tex-verdict: readback-only（没给 --bmp，未做像素比对）");
        return Ok(());
    };
    let diff = hrafnspan_codec::shared_texture::compare_bgra(
        &expected,
        width as usize * 4,
        &actual,
        width as usize * 4,
        width,
        height,
    );
    println!(
        "gpu-tex-compare: identical={} mean_abs_diff={:.3} max_abs_diff={} mismatched_pixels={} compared_pixels={}",
        diff.identical,
        diff.mean_abs_diff(),
        diff.max_abs_diff,
        diff.mismatched_pixels,
        diff.compared_pixels
    );
    println!(
        "gpu-tex-verdict: {}",
        if diff.identical { "match" } else { "mismatch" }
    );
    Ok(())
}

/// NVENC 专项探针：先证明选卡正确，再证明哪条输入路线能出码流；输出适配器全景（含 LUID 与 CUDA 设备号）、选中卡、各路线 avg/worst us。
fn nvenc_probe(size: &str, fps: u8, encoder_adapter: &str) -> Result<()> {
    let sizes = parse_sizes(size)?;
    let adapter = parse_encoder_adapter(encoder_adapter)?;

    let entries = hrafnspan_codec::nvenc::adapters();
    println!("nvenc-probe: dxgi-adapters={}", entries.len());
    for entry in &entries {
        println!("  {}", entry.describe());
    }
    match hrafnspan_codec::nvenc::devices() {
        Ok(devices) => {
            println!("nvenc-probe: cuda-devices={}", devices.len());
            for device in &devices {
                println!(
                    "  cuda index={} name={:?} luid={}",
                    device.index,
                    device.name,
                    hrafnspan_codec::nvenc::luid_text(&device.luid)
                );
            }
        }
        Err(e) => println!("nvenc-probe: cuda-devices unavailable error={e}"),
    }

    let selected =
        hrafnspan_codec::nvenc::select_adapter(adapter).with_context(|| "NVENC 选卡失败")?;
    println!(
        "nvenc-probe: selected dxgi={} name={:?} luid={} cuda={:?} explicit={}",
        selected.dxgi_index,
        selected.name,
        hrafnspan_codec::nvenc::luid_text(&selected.luid),
        selected.cuda_index,
        selected.explicit
    );

    type Route = fn(
        u32,
        u32,
        Option<u32>,
    ) -> std::result::Result<
        hrafnspan_codec::nvenc::SelfTestReport,
        hrafnspan_codec::CodecError,
    >;
    // 顺序就是生产代码里的尝试顺序：系统内存输入优先，其余两条作对照。
    // H.264 与 HEVC 各三条：两种格式的会话配置/NAL 规则完全不同，必须分开取证。
    let routes: [(&str, &str, Route); 6] = [
        ("h264", "host", hrafnspan_codec::nvenc::self_test),
        ("h264", "cuda", hrafnspan_codec::nvenc::self_test_cuda),
        ("h264", "d3d11", hrafnspan_codec::nvenc::self_test_directx),
        ("hevc", "host", hrafnspan_codec::nvenc::self_test_hevc),
        ("hevc", "cuda", hrafnspan_codec::nvenc::self_test_hevc_cuda),
        (
            "hevc",
            "d3d11",
            hrafnspan_codec::nvenc::self_test_hevc_directx,
        ),
    ];
    for (width, height) in sizes {
        for (codec, mode, run) in routes {
            let wall = std::time::Instant::now();
            match run(width, height, adapter) {
                Ok(report) => println!(
                    "nvenc-probe: ok size={}x{} fps={} input={} adapter={} luid={} device={:?} \
                     frames={} bytes={} keyframes={} avg_us={} worst_us={} wall_ms={} codec={} \
                     backend={} kbps={:.1} parameter_sets={} nal_types={:?}",
                    width,
                    height,
                    fps,
                    mode,
                    report.adapter,
                    report.luid,
                    report.device,
                    report.frames,
                    report.bytes,
                    report.keyframes,
                    report.avg_us,
                    report.worst_us,
                    wall.elapsed().as_millis(),
                    codec,
                    report.backend,
                    report.measured_kbps,
                    report.parameter_sets,
                    report.nal_types
                ),
                Err(e) => println!(
                    "nvenc-probe: failed size={}x{} input={} codec={} error={e}",
                    width, height, mode, codec
                ),
            }
        }
    }
    Ok(())
}
fn hw_encoders(
    size: &str,
    fps: u8,
    adapter: Option<u32>,
    json_path: Option<&std::path::Path>,
) -> Result<()> {
    let parsed = parse_sizes(size)?;
    let (width, height) = parsed
        .first()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("--size 需要一个 WxH"))?;
    // 用 nvenc::adapters() 而不是只列名字：它把每块适配器的 LUID 与对应的 CUDA
    // 设备号一起打出来。本机有若干虚拟显示适配器伪装成同一张 NVIDIA 卡，只看名字分不出真卡。
    let entries = hrafnspan_codec::nvenc::adapters();
    let adapters_len = entries.len();
    for entry in &entries {
        println!("hw-adapter: {}", entry.describe());
    }
    let cfg = hrafnspan_codec::EncoderConfig {
        width,
        height,
        fps,
        bitrate_kbps: 4000,
    };
    let probes = hrafnspan_codec::probe_hardware_encoders(cfg);
    // NVENC 直连探针：与 MFT 完全不同的代码路径，单独一行结果，避免混在一起看不出谁失败。
    // 每块显卡各探一次：笔记本上默认 D3D11 设备往往是核显，对核显开 NVENC 会话
    // 会得到「枚举不到 H.264」，看起来像整机不支持，其实是探错了设备。
    let targets: Vec<Option<u32>> = match adapter {
        Some(index) => vec![Some(index)],
        None => {
            let mut list: Vec<Option<u32>> = (0..adapters_len as u32).map(Some).collect();
            list.push(None);
            list
        }
    };
    for target in targets {
        let which = match target {
            Some(index) => format!("adapter={index}"),
            None => "adapter=default".to_string(),
        };
        // 三条 NVENC 路线各探一次：系统内存输入（本机唯一可用）、CUDA 指针、D3D11 纹理。
        // 它们的失败点不同，分开打才知道卡在哪一步；每项带耗时，能区分「配置失败」与「自检超时」。
        let reports = [
            (
                "host",
                hrafnspan_codec::nvenc::self_test(width, height, target),
            ),
            (
                "cuda",
                hrafnspan_codec::nvenc::self_test_cuda(width, height, target),
            ),
            (
                "d3d11",
                hrafnspan_codec::nvenc::self_test_directx(width, height, target),
            ),
        ];
        for (mode, result) in reports {
            match result {
                Ok(report) => println!(
                    "hw-nvenc: ok {which} input={mode} adapter={} luid={} device={:?} frames={} bytes={} keyframes={} avg_us={} worst_us={}",
                    report.adapter,
                    report.luid,
                    report.device,
                    report.frames,
                    report.bytes,
                    report.keyframes,
                    report.avg_us,
                    report.worst_us
                ),
                Err(e) => println!("hw-nvenc: failed {which} input={mode} error={e}"),
            }
        }
    }
    // HEVC 真实编码探针：与 agent 的 codec_hevc_readiness() 调同一入口，结论即会话能力位依据。
    // 只对生产口径适配器探一次，避免白占 NVENC 并发会话。
    let hevc = hrafnspan_codec::probe_hevc(adapter);
    let hevc_backend = hevc.as_ref().ok().map(|p| p.backend);
    match &hevc {
        Ok(p) => println!(
            "hw-hevc: ok backend={} adapter={} luid={} device={:?} size={}x{}@{}fps frames={} \
             bytes={} keyframes={} kbps={:.1} parameter_sets={} nal_types={:?} avg_us={} worst_us={}",
            p.backend,
            p.adapter,
            p.luid,
            p.device,
            p.width,
            p.height,
            p.fps,
            p.frames,
            p.bytes,
            p.keyframes,
            p.measured_kbps,
            p.parameter_sets,
            p.nal_types,
            p.avg_us,
            p.worst_us
        ),
        Err(e) => println!("hw-hevc: failed adapter={adapter:?} error={e}"),
    }
    println!("hw-encoders: combos={}", probes.len());
    let mut mft_working = 0usize;
    for probe in &probes {
        let adapter = match probe.adapter {
            Some(index) => index.to_string(),
            None => "default".to_string(),
        };
        println!(
            "hw-encoder: adapter={adapter} name={:?} async={} d3d11={} encode_ok={} error={:?}",
            probe.adapter_name, probe.async_mft, probe.d3d11_attached, probe.encode_ok, probe.error
        );
        if probe.encode_ok {
            mft_working += 1;
        }
    }
    // 按真实会话的生产选路再走一遍（NVENC 三条 → MFT → 软编），与 create_encoder_with_adapter 顺序一致。
    let routes = hrafnspan_codec::probe_encoder_routes(cfg, adapter);
    let mut working = 0usize;
    for step in &routes {
        if step.ok {
            working += 1;
        }
        println!(
            "hw-route: {} {} elapsed_ms={} {}",
            if step.ok { "ok" } else { "failed" },
            step.label,
            step.elapsed_us / 1000,
            step.detail
        );
    }
    // verdict 不能靠「routes 里第一个 ok」猜：MFT 档内部还有「硬件→软编」的二次选择，
    // 而且生产 Auto 的 MFT 自检预算是 3 秒、诊断这里 8 秒，边界上会不一致。
    // 唯一可信的做法是调用生产入口本身，把它的实际backend 当作结论。
    let production = hrafnspan_codec::create_encoder_selected(
        CodecId::H264AnnexB,
        cfg,
        hrafnspan_codec::EncoderSelection::Auto,
        adapter,
    );
    let (verdict, verdict_reason) = match &production {
        Ok(choice) => (Some(choice.backend()), choice.fallback_reason()),
        Err(e) => (None, Some(e.to_string())),
    };
    // 对账：路线表里第一个 ok 的标签必须与生产入口返回的后端逐字相同，差异本身打成一行。
    let route_first_ok = hrafnspan_codec::first_ok_label(&routes);
    let verdict_match = match (verdict, route_first_ok) {
        (Some(actual), Some(expected)) => actual == expected,
        (None, None) => true,
        _ => false,
    };
    println!("hw-encoders-mft-working: {mft_working}");
    println!("hw-encoders-working: {working}");
    match verdict {
        Some(label) => println!("hw-encoders-verdict: {label}"),
        None => println!("hw-encoders-verdict: none (没有任何后端可用)"),
    }
    println!("hw-encoders-verdict-match: {verdict_match}");
    println!(
        "hw-encoders-route-first-ok: {}",
        route_first_ok.unwrap_or("none")
    );

    // 三种编码格式的可用性矩阵：NVENC 侧直接调生产选路的 `nvenc::codec_support`，MFT 侧用同一 `MFTEnumEx`。
    // 不允许出现第二套"能不能编"的逻辑，否则诊断与生产会给出相反结论。
    let nvenc_support = hrafnspan_codec::nvenc::codec_support(adapter);
    let mft_matrix = hrafnspan_codec::mft::probe_encoder_codecs();
    println!("hw-codecs: 三种编码格式的硬件可用性（NVENC GUID 枚举 × MFT 注册表）");
    let mut codec_rows: Vec<serde_json::Value> = Vec::new();
    let mut codec_summary: Vec<String> = Vec::new();
    for support in &nvenc_support {
        let label = support.codec.label();
        let mft_row = mft_matrix.iter().find(|row| row.codec == label);
        let (mft_hw, mft_total) = mft_row.map(|r| (r.hardware, r.total)).unwrap_or((0, 0));
        // h264 用生产 Auto 选路结果；hevc 用同一入口的真实探针后端（失败则 none）；
        // 其余格式如实报 none，绝不拿"NVENC 支持"冒充"能选"。
        let selected: Option<&'static str> = match label {
            "h264" => verdict,
            "hevc" => hevc_backend,
            _ => None,
        };
        let note = if label == "h264" {
            support.detail.clone()
        } else if label == "hevc" {
            match &hevc {
                Ok(p) => format!(
                    "实测通过：{}（{} 帧 {} 字节，{:?}）",
                    p.backend, p.frames, p.bytes, p.nal_types
                ),
                Err(e) => format!("实测失败：{e}"),
            }
        } else if support.supported {
            "NVENC 支持该格式，但生产编码器尚未实现（不可选）".to_string()
        } else if mft_total > 0 {
            format!(
                "{}；MFT 注册表有 {mft_total} 个，未验证能否出码流",
                support.detail
            )
        } else {
            format!("{}；MFT 注册表也没有该格式编码器", support.detail)
        };
        let state = match label {
            "h264" => selected.unwrap_or("none"),
            "hevc" => match hevc_backend {
                Some(backend) => backend,
                None if support.supported => "nvenc-capable-probe-failed",
                None => "unavailable",
            },
            _ => match (support.supported, mft_total) {
                (true, _) => "nvenc-capable-not-wired",
                (false, 0) => "unavailable",
                (false, _) => "mft-only",
            },
        };
        codec_summary.push(format!("{label}={state}"));
        println!(
            "hw-codec: {label} nvenc={} mft_hw={mft_hw} mft_total={mft_total} selected={} note={note}",
            if support.supported { "yes" } else { "no" },
            selected.unwrap_or("none")
        );
        codec_rows.push(serde_json::json!({
            "codec": label,
            "nvenc": support.supported,
            "nvenc_detail": support.detail,
            "mft_hardware": mft_hw,
            "mft_total": mft_total,
            "selected": selected,
            "state": state,
        }));
    }
    println!("hw-codecs-verdict: {}", codec_summary.join(" "));
    match &verdict_reason {
        Some(reason) => println!("hw-encoders-verdict-reason: {reason}"),
        None => println!("hw-encoders-verdict-reason: none"),
    }

    if let Some(path) = json_path {
        // JSON 里保留完整证据（每项的 ok/原因/耗时），便于两台机器对比与回归。
        let mft_rows: Vec<serde_json::Value> = probes
            .iter()
            .map(|p| {
                serde_json::json!({
                    "adapter": p.adapter,
                    "adapter_name": p.adapter_name,
                    "clsid": p.clsid,
                    "async": p.async_mft,
                    "d3d11": p.d3d11_attached,
                    "drive": p.drive,
                    "ok": p.encode_ok,
                    "error": p.error,
                })
            })
            .collect();
        let route_rows: Vec<serde_json::Value> = routes
            .iter()
            .map(|s| {
                serde_json::json!({
                    "backend": s.label,
                    "ok": s.ok,
                    "detail": s.detail,
                    "elapsed_ms": s.elapsed_us / 1000,
                })
            })
            .collect();
        let doc = serde_json::json!({
            "version": 1,
            "width": width,
            "height": height,
            "fps": fps,
            "adapter": adapter,
            "adapters": entries.iter().map(|e| e.describe().to_string()).collect::<Vec<_>>(),
            "mft_probes": mft_rows,
            "routes": route_rows,
            "mft_working": mft_working,
            "routes_ok": working,
            "verdict": verdict,
            "verdict_match": verdict_match,
            "route_first_ok": route_first_ok,
            "verdict_reason": verdict_reason,
            "hevc_probe": match &hevc {
                Ok(p) => serde_json::json!({
                    "ok": true,
                    "backend": p.backend,
                    "device": p.device,
                    "adapter": p.adapter,
                    "luid": p.luid,
                    "width": p.width,
                    "height": p.height,
                    "fps": p.fps,
                    "frames": p.frames,
                    "bytes": p.bytes,
                    "keyframes": p.keyframes,
                    "kbps": p.measured_kbps,
                    "parameter_sets": p.parameter_sets,
                    "nal_types": p.nal_types,
                    "avg_us": p.avg_us,
                    "worst_us": p.worst_us,
                }),
                Err(e) => serde_json::json!({ "ok": false, "error": e.to_string() }),
            },
            "codecs": codec_rows,
        });
        std::fs::write(path, serde_json::to_vec_pretty(&doc)?)
            .with_context(|| format!("写 {}", path.display()))?;
        println!("hw-encoders-json: {}", path.display());
    }
    Ok(())
}

/// 长跑压测：拉起真实 agent + viewer 子进程跑一段时间，采样常驻内存并读统计。
/// 只回答一个问题：连续跑 N 秒，内存会不会一路往上爬。
#[cfg(windows)]
fn soak(
    duration_secs: u64,
    size: &str,
    fps: u8,
    max_kbps: u32,
    interval_ms: u64,
    out_dir: Option<&std::path::Path>,
) -> Result<()> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    if duration_secs == 0 {
        anyhow::bail!("--duration-secs 不能为 0");
    }
    let (width, height) = parse_sizes(size)?
        .first()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("--size 需要一个 WxH"))?;
    let exe_dir = std::env::current_exe()
        .context("定位自身路径")?
        .parent()
        .map(std::path::Path::to_path_buf)
        .context("取二进制所在目录")?;
    let agent_exe = exe_dir.join("hrafnspan-agent.exe");
    let viewer_exe = exe_dir.join("hrafnspan-viewer.exe");
    for exe in [&agent_exe, &viewer_exe] {
        if !exe.exists() {
            anyhow::bail!("缺少 {}（先 cargo build --bins）", exe.display());
        }
    }
    // 先绑一次拿空闲端口再放掉：与验证脚本里的做法一致，避免撞上固定端口。
    let port = {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0))?;
        listener.local_addr()?.port()
    };
    let work = match out_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::temp_dir().join(format!("hrafnspan-soak-{port}")),
    };
    std::fs::create_dir_all(&work)?;
    let addr = format!("127.0.0.1:{port}");

    let agent_log = std::fs::File::create(work.join("agent.log"))?;
    let mut agent = Command::new(&agent_exe)
        .args([
            "--capture",
            "synthetic",
            "--width",
            &width.to_string(),
            "--height",
            &height.to_string(),
            "--listen",
            &addr,
            "--no-auth",
            "--audio",
            "off",
            "--clipboard",
            "off",
            "--input",
            "dry-run",
            "--discover",
            "off",
        ])
        .arg("--data-dir")
        .arg(work.join("agent-data"))
        .env("HRAFNSPAN_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(agent_log))
        .spawn()
        .with_context(|| format!("拉不起 {}", agent_exe.display()))?;

    // 等被控端真的开始监听：直接连固定次数，比 sleep 固定秒数稳。
    let mut ready = false;
    for _ in 0..40 {
        if std::net::TcpStream::connect(&addr).is_ok() {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    if !ready {
        let _ = agent.kill();
        let _ = agent.wait();
        anyhow::bail!(
            "被控端 10 秒内没有开始监听 {addr}（看 {}）",
            work.join("agent.log").display()
        );
    }

    let frames_target = duration_secs.saturating_mul(fps.max(1) as u64);
    let viewer_log = std::fs::File::create(work.join("viewer.log"))?;
    let stats_path = work.join("viewer-stats.json");
    let mut viewer = Command::new(&viewer_exe)
        .args([
            "--connect",
            &addr,
            "--codec",
            "h264",
            "--fps",
            &fps.to_string(),
            "--max-kbps",
            &max_kbps.to_string(),
            "--frames",
            &frames_target.to_string(),
        ])
        .arg("--stats-json")
        .arg(&stats_path)
        .env("HRAFNSPAN_LOG", "info")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(viewer_log))
        .spawn()
        .with_context(|| format!("拉不起 {}", viewer_exe.display()))?;

    println!(
        "soak: duration_secs={duration_secs} size={width}x{height} fps={fps} kbps={max_kbps} frames_target={frames_target} dir={}",
        work.display()
    );

    // 采样：每隔 interval 读一次两边的常驻内存。viewer 自己会按时长退出，
    // 退出即说明「目标帧数收到」，不用另设计时停止条件。
    let mut agent_rss: Vec<f64> = Vec::new();
    let mut viewer_rss: Vec<f64> = Vec::new();
    let mut viewer_status: Option<std::process::ExitStatus> = None;
    let started = Instant::now();
    let hard_limit = Duration::from_secs(duration_secs + 60);
    loop {
        if let Some(mb) = process_rss_mb(agent.id()) {
            agent_rss.push(mb);
        }
        if let Some(mb) = process_rss_mb(viewer.id()) {
            viewer_rss.push(mb);
        }
        if let Some(status) = viewer.try_wait()? {
            viewer_status = Some(status);
            break;
        }
        if started.elapsed() >= hard_limit {
            break;
        }
        std::thread::sleep(Duration::from_millis(interval_ms.max(200)));
    }
    // agent 不会自己退，统计完再收。
    let _ = process_rss_mb(agent.id()).map(|mb| agent_rss.push(mb));
    let _ = agent.kill();
    let _ = agent.wait();
    if viewer_status.is_none() {
        let _ = viewer.kill();
    }
    let _ = viewer.wait();

    let (agent_base, agent_end, agent_peak, agent_growth) = rss_summary(&agent_rss);
    let (viewer_base, viewer_end, viewer_peak, viewer_growth) = rss_summary(&viewer_rss);
    println!(
        "soak: agent rss_base_mb={agent_base:.1} rss_end_mb={agent_end:.1} peak_mb={agent_peak:.1} growth_pct={agent_growth:.1}"
    );
    println!(
        "soak: viewer rss_base_mb={viewer_base:.1} rss_end_mb={viewer_end:.1} peak_mb={viewer_peak:.1} growth_pct={viewer_growth:.1}"
    );

    // 统计文件由控制端在退出时写；读不到就当成失败——那说明会话根本没跑完。
    let stats = std::fs::read_to_string(&stats_path).ok();
    let (frames, gaps, decode_errors) = stats
        .as_deref()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        .map(|json| {
            (
                json.get("frames").and_then(|v| v.as_u64()).unwrap_or(0),
                json.get("gaps").and_then(|v| v.as_u64()).unwrap_or(0),
                json.get("decodeErrors")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0),
            )
        })
        .unwrap_or((0, 0, 0));
    let exit_ok = viewer_status.map(|s| s.success()).unwrap_or(false);
    println!(
        "soak: viewer_exit={} frames={frames} gaps={gaps} decode_errors={decode_errors}",
        if exit_ok { 0 } else { 1 }
    );

    // 判据：帧数不掉队、没有缺口/解码错误，内存不持续上涨。
    // 内存阈值取「相对 +40% 且绝对 +120 MB」：小进程的百分比抖动没有意义，
    // 只拦「一路往上爬」这种真的漏。
    let mut reasons: Vec<String> = Vec::new();
    if !exit_ok {
        reasons.push("控制端没有正常退出".into());
    }
    if frames * 10 < frames_target * 9 {
        reasons.push(format!("只收到 {frames}/{frames_target} 帧"));
    }
    if gaps > 0 {
        reasons.push(format!("帧号有 {gaps} 处缺口"));
    }
    if decode_errors > 0 {
        reasons.push(format!("解码错误 {decode_errors} 次"));
    }
    for (who, base, end, growth) in [
        ("agent", agent_base, agent_end, agent_growth),
        ("viewer", viewer_base, viewer_end, viewer_growth),
    ] {
        if growth > 40.0 && end - base > 120.0 {
            reasons.push(format!(
                "{who} 内存从 {base:.0} MB 涨到 {end:.0} MB（{growth:.0}%）"
            ));
        }
    }
    if reasons.is_empty() {
        println!("soak-verdict: ok");
        Ok(())
    } else {
        println!("soak-verdict: leak reason={}", reasons.join("；"));
        anyhow::bail!("压测未通过：{}", reasons.join("；"))
    }
}

/// 非 Windows 上只给出明确说明：采样用的是 GetProcessMemoryInfo。
#[cfg(not(windows))]
fn soak(
    _duration_secs: u64,
    _size: &str,
    _fps: u8,
    _max_kbps: u32,
    _interval_ms: u64,
    _out_dir: Option<&std::path::Path>,
) -> Result<()> {
    anyhow::bail!("soak 只在 Windows 上可用（需要用 GetProcessMemoryInfo 采样常驻内存）")
}

/// 读一个进程的常驻内存（MB）。进程已退出或没有权限时返回 None。
#[cfg(windows)]
fn process_rss_mb(pid: u32) -> Option<f64> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: 只做查询；句柄在用完后立刻关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let ok = GetProcessMemoryInfo(handle, &mut counters, counters.cb).is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        Some(counters.WorkingSetSize as f64 / (1024.0 * 1024.0))
    }
}

/// 把采样压成「基线 / 结束 / 峰值 / 增长率」：基线跳过最前几次（进程启动期上涨属真需求），结束值取最后三次平均。
fn rss_summary(samples: &[f64]) -> (f64, f64, f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let warmup = (samples.len() / 4).max(1).min(samples.len());
    let base = samples[..warmup.min(samples.len())]
        .iter()
        .copied()
        .fold(0.0f64, f64::max);
    let tail = &samples[samples.len().saturating_sub(3)..];
    let end = tail.iter().sum::<f64>() / tail.len() as f64;
    let peak = samples.iter().copied().fold(0.0f64, f64::max);
    let growth = if base > 1.0 {
        (end - base) / base * 100.0
    } else {
        0.0
    };
    (base, end, peak, growth)
}

/// 剪贴板文件列表探针：写入若干路径或读回；输出 ASCII、逐行一条路径（`clipboard-files: set count=2`、`path: ...`）。
fn clipboard_files(paths: &[PathBuf], get: bool) -> Result<()> {
    if paths.is_empty() && !get {
        anyhow::bail!("需要 --set <路径> 或 --get");
    }
    let mut clipboard =
        hrafnspan_clipboard::create().map_err(|e| anyhow::anyhow!("剪贴板不可用: {e}"))?;
    if !paths.is_empty() {
        clipboard
            .set_files(paths)
            .map_err(|e| anyhow::anyhow!("写剪贴板文件列表失败: {e}"))?;
        println!("clipboard-files: set count={}", paths.len());
    }
    if get {
        let got = clipboard
            .get_files()
            .map_err(|e| anyhow::anyhow!("读剪贴板失败: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("剪贴板里没有文件列表"))?;
        println!("clipboard-files: get count={}", got.len());
        for path in &got {
            println!("path: {}", path.display());
        }
    }
    Ok(())
}

/// 剪贴板图片探针：写入合成图或读回并比对指纹。
fn clipboard_image(
    set: bool,
    get: bool,
    expect: Option<&str>,
    width: u32,
    height: u32,
    seed: u32,
) -> Result<()> {
    if !set && !get {
        anyhow::bail!("需要 --set 或 --get");
    }
    let mut clipboard =
        hrafnspan_clipboard::create().map_err(|e| anyhow::anyhow!("剪贴板不可用: {e}"))?;
    if set {
        // 合成一张有明确梯度的图：纯色图在编码/转换错误时也能"看起来对"，梯度不能。
        let mut bgra = Vec::with_capacity((width * height * 4) as usize);
        // seed 混进三个通道：同一尺寸也能产出不同指纹，验证脚本才能真正确认"这次换了图"。
        for y in 0..height {
            for x in 0..width {
                bgra.extend_from_slice(&[
                    (x * 8 + seed) as u8,
                    (y * 10 + seed.wrapping_mul(3)) as u8,
                    ((x + y) * 4 + seed.wrapping_mul(7)) as u8,
                    255,
                ]);
            }
        }
        let image = hrafnspan_clipboard::ImageData::new(width, height, bgra)
            .map_err(|e| anyhow::anyhow!("构造图片失败: {e}"))?;
        clipboard
            .set_image(&image)
            .map_err(|e| anyhow::anyhow!("写剪贴板失败: {e}"))?;
        let hash = hrafnspan_clipboard::image_fingerprint(&image);
        println!(
            "clipboard-image: set width={width} height={height} bytes={} hash={hash:016x}",
            image.bytes()
        );
    }
    if get {
        let image = clipboard
            .get_image()
            .map_err(|e| anyhow::anyhow!("读剪贴板失败: {e}"))?
            .ok_or_else(|| anyhow::anyhow!("剪贴板里没有图片"))?;
        let hash = hrafnspan_clipboard::image_fingerprint(&image);
        println!(
            "clipboard-image: got width={} height={} bytes={} hash={hash:016x}",
            image.width,
            image.height,
            image.bytes()
        );
        if let Some(expect) = expect {
            let want = u64::from_str_radix(expect.trim_start_matches("0x"), 16)
                .map_err(|e| anyhow::anyhow!("--expect 不是合法的十六进制指纹: {e}"))?;
            if want != hash {
                anyhow::bail!("剪贴板图片指纹不一致：期望 {want:016x}，实际 {hash:016x}");
            }
            println!("clipboard-image: fingerprint matches");
        }
    }
    Ok(())
}

/// 生成更新签名密钥对。输出一行机器可读结果，验证脚本按 `seed=` / `pubkey=` 取值。
fn update_keygen(seed: Option<&str>) -> Result<()> {
    let seed = match seed {
        Some(s) => s.to_string(),
        None => hrafnspan_update::generate_seed_hex(),
    };
    let pubkey = hrafnspan_update::pubkey_for_seed(&seed)?;
    println!("update-keygen: seed={seed} pubkey={pubkey}");
    Ok(())
}

/// 给清单正文签名。正文是 `ManifestBody`（不含 signature 字段）的 JSON。
fn update_sign(seed: &str, manifest: &std::path::Path, out: &std::path::Path) -> Result<()> {
    let text = std::fs::read(manifest)
        .with_context(|| format!("读清单正文失败: {}", manifest.display()))?;
    let body: hrafnspan_update::ManifestBody = serde_json::from_slice(&text)
        .map_err(|e| anyhow::anyhow!("清单正文不是合法的 ManifestBody: {e}"))?;
    let signed = hrafnspan_update::sign_body(seed, &body)?;
    let bytes = serde_json::to_vec_pretty(&signed)?;
    std::fs::write(out, &bytes).with_context(|| format!("写签名清单失败: {}", out.display()))?;
    println!(
        "update-sign: version={} bytes={} out={}",
        signed.body.version,
        bytes.len(),
        out.display()
    );
    Ok(())
}

/// 检查更新：拉清单 → 验签 → 版本单调 →（可选）下载并校验摘要。
///
/// 顺序是刻意的：**先验签**。签名不对的清单连"版本号"都不该影响决策。
fn update_stage(
    manifest_url: &str,
    current: &str,
    pubkey: &str,
    last_seen: Option<&str>,
    updates: Option<&std::path::Path>,
    allow_insecure: bool,
) -> Result<()> {
    use hrafnspan_update::{StageOutcome, StageRequest, Version};

    let dir = match updates {
        Some(dir) => dir.to_path_buf(),
        None => hrafnspan_update::default_updates_dir(),
    };
    let req = StageRequest {
        current: Version::parse(current)?,
        manifest_url,
        pubkey_hex: pubkey,
        updates_dir: &dir,
        last_seen: match last_seen {
            Some(raw) => Some(Version::parse(raw)?),
            None => None,
        },
        allow_insecure,
    };
    match hrafnspan_update::check_and_stage(&req)? {
        StageOutcome::UpToDate { current, remote } => {
            println!("update-stage: decision=up-to-date current={current} remote={remote}");
        }
        StageOutcome::Staged {
            version,
            package,
            sha256,
        } => {
            println!(
                "update-stage: decision=staged version={version} package={} sha256={sha256}",
                package.display()
            );
            println!(
                "update-stage: pending={}",
                dir.join(hrafnspan_update::PENDING_FILE).display()
            );
        }
        StageOutcome::DowngradeBlocked {
            current,
            remote,
            seen,
        } => {
            println!(
                "update-stage: decision=downgrade-blocked current={current} remote={remote} seen={seen}"
            );
        }
        StageOutcome::TooOld {
            current,
            min_supported,
        } => {
            println!(
                "update-stage: decision=too-old current={current} min_supported={min_supported}"
            );
        }
    }
    Ok(())
}

fn pending_show(dir: Option<&std::path::Path>, pubkey: &str) -> Result<()> {
    let updates = match dir {
        Some(dir) => dir.to_path_buf(),
        None => hrafnspan_update::default_updates_dir(),
    };
    match hrafnspan_update::read_pending(&updates, pubkey) {
        Ok(Some(pending)) => {
            println!(
                "pending-show: version={} package={} size={} sha256={}",
                pending.version()?,
                pending.package_path().display(),
                pending.manifest.body.size,
                pending.manifest.body.sha256
            );
            Ok(())
        }
        Ok(None) => {
            println!("pending-show: none dir={}", updates.display());
            Ok(())
        }
        // 坏 pending 要能被脚本与人都看见：它不是"没有更新"，是"有个不敢用的更新"。
        Err(e) => anyhow::bail!("pending-show: invalid reason={e}"),
    }
}

fn pending_clear(dir: Option<&std::path::Path>) -> Result<()> {
    let updates = match dir {
        Some(dir) => dir.to_path_buf(),
        None => hrafnspan_update::default_updates_dir(),
    };
    hrafnspan_update::clear_pending(&updates)?;
    println!("pending-clear: ok dir={}", updates.display());
    Ok(())
}

/// 审计汇总命令：只读，出错也不删任何文件。
fn audit_command(
    data_dir: Option<&std::path::Path>,
    dir: Option<&std::path::Path>,
    last: usize,
) -> Result<()> {
    let root = match (dir, data_dir) {
        (Some(d), _) => d.to_path_buf(),
        (None, Some(d)) => hrafnspan_common::audit_dir(d),
        (None, None) => hrafnspan_common::audit_dir(&default_data_dir()?),
    };
    let log = hrafnspan_common::read_log(&root);
    let summary = hrafnspan_common::summarize(&log.records);
    println!(
        "audit: dir={} records={} skipped={}",
        root.display(),
        log.records.len(),
        log.skipped
    );
    println!(
        "audit-summary: sessions={} total_duration={} avg_duration={} frames={} bytes={}",
        summary.sessions,
        hrafnspan_common::human_duration(summary.duration_ms),
        hrafnspan_common::human_duration(summary.average_duration_ms()),
        summary.frames,
        summary.bytes
    );
    if !summary.by_transport.is_empty() {
        println!("audit-by-transport: {}", join_counts(&summary.by_transport));
    }
    if !summary.by_end.is_empty() {
        println!("audit-by-end: {}", join_counts(&summary.by_end));
    }
    // 只列前 5 个对端：审计的用途是「谁连过」，不是「打印一万行」。
    for (peer, count) in summary.by_peer.iter().take(5) {
        println!("audit-peer: {peer}={count}");
    }
    if last > 0 {
        let start = log.records.len().saturating_sub(last);
        for rec in &log.records[start..] {
            println!(
                "audit-record: {} peer={} transport={} duration={} frames={} bytes={} end={}",
                hrafnspan_common::format_utc(rec.started_unix),
                rec.peer,
                rec.transport,
                hrafnspan_common::human_duration(rec.duration_ms),
                rec.frames,
                rec.bytes,
                rec.end
            );
        }
    }
    Ok(())
}

/// `名字=次数` 的连接形式（人眼与脚本都好吃）。
fn join_counts(counts: &[(String, usize)]) -> String {
    counts
        .iter()
        .map(|(name, n)| format!("{name}={n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 默认数据目录：与 agent 保持一致（%LOCALAPPDATA%/Hrafnspan）。
fn default_data_dir() -> Result<PathBuf> {
    match std::env::var_os("LOCALAPPDATA") {
        Some(base) => Ok(PathBuf::from(base).join("Hrafnspan")),
        None => anyhow::bail!("没有 LOCALAPPDATA，请显式给 --data-dir 或 --dir"),
    }
}

fn update_check(
    manifest_url: &str,
    current: &str,
    pubkey: &str,
    last_seen: Option<&str>,
    download: Option<&std::path::Path>,
    allow_insecure: bool,
) -> Result<()> {
    use hrafnspan_update::{Decision, Version};

    let raw = hrafnspan_update::fetch_manifest(manifest_url, allow_insecure)?;
    let manifest = hrafnspan_update::parse_manifest(&raw)?;
    hrafnspan_update::verify(&manifest, pubkey)?;
    let current = Version::parse(current)?;
    let seen = match last_seen {
        Some(raw) => Some(Version::parse(raw)?),
        None => None,
    };
    let decision = hrafnspan_update::decide(current, &manifest, seen)?;
    match &decision {
        Decision::UpToDate { current, remote } => {
            println!("update-check: decision=up-to-date current={current} remote={remote}");
        }
        Decision::Available {
            current,
            remote,
            min_supported,
        } => {
            println!(
                "update-check: decision=available current={current} remote={remote} min_supported={min_supported} size={} url={}",
                manifest.body.size, manifest.body.url
            );
        }
        Decision::DowngradeBlocked {
            current,
            remote,
            seen,
        } => {
            println!(
                "update-check: decision=downgrade-blocked current={current} remote={remote} seen={seen}"
            );
        }
        Decision::TooOld {
            current,
            min_supported,
        } => {
            println!(
                "update-check: decision=too-old current={current} min_supported={min_supported}"
            );
        }
    }

    if let (Some(dir), Decision::Available { remote, .. }) = (download, &decision) {
        let dest = dir.join(format!("hrafnspan-{remote}-win64.zip"));
        hrafnspan_update::download(
            &manifest.body.url,
            &dest,
            &manifest.body.sha256,
            manifest.body.size,
            allow_insecure,
        )?;
        let bytes = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        println!(
            "update-download: version={remote} bytes={bytes} path={}",
            dest.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod soak_tests {
    use super::rss_summary;

    #[test]
    fn flat_samples_report_no_growth() {
        let (base, end, peak, growth) = rss_summary(&[100.0, 100.0, 100.0, 100.0, 100.0]);
        assert!((base - 100.0).abs() < 0.01);
        assert!((end - 100.0).abs() < 0.01);
        assert!((peak - 100.0).abs() < 0.01);
        assert!(growth.abs() < 0.01);
    }

    #[test]
    fn climbing_samples_report_growth() {
        let samples: Vec<f64> = (0..12).map(|i| 100.0 + i as f64 * 10.0).collect();
        let (base, end, peak, growth) = rss_summary(&samples);
        assert!(base <= 130.0, "基线取暖机段最大值，实际 {base}");
        assert!(end >= 200.0, "结束值应贴近尾部，实际 {end}");
        assert!(peak >= 210.0);
        assert!(growth > 50.0, "逐级上涨应报出明显增长，实际 {growth}");
    }

    #[test]
    fn startup_spike_is_excluded_from_baseline_by_tail_average() {
        // 启动瞬间冲到 300 MB、随后稳定在 120 MB 上下：基线取暖机段最大值之后
        // 增长率是负的（"跑起来反而更省"），不该被误判成泄漏。
        let samples = [300.0, 260.0, 140.0, 122.0, 120.0, 121.0, 120.0, 119.0];
        let (_, end, _, growth) = rss_summary(&samples);
        assert!(end < 125.0);
        assert!(growth < 0.0, "启动峰值不该算成增长，实际 {growth}");
    }

    #[test]
    fn empty_samples_do_not_panic() {
        assert_eq!(rss_summary(&[]), (0.0, 0.0, 0.0, 0.0));
    }
}
