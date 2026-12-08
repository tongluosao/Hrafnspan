package com.hrafnspan.mobile

/** 「额外出口 IP」的校验、归一化与持久化编码：只收 IP 不收端口（端口由 Rust 按本会话 STUN 同族映射补齐），拒绝域名。
 *  归一化让同一出口的不同写法不占名额；纯 Kotlin，UI / 读盘 / 单测三方共用同一套规则。 */
object PunchAddrs {

    /** 上限 6 条：自动候选已经占了 2 条（每个方向各一条），再多也排不进首批拨号。 */
    const val MAX_ENTRIES = 6

    /** 超出上限时的提示。UI 与单测共用同一句话，避免两处文案漂移。 */
    const val MAX_MESSAGE = "最多 6 条，自动候选已占 2 条"

    /** 带端口时的统一解释：用户按老习惯写 ip:port 时要明确说清端口不用填。 */
    const val PORT_UNNEEDED =
        "只填 IP，不要端口：端口由程序在连接时按 STUN 观测到的映射补齐"

    /** 每条额外出口前面的 NAT 类型：NAT4 端口随目的变化只能靠预测，PRESERVE 两种端口都试；[hint] 文案三端（Android / QML / Rust label）不许各自改写。 */
    enum class NatType(val wire: String, val label: String, val hint: String) {
        AUTO("auto", "自动", "同时按本地端口与观测端口试"),
        NAT1("nat1", "NAT1 全锥", "映射与目的无关"),
        NAT2("nat2", "NAT2 地址限制锥", "映射与目的无关"),
        NAT3("nat3", "NAT3 端口限制锥", "映射与目的无关"),
        NAT4("nat4", "NAT4 对称型", "端口随目的变，只公布预测端口"),
        PRESERVE("preserve", "端口保持", "公网端口等于本机端口（分流出口/静态映射）");

        companion object {
            fun of(raw: String?): NatType? {
                val key = raw?.trim()?.lowercase().orEmpty()
                if (key.isEmpty()) return AUTO
                entries.firstOrNull { it.wire == key }?.let { return it }
                // 契约里 Rust 侧也认 0..5 的数字写法，手改配置写 "ip#5" 一样能落到端口保持。
                return when (key) {
                    "0" -> AUTO
                    "1" -> NAT1
                    "2" -> NAT2
                    "3" -> NAT3
                    "4" -> NAT4
                    "5" -> PRESERVE
                    else -> null
                }
            }
        }
    }

    /** 校验结果：Ok 带归一化后的条目（`ip` 或 `ip#natN`）；Bad 带一句给用户看的原因。 */
    sealed class Check {
        data class Ok(val value: String) : Check()
        data class Bad(val message: String) : Check()
    }

    /** 校验一条手填 IP：认 "1.2.3.4"、裸 IPv6 与带方括号的 v6；带端口的写法一律拒绝并说明原因，不静默丢端口。 */
    fun check(raw: String?): Check = check(raw, null)

    /** 带显式 NAT 类型的校验：[nat] 优先于条目自带的 `#natN`；落盘与下发只认 `ip` / `ip#natN` 一种形态。 */
    fun check(raw: String?, nat: NatType?): Check {
        val text = raw?.trim().orEmpty()
        if (text.isEmpty()) return Check.Bad("填一个 IP，例如 203.0.113.7 或 2001:db8::1")
        val hash = text.indexOf('#')
        val ipPart: String
        var tag: NatType? = null
        if (hash >= 0) {
            ipPart = text.substring(0, hash).trim()
            val rawTag = text.substring(hash + 1).trim()
            tag = NatType.of(rawTag)
                ?: return Check.Bad("未知的 NAT 类型：$rawTag（可用 auto/nat1/nat2/nat3/nat4/preserve）")
        } else {
            ipPart = text
        }
        val ipCheck = checkIp(ipPart)
        if (ipCheck is Check.Bad) return ipCheck
        val ip = (ipCheck as Check.Ok).value
        return Check.Ok(encodeEntry(ip, nat ?: tag ?: NatType.AUTO))
    }

