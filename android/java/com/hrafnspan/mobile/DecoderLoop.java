package com.hrafnspan.mobile;

import android.graphics.Bitmap;
import android.graphics.Canvas;
import android.graphics.Color;
import android.graphics.Paint;
import android.graphics.Rect;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaFormat;
import android.os.Build;
import android.util.Log;
import android.view.Surface;

import java.io.IOException;
import java.nio.ByteBuffer;
import java.nio.ByteOrder;
import java.nio.IntBuffer;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Locale;

/** 解码线程：取整帧 Annex-B 码流喂 MediaCodec，输出直进 Surface；MIME 与 csd 按码流自己认。
 *  硬约束：必须从 IDR 起喂（首帧非关键帧就丢）；解码器按硬解标志显式枚举，并统计入队→出帧耗时。 */
final class DecoderLoop extends Thread {
    interface Listener {
        void onSize(int width, int height);

        /** 解码器真正输出的画面尺寸（INFO_OUTPUT_FORMAT_CHANGED）：状态行分辨率只认这一条，onSize 可能是占位值。 */
        default void onDecodedSize(int width, int height) {}

        /** 一帧真的画上屏（releaseOutputBuffer / unlockCanvasAndPost）；界面用它撤遮罩，原生层首帧阶段在透传解码器下不上报。 */
        void onFrameRendered();

        void onError(String message);
    }

    private static final String TAG = "Hrafnspan";
    /** 单帧上限 16 MiB（与 Rust 侧 MAX_FRAME_BYTES 一致）：1080p 裸 BGRA 就 8.29 MB。 */
    private static final int MAX_FRAME_BYTES = 16 * 1024 * 1024;
    private static final long DECODER_OUTPUT_TIMEOUT_MS = 750;
    private static final String MIME = MediaFormat.MIMETYPE_VIDEO_AVC;

    /** poll_frame 的 flags 位，必须与 Rust 侧 FLAG_KEYFRAME/FLAG_RAW/FLAG_RESET 一致；bit2 不是码流，是 8 字节「宽、高」小端重建通告。 */
    private static final int FLAG_KEYFRAME = 1;
    private static final int FLAG_RAW = 2;
    private static final int FLAG_RESET = 4;

    /** 解码策略：hardware 硬解优先（失败回退系统默认）、software 强制软解、auto 硬解→软解→系统默认。 */
    static final String MODE_HARDWARE = "hardware";
    static final String MODE_SOFTWARE = "software";
    static final String MODE_AUTO = "auto";

    /** 耗时采样窗口：保留最近 120 帧，够算 P95，又不占内存。 */
    private static final int LATENCY_WINDOW = 120;
    /** 超过 2 秒的样本一定是异常（暂停/后台），不计入均值，免得一次卡顿污染整窗。 */
    private static final long LATENCY_MAX_US = 2_000_000L;

    private final long handle;
    private final Surface surface;
    private final Stats stats;
    private final String mode;
    private final Listener listener;

        // 小端：裸帧头宽高为 u32 小端，BGRA 按小端读成 int 恰好是 0xAARRGGBB。
    private final ByteBuffer frameBuf =
            ByteBuffer.allocateDirect(MAX_FRAME_BYTES).order(ByteOrder.LITTLE_ENDIAN);
    private final IntBuffer frameInts = frameBuf.asIntBuffer();
    private final int[] flags = new int[1];
    private final MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();

    // ---- 裸 BGRA 绘制路径（H.264 之外的另一种编码）----
    private Bitmap rawBitmap;
    private int[] rawPixels = new int[0];
    private int rawWidth;
    private int rawHeight;
    private final Paint rawPaint = new Paint();
    private final Rect rawDst = new Rect();
    private final Rect rawSrc = new Rect();

    private volatile boolean running = true;
    private MediaCodec codec;

    /** 本路码流的 MIME：默认 H.264，configure 时按码流参数集改判（服务端换编码不会提前通知）。 */
    private String mime = MIME;

    /** configure 认出来的码流编码（NalUnits.AVC/HEVC）：关键帧判定按它选 nal_unit_type。 */
    private int streamKind = NalUnits.UNKNOWN;

