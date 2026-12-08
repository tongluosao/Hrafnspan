package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 二维码文本清洗与前缀判定：纯 JVM，不需要设备也不需要相机。
 *
 * 这些用例锁的是「扫回来的字符串能直接交给 Rust 解析」这一条契约，
 * 真正的 CRC / 过期 / 重放仍由 Rust 侧判定（见 LinkCodeTest）。
 */
class QrPayloadTest {

    @Test fun 离线邀请可扫码而回传码不能误当邀请拨号() {
        assertEquals("ORP1-ABCD2345", QrPayload.connectionOrNull(" orp1-abcd2345 ")!!.linkCode)
        assertNull(QrPayload.connectionOrNull("ORR1-ABCD2345"))
    }

    @Test
    fun signed_invitation_stays_one_payload_and_legacy_pairing_qr_is_compatible() {
        val signed = QrPayload.connectionOrNull(" or2-abcd2345 ")!!
        assertEquals("OR2-ABCD2345", signed.linkCode)
        assertNull(signed.pairCode)
        val bound = QrPayload.connectionOrNull(" or3-abcd2345 ")!!
        assertEquals("OR3-ABCD2345", bound.linkCode)
        assertNull(bound.pairCode)
        val legacy = QrPayload.connectionOrNull("ORQR1:OR1-ABCD2345:12345678")!!
        assertEquals("OR1-ABCD2345", legacy.linkCode)
        assertEquals("12345678", legacy.pairCode)
    }

    @Test
    fun cleans_whitespace_newlines_and_fullwidth_spaces() {
        assertEquals("OR1-K3M7Q", QrPayload.clean("  OR1-K3M7Q \n"))
        assertEquals("OR1-K3M7Q", QrPayload.clean("OR1\u3000-K3M7Q"))
        assertEquals("OR1-K3M7Q", QrPayload.clean("OR1-\tK3M7Q\r\n"))
        // 不换行空格与零宽字符：在 Java 里不是 whitespace，但在人眼里就是空白。
        assertEquals("OR1-K3M7Q", QrPayload.clean("OR1\u00A0-\u200BK3M7Q\uFEFF"))
    }

    @Test
    fun uppercases_lowercase_payload() {
        // 连接码正文是 Base32，按文档大小写不敏感；有的生成器/分享链路会转小写。
        assertEquals("OR1-K3M7Q-2XJ5B", QrPayload.clean("or1-k3m7q-2xj5b"))
    }

    @Test
    fun accepts_prefix_with_and_without_dash() {
        assertEquals("OR1-K3M7Q", QrPayload.codeOrNull("OR1-K3M7Q"))
        // 连字符被 OCR/输入法吃掉时补回来，Rust 侧本来就认这种写法。
        assertEquals("OR1-K3M7Q", QrPayload.codeOrNull("or1k3m7q"))
        assertTrue(QrPayload.isLinkCode("  OR1-abc123  "))
    }

    @Test
    fun rejects_non_link_code_content() {
        assertNull(QrPayload.codeOrNull(""))
        assertNull(QrPayload.codeOrNull("   "))
        assertNull(QrPayload.codeOrNull("OR1"))
        assertNull(QrPayload.codeOrNull("OR1-"))
        // 换一代协议的前缀不能被当成当前版本吞下去。
        assertNull(QrPayload.codeOrNull("OR9-K3M7Q"))
        // 网址/名片类二维码：不猜、不截取。
        assertNull(QrPayload.codeOrNull("https://example.com/OR1-K3M7Q"))
        assertNull(QrPayload.codeOrNull("WIFI:S:home;T:WPA;P:secret;;"))
        assertFalse(QrPayload.isLinkCode("你好"))
    }

    @Test
    fun keeps_body_after_normalizing() {
        // 规范化只动空白与前缀：正文一个字符都不能丢（丢字符 = 校验失败）。
        val body = "K3M7Q-2XJ5B-8ZP4T-9QW2N"
        assertEquals("OR1-" + body, QrPayload.codeOrNull("  or1-" + body + "\n"))
    }

    @Test
    fun paired_qr_preserves_both_fields_and_leading_zeroes() {
        val paired = QrPayload.connectionOrNull("orqr1:or1-k3m7q:00123456")!!
        assertEquals("OR1-K3M7Q", paired.linkCode)
        assertEquals("00123456", paired.pairCode)
        val legacy = QrPayload.connectionOrNull("OR1-K3M7Q")!!
        assertEquals("OR1-K3M7Q", legacy.linkCode)
        assertNull(legacy.pairCode)
    }

    @Test
    fun rejects_malformed_paired_qr_without_falling_back() {
        assertNull(QrPayload.connectionOrNull("00123456"))
        assertNull(QrPayload.connectionOrNull("ORQR1:OR1-ABCDE"))
        assertNull(QrPayload.connectionOrNull("ORQR1:URL:00123456"))
        for (invalid in listOf("", "1234567", "123456789", "1234 5678", "１２３４５６７８", "00123456:extra")) {
            assertNull(QrPayload.connectionOrNull("ORQR1:OR1-ABCDE:$invalid"))
        }
    }
}
