package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 连接模式（配对 / 账号）：落盘、默认值，以及「只写一项设置」的边界。
 *
 * 模式只决定首页主入口与默认落地页；设备条目、配对码与对端指纹属于本地数据，
 * 切换模式时必须原样保留旧设置。
 */
class ConnectionModeTest {

    @Test
    fun 默认是配对模式() {
        val defaults = SettingsStore(MapPrefsStore()).load()
        assertEquals(SessionDefaults.CONNECTION_PAIR, defaults.connectionMode)
        assertEquals("配对模式", SessionDefaults.connectionModeLabel(defaults.connectionMode))
        assertFalse(SessionDefaults.landsOnAccount(defaults.connectionMode))
    }

    @Test
    fun 切到账号模式后能读回且键名固定() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setConnectionMode(SessionDefaults.CONNECTION_ACCOUNT)
        assertEquals(SessionDefaults.CONNECTION_ACCOUNT, SettingsStore(prefs).load().connectionMode)
        // 键名是契约：首页入口与文档都按这个字面量读；改名等于设置页变成摆设。
        assertEquals(SessionDefaults.CONNECTION_ACCOUNT, prefs.snapshot()["connection.mode"])
        assertEquals("账号模式", SessionDefaults.connectionModeLabel(SettingsStore(prefs).load().connectionMode))
        // 再切回去，读到的是新值而不是缓存。
        store.setConnectionMode(SessionDefaults.CONNECTION_PAIR)
        assertEquals(SessionDefaults.CONNECTION_PAIR, SettingsStore(prefs).load().connectionMode)
    }

    @Test
    fun 认不出来的模式与大小写都收敛到配对() {
        val prefs = MapPrefsStore(mapOf("connection.mode" to "relay"))
        assertEquals(SessionDefaults.CONNECTION_PAIR, SettingsStore(prefs).load().connectionMode)
        // 手改 SharedPreferences 写成大写/带空格也要认。
        prefs.putString("connection.mode", "  ACCOUNT ")
        assertEquals(SessionDefaults.CONNECTION_ACCOUNT, SettingsStore(prefs).load().connectionMode)
        // 坏值不会把默认落地页带进账号页。
        assertFalse(SessionDefaults.landsOnAccount("relay"))
    }

    @Test
    fun 默认落地页跟着模式走() {
        assertFalse(SessionDefaults.landsOnAccount(SessionDefaults.CONNECTION_PAIR))
        assertTrue(SessionDefaults.landsOnAccount(SessionDefaults.CONNECTION_ACCOUNT))
        // 已登录与否交给账号页自己判断：模式只决定「先落在哪一页」。
        assertEquals("配对模式", SessionDefaults.connectionModeLabel("pair"))
        assertEquals("账号模式", SessionDefaults.connectionModeLabel("account"))
    }

    @Test
    fun 恢复默认会把模式改回配对() {
        val prefs = MapPrefsStore(mapOf("connection.mode" to "account"))
        val store = SettingsStore(prefs)
        assertEquals(SessionDefaults.CONNECTION_ACCOUNT, store.load().connectionMode)
        val defaults = store.resetToDefaults()
        assertEquals(SessionDefaults.CONNECTION_PAIR, defaults.connectionMode)
        assertEquals(SessionDefaults.CONNECTION_PAIR, SettingsStore(prefs).load().connectionMode)
        assertEquals(SessionDefaults.CONNECTION_PAIR, prefs.snapshot()["connection.mode"])
    }

    /** 核心断言：切换模式不动设备条目、不动配对码、不动已信任的对端指纹。 */
    @Test
    fun 切换模式不动设备列表与对端指纹() {
        val prefs = MapPrefsStore()
        val devices = DeviceStore(prefs)
        val added = devices.add("书房电脑", "10.0.0.5:9700", 60, 8000, true, "246810")
        val id = added.single().id
        val trusted = devices.trust(id, "9F3A21B7C4D5E6F7", at = 1_700_000_000_000L)
        assertEquals("9f3a21b7c4d5e6f7", trusted.single().fingerprint)

        val beforeText = prefs.snapshot()["devices.v1"] as String
        SettingsStore(prefs).setConnectionMode(SessionDefaults.CONNECTION_ACCOUNT)

        // 设备表原文一字不改：条目、配对码、指纹、信任时间都在原处。
        assertEquals(beforeText, prefs.snapshot()["devices.v1"])
        val after = devices.load()
        assertEquals(trusted, after)
        assertEquals(1, after.size)
        assertEquals("246810", after.single().pair)
        assertEquals("9f3a21b7c4d5e6f7", after.single().fingerprint)
        assertEquals(1_700_000_000_000L, after.single().trustedAt)
    }

    /** 切换只写 connection.mode：其余设置键与设备表都不该被动到。 */
    @Test
    fun 切换模式只写一个键() {
        val prefs = MapPrefsStore()
        DeviceStore(prefs).add("书房电脑", "10.0.0.5:9700", 60, 8000, true)
        val store = SettingsStore(prefs)
        store.setTheme("dark")
        store.setFps(30)
        val before = prefs.snapshot()

        store.setConnectionMode(SessionDefaults.CONNECTION_ACCOUNT)
        val after = prefs.snapshot()

        val touched = (before.keys + after.keys).filter { before[it] != after[it] }.sorted()
        assertEquals(listOf("connection.mode"), touched)
        assertEquals("dark", after["theme.mode"])
        assertEquals(30, after["default_fps"])
        assertEquals(before["devices.v1"], after["devices.v1"])
    }

    @Test
    fun 模式不污染其余默认值() {
        val store = SettingsStore(MapPrefsStore())
        val base = store.load()
        store.setConnectionMode(SessionDefaults.CONNECTION_ACCOUNT)
        assertEquals(base.copy(connectionMode = SessionDefaults.CONNECTION_ACCOUNT), store.load())
    }
}
