package com.hrafnspan.mobile

import org.junit.Assert.*
import org.junit.Test

class RemoteShortcutTest {
    @Test fun canonicalizes_modifiers_and_preserves_chord_order() {
        val chord = RemoteShortcut.parse(" shift + ctrl + k ")!!
        assertEquals("Ctrl+Shift+K", chord.label)
        assertArrayEquals(intArrayOf(0xa2, 0xa0, 0x4b), chord.virtualKeys())
        assertArrayEquals(intArrayOf(0x5b, 0x44), RemoteShortcut.parse("Win+D")!!.virtualKeys())
        assertTrue(RemoteShortcut.isExtended(0x5b))
        assertFalse(RemoteShortcut.isExtended(0xa2))
    }
    @Test fun validates_function_keys_duplicates_and_unknown_input() {
        assertEquals(0x87, RemoteShortcut.parse("F24")!!.keys.single())
        listOf("Ctrl+Ctrl+A", "A+Ctrl", "Ctrl+", "F25", "run calc", "Win+Unknown", "+A").forEach {
            assertNull(it, RemoteShortcut.parse(it))
        }
    }
}
