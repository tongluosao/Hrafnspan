package com.hrafnspan.mobile

/** Bounded shortcut grammar; no commands or scripts are evaluated. */
data class RemoteShortcut(val label: String, val keys: List<Int>) {
    fun virtualKeys(): IntArray = keys.toIntArray()

    companion object {
        private val modifiers = mapOf("CTRL" to ("Ctrl" to 0xa2), "ALT" to ("Alt" to 0xa4),
            "SHIFT" to ("Shift" to 0xa0), "WIN" to ("Win" to 0x5b))
        private val named = mapOf("ESC" to 0x1b, "TAB" to 9, "ENTER" to 13, "SPACE" to 32,
            "BACKSPACE" to 8, "DELETE" to 0x2e, "INSERT" to 0x2d, "HOME" to 0x24,
            "END" to 0x23, "PAGEUP" to 0x21, "PAGEDOWN" to 0x22, "LEFT" to 0x25,
            "UP" to 0x26, "RIGHT" to 0x27, "DOWN" to 0x28, "PRINTSCREEN" to 0x2c)

        @JvmStatic fun parse(raw: String): RemoteShortcut? {
            if (raw.length !in 1..64) return null
            val parts = raw.split('+').map { it.trim().uppercase(java.util.Locale.ROOT) }
            if (parts.size !in 1..5 || parts.any { it.isEmpty() }) return null
            val mods = parts.dropLast(1)
            if (mods.any { it !in modifiers } || mods.distinct().size != mods.size) return null
            val last = parts.last()
            val key = when {
                last.length == 1 && last[0] in 'A'..'Z' -> last[0].code
                last.length == 1 && last[0] in '0'..'9' -> last[0].code
                last.startsWith('F') -> last.drop(1).toIntOrNull()?.takeIf { it in 1..24 }?.let { 0x6f + it }
                else -> named[last]
            } ?: return null
            val canonical = listOf("CTRL", "ALT", "SHIFT", "WIN").filter { it in mods }
            val labels = canonical.map { modifiers.getValue(it).first } + when (last) {
                "ESC" -> "Esc"; "DELETE" -> "Delete"; "SPACE" -> "Space"
                else -> last
            }
            return RemoteShortcut(labels.joinToString("+"), canonical.map { modifiers.getValue(it).second } + key)
        }

        @JvmStatic fun isExtended(virtualKey: Int): Boolean = virtualKey in 0x21..0x2e || virtualKey in 0x5b..0x5c
    }
}
