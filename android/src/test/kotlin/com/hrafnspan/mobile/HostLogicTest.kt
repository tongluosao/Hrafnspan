package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** 被控端纯逻辑：坐标换算、点击判定、端口解析、阶段映射。 */
class HostLogicTest {

    @Test
    fun scaleMapsVirtualDisplayToRealScreen() {
        // 800x1280 的虚拟显示铺到 1600x2560 的屏幕上：两轴都是 2。
        val sc = HostLogic.scale(800, 1280, 1600, 2560)
        assertEquals(2f, sc[0], 0.0001f)
        assertEquals(2f, sc[1], 0.0001f)
    }

    @Test
    fun horizontalScaleKeepsAspectIndependent() {
        // 横屏：虚拟 1280x720，屏幕 1600x900，比例仍是 1.25。
        val sc = HostLogic.scale(1280, 720, 1600, 900)
        assertEquals(1.25f, sc[0], 0.0001f)
        assertEquals(1.25f, sc[1], 0.0001f)
    }

    @Test
    fun invalidVirtualSizeFallsBackToOne() {
        val sc = HostLogic.scale(0, -1, 1600, 2560)
        assertEquals(1f, sc[0], 0.0001f)
        assertEquals(1f, sc[1], 0.0001f)
    }

    @Test
    fun mapPointScalesAndRoundsDown() {
        val sc = HostLogic.scale(800, 1280, 1600, 2560)
        val p = HostLogic.mapPoint(400, 640, sc, 1600, 2560)
        assertEquals(800, p[0])
        assertEquals(1280, p[1])
    }

    @Test
    fun mapPointClampsToScreenEdges() {
        val sc = HostLogic.scale(800, 1280, 1600, 2560)
        val p = HostLogic.mapPoint(5000, -30, sc, 1600, 2560)
        assertEquals(1599, p[0])
        assertEquals(0, p[1])
    }

    @Test
    fun tapDetectionUsesDistanceThreshold() {
        // 阈值 18px：直角边 12px（斜边 16.97）算点击，20px（斜边 28.3）算拖动。
        assertTrue(HostLogic.isTap(100f, 100f, 112f, 112f))
        assertFalse(HostLogic.isTap(100f, 100f, 120f, 120f))
        assertTrue(HostLogic.isTap(100f, 100f, 100f, 100f))
        // 单轴 20px 也已经超过阈值。
        assertFalse(HostLogic.isTap(100f, 100f, 120f, 100f))
    }

    @Test
    fun parsePortAcceptsOnlyValidRange() {
        assertEquals(9710, HostLogic.parsePort("9710"))
        assertEquals(1, HostLogic.parsePort("1"))
        assertEquals(65535, HostLogic.parsePort("65535"))
        assertNull(HostLogic.parsePort("0"))
        assertNull(HostLogic.parsePort("65536"))
        assertNull(HostLogic.parsePort(""))
        assertNull(HostLogic.parsePort("97a0"))
        assertNull(HostLogic.parsePort("971000"))
        assertNull(HostLogic.parsePort("-1"))
    }

    @Test
    fun sanitizePortInputKeepsDigitsAndFiveChars() {
        assertEquals("9710", HostLogic.sanitizePortInput("97a10"))
        assertEquals("65535", HostLogic.sanitizePortInput("6553599"))
        assertEquals("", HostLogic.sanitizePortInput("abc"))
    }

    @Test
    fun phaseFollowsNativeStateWhileRunning() {
        assertEquals(HostPhase.LISTENING, HostLogic.phaseOf(1, true, HostPhase.IDLE))
        assertEquals(HostPhase.STREAMING, HostLogic.phaseOf(2, true, HostPhase.LISTENING))
        assertEquals(HostPhase.ERROR, HostLogic.phaseOf(3, true, HostPhase.STREAMING))
    }

    @Test
    fun phaseKeepsCurrentValueWhenServiceStopped() {
        // 停服务那一秒统计还是上一帧的值，不能又跳回 LISTENING。
        assertEquals(HostPhase.IDLE, HostLogic.phaseOf(2, false, HostPhase.IDLE))
        assertEquals(HostPhase.ERROR, HostLogic.phaseOf(1, false, HostPhase.ERROR))
    }

    @Test
    fun runningMeansListeningOrStreaming() {
        assertTrue(HostUiState(phase = HostPhase.LISTENING).running)
        assertTrue(HostUiState(phase = HostPhase.STREAMING).running)
        assertFalse(HostUiState(phase = HostPhase.IDLE).running)
        assertFalse(HostUiState(phase = HostPhase.ERROR).running)
    }
}
