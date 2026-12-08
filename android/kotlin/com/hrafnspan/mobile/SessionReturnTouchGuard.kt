package com.hrafnspan.mobile

/** 拦住会话退场时又落下的手指，按手势起点判断，直到这次手势结束。 */
internal object SessionReturnTouchGuard {
    private const val TRANSITION_MS = 500L
    private var startedAt = -1L
    private var blockUntil = -1L

    @JvmStatic
    fun arm(start: Long, finish: Long) {
        startedAt = start
        blockUntil = finish + TRANSITION_MS
    }

    fun blocks(downTime: Long): Boolean =
        downTime >= startedAt && downTime < blockUntil
}
