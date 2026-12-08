package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** 设置项的读写与旧值兼容。 */
class SettingsStoreTest {
    @Test
    fun 公网打洞默认关闭且恢复默认后关闭() {
        val prefs = MapPrefsStore()
        val settings = SettingsStore(prefs)
        assertFalse(settings.load().punchOnly)
        settings.setPunchOnly(true)
        assertTrue(SettingsStore(prefs).load().punchOnly)
        settings.resetToDefaults()
        assertFalse(SettingsStore(prefs).load().punchOnly)
    }

    @Test
    fun 空配置读出出厂默认() {
        val defaults = SettingsStore(MapPrefsStore()).load()
        assertEquals(SessionDefaults.DEFAULTS, defaults)
        assertEquals(60, defaults.fps)
        assertEquals(8000, defaults.kbps)
        assertTrue(defaults.tls)
    }

    @Test
    fun 写入后能原样读回() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setFps(30)
        store.setKbps(4000)
        store.setTls(false)
        store.setAudioOn(false)
        store.setMicOn(true)
        store.setClipboardSync(false)
        val loaded = SettingsStore(prefs).load()
        assertEquals(30, loaded.fps)
        assertEquals(4000, loaded.kbps)
        assertFalse(loaded.tls)
        assertFalse(loaded.audioOn)
        assertTrue(loaded.micOn)
        assertFalse(loaded.clipboardSync)
    }

    @Test
    fun 旧版last键被当作回退值() {
        val prefs = MapPrefsStore(
            mapOf(
                "last_fps" to 30,
                "last_kbps" to 12000,
                "last_tls" to false,
            ),
        )
        val loaded = SettingsStore(prefs).load()
        assertEquals(30, loaded.fps)
        assertEquals(12000, loaded.kbps)
        assertFalse(loaded.tls)
    }

    @Test
    fun 新键优先于旧键() {
        val prefs = MapPrefsStore(mapOf("last_fps" to 30, "default_fps" to 120))
        assertEquals(120, SettingsStore(prefs).load().fps)
    }

    @Test
    fun 越界数值写入时被夹住() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setFps(1)
        store.setKbps(999_999)
        assertEquals(SessionDefaults.MIN_FPS, store.load().fps)
        assertEquals(SessionDefaults.MAX_KBPS, store.load().kbps)
        // 读到的旧值同样要夹：手改 SharedPreferences 也不该把编码器搞崩。
        prefs.putInt(SettingsStore.KEY_FPS, 9999)
        assertEquals(SessionDefaults.MAX_FPS, store.load().fps)
    }

    @Test
    fun 解码方式落盘并能读回() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        assertEquals(SessionDefaults.DECODER_HARDWARE, store.load().decoder)
        store.setDecoder("software")
        assertEquals("software", SettingsStore(prefs).load().decoder)
        // 手改 SharedPreferences 塞进怪值也要收敛，不能把会话页的解码器选崩。
        prefs.putString(SettingsStore.KEY_DECODER, "tensor-core")
        assertEquals(SessionDefaults.DECODER_HARDWARE, store.load().decoder)
    }

    @Test
    fun 与会话页共享三个开关的键名() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setMicOn(true)
        store.setAudioOn(false)
        store.setClipboardSync(false)
        // MainActivity 读的就是这三个字面量键，改名会让设置页变成摆设。
        assertEquals(true, prefs.snapshot()["mic.on"])
        assertEquals(false, prefs.snapshot()["sound.on"])
        assertEquals(false, prefs.snapshot()["clipboard.sync"])
    }

    @Test
    fun 默认端口落盘且越界回退到默认值() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        assertEquals(9700, SessionDefaults.DEFAULT_PORT)
        assertEquals(SessionDefaults.DEFAULT_PORT, store.load().port)
        store.setPort(9500)
        assertEquals(9500, SettingsStore(prefs).load().port)
        // 0 / 70000 这类值不该进 Socket：一律回默认端口。
        store.setPort(0)
        assertEquals(SessionDefaults.DEFAULT_PORT, store.load().port)
        store.setPort(70000)
        assertEquals(SessionDefaults.DEFAULT_PORT, store.load().port)
        // 手改 SharedPreferences 塞进脏值也要收敛。
        prefs.putInt(SettingsStore.KEY_PORT, -1)
        assertEquals(SessionDefaults.DEFAULT_PORT, store.load().port)
    }

    @Test
    fun 恢复默认会清掉旧键() {
        val prefs = MapPrefsStore(
            mapOf(
                "last_fps" to 30,
                "last_kbps" to 12000,
                "last_tls" to false,
                "mic.on" to true,
                "sound.on" to false,
            ),
        )
        val store = SettingsStore(prefs)
        val defaults = store.resetToDefaults()
        assertEquals(SessionDefaults.DEFAULTS, defaults)
        assertNull(prefs.snapshot()["last_fps"])
        assertNull(prefs.snapshot()["last_kbps"])
        assertNull(prefs.snapshot()["last_tls"])
        assertEquals(SessionDefaults.DEFAULTS, store.load())
        assertEquals(SessionDefaults.DEFAULT_PORT, store.load().port)
    }

    @Test
    fun 断线自动重连默认开且落盘能读回() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        assertTrue(store.load().autoReconnect)
        store.setAutoReconnect(false)
        assertFalse(SettingsStore(prefs).load().autoReconnect)
        // MainActivity 读的是这个字面量键；改名会让开关变成摆设。
        assertEquals(false, prefs.snapshot()["reconnect.auto"])
        store.setAutoReconnect(true)
        assertTrue(SettingsStore(prefs).load().autoReconnect)
    }

    @Test
    fun 恢复默认会把自动重连改回开() {
        val prefs = MapPrefsStore(mapOf("reconnect.auto" to false))
        val store = SettingsStore(prefs)
        assertFalse(store.load().autoReconnect)
        val defaults = store.resetToDefaults()
        assertTrue(defaults.autoReconnect)
        assertTrue(SettingsStore(prefs).load().autoReconnect)
    }

    @Test
    fun 外观落盘并能读回来() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        assertEquals(SessionDefaults.THEME_SYSTEM, store.load().theme)
        store.setTheme("dark")
        assertEquals(SessionDefaults.THEME_DARK, store.load().theme)
        // 乱写的值不该把界面搞成随机配色。
        store.setTheme("rainbow")
        assertEquals(SessionDefaults.THEME_SYSTEM, store.load().theme)
    }

    @Test
    fun 原始触摸与手写笔默认关且落盘能读回() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        // 默认关：新加的采集路径不能因为升级就改变用户已经习惯了的手感。
        assertFalse(store.load().rawTouch)
        assertFalse(store.load().stylusPassthrough)
        store.setRawTouch(true)
        store.setStylusPassthrough(true)
        assertTrue(SettingsStore(prefs).load().rawTouch)
        assertTrue(SettingsStore(prefs).load().stylusPassthrough)
        // 键名是契约：采集器与设置页都读这两个字面量键。
        assertEquals(true, prefs.snapshot()["raw.touch"])
        assertEquals(true, prefs.snapshot()["stylus.passthrough"])
        store.setRawTouch(false)
        assertFalse(SettingsStore(prefs).load().rawTouch)
    }

    @Test
    fun 打洞地址与探测结果落盘并能读回() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        assertEquals(emptyList<String>(), store.load().punchExtra)
        assertEquals("", store.load().probeAddr)
        assertEquals(0L, store.load().probeAt)

        store.setPunchExtra(listOf("203.0.113.7", "2408:8207::1"))
        assertEquals(listOf("203.0.113.7", "2408:8207::1"), SettingsStore(prefs).load().punchExtra)
        // 键名与格式是契约：Rust 侧按同一份 JSON 读 punch.extra。
        assertEquals("[\"203.0.113.7\",\"2408:8207::1\"]", prefs.snapshot()["punch.extra"])

        val at = 1_764_000_000_000L
        store.setProbe("183.134.225.13:6123", at)
        assertEquals("183.134.225.13:6123", SettingsStore(prefs).load().probeAddr)
        assertEquals(at, SettingsStore(prefs).load().probeAt)
        // 时间按字符串存（PrefsStore 没有长整型口），但读回来必须是 long。
        assertEquals(at.toString(), prefs.snapshot()["punch.probe.at"])

        // 手改 SharedPreferences 塞脏值：读的时候过滤，不能崩、也不能把带端口的旧值当候选。
        prefs.putString(SettingsStore.KEY_PUNCH_EXTRA, "[\"1.2.3.4\",\"1.2.3.4:80\"]")
        assertEquals(listOf("1.2.3.4"), store.load().punchExtra)
        prefs.putString(SettingsStore.KEY_PUNCH_EXTRA, "not json")
        assertEquals(emptyList<String>(), store.load().punchExtra)
        prefs.putString(SettingsStore.KEY_PUNCH_PROBE_AT, "yesterday")
        assertEquals(0L, store.load().probeAt)
    }

    @Test
    fun 打洞地址写入时去重并截到六条() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setPunchExtra(listOf("1.2.3.4", "1.2.3.4", "001.002.003.004"))
        assertEquals(listOf("1.2.3.4"), store.load().punchExtra)
        val eight = (1..8).map { "10.0.0." + it }
        store.setPunchExtra(eight)
        assertEquals(SessionDefaults.PUNCH_MAX, store.load().punchExtra.size)
        assertEquals("10.0.0.1", store.load().punchExtra.first())
    }

    @Test
    fun 恢复默认会把两个采集开关关掉() {
        val prefs = MapPrefsStore(mapOf("raw.touch" to true, "stylus.passthrough" to true))
        val store = SettingsStore(prefs)
        assertTrue(store.load().rawTouch)
        assertTrue(store.load().stylusPassthrough)
        val defaults = store.resetToDefaults()
        assertFalse(defaults.rawTouch)
        assertFalse(defaults.stylusPassthrough)
        assertFalse(SettingsStore(prefs).load().rawTouch)
        assertFalse(SettingsStore(prefs).load().stylusPassthrough)
    }
}