    /** 认编码/找关键帧时最多扫这么多字节：参数集与首个 VCL NAL 必在接入单元开头，缓冲一次分配后复用。 */
    private static final int PROBE_BYTES = 64 * 1024;
    private final byte[] probe = new byte[PROBE_BYTES];
    /** 解码器重建通告带来的新尺寸（0 = 通告没带）：configure 时优先于 stats 快照。 */
    private int pendingWidth;
    private int pendingHeight;
    /** 已 configure 的尺寸，仅供日志与排查（0 表示还没配过）。 */
    private int configuredWidth;
    private int configuredHeight;
    private int requiredInputCapacity;

    /** 「为什么还不开解」只报一次，等关键帧期间不刷屏。 */
    private boolean pendingLogged;
    /** 「第一帧真的入队了」只报一次，是排查黑屏的第一条证据。 */
    private boolean firstFedLogged;
    private boolean waitingForOutput;
    private long waitingForOutputSince;
    private long lastStartupKeyframeRequest;
    private boolean rawStream;

    /** 实际选中的解码器（创建成功后才有值），供界面显示。 */
    private String codecName;
    private boolean codecHardware;
    /** 致命错误（如 software 模式找不到软解）：线程停掉，界面一直显示这条原因。 */
    private volatile String fatalError;

    /** 最近若干帧的「入队→出帧」耗时（微秒），环形复用。 */
    private final long[] latencies = new long[LATENCY_WINDOW];
    private int latencyCount;
    private int latencyNext;
    private long latencySum;
    private long decodedFrames;

    DecoderLoop(long handle, Surface surface, Stats stats, String mode, Listener listener) {
        super("orm-decode");
        this.handle = handle;
        this.surface = surface;
        this.stats = stats;
        this.mode = mode == null ? MODE_HARDWARE : mode;
        this.listener = listener;
    }

    /** 一次查询拿到的解码统计快照；界面每拍读一次，不持有锁。 */
    static final class DecodeStats {
        /** 实际解码器名；还没建好时为 null。 */
        final String codecName;
        final boolean hardware;
        /** 已统计的解码输出帧数（窗口内与累计共用同一个计数）。 */
        final long frames;
        /** 窗口内平均耗时（微秒）。 */
        final long avgUs;
        /** 窗口内 P95 耗时（微秒）。 */
        final long p95Us;
        /** 致命错误（选中/创建失败），null 表示没有。 */
        final String error;

        DecodeStats(String codecName, boolean hardware, long frames,
                    long avgUs, long p95Us, String error) {
            this.codecName = codecName;
            this.hardware = hardware;
            this.frames = frames;
            this.avgUs = avgUs;
            this.p95Us = p95Us;
            this.error = error;
        }
    }

    /** 当前解码器与耗时统计；任何线程可调。 */
    synchronized DecodeStats decodeStats() {
        long avg = 0;
        long p95 = 0;
        if (latencyCount > 0) {
            long[] sample = Arrays.copyOf(latencies, latencyCount);
            Arrays.sort(sample);
            avg = latencySum / latencyCount;
            int index = Math.max(0, (int) Math.ceil(sample.length * 0.95) - 1);
            p95 = sample[index];
        }
        return new DecodeStats(codecName, codecHardware, decodedFrames, avg, p95, fatalError);
    }

    void shutdown() {
        running = false;
    }

