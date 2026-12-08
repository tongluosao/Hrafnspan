package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** 会话持久化：密码不落盘，本机保留会话供服务器验证。 */
class AccountStoreTest {

    private fun session(expiresAt: Long = 0L) = AccountSession(
        baseUrl = "http://127.0.0.1:8799",
        email = "a@b.c",
        userId = "u-9",
        csrf = "c-1",
        cookie = "orm_session=v1",
        expiresAt = expiresAt,
    )

    @Test
    fun 保存后能原样读回且密码不在存储里() {
        val prefs = MapPrefsStore()
        val store = AccountStore(prefs)
        store.save(session())
        val loaded = store.load()!!
        assertEquals("u-9", loaded.userId)
        assertEquals("orm_session=v1", loaded.cookie)
        assertEquals("orm_session=v1", store.cookie())
        val raw = prefs.snapshot().getValue(AccountStore.KEY_ACCOUNT) as String
        assertTrue("存储里不应出现密码字段", !raw.contains("password"))
    }

    @Test
    fun 登录时记录的到期时间已过也保留会话供服务器验证() {
        val prefs = MapPrefsStore()
        val store = AccountStore(prefs)
        val saved = session(expiresAt = 5000L)
        store.save(saved)
        assertEquals(saved, AccountStore(prefs).load())
        assertEquals(session().baseUrl, store.lastServer())
        assertEquals(session().email, store.lastEmail())
    }

    @Test
    fun 退出登录清除会话但保留登录地址与账号() {
        val prefs = MapPrefsStore()
        val store = AccountStore(prefs)
        store.save(session())
        store.clear()
        assertNull(store.load())
        assertEquals("", store.cookie())
        assertTrue(!prefs.snapshot().containsKey(AccountStore.KEY_ACCOUNT))
        assertEquals(session().baseUrl, store.lastServer())
        assertEquals(session().email, store.lastEmail())
    }

    @Test
    fun 坏数据或缺字段当作未登录() {
        val prefs = MapPrefsStore(mapOf(AccountStore.KEY_ACCOUNT to "{not json"))
        assertNull(AccountStore(prefs).load())
        val half = MapPrefsStore(mapOf(AccountStore.KEY_ACCOUNT to "{\"base\":\"http://127.0.0.1:8799\",\"csrf\":\"c\"}"))
        assertNull(AccountStore(half).load())
    }

    @Test
    fun cookie方法不会把整条会话当Cookie返回() {
        val prefs = MapPrefsStore()
        AccountStore(prefs).save(session())
        assertEquals("orm_session=v1", AccountStore(prefs).cookie())
        assertEquals("", AccountStore(MapPrefsStore()).cookie())
    }
}
