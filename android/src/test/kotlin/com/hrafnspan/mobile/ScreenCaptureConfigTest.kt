package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** 屏幕采集参数：分辨率对齐、码率/帧率默认值、统计行格式。 */
class ScreenCaptureConfigTest {

    @Test
    fun portraitTabletScalesLongEdgeTo1280() {
        val spec = ScreenCaptureConfig.choose(1600, 2560)
        assertEquals(800, spec.width)
        assertEquals(1280, spec.height)
        assertEquals(30, spec.fps)
        assertEquals(8_000_000, spec.bitrate)
        assertEquals(2, spec.keyframeSeconds)
    }

    @Test
    fun landscapePhoneKeepsOrientation() {
        val spec = ScreenCaptureConfig.choose(1920, 1080)
        assertEquals(1280, spec.width)
        assertEquals(720, spec.height)
    }

    @Test
    fun alignmentAlwaysMultipleOf16AndEven() {
        val cases = listOf(1600 to 2560, 1081 to 1921, 999 to 777, 2400 to 1080)
        for ((w, h) in cases) {
            val spec = ScreenCaptureConfig.choose(w, h)
            assertEquals("width " + spec.width + " should align 16", 0, spec.width % 16)
            assertEquals("height " + spec.height + " should align 16", 0, spec.height % 16)
            assertTrue(spec.width > 0 && spec.height > 0)
            assertTrue(maxOf(spec.width, spec.height) <= ScreenCaptureConfig.MAX_LONG_EDGE)
        }
    }

    @Test
    fun tinyDisplayNeverProducesZero() {
        // 100x80 对齐到 16 后是 96x80：既不能出现 0，也不能向上取整越过屏幕。
        val spec = ScreenCaptureConfig.choose(100, 80)
        assertEquals(96, spec.width)
        assertEquals(80, spec.height)
        assertEquals(0, spec.width % 16)
        assertEquals(0, spec.height % 16)
    }

    @Test
    fun statsLineMatchesUiContract() {
        val line = ScreenCaptureConfig.statsLine(800, 1280, 29.97, 7.92, 1048576)
        assertEquals("采集 800x1280 · 编码 30.0 fps · 7.92 Mbps · 已写 1.0 MB", line)
    }

    @Test
    fun summaryMentionsTargets() {
        val summary = ScreenCaptureConfig.choose(1600, 2560).summary()
        assertTrue(summary.contains("800x1280"))
        assertTrue(summary.contains("30 fps"))
        assertTrue(summary.contains("8 Mbps"))
        assertTrue(summary.contains("关键帧 2s"))
    }
}
