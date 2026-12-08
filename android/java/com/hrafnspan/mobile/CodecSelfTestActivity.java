package com.hrafnspan.mobile;

import android.app.Activity;
import android.media.MediaCodec;
import android.media.MediaCodecInfo;
import android.media.MediaCodecList;
import android.media.MediaExtractor;
import android.media.MediaFormat;
import android.os.Bundle;
import android.util.Log;
import android.widget.TextView;

import java.io.ByteArrayOutputStream;
import java.io.File;
import java.io.FileInputStream;
import java.io.IOException;
import java.io.InputStream;
import java.nio.ByteBuffer;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;

/** 离线解码自检：把一段 Annex-B 码流直接喂给 MediaCodec，报出真实解出的帧数——不联网、不开 Surface，只回答这台手机哪些 video/hevc 组件能解。
 *  候选必须先试 c2.*：MIUI 上残留的 OMX.qcom.video.decoder.hevc 喂 Annex-B 参数集会在几帧内报 OMX_ErrorHardware（0x80001009）把编解码器打死。用法：adb push 到 /sdcard/Android/data/com.hrafnspan.mobile/files/ 后 --es file 启动，结论同时写 logcat（TAG=Hrafnspan，关键字 CODEC_SELFTEST）。 */
public class CodecSelfTestActivity extends Activity {
    private static final String TAG = "Hrafnspan";
    /** 2 秒 30fps 的样例只有 60 帧，15 秒足够；超时说明解码器卡死而不是慢。 */
    private static final long TIMEOUT_MS = 15_000L;

    private TextView output;

    @Override
    protected void onCreate(Bundle savedInstanceState) {
        super.onCreate(savedInstanceState);
        output = new TextView(this);
        output.setTextSize(16f);
        output.setPadding(32, 32, 32, 32);
        output.setTextIsSelectable(true);
        setContentView(output);
        final String path = getIntent() == null ? null : getIntent().getStringExtra("file");
        output.setText("解码自检中…\n" + (path == null ? "(默认 test.hevc)" : path));
        new Thread(() -> {
            String report;
            try {
                report = runTest(path);
            } catch (Throwable e) {
                // 把栈也带出来：IllegalStateException 之类常常没有 message，光打印 e 什么也看不到。
                report = "自检失败: " + Log.getStackTraceString(e);
                Log.e(TAG, "自检失败\n" + Log.getStackTraceString(e));
            }
            final String text = report;
            runOnUiThread(() -> output.setText(text));
            Log.i(TAG, "CODEC_SELFTEST " + text.replace('\n', ' '));
        }, "codec-selftest").start();
    }

