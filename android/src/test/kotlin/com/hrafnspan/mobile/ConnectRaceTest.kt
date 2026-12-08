package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 连接策略：三档的落盘、默认值，以及「档位 → 下发三元组」的对应关系。
 *
 * 为什么单测盯的是三元组而不是"能不能连上"：下发参数错了有两种表现，而且都不好查——
 * 档位没变（值写错）、或档位变了但带着上一档的间隔（只发 mode 不发 stagger）。
 * 把 (mode, max, stagger) 三件事钉住，就同时挡住了这两种。
 */
class ConnectRaceTest {

    @Test
    fun 默认档是错峰且参数与Rust默认值一致() {
        val defaults = SettingsStore(MapPrefsStore()).load()
        assertEquals(SessionDefaults.RACE_STAGGER, defaults.connectRace)
        // 与 crates/hrafnspan-client/src/race.rs 的 RacePolicy::default() 同值：
        // 手机侧下发的是全量三元组，这三个数一旦和 Rust 默认值分叉，
        // "改一档再改回来"就会把错峰间隔悄悄改掉。
        assertEquals(ConnectRace.Plan(2, 3, 250), ConnectRace.plan(defaults.connectRace))
        assertEquals("错峰（默认）", SessionDefaults.connectRaceLabel(defaults.connectRace))
    }

    @Test
    fun 三档各自的下发参数() {
        // mode：0=serial 1=parallel 2=stagger（与 orm_set_connect_race 逐值对应）。
        assertEquals(ConnectRace.Plan(2, 3, 250), ConnectRace.plan(SessionDefaults.RACE_STAGGER))
        assertEquals(ConnectRace.Plan(1, 3, 0), ConnectRace.plan(SessionDefaults.RACE_PARALLEL))
        assertEquals(ConnectRace.Plan(0, 1, 0), ConnectRace.plan(SessionDefaults.RACE_SERIAL))
        // 参数必须落在 Rust 侧接受的范围里，否则 orm_set_connect_race 直接回 -1。
        for (policy in listOf(
            SessionDefaults.RACE_STAGGER,
            SessionDefaults.RACE_PARALLEL,
            SessionDefaults.RACE_SERIAL,
        )) {
            val plan = ConnectRace.plan(policy)
            assertTrue("mode 越界：" + plan, plan.mode in 0..2)
            assertTrue("maxParallel 越界：" + plan, plan.maxParallel in 1..8)
            assertTrue("staggerMs 越界：" + plan, plan.staggerMs in 0..5_000)
        }
    }

