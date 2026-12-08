package com.hrafnspan.mobile;

import android.media.AudioAttributes;
import android.media.AudioFormat;
import android.media.AudioTrack;
import android.util.Log;

/** 被控端声音的播放端：Opus 在 Rust 里就用 libopus 解成了 PCM，这里只把 PCM 灌进 AudioTrack，不做任何解码。
 *  不走 MediaCodec：Android 的 c2.android.opus.decoder 要求 csd-0 里带完整的 OpusHead（含本流真实的 pre-skip），而协议只传采样率/声道——补一个合成 OpusHead 后不再抛异常，但解码器始终吐不出 PCM（0 KiB）；在 Rust 里解没有这条隐藏契约，还能在桌面单测。 */
final class AudioPlayer {
    private static final String TAG = "Hrafnspan";
    /** 一次最多取 4096 个采样：20 ms 立体声是 1920 个，留一倍余量。 */
    private static final int MAX_SAMPLES = 4096;
    /** 空闲时的轮询间隔：Opus 一包 20 ms，8 ms 足够吸抖动又不空转。 */
    private static final long IDLE_SLEEP_MS = 8;

    private final long handle;
    private final int sampleRate;
    private final int channels;
    /** 直接缓冲区：原生侧直接写 i16，不必再经过 Java 数组拷贝。 */
    private final java.nio.ByteBuffer pcm =
            java.nio.ByteBuffer.allocateDirect(MAX_SAMPLES * 2).order(java.nio.ByteOrder.nativeOrder());

    private AudioTrack track;
    private Thread thread;
    private volatile boolean running;

    private long chunks;
    private long samples;

    AudioPlayer(long handle, int sampleRate, int channels) {
        this.handle = handle;
        this.sampleRate = sampleRate > 0 ? sampleRate : 48000;
        this.channels = channels > 0 ? channels : 2;
    }

    /** 起线程并建 AudioTrack。失败返回 false（调用方据此把「声音」标记成不可用）。 */
    boolean start() {
        if (running) {
            return true;
        }
        try {
            int channelMask = channels == 1
                    ? AudioFormat.CHANNEL_OUT_MONO
                    : AudioFormat.CHANNEL_OUT_STEREO;
            int minBuf = AudioTrack.getMinBufferSize(sampleRate, channelMask,
                    AudioFormat.ENCODING_PCM_16BIT);
            if (minBuf <= 0) {
                Log.w(TAG, "AudioTrack 不接受 " + sampleRate + " Hz " + channels + " 声道");
                return false;
            }
            // 4 倍最小缓冲：太小会频繁欠载（听见咔哒），太大声音会滞后。
            int bufBytes = Math.max(minBuf * 4, sampleRate / 50 * channels * 2 * 4);
            track = new AudioTrack.Builder()
                    .setAudioAttributes(new AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_MEDIA)
                            .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                            .build())
                    .setAudioFormat(new AudioFormat.Builder()
                            .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                            .setSampleRate(sampleRate)
                            .setChannelMask(channelMask)
                            .build())
                    .setBufferSizeInBytes(bufBytes)
                    .setTransferMode(AudioTrack.MODE_STREAM)
                    .build();
            track.play();
        } catch (Exception e) {
            Log.w(TAG, "音频初始化失败：" + e);
            release();
            return false;
        }
        running = true;
        thread = new Thread(new Runnable() {
            @Override
            public void run() {
                pump();
            }
        }, "audio-play");
        thread.start();
        Log.i(TAG, "声音已开启 " + sampleRate + " Hz " + channels + " 声道");
        return true;
    }

    void stop() {
        running = false;
        Thread t = thread;
        thread = null;
        if (t != null) {
            try {
                t.join(500);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
        release();
    }

    private void release() {
        if (track != null) {
            try {
                track.pause();
                track.flush();
                track.release();
            } catch (Exception ignored) {
            }
            track = null;
        }
    }

    private void pump() {
        while (running) {
            int n = Native.audioPoll(handle, pcm, MAX_SAMPLES);
            if (n < 0) {
                // -1 会话没了：不再空转，等 stop()。-2 缓冲区不匹配（不该发生），跳过。
                if (n == -1) {
                    try {
                        Thread.sleep(100);
                    } catch (InterruptedException e) {
                        Thread.currentThread().interrupt();
                        return;
                    }
                }
                continue;
            }
            if (n == 0) {
                try {
                    Thread.sleep(IDLE_SLEEP_MS);
                } catch (InterruptedException e) {
                    Thread.currentThread().interrupt();
                    return;
                }
                continue;
            }
            AudioTrack t = track;
            if (t == null) {
                return;
            }
            try {
                // write(ByteBuffer, sizeInBytes)：缓冲区满时会阻塞，正好当节拍器。
                pcm.position(0);
                pcm.limit(n * 2);
                int wrote = t.write(pcm, n * 2, AudioTrack.WRITE_BLOCKING);
                if (wrote > 0) {
                    samples += wrote / 2;
                    chunks++;
                }
            } catch (Exception e) {
                Log.w(TAG, "PCM 写入失败：" + e);
                running = false;
                return;
            }
        }
    }

    /** 供状态行/日志看的统计。 */
    String stats() {
        String base = chunks + " 块 " + (samples * 2 / 1024) + " KiB";
        int[] st = new int[3];
        if (Native.audioStats(handle, st) == 1) {
            return base + "（队列 " + st[0] + " 丢 " + st[1] + " 补 " + st[2] + "）";
        }
        return base;
    }
}
