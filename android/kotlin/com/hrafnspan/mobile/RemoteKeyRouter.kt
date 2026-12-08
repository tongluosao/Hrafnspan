package com.hrafnspan.mobile

/** One ownership table for Activity and accessibility input; it never records key content. */
class RemoteKeyRouter(private val sink: Sink) {
    fun interface Sink {
        fun send(down: Boolean, virtualKey: Int, scanCode: Int, extended: Boolean): Boolean
    }

    private data class Key(val device: Int, val code: Int)
    private data class Held(val virtualKey: Int, val scanCode: Int, val extended: Boolean)
    private data class Event(val key: Key, val scanCode: Int, val down: Boolean, val time: Long, val repeat: Int)
    private val held = linkedMapOf<Key, Held>()
    private val recent = linkedSetOf<Event>()

    fun alreadyForwarded(device: Int, code: Int, scanCode: Int, down: Boolean, time: Long, repeat: Int): Boolean =
        Event(Key(device, code), scanCode, down, time, repeat) in recent

    fun forward(device: Int, code: Int, scanCode: Int, virtualKey: Int, extended: Boolean,
                down: Boolean, time: Long, repeat: Int): Boolean {
        if (virtualKey == 0) return false
        val key = Key(device, code)
        val event = Event(key, scanCode, down, time, repeat)
        if (event in recent) return true
        if (down) {
            if (!sink.send(true, virtualKey, scanCode, extended)) return false
            held[key] = Held(virtualKey, scanCode, extended)
        } else {
            val owned = held[key]
            if (owned != null) {
                val anotherOwner = held.any { (other, value) -> other != key && value.virtualKey == owned.virtualKey }
                if (!anotherOwner && !sink.send(false, owned.virtualKey, owned.scanCode, owned.extended)) return false
                held.remove(key)
            }
        }
        recent.add(event)
        if (recent.size > 128) recent.remove(recent.first())
        return true
    }

    fun releaseDevice(device: Int) {
        val keys = held.filterKeys { it.device == device }
        keys.keys.forEach(held::remove)
        keys.values.distinctBy { it.virtualKey }.forEach { value ->
            if (held.values.none { it.virtualKey == value.virtualKey })
                sink.send(false, value.virtualKey, value.scanCode, value.extended)
        }
        recent.removeAll { it.key.device == device }
    }

    fun releaseAll() {
        held.values.toList().asReversed().distinctBy { it.virtualKey }.forEach { sink.send(false, it.virtualKey, it.scanCode, it.extended) }
        held.clear()
        recent.clear()
    }
}
