package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 连接码的 Android 侧逻辑：Rust 解析结果的拆包、候选地址排序、指纹比对。
 * 全部是纯函数，不需要真机也不需要原生库（parse() 才走 JNI，这里只测 parseJson）。
 */
class LinkCodeTest {

    @Test
    fun 解析成功的JSON给出指纹地址与剩余秒数() {
        val json = """{"ok":true,"fingerprint":"AB12-CD34","expiresIn":42,"endpoints":["10.0.0.5:9711","192.168.1.9:9711"]}"""
        val result = LinkCodes.parseJson(json)
        assertTrue(result is LinkCodeParse.Ok)
        val info = (result as LinkCodeParse.Ok).info
        assertEquals("AB12-CD34", info.fingerprint)
        assertEquals(listOf("10.0.0.5:9711", "192.168.1.9:9711"), info.endpoints)
        assertEquals(42, info.expiresIn)
    }

    @Test
    fun 原始指纹与绝对过期时间都带出来() {
        val json = """{"ok":true,"fingerprint":"4BB0-6F8E","fingerprint8":"4bb06f8e4e3a7715","expiresAt":1795691760,"expiresIn":60,"endpoints":["10.0.0.5:9711"]}"""
        val info = (LinkCodes.parseJson(json) as LinkCodeParse.Ok).info
        assertEquals("4bb06f8e4e3a7715", info.fingerprint8)
        assertEquals(1795691760L, info.expiresAt)
        // 短指纹必须与原始指纹前 4 字节一致：两处口径漂了就会把正常设备判成仿冒。
        assertEquals("4BB0-6F8E", info.fingerprint8.take(8).chunked(4).joinToString("-").uppercase())
    }

    @Test
    fun 解析失败原样显示Rust给的中文原因() {
        val json = """{"ok":false,"error":"连接码已过期，请让对方重新生成"}"""
        val result = LinkCodes.parseJson(json)
        assertTrue(result is LinkCodeParse.Fail)
        assertEquals("连接码已过期，请让对方重新生成", (result as LinkCodeParse.Fail).message)
    }

    @Test
    fun 失败但没带原因时也给一句人话() {
        val result = LinkCodes.parseJson("""{"ok":false}""")
        assertEquals("连接码不可用", (result as LinkCodeParse.Fail).message)
    }

    @Test
    fun 没有候选地址的码按失败处理() {
        val result = LinkCodes.parseJson("""{"ok":true,"fingerprint":"AB12-CD34","expiresIn":10,"endpoints":[]}""")
        assertTrue(result is LinkCodeParse.Fail)
        assertEquals("连接码里没有可用地址，请让对方重新生成", (result as LinkCodeParse.Fail).message)
    }

    @Test
    fun 坏JSON不会抛异常() {
        assertTrue(LinkCodes.parseJson("not json") is LinkCodeParse.Fail)
        assertTrue(LinkCodes.parseJson("") is LinkCodeParse.Fail)
    }

    @Test
    fun 候选地址优先挑与本机同网段的那个() {
        val endpoints = listOf("198.18.0.1:9711", "10.87.82.205:9711", "192.168.1.9:9711")
        assertEquals(1, LinkCodes.pick(endpoints, listOf("10.87.82.138")))
    }

    @Test
    fun 没有同网段时退回第一个候选() {
        val endpoints = listOf("198.18.0.1:9711", "10.87.82.205:9711")
        assertEquals(0, LinkCodes.pick(endpoints, listOf("172.16.0.4")))
        assertEquals(0, LinkCodes.pick(endpoints, emptyList()))
        assertEquals(-1, LinkCodes.pick(emptyList(), emptyList()))
    }

    @Test
    fun 非IPv4不给网段也不参与匹配() {
        assertEquals("10.87.82", LinkCodes.prefixOf("10.87.82.138"))
        assertEquals(null, LinkCodes.prefixOf("fe80::1"))
        assertEquals(null, LinkCodes.prefixOf("10.87.82"))
        assertEquals(null, LinkCodes.prefixOf("10.87.82.x"))
        assertEquals(null, LinkCodes.prefixOf(""))
    }

    @Test
    fun host从host冒号port里取出来() {
        assertEquals("10.0.0.5", LinkCodes.hostOf("10.0.0.5:9711"))
        assertEquals("10.0.0.5", LinkCodes.hostOf("10.0.0.5"))
        assertEquals("[::1]", LinkCodes.hostOf("[::1]:9711"))
    }

    @Test
    fun 指纹不符才拒绝空指纹不参与比对() {
        assertTrue(LinkCodes.fingerprintMismatch("AB12-CD34", "FFFF-0000"))
        assertTrue(LinkCodes.fingerprintMismatch("AB12-CD34", "ab12-cd34").not())
        assertFalse(LinkCodes.fingerprintMismatch("", "AB12-CD34"))
        assertFalse(LinkCodes.fingerprintMismatch("AB12-CD34", ""))
    }

    @Test
    fun 粘贴内容去掉全角空格与首尾空白() {
        assertEquals("OR1-ABC", LinkCodes.normalize("　 OR1-ABC 　"))
    }
}
