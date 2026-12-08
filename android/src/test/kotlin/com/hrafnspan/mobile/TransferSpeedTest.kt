package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Test

class TransferSpeedTest {
    @Test
    fun belowOneKibIsHidden() {
        assertEquals("", TransferSpeed.format(0.0))
        assertEquals("", TransferSpeed.format(1023.0))
    }

    @Test
    fun kilobytesAreRounded() {
        assertEquals("  1 KB/s", TransferSpeed.format(1024.0))
        assertEquals("  512 KB/s", TransferSpeed.format(512 * 1024.0))
    }

    @Test
    fun megabytesKeepOneDecimal() {
        assertEquals("  1.0 MB/s", TransferSpeed.format(1048576.0))
        assertEquals("  23.5 MB/s", TransferSpeed.format(23.5 * 1048576.0))
    }

    @Test
    fun nanIsHidden() {
        assertEquals("", TransferSpeed.format(Double.NaN))
    }
}
