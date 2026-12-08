package com.hrafnspan.mobile

/** Keep the local and remote copies of each physical key sequence separate. */
internal class KeyboardFilter {
    private data class Key(val device: Int, val code: Int, val scan: Int)
    private val claimed = mutableMapOf<Key, Boolean>()

    val draining: Boolean get() = claimed.isNotEmpty()

    fun route(
        device: Int, code: Int, scan: Int, down: Boolean, repeat: Int, forward: () -> Boolean,
    ): Boolean {
        val key = Key(device, code, scan)
        if (!down) {
            val active = claimed.remove(key) ?: return false
            if (active) forward()
            return true
        }
        val active = claimed[key]
        if (active != null) {
            if (active && !forward()) claimed[key] = false
            return true
        }
        if (repeat != 0 || !forward()) return false
        claimed[key] = true
        return true
    }

    fun removeDevice(device: Int) {
        claimed.keys.removeAll { it.device == device }
    }

    fun drain() {
        claimed.entries.forEach { it.setValue(false) }
    }
}
