package com.hrafnspan.mobile;

/** 原生核心的 Java 门面：纯 C ABI 薄封装，方法名与签名必须与 jni_glue.rs 的注册表逐字一致。 */
public final class Native {
    public static native String windowsSessions(long handle);
    public static native int selectWindowsSession(long handle, long request, String targetJson);
    static {
        System.loadLibrary("hrafnspan_mobile");
        // 注册表由本类显式发起：用 ART 传入的类对象，避免 FindClass 拿到旧类副本导致 RegisterNatives 报 NoSuchMethodError。
        int rc = registerAll();
        if (rc != 0) {
            throw new UnsatisfiedLinkError("Hrafnspan 原生方法注册失败（rc=" + rc + "）");
        }
    }

    /** 把 Rust 侧的 native 方法表注册到本类。返回 0 表示全部注册成功。 */
    private static native int registerAll();

    private Native() {}

    /** 初始化 Rust 侧的文件日志。返回 0 表示成功。 */
    public static native int initLog(String dir);

    /** 竞速策略：mode 0=串行/1=并行/2=错峰，maxParallel 1..8，staggerMs 毫秒；三项必须全量下发。返回 0 已生效、-1 参数非法。 */
    public static native int setConnectRace(int mode, int maxParallel, int staggerMs);

    /** 中继/打洞设置：四个参数全为 null 表示关掉中继走纯直连。返回 0 成功、-1 参数不合法、-2 内部错误。 */
    public static native int setRelay(String relayAddr, String room, String stun, String stunAlt);

    /** 给已设置的中继配鉴权 token（空串/null 清除），账号会话的短期 token 每次 connect 前下发。返回 0 成功、-1 无中继或过长、-2 内部错误。 */
    public static native int setRelayAuth(String token);

    /** 本机控制端身份公钥（base64，32 字节 Ed25519）写入 out；返回写入字节数、-1 读写失败、-2 缓冲太小。 */
    public static native int clientPublicKey(String dataDir, java.nio.ByteBuffer out);

    /** 额外出口 IP：逗号分隔，只填 IP 不填端口（端口由 STUN 观测的同族映射补齐），带端口的整条拒绝。返回 0 已生效、非 0 被拒。 */
    public static native int setPunchExtra(String csv);

    /** 仅使用物理网络设备：打洞套接字绑物理网卡地址绕开 TUN 与代理网卡；下一次连接生效，系统级 VPN 以实测为准。返回 0。 */
    public static native int setPhysicalOnly(boolean on);
    public static native int setPunchOnly(boolean on);

    /** STUN 探测本机 NAT 映射，返回 "ip:port"，失败/超时 null；阻塞调用，旧 .so 无此入口要吞 UnsatisfiedLinkError。 */
    public static native String probeStun(String stun);

    /** 建会话对象，返回句柄（0 表示失败）。 */
    public static native long sessionNew();

    /** 连接并开始串流：tls 0 明文/1 自动/2 强制，kbps 0 表示不限；返回 0 表示已在后台开始连接。 */
    public static native int connect(long handle, String addr, String dataDir,
                                     String pairCode, int fps, int kbps, int tls);

    /** 用连接码连接：候选逐个试，握手后核对对端指纹；addrHint 只是拨号顺序偏好。返回 -4 表示码过期/抄错。 */
    public static native int connectCode(long handle, String code, String addrHint, String dataDir,
                                         String pairCode, int fps, int kbps, int tls);

    /** 阻塞取一帧 H.264 Annex-B：返回帧长（&gt;0）、0 超时、负数错误；flags[0] bit0 是关键帧。 */
    public static native int pollFrame(long handle, java.nio.ByteBuffer buf,
                                       int timeoutMs, int[] flags);

    /** 回传输入。kind：0 移动 / 1 按下 / 2 抬起 / 3 滚轮 / 4 按键按下 / 5 按键抬起。 */
    public static native int sendInput(long handle, int kind, int a, int b, int c);

