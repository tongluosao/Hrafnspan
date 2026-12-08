package com.hrafnspan.mobile

import android.util.Log
import java.net.Inet4Address
import java.net.NetworkInterface
import java.util.Collections

/** 连接码解析成功后的内容：[fingerprint] 是给人看的短指纹（AB12-CD34），[fingerprint8] 是同一份 8 字节的 16 位小写十六进制——跟已配对设备比对必须用后者，别拿短指纹当校验。
 *  [expiresAt] 是绝对 unix 秒，跨进程判断「这段码还作不作数」时不用猜时间基准。 */
data class LinkCodeInfo(
    val fingerprint: String,
    val endpoints: List<String>,
    val expiresIn: Int,
    val fingerprint8: String = "",
    val expiresAt: Long = 0L,
)

/** 解析结果只有两种：拿到了可用地址，或者一句能直接显示给用户的中文原因。 */
sealed interface LinkCodeParse {
    data class Ok(val info: LinkCodeInfo) : LinkCodeParse
    data class Fail(val message: String) : LinkCodeParse
}

/** 连接码的 Android 侧面：解析交给 Rust（orm_linkcode_parse，含重放缓存），这里只做输入清洗、JSON 拆包和候选地址排序。不重算指纹——算错一个字节就会把正常设备判成仿冒，只能调 Rust 那一份实现。 */
object LinkCodes {
    private const val TAG = "Hrafnspan"

    /** 粘贴进来常见全角空格/换行：proto 层本来就忽略分隔符，这里只去掉首尾与全角空格。 */
    fun normalize(raw: String): String = raw.replace('\u3000', ' ').trim()

    /** 调原生解析。返回空串说明参数非法或缓冲不够，按解析失败处理，不抛异常。 */
    fun parse(raw: String): LinkCodeParse {
        val json = Native.linkcodeParse(normalize(raw))
        if (json.isEmpty()) {
            return LinkCodeParse.Fail("连接码解析失败（没有拿到解析结果）")
        }
        return parseJson(json).also { result ->
            when (result) {
                is LinkCodeParse.Ok ->
                    Log.i(TAG, "连接码已解析 fingerprint=" + result.info.fingerprint +
                        " endpoints=" + result.info.endpoints.size + " expiresIn=" + result.info.expiresIn)
                is LinkCodeParse.Fail -> Log.w(TAG, "连接码不可用：" + result.message)
            }
        }
    }

    /** 纯函数：把 Rust 给的 JSON 拆成结果。单测直接喂字符串，不需要真机。 */
    fun parseJson(json: String): LinkCodeParse {
        val row = try {
            MiniJson.parseObject(json)
        } catch (e: IllegalArgumentException) {
            return LinkCodeParse.Fail("连接码解析失败")
        }
        if (!MiniJson.asBool(row, "ok", false)) {
            return LinkCodeParse.Fail(MiniJson.asString(row, "error").ifBlank { "连接码不可用" })
        }
        val endpoints = MiniJson.asStringList(row, "endpoints")
        if (endpoints.isEmpty()) {
            return LinkCodeParse.Fail("连接码里没有可用地址，请让对方重新生成")
        }
        return LinkCodeParse.Ok(
            LinkCodeInfo(
                fingerprint = MiniJson.asString(row, "fingerprint"),
                endpoints = endpoints,
                expiresIn = MiniJson.asInt(row, "expiresIn", 0),
                fingerprint8 = MiniJson.asString(row, "fingerprint8"),
                expiresAt = MiniJson.asLong(row, "expiresAt", 0L),
            )
        )
    }

    /** 候选排序：优先挑与某个本机 IPv4 前 24 位相同的地址——被控端会把所有网卡塞进码里（VPN、虚拟网卡可能排在前面），直接拿第一个地址拨号一半概率连到不通的虚拟网卡；同网段都没有时退回第一个，交给系统选路。 */
    fun pick(endpoints: List<String>, localIps: List<String>): Int {
        if (endpoints.isEmpty()) return -1
        val prefixes = localIps.mapNotNull { prefixOf(it) }.toSet()
        for ((index, endpoint) in endpoints.withIndex()) {
            val prefix = prefixOf(hostOf(endpoint)) ?: continue
            if (prefix in prefixes) return index
        }
        return 0
    }

    /** host:port → host（IPv6 字面量带方括号，这里只处理码里实际会出现的形态）。 */
    fun hostOf(endpoint: String): String = endpoint.substringAfter("://", endpoint)
        .substringBeforeLast(':')

    /** IPv4 的前三段，用来判断「是不是同一个 /24」。不是合法 IPv4 返回 null。 */
    fun prefixOf(ip: String): String? {
        val parts = ip.trim().split('.')
        if (parts.size != 4) return null
        if (parts.any { it.isEmpty() || it.any { c -> !c.isDigit() } }) return null
        return parts.take(3).joinToString(".")
    }

    /** 本机所有非回环 IPv4（含 VPN/虚拟网卡，够用来做同网段判断）。 */
    fun localIpv4s(): List<String> = try {
        Collections.list(NetworkInterface.getNetworkInterfaces())
            .filter { it.isUp && !it.isLoopback }
            .flatMap { Collections.list(it.inetAddresses) }
            .filterIsInstance<Inet4Address>()
            .mapNotNull { it.hostAddress }
            .filter { it.isNotEmpty() }
    } catch (e: Exception) {
        emptyList()
    }

    /** 已配对设备的指纹与码里的不一致：只比短指纹，且只在老记录有值时判。短指纹只有 32 位，做的是「发现抄错/换了设备」，不是密码学校验——真正的公钥校验在 client 侧。 */
    fun fingerprintMismatch(known: String, code: String): Boolean =
        known.isNotBlank() && code.isNotBlank() && !known.equals(code, ignoreCase = true)
}
