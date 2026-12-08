package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** 指纹/信任落盘：旧 JSON 兼容、信任写入、连接码顺带写信任。 */
class DeviceTrustStoreTest {

    private val hexA = "829c8be8a1b2c3d4"
    private val hexB = "ffffffff00000000"

    private fun newStore(prefs: MapPrefsStore = MapPrefsStore()) = DeviceStore(prefs)

    @Test
    fun 新字段往返保留() {
        val device = Device(
            "id-1", "书房电脑", "10.0.0.5:9700", 60, 8000, true, "", 100L,
            fingerprint = hexA, trustedAt = 1234L,
        )
        val text = DeviceStore.encode(listOf(device))
        assertTrue(text.contains("\"fingerprint\""))
        assertTrue(text.contains("\"trustedAt\""))
        assertEquals(listOf(device), DeviceStore.decode(text))
    }

    @Test
    fun 旧版JSON没有指纹字段时视为未信任() {
        // 升级前的数据：只有 id/addr/fp 这些老字段，不能被当成「已信任」。
        val text = """
            [
              {"id":"a","name":"旧设备","addr":"10.0.0.5:9700","fps":30,"kbps":4000,"tls":true,
               "pair":"","lastConnectedAt":900,"fp":"AB12-CD34"}
            ]
        """.trimIndent()
        val d = DeviceStore.decode(text).single()
        assertEquals("", d.fingerprint)
        assertEquals(0L, d.trustedAt)
        // 老的短指纹仍然保留，显示上还能用，但不参与信任判定。
        assertEquals("AB12-CD34", d.fp)
    }

    @Test
    fun 信任按id写入并持久化() {
        val store = newStore()
        store.save(store.load() + Device("id-1", "书房", "10.0.0.5:9700", 30, 4000, false, "", 0L))
        val next = store.trust("id-1", "82:9C:8B:E8:A1:B2:C3:D4", at = 777L)
        assertEquals(hexA, next.single().fingerprint)
        assertEquals(777L, next.single().trustedAt)
        // 重新 load 一次确认真落盘（而不是只改了内存里的列表）。
        assertEquals(hexA, newStore(storePrefs(store)).load().single().fingerprint)
    }

    @Test
    fun 信任未知id不造设备() {
        val store = newStore()
        assertEquals(emptyList<Device>(), store.trust("nope", hexA))
        assertEquals(emptyList<Device>(), store.load())
    }

    @Test
    fun 信任空指纹被拒绝() {
        val store = newStore()
        store.save(store.load() + Device("id-1", "书房", "10.0.0.5:9700", 30, 4000, false, "", 0L))
        assertEquals(0L, store.trust("id-1", "AB12-CD34").single().trustedAt)
    }

    @Test
    fun 按地址信任时已有设备只更新指纹() {
        val store = newStore()
        store.save(store.load() + Device("id-1", "书房", "10.0.0.5:9700", 60, 8000, true, "", 0L))
        val next = store.trustAddr("10.0.0.5:9700", hexA, at = 555L)
        assertEquals(1, next.size)
        assertEquals("id-1", next.single().id)
        assertEquals("书房", next.single().name)
        assertEquals(hexA, next.single().fingerprint)
        assertEquals(555L, next.single().trustedAt)
    }

    @Test
    fun 按地址信任时新地址建一条() {
        val store = newStore()
        val next = store.trustAddr("10.0.0.9:9711", hexA, at = 888L, name = "局域网设备")
        assertEquals("局域网设备", next.single().name)
        assertEquals(hexA, next.single().fingerprint)
        assertEquals(888L, next.single().trustedAt)
        assertEquals(next, store.load())
    }

    @Test
    fun 连接码带来完整指纹时直接记信任() {
        val store = newStore()
        val list = store.upsertLinkCode(
            "连接码 AB12-CD34", "10.0.0.9:9711", "AB12-CD34", at = 4321L, fingerprintHex = hexA,
        )
        assertEquals(hexA, list.single().fingerprint)
        assertEquals(4321L, list.single().trustedAt)
        assertEquals("AB12-CD34", list.single().fp)
    }

    @Test
    fun 换设备后信任指纹被更新而不是保留旧的() {
        val store = newStore()
        store.upsertLinkCode("连接码 AB12-CD34", "10.0.0.9:9711", "AB12-CD34", at = 1L, fingerprintHex = hexA)
        val list = store.upsertLinkCode("连接码 FFFF-0000", "10.0.0.9:9711", "FFFF-0000", at = 2L, fingerprintHex = hexB)
        assertEquals(hexB, list.single().fingerprint)
        assertEquals(2L, list.single().trustedAt)
    }

    @Test
    fun 按地址查询() {
        val store = newStore()
        assertNull(store.findByAddr("10.0.0.5:9700"))
        store.save(store.load() + Device("id-1", "书房", "10.0.0.5:9700", 30, 4000, false, "", 0L))
        assertEquals("id-1", store.findByAddr(" 10.0.0.5:9700 " )?.id)
    }

    /** 用同一份内存 prefs 重新建 store，验证「重新读盘」而不是同实例缓存。 */
    private fun storePrefs(store: DeviceStore): MapPrefsStore = MapPrefsStore(
        mapOf(DeviceStore.KEY_DEVICES to DeviceStore.encode(store.load()))
    )
}
