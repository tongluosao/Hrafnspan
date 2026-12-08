package com.hrafnspan.mobile;

import java.util.Locale;

/** {@code Native.statsText} 那一行（{@code loss=0.0 fec=0 mbps=3.1 jitter=7889 ...}）的解析与显示规则：数值 → 文案收成纯函数（不碰 Android、不读时钟），JVM 单测直接盯规则，界面只负责用「 · 」串起来。
 *  三条规则：jitter 源数据是微秒，显示一律换成毫秒并保留 1 位小数；丢包率 0 不显示（状态行只有一行）；FEC 与目标码率为 0/未知就不编一个数出来。 */
public final class StatsText {

    /** 空快照：老 .so 没有 statsText 入口、或还没连上时用它，所有 label 都是 null。 */
    public static final StatsText EMPTY = new StatsText(0, 0, 0, 0, false, 0, 0, 0, 0, 0, 0, 0, false, null);

    /** 丢包率（百分比，0..=100；没有帧样本时是 0）。 */
    public final double lossPct;
    /** 靠 FEC 救回的分片数。 */
    public final long fec;
    /** 稳态缺帧数。 */
    public final long gap;
    /** 窗口内瞬时码率（Mbps）。 */
    public final double mbps;
    /** 原生层到底有没有给 {@code mbps}：老 .so 缺这个 key 时不能把 0.0 当成「真的 0」。 */
    public final boolean hasMbps;
    /** 帧间隔抖动（微秒）。显示前必须除 1000。 */
    public final long jitterUs;
    /** ABR 当前目标码率（kbps）；0 = 没有自适应目标。 */
    public final int targetKbps;
    /** 接收队列深度（帧）。 */
    public final int queue;
    public final int requestedKbps, appliedKbps, requestedFps, appliedFps;
    public final boolean captureWaiting;
    public final String peerHost;

    private StatsText(double lossPct, long fec, long gap, double mbps, boolean hasMbps,
                      long jitterUs, int targetKbps, int queue,
                      int requestedKbps, int appliedKbps, int requestedFps, int appliedFps, boolean captureWaiting, String peerHost) {
        this.peerHost = peerHost;
        this.captureWaiting = captureWaiting;
        this.lossPct = lossPct;
        this.fec = fec;
        this.gap = gap;
        this.mbps = mbps;
        this.hasMbps = hasMbps;
        this.jitterUs = jitterUs;
        this.targetKbps = targetKbps;
        this.queue = queue;
        this.requestedKbps = requestedKbps;
        this.appliedKbps = appliedKbps;
        this.requestedFps = requestedFps;
        this.appliedFps = appliedFps;
    }

    /** 读当前会话的统计行；空会话、老 .so、解析异常一律返回 {@link #EMPTY}。 */
    public static StatsText read(long handle) {
        if (handle == 0) {
            return EMPTY;
        }
        try {
            return parse(Native.statsText(handle));
        } catch (UnsatisfiedLinkError e) {
            // 老 .so 没注册这个入口：界面少一段数字，不能因此崩。
            return EMPTY;
        } catch (Throwable t) {
            return EMPTY;
        }
    }

