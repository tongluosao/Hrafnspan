package com.hrafnspan.mobile

/** 极简 JSON 读写器：只服务 devices.v1 这一份自有数据，不追求通用性。不用 android 自带的 org.json——纯 JVM 单测里那个是空壳（一调用就 "not mocked"），设备列表的序列化就只能靠真机验证。 */
internal object MiniJson {

    /** 把字符串写成 JSON 字面量（含两侧引号）。 */
    fun quote(value: String): String {
        val sb = StringBuilder(value.length + 16)
        sb.append('"')
        for (c in value) {
            when {
                c == '"' -> sb.append("\\\"")
                c == '\\' -> sb.append("\\\\")
                c == '\n' -> sb.append("\\n")
                c == '\r' -> sb.append("\\r")
                c == '\t' -> sb.append("\\t")
                c < ' ' -> sb.append("\\u").append(c.code.toString(16).padStart(4, '0'))
                else -> sb.append(c)
            }
        }
        sb.append('"')
        return sb.toString()
    }

    /** 按插入顺序拼一个 JSON 对象。值只接受 String / Int / Long / Boolean / null。 */
    class Obj {
        private val body = StringBuilder()
        private var empty = true

        fun put(key: String, value: Any?): Obj {
            if (!empty) body.append(',')
            empty = false
            body.append(quote(key)).append(':')
            when (value) {
                null -> body.append("null")
                is String -> body.append(quote(value))
                is Boolean -> body.append(if (value) "true" else "false")
                is Int, is Long -> body.append(value.toString())
                else -> throw IllegalArgumentException("不支持的值类型：" + value::class.simpleName)
            }
            return this
        }

        fun build(): String = "{" + body + "}"
    }

    /** 拼一个 JSON 数组，元素只能是 [Obj]。 */
    class Arr {
        private val items = ArrayList<String>()

        fun add(obj: Obj): Arr {
            items += obj.build()
            return this
        }

        fun build(): String = items.joinToString(",", prefix = "[", postfix = "]")
    }

    /** 解析「对象数组」；格式不对就抛 [IllegalArgumentException]，调用方负责降级——这样「文件坏了」和「文件不存在」在数据层是两件可分辨的事。 */
    fun parseObjects(text: String): List<Map<String, Any?>> {
        val trimmed = text.trim()
        if (trimmed.isEmpty()) return emptyList()
        val root = Reader(trimmed).readWholeValue()
        val array = root as? List<*> ?: throw IllegalArgumentException("devices.v1 不是数组")
        val out = ArrayList<Map<String, Any?>>(array.size)
        for (item in array) {
            val map = item as? Map<*, *> ?: continue
            val row = LinkedHashMap<String, Any?>(map.size)
            for ((k, v) in map) if (k is String) row[k] = v
            out += row
        }
        return out
    }

    /** 解析单个 JSON 对象（连接码的解析结果就是一个小对象）。 */
    fun parseObject(text: String): Map<String, Any?> {
        val trimmed = text.trim()
        if (trimmed.isEmpty()) throw IllegalArgumentException("空 JSON")
        val root = Reader(trimmed).readWholeValue() as? Map<*, *>
            ?: throw IllegalArgumentException("不是对象")
        val row = LinkedHashMap<String, Any?>(root.size)
        for ((k, v) in root) if (k is String) row[k] = v
        return row
    }

    /** 解析「字符串数组」（punch.extra 就是这种形态）：结构严格、元素宽松——根必须是数组，元素不是字符串的直接跳过；格式不对抛 [IllegalArgumentException]，由 PunchAddrs.decode 降级。 */
    fun parseStringArray(text: String): List<String> {
        val trimmed = text.trim()
        if (trimmed.isEmpty()) return emptyList()
        val root = Reader(trimmed).readWholeValue()
        val array = root as? List<*> ?: throw IllegalArgumentException("不是字符串数组")
        return array.filterIsInstance<String>()
    }

    /** 取字符串数组；元素不是字符串就跳过（地址只会是字符串）。 */
    fun asStringList(row: Map<String, Any?>, key: String): List<String> {
        val raw = row[key] as? List<*> ?: return emptyList()
        return raw.filterIsInstance<String>().filter { it.isNotBlank() }
    }

    fun asString(row: Map<String, Any?>, key: String, def: String = ""): String =
        when (val v = row[key]) {
            is String -> v
            is Int, is Long, is Double -> v.toString()
            else -> def
        }

    fun asInt(row: Map<String, Any?>, key: String, def: Int): Int =
        when (val v = row[key]) {
            is Int -> v
            is Long -> v.toInt()
            is Double -> v.toInt()
            is String -> v.trim().toIntOrNull() ?: def
            else -> def
        }