    /** 原始多指触摸：20 字节/触点（id u8 + 3 字节对齐 + x/y i32 + radiusX/Y u32），phase 0 按下/1 移动/2 抬起/3 取消。返回 0 入队、1 对端未协商触摸、-1 空会话、-2 参数非法、-3 通道已关。 */
    public static native int sendTouch(long handle, java.nio.ByteBuffer points, int len, int phase);

    /** 手写笔：phase 同 sendTouch，pressure 0..1024，tiltX/Y ±90 度，rotation 0..359，flags 1 橡皮擦/2 笔身键/4 笔尾倒置。 */
    public static native int sendPen(long handle, int phase, int x, int y, int pressure,
                                     int tiltX, int tiltY, int rotation, int flags);

    /** 输入法提交的文本（中文/emoji 走这条，不受键盘布局影响）；返回 0 已入队。 */
    public static native int sendText(long handle, String text);

    /** 上传本地文件：dir 空串表示对端默认目录；立即返回，进度用 transferState 轮询。 */
    public static native int sendFile(long handle, String path, String dir);

    /** 上传目录树里的文件：dir 是相对树根的父目录（树根传空串），强制走 FileStartTree 以还原目录结构。 */
    public static native int sendFileTree(long handle, String path, String dir);

    /** 请求被控端把 path 推过来（落在 dataDir/recv）。返回 0 表示已入队。 */
    public static native int requestPull(long handle, String path);

    /** 写入一块麦克风 PCM（48 kHz 单声道 i16，直接缓冲区）上行；返回 0 已入队、-3 会话已关闭。 */
    public static native int micWrite(long handle, java.nio.ByteBuffer pcm, int samples);

    /** 上行语音统计：[已发送块数, 因队列满丢弃的块数]。返回 1 成功。 */
    public static native int micStats(long handle, int[] out);

    /** 会话中请求改目标码率（kbps）：0 已入队、-1 空会话、-3 参数非法；硬件编码器可能拒绝，效果看实际字节数。 */
    public static native int setBitrate(long handle, int kbps);

    /** 会话中请求改采集帧率。返回 0 已入队；-1 空会话 / -3 参数非法。 */
    public static native int setFps(long handle, int fps);

    /** 切换编码：0 raw / 1 H.264；连上前调用只记偏好，会话中调用会结束本段会话按新编码重连（协议无会话内换编码消息）。 */
    public static native int setCodec(long handle, int codec);

    /** 当前编码：0 raw / 1 h264；-1 空会话。 */
    public static native int getCodec(long handle);

    /** 对端编码能力位图：bit0 H.264、bit1 裸 BGRA、bit2 H.265（仅对端 HelloAck 声明 CAP_CODEC_HEVC 时置位）；-1 空会话。 */
    public static native int codecCaps(long handle);

    /** 被控端显示器列表：每行「序号\t描述」；列表没到时返回空串。 */
    public static native String outputs(long handle);
    public static native int[] cursorState(long handle, int knownShape, boolean cached);

    /** 请求被控端改采集的显示器。返回 0 已入队；-1 空会话 / -3 序号非法。 */
    public static native int setOutput(long handle, int index);

    /** 显示器模式表：每行「屏号\t宽\t高\t刷新率\t是否当前(1/0)」；未拿到返回空串，需要时先 requestModes。 */
    public static native String displayModes(long handle);
    public static native int manage(long handle, int requestId, int output, int percent);
    public static native String managementReply(long handle);
    public static native String displayModeReply(long handle);

    /** 对端设备公钥指纹（SHA-256 前 8 字节，16 位小写十六进制）；握手完成前返回空串，调用方按不可校验处理。 */
    public static native String peerFingerprint(long handle);

    /** 对端自报设备名（HelloAck.device_name）；握手前或对端没配名字返回空串，标题回落地址。 */
    public static native String peerDeviceName(long handle);
    public static native int setPresence(long handle, String server, String trust);
    public static native String peerPresenceTrust(long handle);

