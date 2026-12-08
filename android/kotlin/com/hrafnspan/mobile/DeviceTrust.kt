package com.hrafnspan.mobile

/** 首次连接（TOFU）时该怎么处理对端指纹：只做判定，不碰 UI 也不碰网络——会话页拿到 Rust 报上来的指纹后调 [DeviceTrust.decide]，再决定放行、弹确认框还是断开。 */
enum class TrustDecision {
    /** 已信任且指纹一致：可以静默连接。 */
    TRUSTED,

    /** 本地没有记录（新设备，或旧数据里根本没有指纹）：必须让用户确认一次。 */
    FIRST_USE,

    /** 本地有记录但对不上：可能是中间人，也可能是被控端重装/换了 identity。 */
    CHANGED,

    /** 压根没拿到对端指纹：不猜，直接断开。 */
    UNVERIFIABLE,
}

/** 确认框要显示的内容；[expected] 为空表示首次连接。 */
data class TrustPrompt(
    val name: String,
    val addr: String,
    val expected: String,
    val actual: String,
) {
    /** true = 指纹变化（红色警告）；false = 首次连接。 */
    val changed: Boolean get() = DeviceTrust.normalize(expected).isNotEmpty()

    val title: String get() = if (changed) "指纹变化" else "首次连接确认"

    val shortExpected: String get() = DeviceTrust.shortHex(expected)

    val shortActual: String get() = DeviceTrust.shortHex(actual)

    val mismatch: String get() = DeviceTrust.mismatchText(expected, actual)
}

object DeviceTrust {
    /** 指纹十六进制长度：SHA-256 前 8 字节。 */
    const val HEX_LEN = 16

    /** 归一到 16 位小写十六进制（接受大小写、冒号/横线/空格分隔）；不是 8 字节就返回空串——宁可按「没有指纹」处理，也不拿截断的值去比对。 */
    fun normalize(raw: String?): String {
        if (raw.isNullOrBlank()) return ""
        val hex = buildString {
            for (c in raw) {
                when (c) {
                    ':', '-', ' ', '\t', '\n', '\r' -> {}
                    else -> append(c)
                }
            }
        }.lowercase()
        if (hex.length != HEX_LEN) return ""
        return if (hex.all { it in '0'..'9' || it in 'a'..'f' }) hex else ""
    }

    /** 短格式：前 8 位按 2 个一组，`82:9c:8b:e8`。拿不到合法指纹时返回空串。 */
    // 注意：函数名不能叫 short（Kotlin 关键字）。
    fun shortHex(raw: String?): String {
        val hex = normalize(raw)
        if (hex.isEmpty()) return ""
        return hex.substring(0, 8).chunked(2).joinToString(":")
    }

    /** 判定；[stored] 是本地已信任的指纹，[actual] 是本次握手拿到的对端指纹。 */
    fun decide(stored: String?, actual: String?): TrustDecision {
        val a = normalize(actual)
        if (a.isEmpty()) return TrustDecision.UNVERIFIABLE
        val s = normalize(stored)
        if (s.isEmpty()) return TrustDecision.FIRST_USE
        return if (s == a) TrustDecision.TRUSTED else TrustDecision.CHANGED
    }

    /** 只有「已信任且一致」才允许不弹框直接连。 */
    fun canConnectSilently(stored: String?, actual: String?): Boolean =
        decide(stored, actual) == TrustDecision.TRUSTED

    /** 失败/警告文案：带上期望与实际，别只说「连接失败」。 */
    fun mismatchText(expected: String?, actual: String?): String {
        val e = shortHex(expected).ifBlank { "（未知）" }
        val a = shortHex(actual).ifBlank { "（未知）" }
        return "指纹不一致：期望 $e，实际 $a"
    }
}