    /** 解析 {@code key=value} 空格分隔的一行，缺字段用 0 / false；不认识的 key 直接跳过——原生层以后加字段时，老界面还能把认识的那几个显示出来。 */
    public static StatsText parse(String raw) {
        if (raw == null || raw.isEmpty()) {
            return EMPTY;
        }
        double loss = 0;
        long fec = 0;
        long gap = 0;
        double mbps = 0;
        boolean hasMbps = false;
        boolean captureWaiting = false;
        String peerHost = null;
        long jitter = 0;
        int target = 0;
        int queue = 0;
        int requested = 0, applied = 0, requestedFps = 0, appliedFps = 0;
        for (String part : raw.trim().split("\\s+")) {
            int eq = part.indexOf('=');
            if (eq <= 0) {
                continue;
            }
            String key = part.substring(0, eq);
            String val = part.substring(eq + 1);
            try {
                switch (key) {
                    case "loss" -> loss = Double.parseDouble(val);
                    case "fec" -> fec = Math.round(Double.parseDouble(val));
                    case "gap" -> gap = Math.round(Double.parseDouble(val));
                    case "mbps" -> {
                        mbps = Double.parseDouble(val);
                        hasMbps = true;
                    }
                    case "jitter" -> jitter = Math.round(Double.parseDouble(val));
                    case "target" -> target = (int) Math.round(Double.parseDouble(val));
                    case "queue" -> queue = (int) Math.round(Double.parseDouble(val));
                    case "capture_wait" -> captureWaiting = "1".equals(val);
                    case "peer_host" -> peerHost = "-".equals(val) ? "" : val;
                    case "requested" -> requested = Integer.parseInt(val);
                    case "applied" -> applied = Integer.parseInt(val);
                    case "requested_fps" -> requestedFps = Integer.parseInt(val);
                    case "applied_fps" -> appliedFps = Integer.parseInt(val);
                    default -> {
                        // 未来字段：忽略。
                    }
                }
            } catch (NumberFormatException ignored) {
                // 单个字段坏了就跳过，别把整行结论丢掉。
            }
        }
        return new StatsText(loss, fec, gap, mbps, hasMbps, jitter, target, queue,
                requested, applied, requestedFps, appliedFps, captureWaiting, peerHost);
    }

    public String encoderLabel() {
        if (appliedFps <= 0) return "";
        String label = String.format(Locale.US, "编码：%d fps · %.1f Mbps", appliedFps, appliedKbps / 1000.0);
        if (requestedKbps > 0 && requestedKbps != appliedKbps) {
            label += String.format(Locale.US, " · 目标 %.1f Mbps", requestedKbps / 1000.0);
        }
        return label + (requestedFps != appliedFps ? " · 帧率调整未生效" : "");
    }

    // ---- 显示规则：纯函数，单测就在这几个方法上 ----

    /** 「丢包 1.2%」；判据用格式化后的文本而不是原始 double——0.04% 四舍五入就是 0.0%，显示出来等于告诉用户「有丢包但看起来是 0」，不如不显示。 */
    public String lossLabel() {
        if (lossPct <= 0) {
            return null;
        }
        String pct = String.format(Locale.US, "%.1f", lossPct);
        if ("0.0".equals(pct)) {
            return null;
        }
        return "丢包 " + pct + "%";
    }

    /** 「FEC 恢复 12」；0 时 null（没有救回就没有这一项，不写 0）。 */
    public String fecLabel() {
        return fec > 0 ? "FEC 恢复 " + fec : null;
    }

    /** 「实测 3.14 Mbps」；还没收到帧（0.0）或老 .so 没这个字段时 null。 */
    public String mbpsLabel() {
        if (!hasMbps || mbps <= 0) {
            return null;
        }
        return String.format(Locale.US, "实测 %.2f Mbps", mbps);
    }

    /** 「抖动 7.9 ms」；源数据是微秒，这里除 1000，0 表示还没有样本。 */
    public String jitterLabel() {
        return jitterUs > 0 ? String.format(Locale.US, "抖动 %.1f ms", jitterUs / 1000.0) : null;
    }

    /** 「目标 1.09 Mbps（自适应）」；target=0 表示没有 ABR，界面只能显示实测。 */
    public String targetLabel() {
        return targetKbps > 0 ? "目标 " + kbpsLabel(targetKbps) + "（自适应）" : null;
    }

    /** 「队列 3」。 */
    public String queueLabel() {
        return "队列 " + queue;
    }

    /** kbps → Mbps：整数档不带小数（4000 → 4 Mbps），自适应出来的零碎值保留两位（1088 → 1.09 Mbps）。 */
    public static String kbpsLabel(int kbps) {
        if (kbps <= 0) {
            return "不限制";
        }
        if (kbps % 1000 == 0) {
            return (kbps / 1000) + " Mbps";
        }
        return String.format(Locale.US, "%.2f Mbps", kbps / 1000.0);
    }

    /** 微秒 → 毫秒（保留原始精度，格式化交给调用方）。 */
    public static double jitterMs(long us) {
        return us / 1000.0;
    }
}