    @Override
    public void run() {
        try {
            while (running) {
                // 解码输出异步：持续取出已完成输出，不能等下一帧网络数据才送显。
                drainAvailable();
                if (waitingForOutput && android.os.SystemClock.elapsedRealtime()
                        - waitingForOutputSince >= DECODER_OUTPUT_TIMEOUT_MS) {
                    recoverDecoder("解码器收到视频数据后持续没有出画");
                }
                int waitMs = codec == null ? 100 : waitingForOutput ? 4 : 16;
                int n = Native.pollFrame(handle, frameBuf, waitMs, flags);
                if (n == 0) {
                    if (codec == null && !rawStream) requestStartupKeyframe();
                    continue;
                }
                if (n < 0) {
                    listener.onError("取帧失败: " + n + " " + safeLastError());
                    try {
                        sleep(200);
                    } catch (InterruptedException interrupted) {
                        return;
                    }
                    continue;
                }
                // pollFrame 直接写 DIRECT 缓冲、不看 position/limit：每帧必须复位，否则按帧长读会在 limit 处抛 IndexOutOfBounds。
                frameBuf.clear();
                boolean keyframe = (flags[0] & FLAG_KEYFRAME) != 0;
                // 帧自带编码标记：切换编码时队列里可能还有上一编码的帧，不能按当前设置猜。
                boolean raw = (flags[0] & FLAG_RAW) != 0;
                // 重建通告：换分辨率/换编码后必须让出旧 MediaCodec 并按新尺寸重配，否则绿/蓝块花屏。
                if ((flags[0] & FLAG_RESET) != 0) {
                    rawStream = false;
                    onStreamReset(n);
                    continue;
                }
                if (raw) {
                    rawStream = true;
                    drawRaw(n);
                    continue;
                }
                rawStream = false;
                if (codec == null) {
                    // 原生 bit0 只认 H.264 的 IDR，H.265 的 IRAP 判不出来，要按 NAL 类型自己判。
                    if (!keyframe && !startsSequence(n)) {
                        // 还没配好解码器，P 帧毫无意义（解不出来还会报错）。
                        logPending(n, keyframe);
                        requestStartupKeyframe();
                        continue;
                    }
                    if (!configure(n)) {
                        if (!running) {
                            // 软解不可用这类硬性失败：继续轮询也只会每帧刷同一条错误。
                            return;
                        }
                        requestStartupKeyframe();
                        continue;
                    }
                }
                feed(n, keyframe);
            }
        } finally {
            release();
        }
    }

    private String safeLastError() {
        String e = Native.lastError(handle);
        return e == null ? "" : e;
    }

    private void requestStartupKeyframe() {
        long now = android.os.SystemClock.elapsedRealtime();
        if (now - lastStartupKeyframeRequest >= 500 && Native.requestKeyframe(handle) == 0) {
            lastStartupKeyframeRequest = now;
        }
    }

    private void recoverDecoder(String reason) {
        Log.w(TAG, reason + "，等待关键帧恢复");
        pendingWidth = configuredWidth;
        pendingHeight = configuredHeight;
        release();
        requestStartupKeyframe();
    }

    /** 能否作为解码起点：H.264 看 IDR(5)、H.265 看 IRAP(16..21)；帧内无参数集时用上次认出的编码。 */
    private boolean startsSequence(int length) {
        int n = Math.min(length, probe.length);
        if (n < 4) {
            return false;
        }
        for (int i = 0; i < n; i++) {
            probe[i] = frameBuf.get(i);
        }
        // 已经认出来的编码优先：P 帧里没有参数集，靠帧内识别既不可靠也没必要。
        int kind = streamKind;
        if (kind == NalUnits.UNKNOWN) {
            kind = NalUnits.detect(probe, n);
        }
        if (kind == NalUnits.UNKNOWN) {
            return false;
        }
        return NalUnits.hasIrap(probe, n, kind);
    }

    /** 处理「解码器已重建」通告：让出旧 MediaCodec、记住新尺寸，等下一个关键帧重新 configure。 */
    private void onStreamReset(int length) {
        int w = 0;
        int h = 0;
        if (length >= 8) {
            w = frameBuf.getInt(0);
            h = frameBuf.getInt(4);
        }
        if (w > 0 && h > 0) {
            pendingWidth = w;
            pendingHeight = h;
        }
        boolean hadCodec = codec != null;
        int oldW = configuredWidth;
        int oldH = configuredHeight;
        requiredInputCapacity = 0;
        release();
        // 新一路要重新各报一次：旧的一路已经报过「等待关键帧」「首帧入队」。
        pendingLogged = false;
        firstFedLogged = false;
        Log.i(TAG, "解码器重建通告 新尺寸 " + (w > 0 ? w + "x" + h : "未知")
                + " 旧解码器 " + (hadCodec ? oldW + "x" + oldH + " 已释放" : "本就没有")
                + "，等新关键帧重新 configure");
        // 新解码器没有任何参考帧：必须从新的关键帧起画，P 帧只会解错。
        Native.requestKeyframe(handle);
    }

