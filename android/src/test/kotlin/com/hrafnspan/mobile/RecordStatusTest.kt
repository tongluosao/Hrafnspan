package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Test

class RecordStatusTest {
    @Test
    fun underOneHourPadsMinutesAndSeconds() {
        assertEquals("00:12（含声音）", RecordStatus.caption(12, true))
        assertEquals("00:12", RecordStatus.caption(12, false))
    }

    @Test
    fun overOneHourKeepsHours() {
        assertEquals("1:01:01（含声音）", RecordStatus.caption(3661, true))
        assertEquals("1:01:01", RecordStatus.caption(3661, false))
    }

    @Test
    fun negativeClampsToZero() {
        assertEquals("00:00", RecordStatus.caption(-5, false))
    }
}