    /** 请求一份最新模式表（异步，随后读 displayModes）。返回 0 已入队 / -2 通道关闭。 */
    public static native int requestModes(long handle);

    /** 按屏号切换显示模式（refresh 0 表示沿用当前刷新率）：0 已入队、-3 参数非法、-5 被控端未声明改模式能力。 */
    public static native int setDisplayMode(long handle, int output, int width, int height, int refresh);

    /** 被控端是否声明能改显示模式：1 能 / 0 不能 / -1 空会话；模式表非空不代表改得动，返回 0 时界面必须整块禁用。 */
    public static native int canSetDisplayMode(long handle);

    /** 请求把某块屏变成指定分辨率，被控端没有该模式时新建虚拟屏（不像 setDisplayMode 只在已有模式里切）。
     *  返回 0 已入队、-1 空会话、-3 参数非法、-5 不支持虚拟屏；原生层未注册时调用方吞 UnsatisfiedLinkError 回落。 */
    public static native int requestDisplayMode(long handle, int output, int width, int height, int refresh);

    /** 局域网发现：阻塞最多 timeoutMs 毫秒，返回「名字\t地址」多行；必须在工作线程调用，失败/没扫到返回空串。 */
    public static native String discover(int timeoutMs);

    /** 解析连接码返回 JSON（ok/fingerprint/expiresIn/endpoints 或 ok/error）；空串表示参数非法或缓冲不够。 */
    public static native String linkcodeParse(String text);
    /** 开始录制到私有目录的 .h264（停止时才导出 MP4）：0 已入队、-1 空会话、-2 通道关闭、-3 路径非法。 */
    public static native int startRecord(long handle, String path);

    /** 停止录制并收尾（写索引、导出 MP4）。返回 0 已入队、-1 空会话、-2 通道关闭。 */
    public static native int stopRecord(long handle);

    /** 录制状态，格式 "active|path|bytes|err"；没有会话时返回空串。 */
    public static native String recordState(long handle);

    /** 传输状态一行：active|ok|name|sent|total|err；没有传输时 name 为空。 */
    public static native String transferState(long handle);

    /** 一行链路统计「loss=0.0 fec=0 gap=0 mbps=12.5 jitter=4200」；与 sessionStage 分开，老 .so 未注册会抛 UnsatisfiedLinkError。 */
    public static native String statsText(long handle);
    /** Signed return QR for a pending serverless connection; empty otherwise. */
    public static native String offlineReturn(long handle);
    public static native String prepareAccountUdp(String stun, String stunAlt, String extra, boolean publicOnly, boolean physicalOnly);
    public static native boolean setAccountUdp(
            long handle, long preparedId, String sessionId, String answer, String deviceId,
            String peerKey, String directAddr);
    public static native String connectedTarget(long handle);
    public static native int setAutoReconnect(long handle, int enabled);
    public static native int sessionActive(long handle);

    /** 拉取状态一行：active|name|written|total|last_ok|last_path；没有会话时返回 null。 */
    public static native String recvState(long handle);

    /** 请求一个关键帧（例如解码器刚重建）。 */
    public static native int requestKeyframe(long handle);

    /** 读统计：48 字节小端结构，见 Stats.java。 */
    public static native int stats(long handle, java.nio.ByteBuffer out);

    /** 最近一次往返时延（毫秒）：0 表示还没测到，-1 表示空会话。 */
    public static native int rttMs(long handle);

    /** 会话阶段一行：code|stage|detail|elapsed_ms，code 0 解析地址、1 TCP、2 TLS、3 握手、4 等编码器、5 等首帧、6 连续收帧；
     *  可选第 5 段 route、第 6 段 frame_ms，Java 只解析前三段。返回 -1 空会话；入口未注册时调用方捕获 UnsatisfiedLinkError 降级。 */
    public static native String sessionStage(long handle);

    /** 把本机剪贴板文本发给被控端：0 已入队、-1 空会话、-2 空/超长、-3 通道已关；超过 1 MiB 直接拒绝不截断。 */
    public static native int sendClipboard(long handle, String text);

