package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 指纹格式与信任判定：纯 JVM，不碰 Android，也不连设备。
 *
 * 口径跟 Rust 侧一致：SHA-256(设备公钥) 前 8 字节 → 16 位小写十六进制；
 * UI 上只看前 4 字节（`82:9c:8b:e8`），完整 16 位才用来比对。
 */
class DeviceTrustTest {

    private val hexA = "829c8be8a1b2c3d4"
    private val hexB = "ffffffff00000000"

    @Test
    fun 短指纹取前八位两位一组() {
        assertEquals("82:9c:8b:e8", DeviceTrust.shortHex(hexA))
    }

    @Test
    fun 短指纹接受大写与分隔符() {
        assertEquals("82:9c:8b:e8", DeviceTrust.shortHex("82:9C:8B:E8:A1:B2:C3:D4"))
        assertEquals("82:9c:8b:e8", DeviceTrust.shortHex("82-9c-8b-e8-a1-b2-c3-d4"))
    }

    @Test
    fun 非法指纹不算短指纹() {
        assertEquals("", DeviceTrust.shortHex(""))
        assertEquals("", DeviceTrust.shortHex(null))
        // 长度不对、含非十六进制字符：一律当「没有指纹」，不截断、不猜。
        assertEquals("", DeviceTrust.shortHex("82:9c"))
        assertEquals("", DeviceTrust.shortHex("zzzzzzzzzzzzzzzz"))
        assertEquals("", DeviceTrust.shortHex(hexA + "00"))
    }

    @Test
    fun 归一成十六位小写() {
        assertEquals(hexA, DeviceTrust.normalize("82:9C:8B:E8:A1:B2:C3:D4"))
        assertEquals(hexA, DeviceTrust.normalize(" 829C8BE8A1B2C3D4 "))
        assertEquals("", DeviceTrust.normalize("AB12-CD34"))
    }

    @Test
    fun 本机没有记录时判首次() {
        assertEquals(TrustDecision.FIRST_USE, DeviceTrust.decide("", hexA))
        assertEquals(TrustDecision.FIRST_USE, DeviceTrust.decide(null, hexA))
    }

    @Test
    fun 指纹一致判已信任() {
        assertEquals(TrustDecision.TRUSTED, DeviceTrust.decide(hexA, "82:9C:8B:E8:A1:B2:C3:D4"))
    }

    @Test
    fun 指纹不同判变化() {
        assertEquals(TrustDecision.CHANGED, DeviceTrust.decide(hexA, hexB))
    }

    @Test
    fun 没拿到对端指纹时不校验() {
        // 本地有记录也一样：拿不到指纹就断开，绝不因为「记录在」就放行。
        assertEquals(TrustDecision.UNVERIFIABLE, DeviceTrust.decide(hexA, ""))
        assertEquals(TrustDecision.UNVERIFIABLE, DeviceTrust.decide("", ""))
    }

    @Test
    fun 未信任时不允许静默连接() {
        assertFalse(DeviceTrust.canConnectSilently("", hexA))
        assertFalse(DeviceTrust.canConnectSilently(hexA, hexB))
        assertFalse(DeviceTrust.canConnectSilently(hexA, ""))
        assertTrue(DeviceTrust.canConnectSilently(hexA, hexA))
    }

    @Test
    fun 文案带期望与实际() {
        assertEquals("指纹不一致：期望 82:9c:8b:e8，实际 ff:ff:ff:ff", DeviceTrust.mismatchText(hexA, hexB))
        assertEquals("指纹不一致：期望 （未知），实际 ff:ff:ff:ff", DeviceTrust.mismatchText("", hexB))
    }

    @Test
    fun 确认框内容区分首连与指纹变化() {
        val first = TrustPrompt("书房电脑", "10.0.0.5:9700", "", hexA)
        assertFalse(first.changed)
        assertEquals("首次连接确认", first.title)
        assertEquals("82:9c:8b:e8", first.shortActual)

        val changed = TrustPrompt("书房电脑", "10.0.0.5:9700", hexA, hexB)
        assertTrue(changed.changed)
        assertEquals("指纹变化", changed.title)
        assertEquals("82:9c:8b:e8", changed.shortExpected)
        assertEquals("ff:ff:ff:ff", changed.shortActual)
    }
}