    private String runTest(String path) throws IOException {
        File file = path != null ? new File(path)
                : new File(getExternalFilesDir(null), "test.hevc");
        if (!file.isFile()) {
            return "找不到码流文件: " + file.getAbsolutePath();
        }
        StringBuilder sb = new StringBuilder();
        sb.append("文件 ").append(file.getAbsolutePath()).append('\n')
                .append("大小 ").append(file.length()).append(" 字节\n");
        // 容器文件的 MIME 必须问 MediaExtractor：直接嗅 mp4 字节只会嗅到 moov 里的随机字节，判错编码会挑错解码器，等于白解。
        if (file.getName().endsWith(".mp4") || file.getName().endsWith(".mkv")) {
            return runContainerTest(file, sb);
        }
        byte[] all = readAll(file);
        int kind = NalUnits.detect(all, all.length);
        String codecName = kind == NalUnits.HEVC ? "HEVC" : kind == NalUnits.AVC ? "H.264" : "未知";
        String mime = kind == NalUnits.HEVC ? MediaFormat.MIMETYPE_VIDEO_HEVC
                : kind == NalUnits.AVC ? MediaFormat.MIMETYPE_VIDEO_AVC : null;
        sb.append("编码判定 ").append(codecName).append('\n');
        if (mime == null) {
            return sb.append("结论: 不可用（码流里没有参数集）").toString();
        }
        List<int[]> nals = NalUnits.scan(all, all.length, kind);
        int paramCount = 0;
        for (int[] nal : nals) {
            if (NalUnits.isParamSet(nal[2], kind)) {
                paramCount++;
            }
        }
        // 解码器按「访问单元」吃数据而不是单个 NAL：SEI 这类前缀 NAL 要并入紧随后的那片 VCL，参数集只走 csd；分开喂会被当成空 AU（软解 Fatal error、硬解 OMX_ErrorHardware）。
        List<int[]> aus = accessUnits(nals, kind);
        StringBuilder head = new StringBuilder();
        for (int k = 0; k < Math.min(6, nals.size()); k++) {
            int[] nal = nals.get(k);
            head.append(" t").append(nal[2]).append('@').append(nal[0]).append('+')
                    .append(nal[1] - nal[0]);
        }
        Log.i(TAG, "自检 NAL" + head + "；AU " + aus.size() + " 个");
        ByteBuffer csd = NalUnits.paramSets(all, all.length, kind);
        if (csd == null) {
            return sb.append("结论: 不可用（参数集不完整）").toString();
        }
        int csdSize = csd.remaining();
        sb.append("NAL ").append(nals.size()).append(" 个（参数集 ").append(paramCount)
                .append(" 个）；csd ").append(csdSize).append(" 字节\n");

        List<String> candidates = decoderCandidates(mime);
        sb.append("候选解码器 ").append(candidates.size()).append(" 个\n");
        int usable = 0;
        String usableName = null;
        for (String name : candidates) {
            String line = decodeWith(name, all, aus, mime, csdSize);
            sb.append(line).append('\n');
            Log.i(TAG, "自检候选 " + name + " → " + line);
            if (line.startsWith("可用")) {
                usable++;
                if (usableName == null) {
                    usableName = name;
                }
            }
        }
        sb.append(usable > 0
                ? "结论: " + codecName + " 解码可用（" + usable + "/" + candidates.size()
                        + " 个解码器出帧，首选 " + usableName + "）"
                : "结论: " + codecName + " 解码不可用（全部候选都没出帧）");
        return sb.toString();
    }

    /** 支持该 MIME 的解码器，Codec2（c2.*）排前面：createDecoderByType 按厂商偏好挑，MIUI 上会挑到老 OMX 组件直接报硬件错误，必须显式枚举才能逐个试、逐个报。 */
    private static List<String> decoderCandidates(String mime) {
        List<String> names = new ArrayList<>();
        try {
            for (MediaCodecInfo info : new MediaCodecList(MediaCodecList.REGULAR_CODECS)
                    .getCodecInfos()) {
                if (info.isEncoder() || info.isAlias()) {
                    continue;
                }
                for (String type : info.getSupportedTypes()) {
                    if (mime.equalsIgnoreCase(type) && !names.contains(info.getName())) {
                        names.add(info.getName());
                    }
                }
            }
        } catch (RuntimeException e) {
            Log.w(TAG, "枚举解码器失败: " + e);
        }
        names.sort(Comparator.comparingInt(n -> n.startsWith("c2.") ? 0 : 1));
        return names;
    }

    /** 把 NAL 序列切成访问单元：参数集丢弃（已进 csd），其余前缀 NAL 与后面第一个 VCL 合并成一个 AU，返回 {start, end, vclType}。 */
    private static List<int[]> accessUnits(List<int[]> nals, int kind) {
        List<int[]> aus = new ArrayList<>();
        int start = -1;
        for (int[] nal : nals) {
            if (NalUnits.isParamSet(nal[2], kind)) {
                continue;
            }
            boolean vcl = kind == NalUnits.HEVC ? nal[2] < 32 : nal[2] < 24;
            if (start < 0) {
                start = nal[0];
            }
            if (vcl) {
                aus.add(new int[]{start, nal[1], nal[2]});
                start = -1;
            }
        }
        return aus;
    }

