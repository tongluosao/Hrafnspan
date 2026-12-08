package com.hrafnspan.mobile.input

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.PI

/** 手写笔的纯逻辑单测：压力换算、倾斜分解、旋转归一、flags 与掌压窗口。 */
class PenCaptureTest {

    private class RecordingSink : PenStream.Sink {
        data class Call(
            val phase: Int,
            val x: Int,
            val y: Int,
            val pressure: Int,
            val tiltX: Int,
            val tiltY: Int,
            val rotation: Int,
            val flags: Int,
        )

        val calls = ArrayList<Call>()

        override fun pen(
            phase: PenPhase,
            x: Int,
            y: Int,
            pressure: Int,
            tiltX: Int,
            tiltY: Int,
            rotation: Int,
            flags: Int,
        ): Boolean {
            calls.add(Call(phase.wire, x, y, pressure, tiltX, tiltY, rotation, flags))
            return true
        }
    }

    private fun sample(
        phase: PenPhase = PenPhase.MOVE,
        x: Float = 10f,
        y: Float = 20f,
        pressure: Float = 0.5f,
        tiltRadians: Float = 0f,
        orientationRadians: Float = 0f,
        eraser: Boolean = false,
        primaryButton: Boolean = false,
        secondaryButton: Boolean = false,
    ) = PenSample(
        phase = phase,
        x = x,
        y = y,
        pressure = pressure,
        tiltRadians = tiltRadians,
        orientationRadians = orientationRadians,
        eraser = eraser,
        primaryButton = primaryButton,
        secondaryButton = secondaryButton,
    )

    // ---- 阶段 ----

    @Test
    fun 笔阶段字节与协议顺序一致() {
        assertEquals(0, PenPhase.DOWN.wire)
        assertEquals(1, PenPhase.MOVE.wire)
        assertEquals(2, PenPhase.UP.wire)
        assertEquals(3, PenPhase.CANCEL.wire)
    }

    // ---- 压力 ----

    @Test
    fun 压力按零到一千零二十四换算() {
        assertEquals(0, PenMath.pressure(0f))
        assertEquals(512, PenMath.pressure(0.5f))
        assertEquals(1024, PenMath.pressure(1f))
        // 设备偶尔报出略超 1 的压力：夹到满量程而不是丢掉整笔。
        assertEquals(1024, PenMath.pressure(1.5f))
        assertEquals(0, PenMath.pressure(-0.2f))
        assertEquals(0, PenMath.pressure(Float.NaN))
        assertEquals(0, PenMath.pressure(Float.POSITIVE_INFINITY))
    }

    // ---- 倾斜 ----

    @Test
    fun 倾斜按方向分解成两个分量() {
        // 笔杆垂直（θ=0）时两个分量都是 0，与 Windows 一致。
        assertEquals(0, PenMath.tiltX(0f, 0f))
        assertEquals(0, PenMath.tiltY(0f, 0f))
        // 向 X 轴正方向放平：tiltX=90，tiltY=0。
        assertEquals(90, PenMath.tiltX((PI / 2).toFloat(), 0f))
        assertEquals(0, PenMath.tiltY((PI / 2).toFloat(), 0f))
        // 向 Y 轴正向放平：tiltY=90。
        assertEquals(0, PenMath.tiltX((PI / 2).toFloat(), (PI / 2).toFloat()))
        assertEquals(90, PenMath.tiltY((PI / 2).toFloat(), (PI / 2).toFloat()))
        // 反方向是负分量。
        assertEquals(-90, PenMath.tiltX((PI / 2).toFloat(), PI.toFloat()))
    }

    @Test
    fun 倾斜夹到正负九十度() {
        // 120° 的倾斜在物理上不存在（笔杆翻过屏幕平面了），夹到 90。
        val tilt = (PI * 2 / 3).toFloat()
        assertEquals(90, PenMath.tiltX(tilt, 0f))
        assertEquals(-90, PenMath.tiltX(tilt, PI.toFloat()))
        assertEquals(0, PenMath.tiltX(Float.NaN, 0f))
        // 方向角是 NaN 时退化成沿 X 轴，至少不丢整笔。
        assertEquals(90, PenMath.tiltX((PI / 2).toFloat(), Float.NaN))
    }

    // ---- 旋转 ----

    @Test
    fun 旋转取模而不是夹取() {
        assertEquals(0, PenMath.rotationDegrees(0f))
        assertEquals(90, PenMath.rotationDegrees((PI / 2).toFloat()))
        assertEquals(180, PenMath.rotationDegrees(PI.toFloat()))
        // 转一整圈还是同一个朝向：360° 必须归一成 0。
        assertEquals(0, PenMath.rotationDegrees((2 * PI).toFloat()))
        // 负角度补到 0..359。
        assertEquals(270, PenMath.rotationDegrees((-PI / 2).toFloat()))
        assertEquals(0, PenMath.rotationDegrees(Float.NaN))
    }

