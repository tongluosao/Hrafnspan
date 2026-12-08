package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** 设备/设置 → 会话页 extras 的翻译（会话启动契约的第一阶段守护）。 */
class SessionRequestTest {

    @Test
    fun 设备参数翻译成会话页契约() {
        val device = Device("i", "书房", "10.0.0.5:9700", 30, 12000, true, "246810", 0L)
        val request = SessionRequest.of(device)
        assertEquals("10.0.0.5:9700", request.addr)
        assertEquals(30, request.fps)
        assertEquals(12000, request.kbps)
        assertEquals(2, request.tlsFlag())
        val extras = request.extras()
        assertEquals("10.0.0.5:9700", extras["addr"])
        assertEquals(30, extras["fps"])
        assertEquals(12000, extras["kbps"])
        assertEquals(2, extras["tls"])
        assertEquals("246810", extras["pair"])
    }

    @Test
    fun 明文连接时tls标志是零() {
        val request = SessionRequest.direct("10.0.0.5:9700", SessionDefaults(tls = false))
        assertEquals(0, request.tlsFlag())
        assertEquals(0, request.extras()["tls"])
    }

    @Test
    fun 连接码跟着进会话契约() {
        val device = Device("i", "书房", "10.0.0.5:9700", 30, 12000, true, "", 0L, "AB12-CD34")
        val code = "OR1-ABCDE-23456"
        val request = SessionRequest.of(device).copy(linkcode = code)
        // 码单独一个键：会话页据此第一次拨号，addr 仍留给重连与设备列表。
        assertEquals(code, request.extras()["linkcode"])
        assertEquals("10.0.0.5:9700", request.extras()["addr"])
        // 没有码时不传这个键（和 pair 一样，空串等于没填）。
        assertFalse(SessionRequest.of(device).extras().containsKey("linkcode"))
    }

    @Test
    fun paired_qr_uses_scanned_credential_and_requires_tls_for_this_session() {
        val request = SessionRequest.direct("10.0.0.5:9700", SessionDefaults(tls = false), "12345678")
        val code = "OR1-ABCDE-23456"
        val scanned = request.withLinkCode(code, "00123456").extras()
        assertEquals(code, scanned["linkcode"])
        assertEquals("00123456", scanned["pair"])
        assertEquals(2, scanned["tls"])
        val legacy = request.withLinkCode(code, null).extras()
        assertEquals("12345678", legacy["pair"])
        assertEquals(0, legacy["tls"])
    }

    @Test
    fun 没配对码就不传pair() {
        val request = SessionRequest.direct("10.0.0.5:9700", SessionDefaults())
        assertFalse(request.extras().containsKey("pair"))
        // 只有空白的配对码等价于没填。
        val blank = SessionRequest.direct("a:1", SessionDefaults(), "   ")
        assertFalse(blank.extras().containsKey("pair"))
        assertTrue(blank.pair.isEmpty())
    }

    @Test
    fun 地址直连用设置页的默认画质() {
        val defaults = SessionDefaults(fps = 120, kbps = 20000, tls = false)
        val request = SessionRequest.direct(" 9.9.9.9:9700 ", defaults)
        assertEquals("9.9.9.9:9700", request.addr)
        assertEquals(120, request.fps)
        assertEquals(20000, request.kbps)
        assertFalse(request.tls)
    }

    @Test
    fun 解码方式跟着设置进会话契约() {
        val defaults = SessionDefaults(decoder = "software")
        val request = SessionRequest.direct("10.0.0.5:9700", defaults)
        assertEquals("software", request.decoder)
        assertEquals("software", request.extras()["decoder"])
        // 设备条目也带机器级偏好（解码方式是手机芯片的事，与连哪台电脑无关）。
        val device = Device("i", "书房", "10.0.0.5:9700", 60, 8000, true, "", 0L)
        assertEquals("auto", SessionRequest.of(device, SessionDefaults(decoder = "auto")).extras()["decoder"])
    }

    @Test
    fun 认不出的解码方式收敛到硬解() {
        assertEquals("hardware", SessionDefaults.normalizeDecoder(null))
        assertEquals("hardware", SessionDefaults.normalizeDecoder(""))
        assertEquals("hardware", SessionDefaults.normalizeDecoder("gpu?"))
        assertEquals("hardware", SessionDefaults.normalizeDecoder("HW"))
        assertEquals("software", SessionDefaults.normalizeDecoder(" sw "))
        assertEquals("auto", SessionDefaults.normalizeDecoder("AUTO"))
    }

    @Test
    fun 认不出的外观收敛到跟随系统() {
        assertEquals(SessionDefaults.THEME_SYSTEM, SessionDefaults.normalizeTheme(null))
        assertEquals(SessionDefaults.THEME_SYSTEM, SessionDefaults.normalizeTheme(""))
        assertEquals(SessionDefaults.THEME_SYSTEM, SessionDefaults.normalizeTheme("neon"))
        assertEquals(SessionDefaults.THEME_DARK, SessionDefaults.normalizeTheme(" DARK "))
        assertEquals(SessionDefaults.THEME_LIGHT, SessionDefaults.normalizeTheme("Light"))
        assertEquals("深色", SessionDefaults.themeLabel("dark"))
        assertEquals("跟随系统", SessionDefaults.themeLabel("neon"))
    }
    @Test
    fun 画质越界在翻译时被夹住() {
        val device = Device("i", "怪值", "a:1", 9999, 1, true, "", 0L)
        val request = SessionRequest.of(device)
        assertEquals(SessionDefaults.MAX_FPS, request.fps)
        assertEquals(SessionDefaults.MIN_KBPS, request.kbps)
    }
}