    /** 条目里的 IP 部分（丢掉 `#natN` 后缀），用于去重与界面展示。 */
    fun entryIp(entry: String?): String = entry?.substringBefore('#')?.trim().orEmpty()

    /** 条目里的 NAT 类型；没有后缀时是 AUTO。 */
    fun entryNat(entry: String?): NatType {
        val idx = entry?.indexOf('#') ?: -1
        if (idx < 0) return NatType.AUTO
        return NatType.of(entry!!.substring(idx + 1)) ?: NatType.AUTO
    }

    /** 落盘形态：auto 省略后缀，保持旧值干净。 */
    fun encodeEntry(ip: String, nat: NatType): String =
        if (nat == NatType.AUTO) ip else ip + "#" + nat.wire

    private fun checkIp(text: String): Check {

        // 方括号形态：允许 [v6]，但 [v6]:port 说明用户还在按老格式填。
        if (text.startsWith("[")) {
            val close = text.indexOf(']')
            if (close <= 1) return Check.Bad("方括号里要写 IPv6 地址，例如 [2001:db8::1]")
            val host = text.substring(1, close)
            val rest = text.substring(close + 1).trim()
            if (rest.isNotEmpty()) return Check.Bad(PORT_UNNEEDED)
            if (!isIpv6(host)) return Check.Bad("IPv6 地址格式不对：" + host)
            return Check.Ok(host.lowercase())
        }

        val colons = text.count { it == ':' }
        if (colons >= 2) {
            // 两个以上冒号且没有方括号：只能是裸 IPv6。IP 本身不含端口，不会歧义。
            if (!isIpv6(text)) return Check.Bad("IPv6 地址格式不对：" + text)
            return Check.Ok(text.lowercase())
        }
        if (colons == 1) {
            // 一个冒号：IPv4:端口（或写串了）。两种都只可能是在填端口。
            return Check.Bad(PORT_UNNEEDED)
        }
        if (text.any { it.isLetter() }) {
            return Check.Bad("只能填 IP，不能填域名：这里要的是本机出口的公网地址")
        }
        val octets = parseIpv4(text)
            ?: return Check.Bad("IPv4 要四段十进制，例如 203.0.113.7")
        return Check.Ok(octets.joinToString("."))
    }

    /** 收敛成可落盘/下发形态：逐条校验、去重、截到 [MAX_ENTRIES]；读盘也走这里，旧的带端口值被过滤而不是拿去拨号或崩界面。 */
    fun sanitize(values: List<String>?): List<String> {
        if (values.isNullOrEmpty()) return emptyList()
        val out = ArrayList<String>(minOf(values.size, MAX_ENTRIES))
        for (raw in values) {
            val value = (check(raw) as? Check.Ok)?.value ?: continue
            // 同一个 IP 只留一条：类型不同也不该占两个名额。
            val ip = entryIp(value)
            if (out.any { entryIp(it).equals(ip, ignoreCase = true) }) continue
            out += value
            if (out.size >= MAX_ENTRIES) break
        }
        return out
    }

    /** 追加一条：先校验、再查重、最后看名额——顺序有意，满 6 条时也先提示重复（用户更容易看懂）。 */
    fun add(current: List<String>?, raw: String?, nat: NatType = NatType.AUTO): Check {
        val base = sanitize(current)
        val checked = check(raw, nat)
        if (checked is Check.Bad) return checked
        val value = (checked as Check.Ok).value
        val ip = entryIp(value)
        if (base.any { entryIp(it).equals(ip, ignoreCase = true) }) return Check.Bad("这条已经在列表里了")
        if (base.size >= MAX_ENTRIES) return Check.Bad(MAX_MESSAGE)
        return Check.Ok(value)
    }

    /** 就地改一条的类型：只换后缀，顺序原样保留（删了重加会把这条挪到末尾、中途还有丢盘的中间态）；找不到该 IP 原样返回，纯函数不写盘。 */
    fun setNat(current: List<String>?, ip: String?, nat: NatType): List<String> {
        val base = sanitize(current)
        val target = entryIp(ip)
        if (target.isEmpty()) return base
        return base.map { entry ->
            if (entryIp(entry).equals(target, ignoreCase = true)) {
                // 用条目里已经归一化的 IP 重新编码，避免把旧写法写回盘里。
                encodeEntry(entryIp(entry), nat)
            } else {
                entry
            }
        }
    }

