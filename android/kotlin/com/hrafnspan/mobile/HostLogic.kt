package com.hrafnspan.mobile

/** 被控端里不依赖 Android API 的纯逻辑：坐标换算、点击判定、端口解析、阶段映射。抽出来才能在 JVM 单测里直接跑——HostService 是 Service 起不来，而坐标换算错了在真机上只表现为「点不准」，很难靠肉眼定位。 */
object HostLogic {

    const val DEFAULT_PORT = 9710
    const val MIN_PORT = 1
    const val MAX_PORT = 65535

    /** 真实屏幕像素下的点击阈值：小于它算点按，否则算拖动。 */
    const val TAP_SLOP_PX = 18f
    /** 滚轮一格对应的滑动距离（真实屏幕像素）。 */
    const val SCROLL_PX = 90f

    /** 虚拟显示 → 真实屏幕的缩放比例；任一边非法（<=0，比如还没建虚拟显示）时该轴退回 1，宁可点偏也不要除零或放大。 */
    fun scale(virtualW: Int, virtualH: Int, screenW: Int, screenH: Int): FloatArray =
        floatArrayOf(
            if (virtualW > 0) screenW.toFloat() / virtualW else 1f,
            if (virtualH > 0) screenH.toFloat() / virtualH else 1f,
        )

    /** 按比例换算一个点并夹进屏幕：越界会让 dispatchGesture 直接抛异常。 */
    fun mapPoint(x: Int, y: Int, scale: FloatArray, screenW: Int, screenH: Int): IntArray {
        require(scale.size == 2) { "缩放比例必须是两个分量" }
        val maxX = (screenW - 1).coerceAtLeast(0)
        val maxY = (screenH - 1).coerceAtLeast(0)
        val px = (x * scale[0]).toInt().coerceIn(0, maxX)
        val py = (y * scale[1]).toInt().coerceIn(0, maxY)
        return intArrayOf(px, py)
    }

    /** 起点到终点（传换算后的坐标）是否小到算一次点击。 */
    fun isTap(x1: Float, y1: Float, x2: Float, y2: Float): Boolean {
        val dx = x2 - x1
        val dy = y2 - y1
        return dx * dx + dy * dy < TAP_SLOP_PX * TAP_SLOP_PX
    }

    /** 端口文本 → 端口号；空串、非数字、越界都返回 null。 */
    fun parsePort(text: String): Int? {
        if (text.isEmpty() || text.length > 5) return null
        if (!text.all { it in '0'..'9' }) return null
        val value = text.toIntOrNull() ?: return null
        return if (value in MIN_PORT..MAX_PORT) value else null
    }

    /** 输入框过滤：只留数字，最多 5 位。 */
    fun sanitizePortInput(text: String): String = text.filter { it in '0'..'9' }.take(5)

    /** 原生统计里的状态码 → 界面阶段；服务已经停了（running=false）时保留当前阶段，避免停止那一秒又跳回 LISTENING。 */
    fun phaseOf(rawState: Int, running: Boolean, current: HostPhase): HostPhase = when {
        !running -> current
        rawState == 3 -> HostPhase.ERROR
        rawState == 2 -> HostPhase.STREAMING
        else -> HostPhase.LISTENING
    }
}
