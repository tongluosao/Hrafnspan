package com.hrafnspan.mobile

import org.junit.Assert.*
import org.junit.Test

class RemoteKeyRouterTest {
    @Test fun 两个键盘的同一修饰键由最后一个来源释放且忽略孤立抬起() {
        val sent = mutableListOf<Boolean>()
        val router = RemoteKeyRouter { down, _, _, _ -> sent.add(down); true }
        router.forward(1, 113, 29, 0xa2, false, true, 10, 0)
        router.forward(2, 113, 29, 0xa2, false, true, 11, 0)
        router.releaseDevice(1)
        assertEquals(listOf(true, true), sent)
        router.forward(2, 113, 0, 0xa2, false, false, 12, 0)
        router.forward(2, 29, 0, 65, false, false, 13, 0)
        router.releaseAll()
        assertEquals(listOf(true, true, false), sent)
    }

    @Test fun accessibility与Activity重复事件只发一次且长按保留() {
        val sent = mutableListOf<Boolean>()
        val router = RemoteKeyRouter { down, _, _, _ -> sent.add(down); true }
        assertTrue(router.forward(1, 29, 30, 65, false, true, 10, 0))
        assertTrue(router.forward(1, 29, 30, 65, false, true, 10, 0))
        assertTrue(router.forward(1, 29, 30, 65, false, true, 20, 1))
        assertTrue(router.forward(1, 29, 30, 65, false, false, 30, 0))
        router.releaseAll()
        assertEquals(listOf(true, true, false), sent)
    }

    @Test fun 拔掉一个键盘只释放属于它的按键并在失焦释放剩余修饰键() {
        val sent = mutableListOf<Pair<Boolean, Int>>()
        val router = RemoteKeyRouter { down, vk, _, _ -> sent.add(down to vk); true }
        router.forward(1, 113, 29, 0xa2, false, true, 10, 0)
        router.forward(2, 29, 30, 65, false, true, 11, 0)
        router.releaseDevice(2)
        assertEquals(listOf(true to 0xa2, true to 65, false to 65), sent)
        router.releaseAll()
        assertEquals(false to 0xa2, sent.last())
        val count = sent.size
        router.releaseAll()
        assertEquals(count, sent.size)
    }

    @Test fun 发送失败不吞本机事件或留下按键归属() {
        var attempts = 0
        val router = RemoteKeyRouter { _, _, _, _ -> attempts++; false }
        assertFalse(router.forward(1, 29, 30, 65, false, true, 10, 0))
        router.releaseAll()
        assertEquals(1, attempts)
    }
}