    /** 落盘形态：JSON 字符串数组（键 punch.extra）。 */
    fun encode(values: List<String>?): String {
        val clean = sanitize(values)
        return "[" + clean.joinToString(",") { MiniJson.quote(it) } + "]"
    }

    /** 读盘形态：坏 JSON / 非字符串元素一律按空列表或跳过，绝不抛。 */
    fun decode(text: String?): List<String> {
        val raw = text?.trim().orEmpty()
        if (raw.isEmpty()) return emptyList()
        val parsed = try {
            MiniJson.parseStringArray(raw)
        } catch (t: Throwable) {
            emptyList()
        }
        return sanitize(parsed)
    }

    /** 下发形态：逗号拼接（Native.setPunchExtra 的 csv 参数），空列表给空串。 */
    fun csv(values: List<String>?): String = sanitize(values).joinToString(",")

    /** STUN 结果展示形态：STUN 回的是观测到的 ip:端口，只做去空白与粗判，坏了返回 null 当「没检测到」。 */
    fun normalizeProbe(raw: String?): String? {
        val text = raw?.trim().orEmpty()
        if (text.isEmpty()) return null
        val colon = text.lastIndexOf(':')
        if (colon <= 0 || colon == text.length - 1) return null
        val host = text.substring(0, colon).trim()
        val portText = text.substring(colon + 1).trim()
        if (!portText.all { it.isDigit() }) return null
        val port = portText.toIntOrNull() ?: return null
        if (port !in 1..65535) return null
        if (host.isEmpty()) return null
        return host + ":" + port
    }

    /** 「出口地址」摘要：没检测过给「未检测」，检测过给地址 + 相对时间；atMs <= 0 或时间倒流只显示地址。 */
    fun probeSummary(addr: String?, atMs: Long, nowMs: Long): String {
        val a = addr?.trim().orEmpty()
        if (a.isEmpty()) return "未检测"
        val ago = nowMs - atMs
        if (atMs <= 0L || ago < 0L) return a
        return a + " · " + agoLabel(ago)
    }

    /** 相对时间：60 秒内「刚刚」，之后按分钟/小时/天取整。 */
    fun agoLabel(ms: Long): String = when {
        ms < 60_000L -> "刚刚"
        ms < 3_600_000L -> (ms / 60_000L).toString() + " 分钟前"
        ms < 86_400_000L -> (ms / 3_600_000L).toString() + " 小时前"
        else -> (ms / 86_400_000L).toString() + " 天前"
    }

    /** IPv4：四段十进制，每段 0-255；返回归一化后的四段（去掉前导零）。 */
    private fun parseIpv4(host: String): List<Int>? {
        val parts = host.split('.')
        if (parts.size != 4) return null
        val out = ArrayList<Int>(4)
        for (part in parts) {
            if (part.isEmpty() || part.length > 3 || !part.all { it.isDigit() }) return null
            val value = part.toIntOrNull() ?: return null
            if (value !in 0..255) return null
            out += value
        }
        return out
    }

    /** IPv6：至少两个冒号、至多一处 "::"，每组 1-4 位十六进制。不做前缀/作用域等花活。 */
    private fun isIpv6(host: String): Boolean {
        val h = host.trim()
        if (h.isEmpty() || h.count { it == ':' } < 2) return false
        val halves = h.split("::")
        if (halves.size > 2) return false
        val groups = halves.flatMap { half ->
            if (half.isEmpty()) emptyList() else half.split(":")
        }
        if (groups.any { g ->
                g.isEmpty() || g.length > 4 ||
                    !g.all { it in '0'..'9' || it in 'a'..'f' || it in 'A'..'F' }
            }
        ) {
            return false
        }
        return if (halves.size == 2) groups.size <= 7 else groups.size == 8
    }
}
