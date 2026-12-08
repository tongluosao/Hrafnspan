package com.hrafnspan.mobile

import java.util.Locale

/** 录制时长文案：「含声音」不能由界面自己猜——会话线程可能因内存上限停掉音频，也可能对端根本没开声音，原生层从 recordState 的 audio_packets 判断后传进来，这里只负责排版；纯函数才能用 JVM 单测锁住（Compose 浮层跑不了单测）。 */
object RecordStatus {
    /** 例：12 -> "00:12"；3661 -> "1:01:01"；[withSound] 为真时追加「（含声音）」。 */
    @JvmStatic
    fun caption(elapsedSeconds: Long, withSound: Boolean): String {
        val sec = elapsedSeconds.coerceAtLeast(0)
        val h = sec / 3600
        val m = (sec % 3600) / 60
        val s = sec % 60
        val text = if (h > 0) {
            String.format(Locale.US, "%d:%02d:%02d", h, m, s)
        } else {
            String.format(Locale.US, "%02d:%02d", m, s)
        }
        return if (withSound) "$text（含声音）" else text
    }
}
