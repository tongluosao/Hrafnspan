package com.hrafnspan.mobile

/** 二维码里那段文本的清洗与判定（纯 Kotlin，不碰 Android 与原生库）：摄像头/生成器会带来换行、全角空格、小写字母，而连接码正文对大小写、连字符、空白都不敏感，这里先收敛成规范形态（OR1- 开头、全大写、无空白）再交给 [LinkCodes.parse] 做 CRC / 过期 / 重放判定。
 *  刻意不做 CRC：校验只有 Rust 那一份实现，Android 侧重算会让两端口径漂移。 */
object QrPayload {

    /** 协议层的前缀（不含连字符）。对应 Rust 的 `LINK_CODE_PREFIX`。 */
    const val PREFIX = "OR1"

    /** 规范形态的前缀，用户能直接看到的那三个字符加连字符。 */
    const val PREFIX_TEXT = "OR1-"
    private const val PAIRED_PREFIX = "ORQR1:"

    class Connection(val linkCode: String, val pairCode: String? = null)

    /** 清洗：去掉所有空白与零宽字符并统一大写。空白含全角空格 U+3000 与制表/换行；不换行空格 U+00A0 在 Java 里 isWhitespace() 为 false，单独列出；零宽空格 U+200B / BOM U+FEFF 留着只会让前缀匹配失败。 */
    fun clean(raw: String): String {
        val out = StringBuilder(raw.length)
        for (ch in raw) {
            if (ch.isWhitespace()) continue
            if (ch == '\u00A0' || ch == '\u200B' || ch == '\uFEFF') continue
            out.append(ch)
        }
        return out.toString().uppercase()
    }

    /** 清洗后是连接码形态就返回规范文本（`OR1-…`），否则 null。只认 `OR1` 前缀：扫到网址、名片一律当「不是连接码」，不猜也不截取中间一段（猜错就是往陌生地址拨号）；缺连字符的 `OR1XXXX` 补成 `OR1-XXXX`，Rust 侧本来就认。 */
    fun codeOrNull(raw: String): String? {
        val text = clean(raw)
        val prefix = when {
            text.startsWith("ORP1") -> "ORP1"
            text.startsWith("OR3") -> "OR3"
            text.startsWith("OR2") -> "OR2"
            text.startsWith(PREFIX) -> PREFIX
            else -> return null
        }
        val body = text.substring(prefix.length).trimStart('-')
        if (body.isEmpty()) return null
        return "$prefix-$body"
    }

    /** 给 UI/日志用的一句话结论，不抛异常。 */
    fun isLinkCode(raw: String): Boolean = codeOrNull(raw) != null

    /** 配对二维码的两个字段分别交给会话，只有 OR1 部分进入连接码解析与重放缓存。 */
    fun connectionOrNull(raw: String): Connection? {
        val text = raw.trim()
        if (!text.startsWith(PAIRED_PREFIX, ignoreCase = true)) {
            return codeOrNull(text)?.let { Connection(it) }
        }
        val separator = text.indexOf(':', PAIRED_PREFIX.length)
        if (separator < 0) return null
        val pairCode = text.substring(separator + 1)
        if (!isPairCode(pairCode)) return null
        val linkCode = codeOrNull(text.substring(PAIRED_PREFIX.length, separator)) ?: return null
        return Connection(linkCode, pairCode)
    }

    fun isPairCode(code: String): Boolean =
        code.length == 8 && code.all { it in '0'..'9' }
}
