package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 账号设备的本地覆盖：别名（重命名）与隐藏（删除）。
 *
 * 这两项刻意只写本机 SharedPreferences——服务端没有改名/删除接口，客户端也不该替它做决定。
 * 断言同时锁住「服务端字段不被改写」和「换一个 Store 实例还能读回」。
 */
class AccountDevicePrefsTest {

    private fun device(
        id: String,
        name: String,
        online: Boolean = false,
        addr: String = "",
        lastSeen: Long? = null,
    ) = AccountDevice(
        id = id,
        name = name,
        online = online,
        addr = addr,
        lastSeen = lastSeen,
        endpoints = if (addr.isBlank()) emptyList() else listOf(addr),
    )

    @Test
    fun 别名写入本机且换实例还能读回() {
        val prefs = MapPrefsStore()
        val store = AccountDevicePrefs(prefs)
        store.setAlias("d1", "  客厅电脑  ")
        assertEquals("客厅电脑", store.aliasOf("d1"))
        assertTrue(prefs.snapshot().containsKey(AccountDevicePrefs.KEY_ALIAS))
        // 重新进页面会新建 Store：键名固定，必须读得回来。
        assertEquals("客厅电脑", AccountDevicePrefs(prefs).aliasOf("d1"))
    }

    @Test
    fun 别名留空即恢复服务端名称() {
        val prefs = MapPrefsStore()
        val store = AccountDevicePrefs(prefs)
        store.setAlias("d1", "临时名字")
        store.setAlias("d1", "   ")
        assertEquals("", store.aliasOf("d1"))
        assertFalse(prefs.snapshot().containsKey(AccountDevicePrefs.KEY_ALIAS))
        assertEquals("服务端名字", store.decorate(listOf(device("d1", "服务端名字"))).single().name)
    }

    @Test
    fun 隐藏只影响本机列表且可撤销() {
        val prefs = MapPrefsStore()
        val store = AccountDevicePrefs(prefs)
        val list = listOf(device("d1", "A"), device("d2", "B"))
        store.hide("d1")
        assertEquals(setOf("d1"), store.hidden())
        assertEquals(listOf("d2"), store.decorate(list).map { it.id })
        store.unhide("d1")
        assertEquals(2, store.decorate(list).size)
        store.hide("d1")
        store.hide("d2")
        assertEquals(0, store.decorate(list).size)
        // 隐藏是纯本地状态，必须留一条整体恢复的回头路。
        store.clearHidden()
        assertEquals(2, store.decorate(list).size)
    }

    @Test
    fun 装饰只改显示名不动服务端字段() {
        val store = AccountDevicePrefs(MapPrefsStore())
        val origin = device("d1", "服务端名字", online = true, addr = "10.0.0.9:7000", lastSeen = 123L)
        store.setAlias("d1", "别名")
        val shown = store.decorate(listOf(origin)).single()
        assertEquals("别名", shown.name)
        assertEquals("d1", shown.id)
        assertTrue(shown.online)
        assertEquals("10.0.0.9:7000", shown.addr)
        assertEquals(123L, shown.lastSeen)
        assertEquals(listOf("10.0.0.9:7000"), shown.endpoints)
        // 原对象不能被就地改写：会话/重连用的还是服务端字段。
        assertEquals("服务端名字", origin.name)
    }

    @Test
    fun 搜索按名称别名与ID过滤且大小写不敏感() {
        val store = AccountDevicePrefs(MapPrefsStore())
        val a = device("aaaa1111", "客厅电脑")
        val b = device("bbbb2222", "Office PC")
        store.setAlias("bbbb2222", "工作机")
        val shown = store.decorate(listOf(a, b))
        assertEquals(listOf("aaaa1111"), store.filter(shown, "客厅").map { it.id })
        assertEquals(listOf("bbbb2222"), store.filter(shown, "工作").map { it.id })
        assertEquals(listOf("bbbb2222"), store.filter(shown, "BBBB").map { it.id })
        assertEquals(2, store.filter(shown, "  ").size)
        assertTrue(store.filter(shown, "不存在").isEmpty())
        // 未装饰的原始列表也按别名命中：界面换了渲染顺序也不会丢结果。
        assertEquals("bbbb2222", store.filter(listOf(a, b), "工作机").single().id)
    }

    @Test
    fun 坏的本地数据当作没有覆盖() {
        val prefs = MapPrefsStore(
            mapOf(
                AccountDevicePrefs.KEY_ALIAS to "{not json",
                AccountDevicePrefs.KEY_HIDDEN to "d1\n\nd1",
            )
        )
        val store = AccountDevicePrefs(prefs)
        assertTrue(store.aliases().isEmpty())
        assertEquals(setOf("d1"), store.hidden())
        assertEquals(1, store.decorate(listOf(device("d1", "A"), device("d2", "B"))).size)
    }
}
