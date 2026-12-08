package com.hrafnspan.mobile

import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.view.Surface
import java.io.BufferedOutputStream
import java.io.File
import java.io.FileOutputStream

/** MediaCodec H.264 编码器（surface 输入）：屏幕画面直接进编码器，不经过 Bitmap/ImageReader。输出是 AVCC 分片，逐帧转成 Annex-B 写入 .h264；停止用「置 running=false + join」而不是 EOS——只要文件里已有完整的 SPS/PPS/IDR 就能回放与解析。 */
class ScreenEncoder(
    private val spec: ScreenCaptureConfig.Spec,
    private val outputFile: File? = null,
    private val onProgress: (frames: Long, bytes: Long, elapsedMs: Long, firstFrameMs: Long, keyFrames: Int) -> Unit,
    private val onError: (String) -> Unit,
    /** 逐帧出口：非空时每帧（Annex-B，已带 SPS/PPS）回调一次供被控端推流；落盘与推流共用同一条编码链路，区别只在这里要不要把字节交出去。 */
    private val onFrame: ((annexB: ByteArray, keyframe: Boolean, ptsUs: Long) -> Unit)? = null,
) {

    private var codec: MediaCodec? = null
    private var writer: BufferedOutputStream? = null
    private var drainThread: Thread? = null
    private var surface: Surface? = null

    @Volatile
    private var running = false
    private var startedNs = 0L
    private var frames = 0L
    private var encodedBytes = 0L
    private var keyFrames = 0
    private var firstFrameMs = -1L
    private var lastFlushMs = 0L
    private var lastPtsUs = 0L
    private var wroteCsd = false

    /** 推流模式下把 SPS/PPS 攒下来，拼到下一帧前面（控制端的解码器不认「单独一包配置」）。 */
    private val pendingCsd = java.io.ByteArrayOutputStream()

    /** 枚举系统里的 H.264 编码器，优先选「支持 surface 输入 + CBR」的那个：OMX.qcom.video.encoder.avc 不支持 CBR，直接 createEncoderByType 会落到 VBR，c2.qti.avc.encoder 才带 CBR。 */
    private fun pickEncoder(): MediaCodec {
        var fallback: String? = null
        try {
            val list = MediaCodecList(MediaCodecList.REGULAR_CODECS)
            for (info in list.codecInfos) {
                if (!info.isEncoder) continue
                if (info.supportedTypes.none { it.equals(MIME, true) }) continue
                val caps = try {
                    info.getCapabilitiesForType(MIME)
                } catch (_: Exception) {
                    continue
                }
                val surfaceOk = caps.colorFormats?.contains(
                    MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface,
                ) == true
                val cbr = caps.encoderCapabilities?.isBitrateModeSupported(
                    MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
                ) ?: false
                android.util.Log.i(
                    "HrafnspanScreen",
                    "候选编码器 " + info.name + " surface=" + surfaceOk + " cbr=" + cbr,
                )
                if (surfaceOk && info.name.startsWith("OMX.qcom")) {
                    return MediaCodec.createByCodecName(info.name)
                }
                if (surfaceOk && cbr && fallback == null) fallback = info.name
                if (surfaceOk && fallback == null) fallback = info.name
            }
        } catch (e: Exception) {
            android.util.Log.w("HrafnspanScreen", "枚举编码器失败 " + e.message)
        }
        return if (fallback != null) {
            MediaCodec.createByCodecName(fallback)
        } else {
            MediaCodec.createEncoderByType(MIME)
        }
    }

    private fun supportsCbr(c: MediaCodec): Boolean {
        return try {
            val caps = c.codecInfo.getCapabilitiesForType(MIME)
            caps.encoderCapabilities?.isBitrateModeSupported(
                MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR,
            ) ?: false
        } catch (_: Exception) {
            false
        }
    }

    /** VirtualDisplay 的输出来源；[start] 之后才可用。 */
    val inputSurface: Surface get() = surface!!

    fun start() {
        try {
            val format = MediaFormat.createVideoFormat(MIME, spec.width, spec.height)
            format.setInteger(MediaFormat.KEY_COLOR_FORMAT, MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface)
            format.setInteger(MediaFormat.KEY_BIT_RATE, spec.bitrate)
            format.setInteger(MediaFormat.KEY_FRAME_RATE, spec.fps)
            format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, spec.keyframeSeconds)
            // 静态画面下 VBR 会掉到几十 kbps，验证「8 Mbps 目标」没有意义；所以优先挑支持 CBR 的编码器（同一台机器上 OMX 与 c2 能力不同）。
            val c = pickEncoder()
            val cbr = supportsCbr(c)
            format.setInteger(
                MediaFormat.KEY_BITRATE_MODE,
                if (cbr) {
                    MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_CBR
                } else {
                    MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR
                },
            )
            // 不设重复帧：重复帧会占掉码率预算，噪声测试里反而把真实帧挤小。
            android.util.Log.i("HrafnspanScreen", "编码器 codec=" + c.name + " cbr=" + cbr)
            c.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
            surface = c.createInputSurface()
            c.start()
            codec = c

            // 推流模式没有输出文件：writer 为 null，帧只走 onFrame。
            outputFile?.let { file ->
                file.parentFile?.mkdirs()
                if (file.exists() && !file.delete()) {
                    throw IllegalStateException("旧文件删不掉：" + file.absolutePath)
                }
                writer = BufferedOutputStream(FileOutputStream(file), 1 shl 20)
            }
            startedNs = System.nanoTime()
            running = true
            drainThread = Thread { drainLoop() }.also {
                it.name = "screen-h264-drain"
                it.start()
            }
        } catch (e: Exception) {
            running = false
            onError("编码器启动失败：" + (e.message ?: e.javaClass.simpleName))
            releaseQuietly()
        }
    }

    private fun drainLoop() {
        val c = codec ?: return
        val info = MediaCodec.BufferInfo()
        try {
            while (running) {
                val index = c.dequeueOutputBuffer(info, 10_000)
                when {
                    index == MediaCodec.INFO_OUTPUT_FORMAT_CHANGED -> writeCodecConfig(c)
                    index >= 0 -> {
                        val buffer = c.getOutputBuffer(index)
                        if (buffer != null && info.size > 0) {
                            buffer.position(info.offset)
                            buffer.limit(info.offset + info.size)
                            val data = ByteArray(info.size)
                            buffer.get(data)
                            handleOutput(data, info.flags, info.presentationTimeUs)
                        }
                        c.releaseOutputBuffer(index, false)
                        if (info.flags and MediaCodec.BUFFER_FLAG_END_OF_STREAM != 0) break
                    }
                    else -> Unit
                }
            }
        } catch (e: Exception) {
            if (running) {
                running = false
                onError("编码中断：" + (e.message ?: e.javaClass.simpleName))
            }
        }
    }

    private fun writeCodecConfig(c: MediaCodec) {
        if (wroteCsd) return
        // csd-0 通常只有 SPS，PPS 在 csd-1：两个都写，否则解不出来。
        val format = c.outputFormat
        var wrote = false
        for (i in 0..3) {
            val csd = format.getByteBuffer("csd-" + i) ?: break
            val data = ByteArray(csd.remaining())
            csd.get(data)
            val annexB = H264Nal.normalizeToAnnexB(data)
            if (annexB.isNotEmpty()) {
                try {
                    writer?.write(annexB)
                } catch (_: Exception) {
                }
                // 推流：配置包先攒着，拼进下一帧，控制端一次就能拿到完整解码参数。
                if (onFrame != null) pendingCsd.write(annexB)
                wrote = true
            }
        }
        wroteCsd = wrote
    }

    /** 请求编码器立刻产出一个 IDR：旋转重建、控制端点「刷新画面」、丢帧后都要用——不主动要就得等 I 帧间隔（默认 2 秒），控制端会一直花屏。 */
    fun requestKeyframe() {
        val c = codec ?: return
        try {
            val params = android.os.Bundle()
            params.putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            c.setParameters(params)
        } catch (e: Exception) {
            android.util.Log.w("HrafnspanScreen", "请求关键帧失败 " + e.message)
        }
    }

    private fun handleOutput(data: ByteArray, flags: Int, presentationTimeUs: Long) {
        // 固定 30fps：surface 输入会按屏幕刷新（60Hz）送帧，这里按 PTS 节流，保证输出约 30 帧/秒，统计口径与「固定 30 fps」一致。
        if (frames > 0 && presentationTimeUs - lastPtsUs < 33_000L) return
        lastPtsUs = presentationTimeUs
        if (flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG != 0) {
            // 少数机型把 SPS/PPS 当普通输出帧给一次；同样按 Annex-B 归一化。
            if (!wroteCsd) {
                val annexB = H264Nal.normalizeToAnnexB(data)
                if (annexB.isNotEmpty()) {
                    try {
                        writer?.write(annexB)
                    } catch (_: Exception) {
                    }
                    if (onFrame != null) pendingCsd.write(annexB)
                    wroteCsd = true
                }
            }
            return
        }
        var annexB = H264Nal.normalizeToAnnexB(data)
        if (annexB.isEmpty()) return
        // 推流模式：把攒着的 SPS/PPS 拼到这一帧前面（通常是 IDR）。
        if (onFrame != null && pendingCsd.size() > 0) {
            val merged = java.io.ByteArrayOutputStream(pendingCsd.size() + annexB.size)
            merged.write(pendingCsd.toByteArray())
            merged.write(annexB)
            pendingCsd.reset()
            annexB = merged.toByteArray()
        }
        try {
            writer?.write(annexB)
        } catch (_: Exception) {
        }
        if (frames < 3) {
            android.util.Log.i("HrafnspanScreen", "首帧输出 avcc=" + data.size + " annexB=" + annexB.size + " flags=" + flags)
        }
        // 文件长度是页面/验证脚本的直观指标：缓冲超过 1 MB 才落盘会长时间显示 0 B。
        val nowMs = (System.nanoTime() - startedNs) / 1_000_000
        if (nowMs - lastFlushMs >= 2000) {
            lastFlushMs = nowMs
            try {
                writer?.flush()
            } catch (_: Exception) {
            }
        }
        val keyframe = flags and MediaCodec.BUFFER_FLAG_KEY_FRAME != 0
        frames++
        encodedBytes += annexB.size
        if (keyframe) keyFrames++
        val elapsed = (System.nanoTime() - startedNs) / 1_000_000
        if (firstFrameMs < 0) firstFrameMs = elapsed
        // 推流出口放在统计之后、进度之前：帧已经归一到 Annex-B 且带上了 SPS/PPS。
        try {
            onFrame?.invoke(annexB, keyframe, presentationTimeUs)
        } catch (e: Exception) {
            android.util.Log.w("HrafnspanScreen", "推流回调异常 " + e.message)
        }
        onProgress(frames, encodedBytes, elapsed, firstFrameMs, keyFrames)
    }

    /** 幂等停止：先停循环再收编码器，避免 stop 与 dequeue 并发。 */
    fun stop() {
        running = false
        try {
            writer?.flush()
        } catch (_: Exception) {
        }
        drainThread?.let {
            try {
                it.join(1200)
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
            }
        }
        drainThread = null
        releaseQuietly()
    }

    private fun releaseQuietly() {
        try {
            codec?.stop()
        } catch (_: Exception) {
        }
        try {
            codec?.release()
        } catch (_: Exception) {
        }
        codec = null
        try {
            writer?.close()
        } catch (_: Exception) {
        }
        writer = null
        try {
            surface?.release()
        } catch (_: Exception) {
        }
        surface = null
    }

    companion object {
        const val MIME = MediaFormat.MIMETYPE_VIDEO_AVC
    }
}