    fun asLong(row: Map<String, Any?>, key: String, def: Long): Long =
        when (val v = row[key]) {
            is Int -> v.toLong()
            is Long -> v
            is Double -> v.toLong()
            is String -> v.trim().toLongOrNull() ?: def
            else -> def
        }

    fun asBool(row: Map<String, Any?>, key: String, def: Boolean): Boolean =
        when (val v = row[key]) {
            is Boolean -> v
            is String -> when (v.trim().lowercase()) {
                "true", "1", "yes" -> true
                "false", "0", "no" -> false
                else -> def
            }
            else -> def
        }

    /** 递归下降读一个完整值，并拒绝尾随垃圾（截断的文件应当被当成坏文件）。 */
    private class Reader(private val text: String) {
        private var pos = 0

        fun readWholeValue(): Any? {
            val value = readValue()
            skipWhitespace()
            if (pos != text.length) fail("值后面还有多余内容")
            return value
        }

        private fun fail(message: String): Nothing =
            throw IllegalArgumentException(message + "（位置 " + pos + "）")

        private fun skipWhitespace() {
            while (pos < text.length && text[pos].isWhitespace()) pos++
        }

        private fun expect(literal: String) {
            if (!text.startsWith(literal, pos)) fail("期望 " + literal)
            pos += literal.length
        }

        private fun readValue(): Any? {
            skipWhitespace()
            if (pos >= text.length) fail("数据提前结束")
            return when (val c = text[pos]) {
                '{' -> readObject()
                '[' -> readArray()
                '"' -> readString()
                't' -> { expect("true"); true }
                'f' -> { expect("false"); false }
                'n' -> { expect("null"); null }
                else -> if (c == '-' || c in '0'..'9') readNumber() else fail("意外的字符 '" + c + "'")
            }
        }

        private fun readObject(): Map<String, Any?> {
            val out = LinkedHashMap<String, Any?>()
            pos++ // '{'
            skipWhitespace()
            if (pos < text.length && text[pos] == '}') { pos++; return out }
            while (true) {
                skipWhitespace()
                if (pos >= text.length || text[pos] != '"') fail("对象的键必须是字符串")
                val key = readString()
                skipWhitespace()
                if (pos >= text.length || text[pos] != ':') fail("键后面缺冒号")
                pos++
                out[key] = readValue()
                skipWhitespace()
                if (pos >= text.length) fail("对象没有闭合")
                when (text[pos]) {
                    ',' -> pos++
                    '}' -> { pos++; return out }
                    else -> fail("对象成员之间缺逗号")
                }
            }
        }

        private fun readArray(): List<Any?> {
            val out = ArrayList<Any?>()
            pos++ // '['
            skipWhitespace()
            if (pos < text.length && text[pos] == ']') { pos++; return out }
            while (true) {
                out += readValue()
                skipWhitespace()
                if (pos >= text.length) fail("数组没有闭合")
                when (text[pos]) {
                    ',' -> pos++
                    ']' -> { pos++; return out }
                    else -> fail("数组元素之间缺逗号")
                }
            }
        }

        private fun readString(): String {
            val sb = StringBuilder()
            pos++ // 开引号
            while (true) {
                if (pos >= text.length) fail("字符串没有闭合")
                when (val c = text[pos++]) {
                    '"' -> return sb.toString()
                    '\\' -> {
                        if (pos >= text.length) fail("转义序列不完整")
                        when (val e = text[pos++]) {
                            '"' -> sb.append('"')
                            '\\' -> sb.append('\\')
                            '/' -> sb.append('/')
                            'b' -> sb.append('\b')
                            'f' -> sb.append('\u000C')
                            'n' -> sb.append('\n')
                            'r' -> sb.append('\r')
                            't' -> sb.append('\t')
                            'u' -> {
                                if (pos + 4 > text.length) fail("\\u 转义不完整")
                                val code = text.substring(pos, pos + 4).toIntOrNull(16) ?: fail("\\u 转义不是十六进制")
                                pos += 4
                                sb.append(code.toChar())
                            }
                            else -> fail("不认识的转义 '\\" + e + "'")
                        }
                    }
                    else -> sb.append(c)
                }
            }
        }

        private fun readNumber(): Any {
            val start = pos
            if (pos < text.length && text[pos] == '-') pos++
            while (pos < text.length && (text[pos].isDigit() || text[pos] in ".eE+-")) pos++
            val raw = text.substring(start, pos)
            return raw.toLongOrNull() ?: raw.toDoubleOrNull() ?: fail("数字格式不对：" + raw)
        }
    }
}
