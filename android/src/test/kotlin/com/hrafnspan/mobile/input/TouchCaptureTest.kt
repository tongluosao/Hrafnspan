package com.hrafnspan.mobile.input

import com.hrafnspan.mobile.MapPrefsStore
import com.hrafnspan.mobile.SettingsStore
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 原始触摸的纯逻辑单测：打包布局、阶段选择、坐标换算、开关与掌压抑制。
 *
 * 这些全部不碰 MotionEvent——采集器之外的部分必须在 JVM 上就能钉死，
 * 否则每次改一行打包代码都要上真机点屏幕。
 */
class TouchCaptureTest {

    private class RecordingSink : TouchStream.Sink {
        val sent = ArrayList<Pair<TouchPhase, List<TouchPoint>>>()
        var result = true

        override fun touch(phase: TouchPhase, points: List<TouchPoint>): Boolean {
            sent.add(phase to points)
            return result
        }
    }

    private class RecordingPenSink : PenStream.Sink {
        val calls = ArrayList<List<Int>>()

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
            calls.add(listOf(phase.wire, x, y, pressure, tiltX, tiltY, rotation, flags))
            return true
        }
    }

    private fun pointer(id: Int, x: Float, y: Float, toolMajor: Float = 0f) =
        RawPointer(id = id, x = x, y = y, toolMajor = toolMajor)

    // ---- 打包布局 ----

    @Test
    fun 触点打包是二十字节且字段落在固定偏移() {
        assertEquals(20, TouchPacket.BYTES_PER_POINT)
        assertEquals(10, TouchPacket.MAX_POINTS)
        val bytes = TouchPacket.pack(listOf(TouchPoint(3, -12, 34, 5, 6)))
        assertEquals(20, bytes.size)
        assertEquals(3, bytes[0].toInt() and 0xFF)
        // 1..3 是保留对齐字节，必须写 0（Rust 侧只跳过，但 hex dump 要能读）。
        assertEquals(listOf(0, 0, 0), (1..3).map { bytes[it].toInt() })
        // 小端：-12 = 0xFFFFFFF4，34 = 0x22。
        assertEquals(listOf(0xF4, 0xFF, 0xFF, 0xFF), (4..7).map { bytes[it].toInt() and 0xFF })
        assertEquals(listOf(0x22, 0x00, 0x00, 0x00), (8..11).map { bytes[it].toInt() and 0xFF })
        assertEquals(5, readInt(bytes, 12))
        assertEquals(6, readInt(bytes, 16))
    }

    @Test
    fun 打包与解析能原样往返() {
        val points = listOf(
            TouchPoint(0, 0, 0, 0, 0),
            TouchPoint(255, Int.MIN_VALUE, Int.MAX_VALUE, 0xFFFF, 1),
            TouchPoint(7, -1, -2, 3, 4),
        )
        assertEquals(points, TouchPacket.unpack(TouchPacket.pack(points)))
        // 带 offset 解析：调用方复用的缓冲区未必从 0 开始。
        val padded = ByteArray(4) + TouchPacket.pack(points)
        assertEquals(points, TouchPacket.unpack(padded, offset = 4))
        assertEquals(points.subList(0, 1), TouchPacket.unpack(padded, offset = 4, length = 20))
    }

    @Test
    fun 超出手指上限的触点按十根截断() {
        val twelve = (0 until 12).map { TouchPoint(it, it, it, 0, 0) }
        val bytes = TouchPacket.pack(twelve)
        assertEquals(10 * TouchPacket.BYTES_PER_POINT, bytes.size)
        val parsed = TouchPacket.unpack(bytes)
        assertEquals(10, parsed.size)
        assertEquals((0 until 10).toList(), parsed.map { it.id })
    }

    @Test(expected = IllegalArgumentException::class)
    fun 长度不是二十的整数倍直接拒绝解析() {
        TouchPacket.unpack(ByteArray(21))
    }

    private fun readInt(bytes: ByteArray, offset: Int): Int =
        (bytes[offset].toInt() and 0xFF) or
            ((bytes[offset + 1].toInt() and 0xFF) shl 8) or
            ((bytes[offset + 2].toInt() and 0xFF) shl 16) or
            ((bytes[offset + 3].toInt() and 0xFF) shl 24)

    // ---- 阶段选择 ----

    @Test
    fun 按下只带新增的那一根手指() {
        val a = pointer(0, 10f, 10f)
        val b = pointer(1, 20f, 20f)
        val down = TouchPhases.select(TouchAction.DOWN, 0, listOf(a, b))!!
        assertEquals(TouchPhase.START, down.phase)
        assertEquals(listOf(0), down.pointers.map { it.id })
        val second = TouchPhases.select(TouchAction.POINTER_DOWN, 1, listOf(a, b))!!
        assertEquals(TouchPhase.START, second.phase)
        assertEquals(listOf(1), second.pointers.map { it.id })
    }

    @Test
    fun 移动带全部手指() {
        val batch = TouchPhases.select(TouchAction.MOVE, -1, listOf(pointer(0, 1f, 1f), pointer(1, 2f, 2f)))!!
        assertEquals(TouchPhase.MOVE, batch.phase)
        assertEquals(listOf(0, 1), batch.pointers.map { it.id })
    }

    @Test
    fun 抬起一根手指不能结束整组() {
        val a = pointer(0, 1f, 1f)
        val b = pointer(1, 2f, 2f)
        val up = TouchPhases.select(TouchAction.POINTER_UP, 1, listOf(a, b))!!
        assertEquals(TouchPhase.END, up.phase)
        // 只带抬起的那一根：其余手指还在屏幕上，整组不能结束。
        assertEquals(listOf(1), up.pointers.map { it.id })
        val last = TouchPhases.select(TouchAction.UP, 0, listOf(a))!!
        assertEquals(TouchPhase.END, last.phase)
        assertEquals(listOf(0), last.pointers.map { it.id })
    }

    @Test
    fun 取消把整组触点一起交出去() {
        val batch = TouchPhases.select(
            TouchAction.CANCEL,
            -1,
            listOf(pointer(0, 1f, 1f), pointer(1, 2f, 2f), pointer(2, 3f, 3f)),
        )!!
        assertEquals(TouchPhase.CANCEL, batch.phase)
        assertEquals(3, batch.pointers.size)
    }

    @Test
    fun 找不到受影响触点或没有触点时不发批次() {
        assertNull(TouchPhases.select(TouchAction.POINTER_UP, 9, listOf(pointer(0, 1f, 1f))))
        assertNull(TouchPhases.select(TouchAction.MOVE, -1, emptyList()))
        assertNull(TouchPhases.select(TouchAction.POINTER_DOWN, 5, emptyList()))
    }

    // ---- 坐标换算 ----

    @Test
    fun 视口换算与主界面同比例并夹进画面() {
        val geometry = ViewportGeometry(viewWidth = 1000, viewHeight = 500, remoteWidth = 2000, remoteHeight = 1000)
        assertEquals(1000, geometry.x(500f))
        assertEquals(500, geometry.y(250f))
        // 四舍五入而不是截断：斜向移动时截断会稳定偏 1 像素。
        assertEquals(1, geometry.x(0.6f))
        // 越界夹进画面：被控端不该收到负坐标或远端尺寸之外的坐标。
        assertEquals(0, geometry.x(-500f))
        assertEquals(1999, geometry.x(9999f))
        assertEquals(999, geometry.y(9999f))
        // 尺寸还没量出来时退化成恒等映射，但仍不许出负数。
        val degenerate = ViewportGeometry(0, 0, 0, 0)
        assertEquals(7, degenerate.x(7f))
        assertEquals(0, degenerate.x(-3f))
    }

    // ---- 发送侧 ----

    @Test
    fun 开关关闭时一个批次都不发() {
        val sink = RecordingSink()
        val stream = TouchStream(sink)
        val batch = TouchBatch(TouchPhase.START, listOf(pointer(0, 1f, 2f)))
        assertFalse(stream.onBatch(batch, now = 1000))
        assertTrue(sink.sent.isEmpty())
        stream.enabled = true
        assertTrue(stream.onBatch(batch, now = 1000))
        assertEquals(1, sink.sent.size)
        assertEquals(TouchPhase.START, sink.sent[0].first)
    }

    @Test
    fun 半径取长轴一半且脏值填零() {
        val sink = RecordingSink()
        val stream = TouchStream(sink)
        stream.enabled = true
        stream.onBatch(
            TouchBatch(
                TouchPhase.MOVE,
                listOf(pointer(0, 1f, 1f, toolMajor = 24f), pointer(1, 2f, 2f, toolMajor = 0f), pointer(2, 3f, 3f, toolMajor = Float.NaN)),
            ),
            now = 0,
        )
        val points = sink.sent[0].second
        assertEquals(12, points[0].radiusX)
        assertEquals(12, points[0].radiusY)
        assertEquals(0, points[1].radiusX)
        assertEquals(0, points[2].radiusX)
    }

    @Test
    fun 掌压窗口内丢弃手指且计入诊断() {
        val sink = RecordingSink()
        val palm = PalmGuard()
        val stream = TouchStream(sink, palm = palm)
        stream.enabled = true
        val batch = TouchBatch(TouchPhase.MOVE, listOf(pointer(0, 1f, 1f)))
        palm.notePen(1_000)
        assertFalse(stream.onBatch(batch, now = 1_200))
        assertEquals(1, stream.droppedByPalm)
        assertTrue(sink.sent.isEmpty())
        // 窗口是 500 ms：恰好 500 ms 时恢复（避免抬笔后掌根补一批触摸）。
        assertTrue(stream.onBatch(batch, now = 1_500))
        assertEquals(1, stream.droppedByPalm)
        assertEquals(1, sink.sent.size)
    }

    @Test
    fun 抑制窗口过后第一根手指立刻恢复() {
        val sink = RecordingSink()
        val palm = PalmGuard(windowMs = 500)
        val stream = TouchStream(sink, palm = palm)
        stream.enabled = true
        val batch = TouchBatch(TouchPhase.MOVE, listOf(pointer(0, 5f, 5f)))
        palm.notePen(2_000)
        // 窗口内：连第一根手指都不发。
        assertFalse(stream.onBatch(batch, now = 2_499))
        assertEquals(1, stream.droppedByPalm)
        assertTrue(sink.sent.isEmpty())
        // 窗口过后的第一根手指必须立刻发出去：500 ms 是延迟，不是永久静音。
        assertTrue(stream.onBatch(batch, now = 2_500))
        assertEquals(1, sink.sent.size)
        assertEquals(1, stream.droppedByPalm)
        // 之后连续事件都正常，不会再被历史窗口挡住。
        assertTrue(stream.onBatch(batch, now = 2_516))
        assertEquals(2, sink.sent.size)
    }

    @Test
    fun 历史采样只计数不逐点发() {
        val sink = RecordingSink()
        val stream = TouchStream(sink)
        stream.enabled = true
        val batch = TouchBatch(TouchPhase.MOVE, listOf(pointer(0, 1f, 1f)))
        stream.onBatch(batch, now = 0, historySamples = 3)
        stream.onBatch(batch, now = 16, historySamples = 2)
        assertEquals(5, stream.droppedHistory)
        // 每帧仍然只发一批：限速的关键是「一次回调一批」。
        assertEquals(2, sink.sent.size)
    }

    // ---- 开关接线 ----

    @Test
    fun 两个采集开关默认关且由设置项驱动() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        val touch = TouchCapture(TouchStream(RecordingSink()))
        val pen = PenCapture(PenStream(RecordingPenSink()))
        CaptureSwitches.apply(store, touch, pen)
        assertFalse(touch.enabled)
        assertFalse(pen.enabled)
        store.setRawTouch(true)
        store.setStylusPassthrough(true)
        CaptureSwitches.apply(store, touch, pen)
        assertTrue(touch.enabled)
        assertTrue(pen.enabled)
        // 键名是契约：改了就等于开关失效。
        assertEquals(true, prefs.snapshot()["raw.touch"])
        assertEquals(true, prefs.snapshot()["stylus.passthrough"])
    }
}