    /** 取走对端推来的剪贴板文本（取走即清空）；没有新内容返回 null。 */
    public static native String takeClipboard(long handle);

    /** 把本机剪贴板图片发给被控端：自上而下 32bpp BGRA 直接缓冲区；0 已入队、-2 参数不对、-3 通道已关、-4 太大。 */
    public static native int sendClipboardImage(long handle, int width, int height, java.nio.ByteBuffer bgra, int len);

    /** 待处理剪贴板图片的字节数（0 表示没有）。先用它决定分配多大的直接缓冲区。 */
    public static native int clipboardImageSize(long handle);

    /** 取走对端推来的剪贴板图片写进直接缓冲区，返回字节数（0 表示没有）；outDims 长度 2，成功时写宽高。 */
    public static native int takeClipboardImage(long handle, java.nio.ByteBuffer out, int[] outDims);

    /** 读被控端音频参数：out[0] 采样率、out[1] 声道数；1 已知、0 还没收到 AudioFormat、-1 空会话。 */
    public static native int audioFormat(long handle, int[] out);

    /** 取一块待播放 PCM（48 kHz 交错 i16）写进直接缓冲区，capSamples 是采样上限；返回采样数、0 暂无、-1 空会话、-2 缓冲区不合适。 */
    public static native int audioPoll(long handle, java.nio.ByteBuffer buf, int capSamples);

    /** 音频队列统计：out[0] 待播块、out[1] 延迟超限丢弃、out[2] PLC 补出；1 成功、-1 空会话、-2 缓冲区不对。 */
    public static native int audioStats(long handle, int[] out);

    /** 最近一次错误文本，没有错误时返回 null。 */
    public static native String lastError(long handle);

    public static native int revokeSavedPairing(long handle, String addr, String dataDir, String trust, int requestId);

    public static native int stop(long handle);

    public static native void free(long handle);

    // ---- 被控端（本机当 host，桌面来连）----

    /** 建被控端对象，返回句柄（0 表示失败）。 */
    public static native long hostNew();

    /** 开始监听并推流：pairCode 空则自动生成八位码；noAuth 只用于调试，调用方必须提示风险。返回 0 已启动、-3 已启动过、-4 身份文件或线程失败。 */
    public static native int hostStart(long handle, int port, int width, int height,
                                       int fps, int kbps, String pairCode, String dataDir,
                                       boolean noAuth);

    /** 编码器产出一帧 Annex-B 后调用（不阻塞，队列满丢帧返回 -4）；keyframe 为 true 表示 IDR。 */
    public static native int hostPushFrame(long handle, java.nio.ByteBuffer buf, int len,
                                           boolean keyframe, long ptsUs);

    /** 取一条待注入输入：out[0..3] = kind,a,b,c。返回 1 取到、0 没有、-1 空句柄。 */
    public static native int hostPollInput(long handle, int[] out);

    /** 是否需要立刻产出一个关键帧（取走即清）。 */
    public static native int hostTakeKeyframeRequest(long handle);

    /** 主动要求下一次出帧为 IDR（旋转后重建编码器时用）。 */
    public static native int hostForceKeyframe(long handle);

    /** 给控制端发通告。code：0 普通 / 1 采集不可用 / 2 已恢复 / 3 输入不可用。 */
    public static native int hostSendNotice(long handle, int level, int code, String text);

    /** 读统计，布局见 host.rs 的 HostStats（9 个字段）。 */
    public static native int hostStats(long handle, java.nio.ByteBuffer out);

    /** 当前生效的配对码（自动生成时页面要显示它）。 */
    public static native String hostPairCode(long handle);

    /** 最近一条收到的输入原文（调试/验收用）。 */
    public static native String hostLastInput(long handle);

    /** 最近一次错误文本，没有错误时返回 null。 */
    public static native String hostLastError(long handle);

    public static native int hostStop(long handle);

    public static native void hostFree(long handle);
}
