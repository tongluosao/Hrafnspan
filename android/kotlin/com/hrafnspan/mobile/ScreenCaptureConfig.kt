package com.hrafnspan.mobile

import java.util.Locale

/** 屏幕采集与编码的纯参数：分辨率、码率、帧率、关键帧间隔。抽出来是因为 MediaCodec 参数写死在服务里就只能靠真机反复试；16 的对齐来自 H.264 宏块的常见要求，宽高为偶数则是 4:2:0 色度的前提。 */
object ScreenCaptureConfig {

    /** 实验第一刀固定 30 fps。 */
    const val TARGET_FPS = 30

    /** 8 Mbps：平板 720p~800p 的清晰度与回环带宽的折中，真机实测落在 4–12 Mbps 都算正常。 */
    const val TARGET_BITRATE = 8_000_000

    /** 2 秒一个关键帧：直播/回放都能接受，文件也不会全是 IDR。 */
    const val KEYFRAME_SECONDS = 2

    /** 本地闭环最多录 30 秒，避免忘关把存储写满。 */
    const val MAX_SECONDS = 30

    /** H.264 宏块对齐。 */
    const val ALIGN = 16

    /** 长边上限：2K 平板按 1280 长边编码，码率与编码耗时都可控。 */
    const val MAX_LONG_EDGE = 1280

    data class Spec(
        val width: Int,
        val height: Int,
        val fps: Int = TARGET_FPS,
        val bitrate: Int = TARGET_BITRATE,
        val keyframeSeconds: Int = KEYFRAME_SECONDS,
    ) {
        fun summary(): String =
            "采集 " + width + "x" + height +
                " · 目标 " + fps + " fps · " + (bitrate / 1_000_000) + " Mbps" +
                " · 关键帧 " + keyframeSeconds + "s"
    }

    /** 向下对齐；至少保留一个对齐单位，避免超小窗口算出 0。 */
    fun alignDown(value: Int, align: Int = ALIGN): Int {
        if (value <= align) return align
        return (value / align) * align
    }

    /** 按屏幕真实像素选编码尺寸：长边缩到 [maxLongEdge] 以内、短边等比缩，再分别向下对齐到 16；返回的宽高方向跟屏幕一致（竖屏就宽 < 高），VirtualDisplay 的尺寸直接用它。 */
    fun choose(displayWidth: Int, displayHeight: Int, maxLongEdge: Int = MAX_LONG_EDGE): Spec {
        require(displayWidth > 0 && displayHeight > 0) { "屏幕尺寸必须为正" }
        val long = maxOf(displayWidth, displayHeight)
        val short = minOf(displayWidth, displayHeight)
        val scaledLong = minOf(long, maxLongEdge)
        val scaledShort = (short.toLong() * scaledLong / long).toInt()
        val encodedLong = alignDown(scaledLong)
        val encodedShort = alignDown(scaledShort)
        return if (displayWidth >= displayHeight) {
            Spec(encodedLong, encodedShort)
        } else {
            Spec(encodedShort, encodedLong)
        }
    }

    /** 页面上那一行：采集 WxH · 编码 N fps · X Mbps · 已写 Y MB。 */
    fun statsLine(width: Int, height: Int, fps: Double, mbps: Double, bytes: Long): String {
        return "采集 " + width + "x" + height +
            " · 编码 " + String.format(Locale.US, "%.1f", fps) + " fps" +
            " · " + String.format(Locale.US, "%.2f", mbps) + " Mbps" +
            " · 已写 " + megaBytes(bytes) + " MB"
    }

    /** 字节 → MB（保留一位小数，界面/日志共用）。 */
    fun megaBytes(bytes: Long): String = String.format(Locale.US, "%.1f", bytes / 1048576.0)
}
