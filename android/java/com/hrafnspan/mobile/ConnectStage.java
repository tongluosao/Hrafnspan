package com.hrafnspan.mobile;

import android.util.Log;

/** 会话阶段：从 {@link Native#sessionStage(long)} 的一行文本解析出的结构化视图，连接六段（解析地址 → TCP → TLS → 握手 → 起流 → 首帧）由 Rust 侧产生，这里只解析并给中性文案，不另造一套判断。
 *  前向兼容：原生层没注册这个入口时 {@link #read(long)} 返回 null 并只打一条日志，界面按 stats.state 粗粒度降级。 */
public final class ConnectStage {

    /** 解析地址 / 选路。 */
    public static final int RESOLVING = 0;
    /** TCP 连接（QUIC 建连也归这一段）。 */
    public static final int TCP = 1;
    /** TLS 握手（QUIC 内部完成，QUIC 模式下这一段会被跳过）。 */
    public static final int TLS = 2;
    /** 协议握手（Hello / 鉴权 / HelloAck）。 */
    public static final int HANDSHAKE = 3;
    /** 已发 StartStream，等被控端起编码器。 */
    public static final int START_STREAM = 4;
    /** 等首个关键帧并解出来。 */
    public static final int FIRST_FRAME = 5;
    /** 连续收帧，会话进入稳态。 */
    public static final int STREAMING = 6;
    /** 换编码重开会话（Rust 的 SessionStage::Restarting）：不是第七步——此时用户已经在看画面，该出顶部提示条而不是把画面盖住（见 SessionOverlay.SwitchingCodecBanner）。 */
    public static final int RESTARTING = 7;

    /** 遮罩上的六行步骤，与 code 0..5 一一对应（streaming 时遮罩整块消失）；用数组而非枚举是因为 Compose 循环渲染要下标。 */
    public static final String[] STEP_LABELS = {
            "解析地址", "建立连接", "加密通道", "协议握手", "启动画面", "首个关键帧",
    };

    public final int code;
    /** Rust 侧的稳定标识（resolving/tcp/...），只用于日志。 */
    public final String stage;
    /** 给人看的一句话（Rust 的 SessionStage::detail），直接显示。 */
    public final String detail;
    /** 进入当前阶段已经过的毫秒数。 */
    public final long elapsedMs;
    /** 线路：direct / relay / punch；空串表示原生层这一版还没上报。 */
    public final String route;
    /** 相邻两帧的到达间隔（毫秒，本机实测），0 表示这一版还没上报；不是端到端延迟——跨机两端时钟不同源，拿 capture_ts 相减只会得到负值或天文数字。 */
    public final int frameMs;
    /** 丢包率（百分比，一位小数）；0 表示这一拍没有丢包，也用于「老 .so 没这一段」。 */
    public final double lossPct;
    /** FEC 救回的包数；0 表示没有，或这一版还没上报。 */
    public final long fec;
    /** 原始一行，日志里原样打出来便于对照。 */
    public final String raw;

    private ConnectStage(int code, String stage, String detail, long elapsedMs,
                         String route, int frameMs, double lossPct, long fec, String raw) {
        this.code = code;
        this.stage = stage;
        this.detail = detail;
        this.elapsedMs = elapsedMs;
        this.route = route;
        this.frameMs = frameMs;
        this.lossPct = lossPct;
        this.fec = fec;
        this.raw = raw;
    }

    /** 原生层是否提供这个入口；一次失败之后不再重复试探（同一个 .so 不会中途长出方法）。 */
    private static volatile boolean unsupported;

    /** 读当前阶段；空会话、没注册、解析失败都返回 null（调用方自己降级）。 */
    public static ConnectStage read(long handle) {
        if (handle == 0 || unsupported) {
            return null;
        }
        try {
            return parse(Native.sessionStage(handle));
        } catch (UnsatisfiedLinkError e) {
            unsupported = true;
            // 这条日志只在第一次出现：说明 .so 还没把 orm_session_stage 注册进方法表。
            Log.i("Hrafnspan", "sessionStage 未注册，连接遮罩按 stats.state 降级");
            return null;
        } catch (Throwable t) {
            unsupported = true;
            Log.w("Hrafnspan", "sessionStage 读取失败：" + t);
            return null;
        }
    }

    /** 解析 {@code code|stage|detail|elapsed_ms[|route|frame_ms|loss_pct|fec]}；格式不对返回 null。 */
    static ConnectStage parse(String raw) {
        if (raw == null || raw.isEmpty()) {
            return null;
        }
        String[] p = raw.split("\\|", -1);
        if (p.length < 4) {
            return null;
        }
        int code;
        long elapsed;
        try {
            code = Integer.parseInt(p[0].trim());
            elapsed = Long.parseLong(p[3].trim());
        } catch (NumberFormatException e) {
            return null;
        }
        // 白名单而不是「<= STREAMING」：Rust 侧加阶段（如 RESTARTING=7）时，旧解析器只该丢掉不认识的 code，不该连整行一起丢。
        if (code < RESOLVING || code > RESTARTING) {
            return null;
        }
        // 扩展字段一律「有就用、没有就空」：这是和老版本 .so 共存的唯一办法。
        String route = p.length > 4 ? p[4].trim() : "";
        int frameMs = 0;
        if (p.length > 5) {
            try {
                frameMs = Integer.parseInt(p[5].trim());
            } catch (NumberFormatException ignored) {
                frameMs = 0;
            }
        }
        // 第 7/8 段：丢包率与 FEC 救回；老 .so 只有 6 段，缺就当 0——界面上 0 表示「没丢包」，与「没上报」同样不显示。
        double lossPct = 0;
        long fec = 0;
        if (p.length > 6) {
            try {
                lossPct = Double.parseDouble(p[6].trim());
            } catch (NumberFormatException ignored) {
                lossPct = 0;
            }
        }
        if (p.length > 7) {
            try {
                fec = Long.parseLong(p[7].trim());
            } catch (NumberFormatException ignored) {
                fec = 0;
            }
        }
        String detail = p[2].trim();
        if (detail.isEmpty() && code == RESTARTING) {
            // 换编码时原生层还没给文案就先顶上这一句：总比状态行空着强。
            detail = "正在切换编码";
        }
        return new ConnectStage(code, p[1].trim(), detail, elapsed, route, frameMs, lossPct, fec, raw);
    }

    /** 步骤下标（0..5）；streaming 返回 6，调用方据此判断「遮罩该不该收」。 */
    public static int stepIndex(int code) {
        if (code < 0 || code == RESTARTING) {
            // 换编码不是「第几步」：重开会话又从第一步开始，但这时遮罩本来是收起的。
            return 0;
        }
        return Math.min(code, STREAMING);
    }

    /** 是否已经有可信画面（首帧之后）。 */
    public static boolean hasFrame(int code) {
        return code >= FIRST_FRAME;
    }

    /** 线路的人话；空串表示原生层没上报，调用方自己兜底。 */
    public static String routeLabel(String route) {
        if (route == null) {
            return "";
        }
        switch (route.trim().toLowerCase(java.util.Locale.ROOT)) {
            case "direct":
                return "P2P 直连";
            case "presence":
                return "地址服务";
            case "relay":
                return "中继";
            case "punch":
            case "quic":
                return "P2P 打洞";
            default:
                return "";
        }
    }
}