    /** 从串行切回错峰必须把 250ms/3 条给回来，不能残留串行的 1 条。 */
    @Test
    fun 切回错峰不残留上一档的参数() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setConnectRace(SessionDefaults.RACE_SERIAL)
        assertEquals(ConnectRace.Plan(0, 1, 0), ConnectRace.plan(SettingsStore(prefs).load().connectRace))
        store.setConnectRace(SessionDefaults.RACE_STAGGER)
        assertEquals(
            ConnectRace.Plan(2, 3, 250),
            ConnectRace.plan(SettingsStore(prefs).load().connectRace),
        )
    }

    @Test
    fun 档位落盘且键名固定() {
        val prefs = MapPrefsStore()
        val store = SettingsStore(prefs)
        store.setConnectRace(SessionDefaults.RACE_PARALLEL)
        assertEquals(SessionDefaults.RACE_PARALLEL, SettingsStore(prefs).load().connectRace)
        // 键名是契约：启动路径与文档都按这个字面量读；改名等于设置页变成摆设。
        assertEquals(SessionDefaults.RACE_PARALLEL, prefs.snapshot()["connect.race"])
        store.setConnectRace(SessionDefaults.RACE_SERIAL)
        assertEquals(SessionDefaults.RACE_SERIAL, SettingsStore(prefs).load().connectRace)
    }

    @Test
    fun 认不出来的写法与大小写都收敛到错峰() {
        val prefs = MapPrefsStore(mapOf("connect.race" to "tensor-core"))
        assertEquals(SessionDefaults.RACE_STAGGER, SettingsStore(prefs).load().connectRace)
        prefs.putString("connect.race", "  PARALLEL ")
        assertEquals(SessionDefaults.RACE_PARALLEL, SettingsStore(prefs).load().connectRace)
        // 与 Rust 侧 RaceMode::parse 的别名保持一致：off/0/none 都是串行。
        prefs.putString("connect.race", "off")
        assertEquals(SessionDefaults.RACE_SERIAL, SettingsStore(prefs).load().connectRace)
        prefs.putString("connect.race", "0")
        assertEquals(SessionDefaults.RACE_SERIAL, SettingsStore(prefs).load().connectRace)
        prefs.putString("connect.race", "all")
        assertEquals(SessionDefaults.RACE_PARALLEL, SettingsStore(prefs).load().connectRace)
    }

    @Test
    fun 恢复默认把策略改回错峰() {
        val prefs = MapPrefsStore(mapOf("connect.race" to "serial"))
        val store = SettingsStore(prefs)
        assertEquals(SessionDefaults.RACE_SERIAL, store.load().connectRace)
        val defaults = store.resetToDefaults()
        assertEquals(SessionDefaults.RACE_STAGGER, defaults.connectRace)
        assertEquals(SessionDefaults.RACE_STAGGER, SettingsStore(prefs).load().connectRace)
        assertEquals(SessionDefaults.RACE_STAGGER, prefs.snapshot()["connect.race"])
    }

    /** 下发的就是 plan 里那三个数，一个不多一个不少。 */
    @Test
    fun 下发把三元组原样送到原生层() {
        val seen = ArrayList<Triple<Int, Int, Int>>()
        val rc = ConnectRace.apply(SessionDefaults.RACE_PARALLEL) { mode, maxParallel, staggerMs ->
            seen.add(Triple(mode, maxParallel, staggerMs))
            0
        }
        assertEquals(0, rc)
        assertEquals(listOf(Triple(1, 3, 0)), seen)
        // 通过 SettingsStore 读盘再下发（启动路径）也要走同一套参数。
        val prefs = MapPrefsStore()
        SettingsStore(prefs).setConnectRace(SessionDefaults.RACE_SERIAL)
        val startup = ArrayList<Triple<Int, Int, Int>>()
        val rc2 = ConnectRace.send(SettingsStore(prefs)) { mode, maxParallel, staggerMs ->
            startup.add(Triple(mode, maxParallel, staggerMs))
            0
        }
        assertEquals(0, rc2)
        assertEquals(listOf(Triple(0, 1, 0)), startup)
    }

    @Test
    fun 原生拒绝或不可用时只返回错误码不抛异常() {
        // Rust 侧参数非法时返回 -1：调用方（设置页）据此提示，不该崩。
        assertEquals(-1, ConnectRace.apply(SessionDefaults.RACE_STAGGER) { _, _, _ -> -1 })
        // 旧 .so 没注册 setConnectRace：JNI 会抛 UnsatisfiedLinkError。
        assertEquals(
            -1,
            ConnectRace.apply(SessionDefaults.RACE_STAGGER) { _, _, _ ->
                throw UnsatisfiedLinkError("setConnectRace")
            },
        )
    }

    @Test
    fun 三档文案都写清了怎么拨() {
        // 弹窗里的说明必须提到档位的关键差异，否则用户只能瞎选。
        assertTrue(SessionDefaults.connectRaceSummary(SessionDefaults.RACE_STAGGER).contains("250ms"))
        assertTrue(SessionDefaults.connectRaceSummary(SessionDefaults.RACE_PARALLEL).contains("同时"))
        assertTrue(SessionDefaults.connectRaceSummary(SessionDefaults.RACE_SERIAL).contains("7.5"))
        assertEquals("并行", SessionDefaults.connectRaceLabel(SessionDefaults.RACE_PARALLEL))
        assertEquals("串行", SessionDefaults.connectRaceLabel(SessionDefaults.RACE_SERIAL))
    }
}