    /** 等关键帧期间只报一次，说明「收到了帧、只是还不是起点」，与「一帧都没收到」区分开。 */
    private void logPending(int length, boolean nativeKeyframe) {
        if (pendingLogged) {
            return;
        }
        pendingLogged = true;
        int n = Math.min(length, probe.length);
        for (int i = 0; i < n; i++) {
            probe[i] = frameBuf.get(i);
        }
        int kind = NalUnits.detect(probe, n);
        Log.i(TAG, "等待关键帧：帧长 " + length + " 字节 原生关键帧标志 " + nativeKeyframe
                + " 编码判定 " + kindName(kind) + "（H.264 认 IDR=5，H.265 认 IRAP=16..21）");
    }

    private static String kindName(int kind) {
        return kind == NalUnits.HEVC ? "H.265" : kind == NalUnits.AVC ? "H.264" : "未知";
    }

    /** 用第一帧关键帧里的参数集配好解码器：H.264 的 csd-0=SPS、csd-1=PPS，HEVC 三组参数集拼进 csd-0。 */
    private boolean configure(int length) {
        byte[] bytes = frameBufBytes(0, length);
        int kind = NalUnits.detect(bytes, length);
        if (kind == NalUnits.UNKNOWN) {
            listener.onError("关键帧里没有参数集（SPS/PPS）");
            return false;
        }
        boolean hevc = kind == NalUnits.HEVC;
        streamKind = kind;
        mime = hevc ? MediaFormat.MIMETYPE_VIDEO_HEVC : MIME;
        // 尺寸只信 Rust 从 SPS 解析的值；拿不到先用占位值 configure，真正的尺寸以 INFO_OUTPUT_FORMAT_CHANGED 为准。
        int knownW = pendingWidth > 0 ? pendingWidth : Math.max(stats.width, 0);
        int knownH = pendingHeight > 0 ? pendingHeight : Math.max(stats.height, 0);
        int width = knownW > 0 ? knownW : 1280;
        int height = knownH > 0 ? knownH : 720;
        Log.i(TAG, "配置解码器 " + (hevc ? "HEVC(video/hevc)" : "H.264(video/avc)")
                + " 关键帧 " + length + " 字节 已知尺寸 " + knownW + "x" + knownH
                + " 原生关键帧标志 " + ((flags[0] & 1) != 0));
        MediaFormat format = MediaFormat.createVideoFormat(mime, width, height);
        if (requiredInputCapacity > 0) {
            format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, Math.max(length, requiredInputCapacity));
        }
        if (hevc) {
            // csd-0 必须是 VPS+SPS+PPS 连在一起：只给 SPS/PPS 平台不认，configure 会失败。
            ByteBuffer csd = NalUnits.paramSets(bytes, length, kind);
            if (csd == null) {
                listener.onError("关键帧里没有 VPS/SPS/PPS");
                return false;
            }
            format.setByteBuffer("csd-0", csd);
            Log.i(TAG, "HEVC 参数集 csd-0 " + csd.remaining() + " 字节（VPS/SPS/PPS，缺 VPS 时自动略过）"
                    + " 占位尺寸 " + width + "x" + height);
        } else {
            int[] csd = extractCsd(length);
            if (csd == null) {
                listener.onError("关键帧里没有 SPS/PPS");
                return false;
            }
            ByteBuffer sps = ByteBuffer.allocate(csd[1] - csd[0]);
            sps.put(bytes, csd[0], csd[1] - csd[0]).position(0);
            ByteBuffer pps = ByteBuffer.allocate(csd[3] - csd[2]);
            pps.put(bytes, csd[2], csd[3] - csd[2]).position(0);
            format.setByteBuffer("csd-0", sps);
            format.setByteBuffer("csd-1", pps);
        }

