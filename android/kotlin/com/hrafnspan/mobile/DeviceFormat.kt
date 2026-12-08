package com.hrafnspan.mobile

import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/** 入口页要显示的文本与地址校验：与 UI 框架无关（Miuix / Material 都一样），且都能在纯 JVM 上测——时间文案与地址校验错了，界面看起来能用但体验是坏的。 */
object DeviceFormat {

    private const val MINUTE = 60_000L
    private const val HOUR = 60 * MINUTE
    private const val DAY = 24 * HOUR

    /** 「最近连接」文案：从未连过 → 从未连接；一分钟内 → 刚刚；一小时内 → N 分钟前；一天内 → N 小时前；七天内 → N 天前；更早 → 具体日期（跨天看日期比看天数有用）。 */
    fun formatLastConnected(lastConnectedAt: Long, now: Long = System.currentTimeMillis()): String {
        if (lastConnectedAt <= 0L) return "从未连接"
        val delta = now - lastConnectedAt
        if (delta < 0L) return "刚刚"
        return when {
            delta < MINUTE -> "刚刚"
            delta < HOUR -> (delta / MINUTE).toString() + " 分钟前"
            delta < DAY -> (delta / HOUR).toString() + " 小时前"
            delta < 7 * DAY -> (delta / DAY).toString() + " 天前"
            else -> SimpleDateFormat("yyyy-MM-dd HH:mm", Locale.CHINA).format(Date(lastConnectedAt))
        }
    }

    /** 列表标题：人给的实名 > 被控端自报的设备名 > 地址。[Device.name] 只有在「不等于地址」时才算实名——添加表单留空时存进去的就是地址，所以改过名之后对端自报的名字不会再把标题盖回去。 */
    fun title(device: Device): String {
        if (device.name.isNotBlank() && device.name != device.addr && normalizeAddress(device.name) == null) return device.name
        if (device.peerName.isNotBlank()) return device.peerName
        return deviceHost(device).ifBlank { "远程设备" }
    }

    /** 卡片副标题：地址 + 最近连接时间，一处拼好省得每个 Composable 各写一遍。 */
    fun subtitle(device: Device, now: Long = System.currentTimeMillis()): String =
        listOf(deviceHost(device), formatLastConnected(device.lastConnectedAt, now))
            .filter(String::isNotBlank).joinToString(" · ")

    fun deviceHost(device: Device): String = device.peerHost.ifBlank {
        displayHost(device.addr).takeUnless(::isTunnelHost).orEmpty()
    }

    internal fun isTunnelHost(host: String): Boolean {
        val clean = host.removePrefix("::ffff:")
        val parts = clean.split('.')
        return parts.size == 4 && parts[0] == "198" && parts[1] in listOf("18", "19")
    }

    /** Keep the dialable endpoint in storage; cards show only its host. */
    fun displayHost(endpoint: String): String {
        val text = endpoint.trim().substringAfter("://", endpoint.trim())
        if (text.startsWith("[")) return text.substringAfter('[').substringBefore(']')
        return if (text.count { it == ':' } == 1 && text.substringAfterLast(':').toIntOrNull() in 1..65535)
            text.substringBeforeLast(':') else text
    }

    /** 地址规范化：去掉首尾空白，要求 host:port 形式、端口 1..65535。[defaultPort] 有效（1..65535）时给只填了 host 的输入补上这个端口——用户在设置页填了默认端口就意味着「用它」；默认值 0 表示必须显式写端口。 */
    fun normalizeAddress(raw: String, defaultPort: Int = 0): String? {
        val text = raw.trim()
        if (text.isEmpty()) return null
        for (scheme in listOf("quic://", "udp://", "tcp://", "tls://", "session://")) {
            if (text.startsWith(scheme, ignoreCase = true)) {
                val address = normalizeAddress(text.substring(scheme.length), defaultPort) ?: return null
                if (address.contains("://")) return null
                return scheme + address
            }
        }
        if (text.indexOf(':') < 0 && defaultPort in 1..65535) {
            return normalizeAddress(text + ":" + defaultPort)
        }
        val colon = text.lastIndexOf(':')
        if (colon <= 0 || colon == text.length - 1) return null
        val host = text.substring(0, colon).trim().trim('[', ']')
        val port = text.substring(colon + 1).trim().toIntOrNull() ?: return null
        if (host.isEmpty() || host.any { it.isWhitespace() }) return null
        if (port !in 1..65535) return null
        // 端口写回数字本身：用户填 09700 也能存成 9700。
        return (if (host.contains(':')) "[$host]" else host) + ":" + port
    }

    /** UDP reachability cannot be inferred from an unrelated TCP port probe. */
    fun tcpProbeTarget(endpoint: String): Pair<String, Int>? {
        val normalized = normalizeAddress(endpoint) ?: return null
        val scheme = normalized.substringBefore("://", "tcp")
        if (scheme == "quic" || scheme == "udp") return null
        val address = normalized.substringAfter("://", normalized)
        return address.substringBeforeLast(':').trim('[', ']') to address.substringAfterLast(':').toInt()
    }

    /** 校验失败时的中文提示；通过返回 null。有默认端口时提示里带上它，用户才知道补的是什么。 */
    fun addressError(raw: String, defaultPort: Int = 0): String? {
        val text = raw.trim()
        if (text.isEmpty()) return "地址不能为空"
        if (normalizeAddress(text, defaultPort) == null) {
            return if (defaultPort in 1..65535) {
                "地址要写成 host:port（只填 IP 时用默认端口 " + defaultPort + "）"
            } else {
                "地址要写成 host:port，例如 192.168.1.10:9700"
            }
        }
        return null
    }
}
