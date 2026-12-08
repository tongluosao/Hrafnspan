package com.hrafnspan.mobile

import org.junit.Assert.*
import org.junit.Test

class ResolutionOptionsTest {
    @Test fun 一级分辨率去重而二级刷新率只属于所选分辨率() {
        val rows = listOf("0\t1920\t1080\t60\t1", "0\t1920\t1080\t144\t0",
            "0\t1280\t720\t120\t0", "1\t1920\t1080\t240\t1")
        val choices = ResolutionChoice.listFor(rows, 0, 2560, 1600)
        val hd = choices.single { it.width == 1920 && it.height == 1080 }
        assertEquals(144, hd.refresh)
        assertTrue(hd.current)
        assertEquals(listOf(144, 60), ResolutionChoice.refreshRates(rows, hd))
        assertEquals(60, ResolutionChoice.originalMode(rows, 0)?.refresh)
        val native = choices.single { it.width == 2560 && it.height == 1600 }
        assertFalse(native.onHost)
        assertEquals(listOf(0), ResolutionChoice.refreshRates(rows, native))
        assertEquals(choices.size, choices.distinctBy { it.width to it.height }.size)
    }

    @Test fun 跟随本机保留完整模式而缺少刷新率时走虚拟屏() {
        val modes = listOf("0\t2560\t1600\t60\t0", "0\t2560\t1600\t120\t1", "0\t2560\t1600\t144\t0")
        fun follow(hz: Int) = ResolutionChoice.listFor(modes, 0, 2560, 1600, hz).single { it.controllerNative }
        assertTrue(follow(120).onHost)
        assertEquals(120, follow(120).refresh)
        assertFalse(follow(110).onHost)
        assertEquals(110, follow(110).refresh)
        assertEquals(120, ResolutionChoice.listFor(emptyList(), 0, 2560, 1600, 120).single { it.controllerNative }.refresh)
    }
}