        try {
            MediaCodec created = openCodec(format);
            codec = created;
            configuredWidth = knownW;
            configuredHeight = knownH;
            if (knownW > 0 && knownH > 0) {
                // 立刻把新尺寸报给界面：INFO_OUTPUT_FORMAT_CHANGED 要等第一帧出解码器。
                listener.onSize(knownW, knownH);
            }
            // 用掉了就清掉：下一次重建会带新值，留着只会拿旧通告冒充新尺寸。
            pendingWidth = 0;
            pendingHeight = 0;
            return true;
        } catch (IOException | RuntimeException e) {
            String message = "解码器初始化失败: " + e;
            fatalError = message;
            running = false;
            Log.e(TAG, message);
            listener.onError(message);
            return false;
        }
    }

    /** 画一帧裸 BGRA（RawBgra）：8 字节「宽、高」u32 小端头 + 逐行 BGRA，用 lockHardwareCanvas 直接合成。 */
    private void drawRaw(int length) {
        if (surface == null || length < 8) {
            return;
        }
        int w = frameBuf.getInt(0);
        int h = frameBuf.getInt(4);
        if (w <= 0 || h <= 0 || w > 16384 || h > 16384) {
            return;
        }
        if (length < 8L + (long) w * h * 4) {
            return;
        }
        // 换编码时 MediaCodec 必须先让出 Surface：两边同时往一块 surface 上送，画面会花。
        release();
        if (rawBitmap == null || rawWidth != w || rawHeight != h) {
            rawWidth = w;
            rawHeight = h;
            rawPixels = new int[w * h];
            rawBitmap = Bitmap.createBitmap(w, h, Bitmap.Config.ARGB_8888);
            rawSrc.set(0, 0, w, h);
            listener.onSize(w, h);
            Log.i(TAG, "裸 BGRA 尺寸 " + w + "x" + h + "（每帧 " + (8L + (long) w * h * 4) + " 字节）");
        }
        // 头 8 字节 = 2 个 int；BGRA 按小端读成 int 就是 0xAARRGGBB（省掉逐通道移位）。
        int count = w * h;
        for (int i = 0; i < count; i++) {
            rawPixels[i] = frameInts.get(2 + i);
        }
        rawBitmap.setPixels(rawPixels, 0, w, 0, 0, w, h);
        Canvas canvas = null;
        try {
            canvas = surface.lockHardwareCanvas();
            if (canvas == null) {
                return;
            }
            int cw = canvas.getWidth();
            int ch = canvas.getHeight();
            if (cw <= 0 || ch <= 0) {
                return;
            }
            // 等比居中：与 MediaCodec 的 fit 行为一致，不把画面拉变形。
            float scale = Math.min(cw / (float) w, ch / (float) h);
            int dw = Math.max(1, Math.round(w * scale));
            int dh = Math.max(1, Math.round(h * scale));
            int left = (cw - dw) / 2;
            int top = (ch - dh) / 2;
            canvas.drawColor(Color.BLACK);
            rawDst.set(left, top, left + dw, top + dh);
            canvas.drawBitmap(rawBitmap, rawSrc, rawDst, rawPaint);
        } catch (RuntimeException e) {
            // Surface 正在消失（旋转/切后台）时会抛 IllegalStateException：丢这一帧即可。
            return;
        } finally {
            if (canvas != null) {
                try {
                    surface.unlockCanvasAndPost(canvas);
                } catch (RuntimeException ignored) {
                    // surface 已失效；下一帧会重新锁。
                }
            }
        }
        synchronized (this) {
            decodedFrames++;
            codecName = "raw-bgra";
            codecHardware = true;
        }
        // 裸帧也是画面：首帧到了遮罩就该收（这里已经出了 synchronized，回调里不会死锁）。
        listener.onFrameRendered();
    }

    /** 按策略挑解码器并 configure/start：hardware 只试硬解、auto 硬解→软解→系统默认、software 只试软解且绝不静默回退。 */
    private MediaCodec openCodec(MediaFormat format) throws IOException {
        List<MediaCodecInfo> hardware = new ArrayList<>();
        List<MediaCodecInfo> software = new ArrayList<>();
        MediaCodecList list = new MediaCodecList(MediaCodecList.REGULAR_CODECS);
        for (MediaCodecInfo candidate : list.getCodecInfos()) {
            if (candidate.isEncoder() || candidate.isAlias()) {
                continue;
            }
            if (!supportsType(candidate, mime)) {
                continue;
            }
            (isHardware(candidate) ? hardware : software).add(candidate);
        }
        Log.i(TAG, "解码候选 硬解 " + hardware.size() + " 个" + names(hardware)
                + "；软解 " + software.size() + " 个" + names(software) + "；策略 " + mode);

        if (MODE_SOFTWARE.equals(mode)) {
            if (software.isEmpty()) {
                throw new IOException("本机没有可用的软件解码器（已拒绝回退硬解）；mime=" + mime);
            }
            MediaCodec created = tryCreate(software, format, false);
            if (created == null) {
                throw new IOException("软件解码器全部创建失败" + names(software) + "；mime=" + mime);
            }
            return created;
        }

        MediaCodec created = tryCreate(hardware, format, true);
        if (created != null) {
            return created;
        }
        if (MODE_AUTO.equals(mode)) {
            created = tryCreate(software, format, false);
            if (created != null) {
                return created;
            }
        }
        Log.w(TAG, "硬件解码器不可用，回退 createDecoderByType(" + mime + ")");
        MediaCodec fallback = MediaCodec.createDecoderByType(mime);
        configureAndStart(fallback, format);
        boolean hardwareFlag = hardwareByName(fallback.getName());
        rememberCodec(fallback.getName(), hardwareFlag);
        // 回退发生在 hardware 模式时明确标注，避免把「软解」当成功糊过去。
        Log.w(TAG, "解码回退 createDecoderByType 选中 " + fallback.getName()
                + " hw=" + hardwareFlag);
        return fallback;
    }

    /** 按候选顺序逐个 createByCodecName + configure + start；失败的释放掉换下一个。 */
    private MediaCodec tryCreate(List<MediaCodecInfo> candidates, MediaFormat format,
                                 boolean expectHardware) {
        for (MediaCodecInfo candidate : candidates) {
            String name = candidate.getName();
            MediaCodec created = null;
            try {
                created = MediaCodec.createByCodecName(name);
                configureAndStart(created, format);
                rememberCodec(name, expectHardware);
                return created;
            } catch (IOException | RuntimeException e) {
                Log.w(TAG, "解码器候选 " + name + " 创建/配置失败: " + e);
                if (created != null) {
                    try {
                        created.release();
                    } catch (RuntimeException ignored) {
                        // 创建到一半就失败的实例，release 再抛也只能丢掉。
                    }
                }
            }
        }
        return null;
    }

    private void configureAndStart(MediaCodec target, MediaFormat format) throws IOException {
        if (android.os.Build.VERSION.SDK_INT >= 30) {
            boolean lowLatency = target.getCodecInfo().getCapabilitiesForType(mime)
                    .isFeatureSupported(MediaCodecInfo.CodecCapabilities.FEATURE_LowLatency);
            format.setInteger(MediaFormat.KEY_LOW_LATENCY, lowLatency ? 1 : 0);
        }
        target.configure(format, surface, null, 0);
        target.start();
    }

    /** 记下实际选中的解码器并打日志：这行就是「有没有走硬解」的证据。 */
    private synchronized void rememberCodec(String name, boolean hardware) {
        codecName = name;
        codecHardware = hardware;
        Log.i(TAG, "解码器 " + name + " hw=" + hardware + " 策略 " + mode);
    }

    /** 这个解码器是否支持当前码流的 MIME（H.264 时与旧行为完全一致）。 */
    private static boolean supportsType(MediaCodecInfo candidate, String mime) {
        try {
            for (String type : candidate.getSupportedTypes()) {
                if (mime.equalsIgnoreCase(type)) {
                    return true;
                }
            }
        } catch (RuntimeException ignored) {
            // 个别 OEM 的 codec info 读能力会抛异常，当作不支持。
        }
        return false;
    }

    /** API 29+ 有权威标志；更老的系统按名字前缀推断（OMX.google / c2.android 是软解）。 */
    private static boolean isHardware(MediaCodecInfo candidate) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            return candidate.isHardwareAccelerated() && !candidate.isSoftwareOnly();
        }
        String name = candidate.getName().toLowerCase(Locale.ROOT);
        return !name.startsWith("omx.google.") && !name.startsWith("c2.android.");
    }

    /** createDecoderByType 之后按名字反查硬解标志；查不到就用同样的前缀规则。 */
    private static boolean hardwareByName(String name) {
        try {
            for (MediaCodecInfo candidate : new MediaCodecList(MediaCodecList.REGULAR_CODECS)
                    .getCodecInfos()) {
                if (candidate.getName().equals(name)) {
                    return isHardware(candidate);
                }
            }
        } catch (RuntimeException ignored) {
            // 枚举失败就退回名字前缀判断。
        }
        String lower = name.toLowerCase(Locale.ROOT);
        return !lower.startsWith("omx.google.") && !lower.startsWith("c2.android.");
    }

    private static String names(List<MediaCodecInfo> list) {
        if (list.isEmpty()) {
            return "";
        }
        StringBuilder sb = new StringBuilder(" [");
        for (int i = 0; i < list.size(); i++) {
            if (i > 0) {
                sb.append(", ");
            }
            sb.append(list.get(i).getName());
        }
        return sb.append(']').toString();
    }

    /** 在 Annex-B 里找 SPS(7) 与 PPS(8) 的载荷范围，返回 {spsStart,spsEnd,ppsStart,ppsEnd}，找不到返回 null。 */
    private int[] extractCsd(int length) {
        int spsStart = -1, spsEnd = -1, ppsStart = -1, ppsEnd = -1;
        int i = 0;
        int nalHeader = -1;
        int nalType = -1;
        while (i + 3 < length) {
            boolean start = frameBuf.get(i) == 0 && frameBuf.get(i + 1) == 0
                    && (frameBuf.get(i + 2) == 1 || (frameBuf.get(i + 2) == 0 && frameBuf.get(i + 3) == 1));
            if (!start) {
                i++;
                continue;
            }
            int header = (frameBuf.get(i + 2) == 1) ? i + 3 : i + 4;
            if (nalHeader >= 0 && header <= length) {
                int end = trimTrailingZeros(nalHeader + 1, i);
                if (nalType == 7 && spsStart < 0 && end > nalHeader + 1) {
                    spsStart = nalHeader + 1;
                    spsEnd = end;
                } else if (nalType == 8 && ppsStart < 0 && end > nalHeader + 1) {
                    ppsStart = nalHeader + 1;
                    ppsEnd = end;
                }
            }
            if (header < length) {
                nalHeader = header;
                nalType = frameBuf.get(header) & 0x1f;
            } else {
                nalHeader = -1;
            }
            i = header;
        }
        if (nalHeader >= 0 && nalType == 7 && spsStart < 0) {
            int end = trimTrailingZeros(nalHeader + 1, length);
            spsStart = nalHeader + 1;
            spsEnd = end;
        } else if (nalHeader >= 0 && nalType == 8 && ppsStart < 0) {
            int end = trimTrailingZeros(nalHeader + 1, length);
            ppsStart = nalHeader + 1;
            ppsEnd = end;
        }
        if (spsStart < 0 || ppsStart < 0 || spsEnd <= spsStart || ppsEnd <= ppsStart) {
            return null;
        }
        return new int[]{spsStart, spsEnd, ppsStart, ppsEnd};
    }

    private int trimTrailingZeros(int from, int to) {
        int end = to;
        while (end > from && frameBuf.get(end - 1) == 0) {
            end--;
        }
        return end;
    }

    private byte[] frameBufBytes(int offset, int length) {
        byte[] out = new byte[length];
        for (int i = 0; i < length; i++) {
            out[i] = frameBuf.get(offset + i);
        }
        return out;
    }

    private void feed(int length, boolean keyframe) {
        MediaCodec active = codec;
        if (active == null) {
            return;
        }
        try {
            int index = active.dequeueInputBuffer(0);
            long deadline = System.nanoTime() + 60_000_000;
            while (index < 0 && running && System.nanoTime() < deadline) {
                drain(active);
                index = active.dequeueInputBuffer(2_000);
            }
            if (index < 0) {
                // An undecoded reference cannot be dropped on its own.
                recoverDecoder("解码器输入队列阻塞");
                return;
            }
            ByteBuffer input = active.getInputBuffer(index);
            if (input == null) {
                recoverDecoder("解码器未提供输入缓冲");
                return;
            }
            input.clear();
            if (input.capacity() < length) {
                // 输入缓冲比这一帧小（H.265 关键帧常见）：硬塞会 BufferOverflow 把线程打死。
                requiredInputCapacity = Math.max(requiredInputCapacity, length);
                recoverDecoder("输入缓冲 " + input.capacity() + " 字节装不下帧长 " + length);
                return;
            }
            frameBuf.position(0);
            frameBuf.limit(length);
            input.put(frameBuf);
            long ptsUs = System.nanoTime() / 1000;
            active.queueInputBuffer(index, 0, length, ptsUs, 0);
            if (!waitingForOutput) {
                waitingForOutputSince = android.os.SystemClock.elapsedRealtime();
            }
            waitingForOutput = true;
            if (!firstFedLogged) {
                firstFedLogged = true;
                Log.i(TAG, "首帧入队 codec=" + mime + " 帧长 " + length + " 关键帧 " + keyframe);
            }
            drain(active);
        } catch (MediaCodec.CodecException e) {
            recoverDecoder("解码失败 " + e.getDiagnosticInfo());
        }
    }

    private void drainAvailable() {
        MediaCodec active = codec;
        if (active == null) {
            return;
        }
        try {
            drain(active);
        } catch (MediaCodec.CodecException e) {
            recoverDecoder("解码输出失败 " + e.getDiagnosticInfo());
        }
    }

    private void drain(MediaCodec active) {
        while (true) {
            int index = active.dequeueOutputBuffer(info, 0);
            if (index >= 0) {
                // 入队时把 nanoTime 写进了 pts，出帧时一减就是这一帧在解码器里的总耗时。
                recordLatency(System.nanoTime() / 1000 - info.presentationTimeUs);
                active.releaseOutputBuffer(index, true);
                waitingForOutput = false;
                // 真正送显的这一帧才算「有画面」：configure/首包都不算。
                listener.onFrameRendered();
                continue;
            }
            if (index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                MediaFormat format = active.getOutputFormat();
                int w = format.getInteger(MediaFormat.KEY_WIDTH, 0);
                int h = format.getInteger(MediaFormat.KEY_HEIGHT, 0);
                if (w > 0 && h > 0) {
                    int[] visible = DecodedCrop.visibleSize(w, h,
                            format.getInteger("crop-left", 0), format.getInteger("crop-top", 0),
                            format.getInteger("crop-right", w - 1), format.getInteger("crop-bottom", h - 1));
                    w = visible[0];
                    h = visible[1];
                    // 这一条是权威尺寸：状态行只认它（见 Listener#onDecodedSize）。
                    listener.onDecodedSize(w, h);
                }
                continue;
            }
            return;
        }
    }

    /** 记一帧耗时；窗口满后覆盖最旧的样本，每窗口打一行均值/P95 日志便于离线核对。 */
    private synchronized void recordLatency(long latencyUs) {
        if (latencyUs <= 0 || latencyUs > LATENCY_MAX_US) {
            return;
        }
        if (latencyCount < latencies.length) {
            latencies[latencyCount++] = latencyUs;
            latencySum += latencyUs;
        } else {
            latencySum -= latencies[latencyNext];
            latencies[latencyNext] = latencyUs;
            latencySum += latencyUs;
            latencyNext = (latencyNext + 1) % latencies.length;
        }
        decodedFrames++;
        if (decodedFrames % LATENCY_WINDOW == 0) {
            DecodeStats snapshot = decodeStats();
            Log.i(TAG, "解码耗时 " + snapshot.codecName
                    + " 均值 " + snapshot.avgUs + "µs P95 " + snapshot.p95Us + "µs"
                    + " 帧 " + snapshot.frames);
        }
    }

    private void release() {
        MediaCodec active = codec;
        codec = null;
        waitingForOutput = false;
        if (active == null) {
            return;
        }
        try {
            active.stop();
        } catch (RuntimeException ignored) {
            // 已经出错停了，再停一次会抛 IllegalStateException，忽略即可。
        }
        try {
            active.release();
        } catch (RuntimeException ignored) {
        }
    }
}
