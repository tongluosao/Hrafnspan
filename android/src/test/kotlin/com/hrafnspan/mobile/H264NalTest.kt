package com.hrafnspan.mobile

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** Annex-B 计数与 AVCC→Annex-B 转换：验证脚本与停止摘要都依赖它。 */
class H264NalTest {

    private fun start4(): ByteArray = byteArrayOf(0, 0, 0, 1)
    private fun start3(): ByteArray = byteArrayOf(0, 0, 1)

    /** 0x80 以上的字面量在 Kotlin 里超出 Byte 范围，用 Int 列表统一转。 */
    private fun b(vararg values: Int): ByteArray = ByteArray(values.size) { values[it].toByte() }

    private fun annexB(vararg parts: ByteArray): ByteArray {
        val out = java.io.ByteArrayOutputStream()
        for (p in parts) out.write(p)
        return out.toByteArray()
    }

    @Test
    fun countsSpsPpsIdrAndNonIdr() {
        val bytes = annexB(
            start4(), byteArrayOf(0x67, 0x42, 0x00, 0x1F),
            start4(), b(0x68, 0xCE, 0x3C, 0x80),
            start4(), b(0x65, 0x88, 0x84),
            start3(), b(0x41, 0x9A, 0x02),
            start3(), b(0x41, 0x9A, 0x03),
        )
        val counts = H264Nal.count(bytes)
        assertEquals(1, counts.sps)
        assertEquals(1, counts.pps)
        assertEquals(1, counts.idr)
        assertEquals(2, counts.nonIdr)
        assertEquals(0, counts.other)
        assertEquals(3, counts.frames)
        assertTrue(counts.hasParameterSets)
        assertEquals(bytes.size, counts.totalBytes)
    }

    @Test
    fun garbageWithoutStartCodeCountsNothing() {
        val counts = H264Nal.count(byteArrayOf(1, 2, 3, 4, 5))
        assertEquals(0, counts.frames)
        assertEquals(0, counts.sps)
        assertFalse(counts.hasParameterSets)
    }

    @Test
    fun emptyInputIsSafe() {
        val counts = H264Nal.count(ByteArray(0))
        assertEquals(0, counts.frames)
        assertEquals(0, counts.totalBytes)
    }

    @Test
    fun avccToAnnexBPrependsStartCodes() {
        val src = b(0, 0, 0, 2, 0x67, 0xAA, 0, 0, 0, 1, 0x65)
        val out = H264Nal.avccToAnnexB(src)
        assertArrayEquals(b(0, 0, 0, 1, 0x67, 0xAA, 0, 0, 0, 1, 0x65), out)
        val counts = H264Nal.count(out)
        assertEquals(1, counts.sps)
        assertEquals(1, counts.idr)
    }

    @Test
    fun truncatedAvccStopsWithoutGuessing() {
        val src = byteArrayOf(0, 0, 0, 9, 0x65, 0x01)
        assertEquals(0, H264Nal.avccToAnnexB(src).size)
    }

    @Test
    fun normalizeKeepsAnnexBUntouched() {
        val annex = annexB(start4(), b(0x67, 0x42), start4(), b(0x65, 0x88))
        assertArrayEquals(annex, H264Nal.normalizeToAnnexB(annex))
        assertEquals(1, H264Nal.count(H264Nal.normalizeToAnnexB(annex)).idr)
    }

    @Test
    fun normalizeConvertsAvcc() {
        val avcc = b(0, 0, 0, 2, 0x67, 0xAA, 0, 0, 0, 1, 0x65)
        val out = H264Nal.normalizeToAnnexB(avcc)
        assertEquals(4, H264Nal.startCodeLength(out, 0))
        assertEquals(1, H264Nal.count(out).idr)
    }

    @Test
    fun threeByteStartCodeIsRecognized() {
        val out = H264Nal.avccToAnnexB(byteArrayOf(0, 0, 0, 1, 0x41))
        assertEquals(3, H264Nal.startCodeLength(byteArrayOf(0, 0, 1, 0x41), 0))
        assertEquals(1, H264Nal.count(out).nonIdr)
    }
}
