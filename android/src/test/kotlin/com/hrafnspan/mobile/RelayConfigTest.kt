package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 中继 / 打洞的下发口：只测参数拼装与降级，不碰 JNI。
 *
 * 真机上这两个 native 方法还没有（Rust 侧由主控 agent 并行实现），
 * 所以「旧 .so 抛 UnsatisfiedLinkError 时不能把连接入口带崩」是必须钉住的行为。
 */
class RelayConfigTest {

    @Test
    fun 打洞地址按逗号拼接下发() {
        var punchCsv: String? = null
        var punchCalls = 0
        val settings = SessionDefaults(
            relayAddr = "relay.example:9802",
            relayRoom = "room",
            punchExtra = listOf("5.6.7.8", "2408:8207::1"),
        )
        val rc = RelayConfig.apply(
            settings,
            send = { _, _, _, _ -> 0 },
            sendPunch = { csv ->
                punchCalls++
                punchCsv = csv
                0
            },
        )
        assertEquals(0, rc)
        assertEquals(1, punchCalls)
        // 只下发 IP：端口由 native 侧在打洞时按 STUN 观测到的映射补齐。
        assertEquals("5.6.7.8,2408:8207::1", punchCsv)
    }

    @Test
    fun 没配中继也要下发打洞地址() {
        val relayArgs = ArrayList<String?>()
        var punchCsv: String? = null
        RelayConfig.apply(
            SessionDefaults(punchExtra = listOf("5.6.7.8"), stunServer = "stun.example:3478", stunAlt = "backup.example:3478"),
            send = { a, r, s, al ->
                relayArgs += listOf(a, r, s, al)
                0
            },
            sendPunch = { csv ->
                punchCsv = csv
                0
            },
        )
        // 没有中继时，扫码仍需使用用户配置的主、备用 STUN。
        assertEquals(listOf(null, null, "stun.example:3478", "backup.example:3478"), relayArgs)
        assertEquals("5.6.7.8", punchCsv)
    }

    @Test
    fun 原生缺失时下发不抛异常() {
        // 旧 .so 没有 setPunchExtra：UnsatisfiedLinkError 是 Error（不是 Exception），必须一起吞掉。
        val rc = RelayConfig.apply(
            SessionDefaults(relayAddr = "relay.example:9802", relayRoom = "room"),
            send = { _, _, _, _ -> 0 },
            sendPunch = { throw UnsatisfiedLinkError("no setPunchExtra") },
        )
        assertEquals(0, rc)
        assertEquals(
            -1,
            RelayConfig.applyPunch(SessionDefaults(), sendPunch = { throw UnsatisfiedLinkError("no setPunchExtra") }),
        )
    }

    @Test
    fun 探测失败返回null而不是抛() {
        assertNull(RelayConfig.probe(SessionDefaults(stunServer = "")))
        assertNull(RelayConfig.probe(SessionDefaults(), ask = { null }))
        assertNull(RelayConfig.probe(SessionDefaults(), ask = { throw UnsatisfiedLinkError("no probeStun") }))
        assertNull(RelayConfig.probe(SessionDefaults(), stun = "  ", ask = { "1.2.3.4:80" }))
        assertNull(RelayConfig.probe(SessionDefaults(), ask = { "   " }))
    }

    @Test
    fun 探测成功返回归一化地址() {
        assertEquals(
            "183.134.225.13:6123",
            RelayConfig.probe(SessionDefaults(stunServer = "stun.example:3478"), ask = { "183.134.225.13:6123" }),
        )
        // 形态不标准就当没检测到：界面显示「未检测」，而不是把一个拨不通的串当地址。
        assertNull(RelayConfig.probe(SessionDefaults(), ask = { " weird " }))
        // IPv6 打洞时 STUN 也可能回 [v6]:port，这里要能接受。
        assertEquals(
            "[2001:db8::9]:6123",
            RelayConfig.probe(SessionDefaults(), ask = { "[2001:db8::9]:6123" }),
        )
    }
}
