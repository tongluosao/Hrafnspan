package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyboardFilterTest {
    @Test fun capturedDownRepeatAndUpAreConsumedTogether() {
        val filter = KeyboardFilter()
        var sends = 0
        fun event(down: Boolean, repeat: Int = 0) =
            filter.route(1, 61, 15, down, repeat) { sends++; true }

        assertTrue(event(true))
        assertTrue(event(true, 1))
        assertTrue(event(false))
        assertFalse(filter.draining)
        assertEquals(3, sends)
    }

    @Test fun aKeyThatStartedLocallyStaysLocalWhenCaptureStarts() {
        val filter = KeyboardFilter()
        assertFalse(filter.route(1, 61, 15, true, 0) { false })
        assertFalse(filter.route(1, 61, 15, true, 1) { error("local repeat forwarded") })
        assertFalse(filter.route(1, 61, 15, false, 0) { error("local release forwarded") })
    }

    @Test fun focusLossDrainsOldKeysEvenAfterTheSessionRegainsFocus() {
        val filter = KeyboardFilter()
        assertTrue(filter.route(1, 61, 15, true, 0) { true })
        filter.drain()
        assertTrue(filter.draining)
        assertTrue(filter.route(1, 61, 15, true, 1) { error("old repeat forwarded") })
        assertTrue(filter.route(1, 61, 15, false, 0) { error("old release forwarded") })
        assertFalse(filter.draining)
        assertTrue(filter.route(1, 61, 15, true, 0) { true })
        filter.removeDevice(1)
        assertFalse(filter.draining)
    }
}
