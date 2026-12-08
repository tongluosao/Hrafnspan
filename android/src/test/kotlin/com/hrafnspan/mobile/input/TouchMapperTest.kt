package com.hrafnspan.mobile.input

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TouchMapperTest {
    private class Recorder : TouchMapper.Sink {
        val events = mutableListOf<String>()
        override fun moveTo(x: Int, y: Int) { events += "moveTo($x,$y)" }
        override fun moveBy(dx: Int, dy: Int) { events += "moveBy($dx,$dy)" }
        override fun button(button: Int, down: Boolean) { events += "button($button," + (if (down) "down" else "up") + ")" }
        override fun wheel(notches: Int, horizontal: Boolean, ctrl: Boolean) {
            events += "wheel(" + notches + "," + (if (horizontal) "h" else "v") + "," + (if (ctrl) "ctrl" else "-") + ")"
        }
    }

    private fun mapper(rec: Recorder, mode: TouchMapper.Mode): TouchMapper {
        val m = TouchMapper(rec)
        m.mode = mode
        return m
    }

    @Test
    fun directTapIsLeftClick() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(100, 200, 0)
        m.onUp(100, 200, 60)
        assertEquals(listOf("moveTo(100,200)", "button(0,down)", "moveTo(100,200)", "button(0,up)"), rec.events)
    }

    @Test
    fun directDragKeepsLeftButtonDown() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(10, 10, 0)
        m.onMove(40, 30, 16)
        m.onMove(70, 50, 32)
        m.onUp(70, 50, 200)
        assertEquals("button(0,up)", rec.events.last())
        assertTrue(rec.events.contains("moveTo(40,30)"))
        assertTrue(rec.events.contains("moveTo(70,50)"))
    }

    @Test
    fun directLongPressSendsRightClickAndNoExtraLeftUp() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(5, 5, 0)
        m.onLongPress(600)
        m.onUp(5, 5, 700)
        assertEquals(listOf("moveTo(5,5)", "button(0,down)", "button(0,up)", "button(1,down)", "button(1,up)"), rec.events)
    }

    @Test
    fun directLongPressIsSuppressedAfterMoving() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(0, 0, 0)
        m.onMove(100, 0, 100)
        m.onLongPress(600)
        assertFalse(rec.events.any { it.startsWith("button(1") })
    }

    @Test
    fun directTwoFingerScrollEmitsWheel() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(100, 100, 0)
        m.onSecondDown(100, 100, 200, 100, 10)
        m.onTwoMove(100, 60, 200, 60)
        m.onTwoMove(100, 20, 200, 20)
        assertTrue(rec.events.any { it.startsWith("wheel(1,v") })
    }

    @Test
    fun pinchEmitsCtrlWheel() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(100, 100, 0)
        m.onSecondDown(100, 100, 200, 100, 10)
        m.onTwoMove(100, 100, 260, 100)
        assertTrue(rec.events.any { it == "wheel(-1,v,ctrl)" || it == "wheel(1,v,ctrl)" })
    }

    @Test
    fun touchpadTapClicksWithoutMovingCursor() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.TOUCHPAD)
        m.onDown(10, 10, 0)
        m.onUp(10, 12, 80)
        assertEquals(listOf("button(0,down)", "button(0,up)"), rec.events)
    }

    @Test
    fun touchpadMoveEmitsRelativeDeltas() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.TOUCHPAD)
        m.onDown(10, 10, 0)
        m.onMove(30, 40, 16)
        assertTrue(rec.events.any { it.startsWith("moveBy(") })
        assertFalse(rec.events.any { it.startsWith("button(") })
    }

    @Test
    fun touchpadDoubleTapClicksTwice() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.TOUCHPAD)
        m.onDown(10, 10, 0); m.onUp(10, 10, 60)
        m.onDown(11, 11, 200); m.onUp(11, 11, 250)
        assertEquals(4, rec.events.count { it.startsWith("button(0") })
    }

    @Test
    fun touchpadLongPressSendsRightClick() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.TOUCHPAD)
        m.onDown(10, 10, 0)
        m.onLongPress(600)
        m.onUp(10, 10, 700)
        assertEquals(listOf("button(1,down)", "button(1,up)"), rec.events)
    }

    @Test
    fun touchpadTwoFingerTapSendsRightClick() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.TOUCHPAD)
        m.onDown(10, 10, 0)
        m.onSecondDown(10, 10, 60, 10, 30)
        m.onSecondUp(120)
        assertTrue(rec.events.contains("button(1,down)"))
    }

    @Test
    fun flingContinuesAfterTwoFingerUpThenStops() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(100, 100, 0)
        m.onSecondDown(100, 100, 200, 100, 0)
        m.onTwoMove(100, 40, 200, 40)
        m.onTwoMove(100, 0, 200, 0)
        val before = rec.events.count { it.startsWith("wheel(") }
        m.onSecondUp(40)
        var now = 40L
        repeat(60) { now += 16; m.onTick(now) }
        val after = rec.events.count { it.startsWith("wheel(") }
        assertTrue("惯性应继续发滚轮事件（before=$before after=$after）", after > before)
        val settled = rec.events.size
        now += 2000; m.onTick(now)
        assertEquals(settled, rec.events.size)
    }

    @Test
    fun switchingModeReleasesHeldButtons() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(1, 1, 0)
        m.mode = TouchMapper.Mode.TOUCHPAD
        assertTrue(rec.events.contains("button(0,up)"))
    }

    @Test
    fun externalWheelAxisIsForwarded() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onWheelAxis(2, horizontal = false)
        assertEquals(listOf("wheel(2,v,-)"), rec.events)
    }

    @Test
    fun hoverMoveDoesNotFightActiveTouch() {
        val rec = Recorder()
        val m = mapper(rec, TouchMapper.Mode.DIRECT)
        m.onDown(5, 5, 0)
        val before = rec.events.size
        m.onHoverMove(9, 9)
        assertEquals(before, rec.events.size)
    }
}
