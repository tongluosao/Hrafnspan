// Hrafnspan 安卓控制端 —— 麦克风上行（手机 → 被控端）：只做采集与格式适配，PCM 交给 Rust 侧的 libopus 编码并随会话发出；不在 Java 里编码——编码器要按 20 ms 一块喂，再开一层线程池只会多两次内存拷贝。
package com.hrafnspan.mobile;

import android.media.AudioFormat;
import android.media.AudioRecord;
import android.media.MediaRecorder;
import android.util.Log;

import java.nio.ByteBuffer;
import java.nio.ByteOrder;

public final class AudioCapture {
    private static final String TAG = "Hrafnspan";

    /** 采样率固定 48 kHz：Opus 原生支持，手机麦克风也天然是这个档位，不做重采样。 */
    public static final int SAMPLE_RATE = 48000;
    /** 一包 20 ms：Opus 的标准帧长，丢一包只影响 20 ms，语音几乎听不出来。 */
    private static final int SAMPLES_PER_BLOCK = SAMPLE_RATE / 50;

    private final long handle;
    private AudioRecord record;
    private Thread thread;
    private volatile boolean running;

    private final ByteBuffer pcm =
            ByteBuffer.allocateDirect(SAMPLES_PER_BLOCK * 2).order(ByteOrder.nativeOrder());

    private volatile long blocks;
    private volatile long dropped;

    public AudioCapture(long handle) {
        this.handle = handle;
    }

    public boolean start() {
        if (running) {
            return true;
        }
        int minBuf = AudioRecord.getMinBufferSize(
                SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO, AudioFormat.ENCODING_PCM_16BIT);
        if (minBuf <= 0) {
            Log.w(TAG, "麦克风不支持 48 kHz 单声道");
            return false;
        }
        try {
            record = new AudioRecord(MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                    SAMPLE_RATE, AudioFormat.CHANNEL_IN_MONO,
                    AudioFormat.ENCODING_PCM_16BIT, Math.max(minBuf * 2, SAMPLES_PER_BLOCK * 8));
        } catch (RuntimeException e) {
            Log.w(TAG, "创建 AudioRecord 失败：" + e);
            return false;
        }
        if (record.getState() != AudioRecord.STATE_INITIALIZED) {
            Log.w(TAG, "AudioRecord 未初始化（可能没有录音权限）");
            record.release();
            record = null;
            return false;
        }
        running = true;
        record.startRecording();
        Thread t = new Thread(new Runnable() {
            @Override
            public void run() {
                loop();
            }
        }, "hrafnspan-mic");
        t.setDaemon(true);
        thread = t;
        t.start();
        Log.i(TAG, "麦克风 -> 开（" + SAMPLE_RATE + " Hz 单声道，每块 " + SAMPLES_PER_BLOCK + " 采样）");
        return true;
    }

    private void loop() {
        short[] buf = new short[SAMPLES_PER_BLOCK];
        while (running) {
            int n;
            try {
                n = record.read(buf, 0, SAMPLES_PER_BLOCK);
            } catch (RuntimeException e) {
                Log.w(TAG, "读麦克风失败：" + e);
                break;
            }
            if (n <= 0) {
                if (n < 0) {
                    Log.w(TAG, "读麦克风返回 " + n);
                    break;
                }
                continue;
            }
            pcm.clear();
            pcm.asShortBuffer().put(buf, 0, n);
            int rc = Native.micWrite(handle, pcm, n);
            if (rc == 0) {
                blocks++;
            } else if (rc == -3) {
                // 会话关了：不用报错，停就行（重连后 UI 会重新拉起）。
                break;
            } else {
                dropped++;
            }
        }
        Log.i(TAG, "麦克风 -> 停（共 " + blocks + " 块，丢 " + dropped + "）");
    }

    /** 一行统计，信息面板用。 */
    public String stats() {
        int[] out = new int[2];
        int rc = Native.micStats(handle, out);
        if (rc != 1) {
            return "上行 " + blocks + " 块";
        }
        return "上行 " + out[0] + " 块（丢 " + out[1] + "）";
    }

    public void stop() {
        running = false;
        AudioRecord r = record;
        record = null;
        if (r != null) {
            try {
                r.stop();
            } catch (RuntimeException e) {
                Log.w(TAG, "停止录音失败：" + e);
            }
            r.release();
        }
        Thread t = thread;
        thread = null;
        if (t != null && t != Thread.currentThread()) {
            try {
                t.join(300);
            } catch (InterruptedException e) {
                Thread.currentThread().interrupt();
            }
        }
    }
}
