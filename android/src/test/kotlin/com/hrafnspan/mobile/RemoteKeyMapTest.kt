package com.hrafnspan.mobile

import android.view.KeyEvent
import org.junit.Assert.*
import org.junit.Test

class RemoteKeyMapTest {
    @Test fun unmappedPhysicalArrowsKeepWindowsExtendedScanCodes() {
        val arrows = listOf(103 to 0x26, 105 to 0x25, 106 to 0x27, 108 to 0x28)
        for ((scan, vk) in arrows) {
            val code = RemoteKeyMap.resolveKeyCode(KeyEvent.KEYCODE_UNKNOWN, scan)
            assertTrue(RemoteKeyMap.isArrow(code))
            assertTrue(RemoteKeyMap.extended(code))
            assertEquals(vk, RemoteKeyMap.virtualKey(code))
        }
        assertEquals(KeyEvent.KEYCODE_A, RemoteKeyMap.resolveKeyCode(KeyEvent.KEYCODE_A, 105))
    }

    @Test fun Linux扩展扫描码转换成Windows扫描码并保留左右修饰键() {
        assertEquals(0xa2, RemoteKeyMap.virtualKey(KeyEvent.KEYCODE_CTRL_LEFT))
        assertEquals(0xa3, RemoteKeyMap.virtualKey(KeyEvent.KEYCODE_CTRL_RIGHT))
        assertEquals(0x1d, RemoteKeyMap.scanCode(KeyEvent.KEYCODE_CTRL_RIGHT, 97))
        assertTrue(RemoteKeyMap.extended(KeyEvent.KEYCODE_CTRL_RIGHT))
        assertEquals(0x5c, RemoteKeyMap.virtualKey(KeyEvent.KEYCODE_META_RIGHT))
        assertEquals(0x5c, RemoteKeyMap.scanCode(KeyEvent.KEYCODE_META_RIGHT, 126))
        assertTrue(RemoteKeyMap.extended(KeyEvent.KEYCODE_META_RIGHT))
    }

    @Test fun 小键盘回车除号和功能键使用正确Windows编码() {
        assertEquals(0x1c, RemoteKeyMap.scanCode(KeyEvent.KEYCODE_NUMPAD_ENTER, 96))
        assertEquals(0x35, RemoteKeyMap.scanCode(KeyEvent.KEYCODE_NUMPAD_DIVIDE, 98))
        assertEquals(0x6f, RemoteKeyMap.virtualKey(KeyEvent.KEYCODE_NUMPAD_DIVIDE))
        assertEquals(0x7b, RemoteKeyMap.virtualKey(KeyEvent.KEYCODE_F12))
        assertEquals(0x4b, RemoteKeyMap.scanCode(KeyEvent.KEYCODE_DPAD_LEFT, 105))
        assertEquals(0, RemoteKeyMap.scanCode(KeyEvent.KEYCODE_MEDIA_PLAY_PAUSE, 164))
    }
}