    private String decodeWith(String name, byte[] all, List<int[]> nals, String mime, int csdSize) {
        MediaCodec codec = null;
        try {
            MediaFormat format = MediaFormat.createVideoFormat(mime, 640, 360);
            format.setByteBuffer("csd-0", NalUnits.paramSets(all, all.length,
                    mime.equals(MediaFormat.MIMETYPE_VIDEO_HEVC) ? NalUnits.HEVC : NalUnits.AVC));
            format.setInteger(MediaFormat.KEY_MAX_INPUT_SIZE, 2 * 1024 * 1024);
            codec = MediaCodec.createByCodecName(name);
            codec.configure(format, null, null, 0);
            codec.start();
            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            int fed = 0;
            int frames = 0;
            int outWidth = 0;
            int outHeight = 0;
            boolean eosQueued = false;
            boolean eosSeen = false;
            int framesBeforeEos = -1;
            long pts = 0;
            long now = System.currentTimeMillis();
            long allFedAt = 0;
            long lastOutAt = now;
            long deadline = now + TIMEOUT_MS;
            while (!eosSeen && System.currentTimeMillis() < deadline) {
                // 只喂真数据：等解码器时绝不拿空输入缓冲凑数（空 buffer 会被当成空 AU）；EOS 也晚发——硬解收到 EOS 会把还没吐出来的帧丢掉。
                if (fed < nals.size()) {
                    int in = codec.dequeueInputBuffer(5_000);
                    if (in >= 0) {
                        int[] nal = nals.get(fed++);
                        ByteBuffer buf = codec.getInputBuffer(in);
                        if (buf != null) {
                            buf.clear();
                            buf.put(all, nal[0], nal[1] - nal[0]);
                            codec.queueInputBuffer(in, 0, nal[1] - nal[0], pts, 0);
                            pts += 33_333;
                        }
                        if (fed == nals.size()) {
                            allFedAt = System.currentTimeMillis();
                        }
                    }
                } else if (!eosQueued && allFedAt > 0
                        && System.currentTimeMillis() - allFedAt > 1_200) {
                    // 先不带 EOS 等 1.2 秒把帧收干净再发 EOS：前后各出多少帧，直接说明「少帧」是没解还是被 EOS 截断。
                    int in = codec.dequeueInputBuffer(5_000);
                    if (in >= 0) {
                        framesBeforeEos = frames;
                        codec.queueInputBuffer(in, 0, 0, pts,
                                MediaCodec.BUFFER_FLAG_END_OF_STREAM);
                        eosQueued = true;
                    }
                }
                int out = codec.dequeueOutputBuffer(info, 5_000);
                if (out == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    MediaFormat f = codec.getOutputFormat();
                    outWidth = f.getInteger("width");
                    outHeight = f.getInteger("height");
                } else if (out >= 0) {
                    frames++;
                    lastOutAt = System.currentTimeMillis();
                    if ((info.flags & MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                        eosSeen = true;
                    }
                    codec.releaseOutputBuffer(out, false);
                }
                // 软解可能攒到最后才批量出帧：EOS 之后再静默 1.5 秒才算真的完了。
                if (eosQueued && System.currentTimeMillis() - lastOutAt > 1_500) {
                    break;
                }
            }
            return frames > 0
                    ? "可用: 解出 " + frames + " 帧（EOS 前 " + framesBeforeEos + " 帧；喂 "
                            + fed + " 个 AU，输出 "
                            + outWidth + "x" + outHeight + "，csd " + csdSize + " 字节）"
                    : "不可用: 喂 " + fed + " 个 AU 但 0 帧输出";
        } catch (Throwable e) {
            return "不可用: " + Log.getStackTraceString(e).split("\n")[0]
                    + "（" + e.getClass().getSimpleName() + "）";
        } finally {
            if (codec != null) {
                try {
                    codec.stop();
                } catch (RuntimeException ignored) {
                    // 已经出错的解码器 stop 会抛，没什么可做的。
                }
                codec.release();
            }
        }
    }

    /** 容器路径：MediaExtractor 自己切 AU、给 csd，是最官方的喂法；它和裸 Annex-B 路径的帧数差，就是「我们的喂法」与「标准喂法」的差。 */
    private String runContainerTest(File file, StringBuilder sb) {
        // 先问容器要 MIME：这一步决定了后面挑哪一族解码器。
        String mime = null;
        MediaExtractor probe = new MediaExtractor();
        try {
            probe.setDataSource(file.getAbsolutePath());
            for (int t = 0; t < probe.getTrackCount(); t++) {
                String m = probe.getTrackFormat(t).getString(MediaFormat.KEY_MIME);
                if (m != null && m.startsWith("video/")) {
                    mime = m;
                    break;
                }
            }
        } catch (IOException e) {
            return sb.append("打不开容器: ").append(e).toString();
        } finally {
            probe.release();
        }
        if (mime == null) {
            return sb.append("容器里没有视频轨").toString();
        }
        sb.append("容器视频 MIME ").append(mime).append('\n');
        List<String> candidates = decoderCandidates(mime);
        sb.append("容器路径（MediaExtractor）；候选解码器 ").append(candidates.size()).append(" 个\n");
        int usable = 0;
        String usableName = null;
        for (String name : candidates) {
            String line = decodeWithExtractor(name, file);
            sb.append(line).append('\n');
            Log.i(TAG, "自检容器候选 " + name + " → " + line);
            if (line.startsWith("可用")) {
                usable++;
                if (usableName == null) {
                    usableName = name;
                }
            }
        }
        sb.append(usable > 0
                ? "结论: 解码可用（" + usable + "/" + candidates.size() + " 个解码器出帧，首选 "
                        + usableName + "）"
                : "结论: 不可用（全部候选都没出帧）");
        return sb.toString();
    }

    private String decodeWithExtractor(String name, File file) {
        MediaExtractor extractor = new MediaExtractor();
        MediaCodec codec = null;
        try {
            extractor.setDataSource(file.getAbsolutePath());
            int track = -1;
            MediaFormat format = null;
            for (int t = 0; t < extractor.getTrackCount(); t++) {
                MediaFormat f = extractor.getTrackFormat(t);
                String m = f.getString(MediaFormat.KEY_MIME);
                if (m != null && m.startsWith("video/")) {
                    track = t;
                    format = f;
                    break;
                }
            }
            if (track < 0 || format == null) {
                return "不可用: 容器里没有视频轨";
            }
            extractor.selectTrack(track);
            codec = MediaCodec.createByCodecName(name);
            codec.configure(format, null, null, 0);
            codec.start();
            MediaCodec.BufferInfo info = new MediaCodec.BufferInfo();
            boolean inputDone = false;
            boolean outputDone = false;
            int frames = 0;
            int outWidth = 0;
            int outHeight = 0;
            long deadline = System.currentTimeMillis() + TIMEOUT_MS;
            while (!outputDone && System.currentTimeMillis() < deadline) {
                if (!inputDone) {
                    int in = codec.dequeueInputBuffer(5_000);
                    if (in >= 0) {
                        ByteBuffer buf = codec.getInputBuffer(in);
                        int size = buf == null ? -1 : extractor.readSampleData(buf, 0);
                        if (size < 0) {
                            codec.queueInputBuffer(in, 0, 0, 0,
                                    MediaCodec.BUFFER_FLAG_END_OF_STREAM);
                            inputDone = true;
                        } else {
                            codec.queueInputBuffer(in, 0, size, extractor.getSampleTime(), 0);
                            extractor.advance();
                        }
                    }
                }
                int outIndex = codec.dequeueOutputBuffer(info, 5_000);
                if (outIndex == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED) {
                    MediaFormat of = codec.getOutputFormat();
                    outWidth = of.getInteger("width");
                    outHeight = of.getInteger("height");
                } else if (outIndex >= 0) {
                    frames++;
                    if ((info.flags & MediaCodec.BUFFER_FLAG_END_OF_STREAM) != 0) {
                        outputDone = true;
                    }
                    codec.releaseOutputBuffer(outIndex, false);
                }
            }
            return frames > 0
                    ? "可用: 解出 " + frames + " 帧（输出 " + outWidth + "x" + outHeight + "）"
                    : "不可用: 0 帧输出";
        } catch (Throwable e) {
            return "不可用: " + Log.getStackTraceString(e).split("\n")[0];
        } finally {
            if (codec != null) {
                try {
                    codec.stop();
                } catch (RuntimeException ignored) {
                    // 已出错的解码器 stop 可能抛。
                }
                codec.release();
            }
            extractor.release();
        }
    }

    private static byte[] readAll(File file) throws IOException {
        try (InputStream in = new FileInputStream(file)) {
            ByteArrayOutputStream out = new ByteArrayOutputStream((int) file.length());
            byte[] chunk = new byte[64 * 1024];
            int n;
            while ((n = in.read(chunk)) > 0) {
                out.write(chunk, 0, n);
            }
            return out.toByteArray();
        }
    }
}