    // ---- flags ----

    @Test
    fun 按钮与橡皮擦映射成协议flags() {
        assertEquals(0, PenMath.flags(eraser = false, primaryButton = false, secondaryButton = false))
        assertEquals(PenFlags.BARREL, PenMath.flags(false, true, false))
        assertEquals(PenFlags.BARREL, PenMath.flags(false, false, true))
        assertEquals(PenFlags.BARREL, PenMath.flags(false, true, true))
        // 橡皮擦同时置 ERASER 与 INVERTED：物理上就是把笔倒过来用。
        assertEquals(PenFlags.ERASER or PenFlags.INVERTED, PenMath.flags(true, false, false))
        assertEquals(
            PenFlags.ERASER or PenFlags.INVERTED or PenFlags.BARREL,
            PenMath.flags(true, false, true),
        )
    }

    // ---- 发送侧 ----

    @Test
    fun 开关关闭时笔事件不发送() {
        val sink = RecordingSink()
        val stream = PenStream(sink)
        assertFalse(stream.onSample(sample(), now = 0))
        assertTrue(sink.calls.isEmpty())
        stream.enabled = true
        assertTrue(stream.onSample(sample(phase = PenPhase.DOWN), now = 0))
        assertEquals(listOf(0), sink.calls.map { it.phase })
    }

    @Test
    fun 发送时换算字段并油过几何映射() {
        val sink = RecordingSink()
        val stream = PenStream(sink, geometry = ViewportGeometry(100, 100, 200, 200))
        stream.enabled = true
        stream.onSample(
            sample(
                phase = PenPhase.DOWN,
                x = 50f,
                y = 25f,
                pressure = 0.25f,
                tiltRadians = (PI / 2).toFloat(),
                orientationRadians = 0f,
                eraser = true,
                primaryButton = true,
            ),
            now = 0,
        )
        val call = sink.calls.single()
        assertEquals(PenPhase.DOWN.wire, call.phase)
        assertEquals(100, call.x)
        assertEquals(50, call.y)
        assertEquals(256, call.pressure)
        assertEquals(90, call.tiltX)
        assertEquals(0, call.tiltY)
        assertEquals(0, call.rotation)
        assertEquals(PenFlags.ERASER or PenFlags.INVERTED or PenFlags.BARREL, call.flags)
    }

    @Test
    fun 历史采样只计数() {
        val sink = RecordingSink()
        val stream = PenStream(sink)
        stream.enabled = true
        stream.onSample(sample(), now = 0, historySamples = 4)
        stream.onSample(sample(), now = 8, historySamples = 1)
        assertEquals(5, stream.droppedHistory)
        assertEquals(2, sink.calls.size)
    }

    // ---- 掌压抑制 ----

    @Test
    fun 笔活动后五百毫秒内手指被判定为掌压() {
        val palm = PalmGuard()
        // 从没用过笔：手指正常放行。
        assertFalse(palm.fingerBlocked(0))
        assertFalse(palm.fingerBlocked(1_000_000))
        palm.notePen(1_000)
        assertTrue(palm.fingerBlocked(1_000))
        assertTrue(palm.fingerBlocked(1_200))
        assertTrue(palm.fingerBlocked(1_499))
        // 恰好到窗口末尾就恢复。
        assertFalse(palm.fingerBlocked(1_500))
        // 时钟回退（测试注入/系统调整）不能把手指永久封死。
        assertFalse(palm.fingerBlocked(999))
    }

    @Test
    fun 笔一动就刷新掌压窗口() {
        val palm = PalmGuard(windowMs = 300)
        palm.notePen(1_000)
        // 1_250 时又有一笔：窗口从这一刻重新开始，不能被上一次的到期时间提前放行。
        palm.notePen(1_250)
        assertTrue(palm.fingerBlocked(1_400))
        assertTrue(palm.fingerBlocked(1_549))
        assertFalse(palm.fingerBlocked(1_550))
    }

    @Test
    fun 发送笔事件会刷新窗口() {
        val sink = RecordingSink()
        val palm = PalmGuard()
        val stream = PenStream(sink, palm = palm)
        stream.enabled = true
        stream.onSample(sample(), now = 5_000)
        assertTrue(palm.fingerBlocked(5_200))
        // 开关关着时不该刷新窗口：关掉笔透传后手指要能马上用。
        val offSink = RecordingSink()
        val offStream = PenStream(offSink, palm = palm)
        offStream.onSample(sample(), now = 6_000)
        assertFalse(palm.fingerBlocked(6_100))
    }
}
