package com.hrafnspan.mobile

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class SessionReturnTouchGuardTest {
    @Test
    fun 手势从防误触期间开始时整段都被拦住() {
        SessionReturnTouchGuard.arm(1_000L, 1_200L)
        assertFalse(SessionReturnTouchGuard.blocks(999L))
        assertTrue(SessionReturnTouchGuard.blocks(1_000L))
        assertTrue(SessionReturnTouchGuard.blocks(1_699L))
        assertFalse(SessionReturnTouchGuard.blocks(1_700L))
    }
}
