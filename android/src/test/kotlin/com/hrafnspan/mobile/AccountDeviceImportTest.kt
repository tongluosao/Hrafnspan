package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 账号设备 → 本机直连列表的导入判定（纯 JVM 单测）。
 *
 * 这里锁的是三条硬规则：分页合并按服务端顺序去重；已吊销一律不可导入；
 * 没有地址就如实标「暂无可拨地址」，绝不伪造地址。
 */
class AccountDeviceImportTest {

    private fun row(id: String, name: String = "设备" + id, revoked: Boolean = false) =
        AccountDeviceRow(id = id, name = name, revoked = revoked)

    private fun local(name: String, addr: String) =
        Device(
            id = "local-" + name,
            name = name,
            addr = addr,
            fps = 60,
            kbps = 20000,
            tls = true,
            pair = "",
            lastConnectedAt = 0L,
        )

    // ---- 分页合并 ----

    @Test
    fun 多页按顺序合并并按id去重() {
        val p1 = AccountDevicePage(devices = listOf(row("d1"), row("d2")), page = 1, total = 3, hasMore = true)
        val p2 = AccountDevicePage(devices = listOf(row("d2"), row("d3")), page = 2, total = 3, hasMore = false)
        val table = AccountDevicePages.merge(listOf(p1, p2))
        assertEquals(listOf("d1", "d2", "d3"), table.rows.map { it.id })
        assertEquals(2, table.pages)
        assertEquals(3, table.total)
        assertTrue("最后一页 hasMore=false 不该标记截断", !table.truncated)
    }

    @Test
    fun 撞到页数上限时标记截断() {
        val p = AccountDevicePage(devices = listOf(row("d1")), page = 1, total = 999, hasMore = true)
        val table = AccountDevicePages.merge(listOf(p, p.copy(page = 2)))
        assertTrue(table.truncated)
        // 两页内容相同：去重后仍只有一条，total 仍按服务端的 999 保留。
        assertEquals(1, table.rows.size)
        assertEquals(999, table.total)
    }

    @Test
    fun hasMore边界决定是否继续翻页() {
        val more = AccountDevicePage(devices = listOf(row("d1")), hasMore = true)
        val last = AccountDevicePage(devices = listOf(row("d2")), hasMore = false)
        val empty = AccountDevicePage(devices = emptyList(), hasMore = true)
        assertTrue("还有下一页且没到上限", AccountDevicePages.shouldContinue(more, 1, 50))
        assertTrue("hasMore=false 立即停", !AccountDevicePages.shouldContinue(last, 1, 50))
        assertTrue("空页即使 hasMore=true 也停（防死循环）", !AccountDevicePages.shouldContinue(empty, 1, 50))
        assertTrue("已到页数上限就停", !AccountDevicePages.shouldContinue(more, 50, 50))
        assertTrue("上限为 1 时抓完第一页即停", !AccountDevicePages.shouldContinue(more, 1, 1))
    }

    @Test
    fun 页大小夹紧到服务端上限并且URL可预期() {
        assertEquals(200, AccountDevicePages.clampPageSize(500))
        assertEquals(1, AccountDevicePages.clampPageSize(0))
        assertEquals(
            "http://127.0.0.1:8799/api/account/devices?page=2&pageSize=200",
            AccountDevicePages.url("http://127.0.0.1:8799", 2, 500),
        )
    }

    @Test
    fun 空列表合并出空表() {
        val table = AccountDevicePages.merge(listOf(AccountDevicePage(devices = emptyList(), total = 0)))
        assertTrue(table.rows.isEmpty())
        assertEquals(0, table.total)
        assertTrue(!table.truncated)
    }

    // ---- 导入判定 ----

    @Test
    fun 已吊销即使有地址也不可导入() {
        val plans = AccountDeviceImport.plan(
            listOf(row("d1", revoked = true)),
            mapOf("d1" to "10.0.0.9:9700"),
            emptyList(),
        )
        val decision = plans.single().decision
        assertTrue(decision is AccountImportDecision.Revoked)
        assertTrue(!plans.single().importable)
    }

    @Test
    fun 没有地址标暂无可拨地址且不伪造() {
        val plans = AccountDeviceImport.plan(listOf(row("d1")), emptyMap(), emptyList())
        assertEquals(AccountImportDecision.NoAddress, plans.single().decision)
        assertEquals("", plans.single().addr)
        assertTrue(plans.single().notImportable())
        assertTrue(AccountDeviceImport.describe(plans.single()).contains("暂无可拨地址"))
    }

    @Test
    fun 本机已有同地址判为已在列表() {
        val plans = AccountDeviceImport.plan(
            listOf(row("d1", name = "工作机")),
            mapOf("d1" to "10.0.0.9:9700"),
            listOf(local("本机旧名", "10.0.0.9:9700")),
        )
        val decision = plans.single().decision as AccountImportDecision.AlreadyLocal
        assertEquals("本机旧名", decision.localName)
        assertTrue(AccountDeviceImport.describe(plans.single()).contains("本机旧名"))
    }

    @Test
    fun 同一批里两行同地址只有第一条可导入() {
        val plans = AccountDeviceImport.plan(
            listOf(row("d1", name = "A"), row("d2", name = "B")),
            mapOf("d1" to "10.0.0.9:9700", "d2" to "10.0.0.9:9700"),
            emptyList(),
        )
        assertTrue(plans[0].importable)
        val second = plans[1].decision as AccountImportDecision.AlreadyLocal
        assertEquals("A", second.localName)
    }

    @Test
    fun 勾选结果只含可导入项且保持表内顺序() {
        val plans = AccountDeviceImport.plan(
            listOf(row("d1"), row("d2"), row("d3", revoked = true)),
            mapOf("d1" to "10.0.0.9:9700"),
            emptyList(),
        )
        val picks = AccountDeviceImport.picks(plans, setOf("d1", "d2", "d3"))
        assertEquals(1, picks.size)
        assertEquals("d1", picks[0].deviceId)
        assertEquals("10.0.0.9:9700", picks[0].addr)
        // 没勾选就一条都不导入。
        assertTrue(AccountDeviceImport.picks(plans, emptySet()).isEmpty())
    }

    @Test
    fun 地址索引只收有地址的设备并且缺地址的才需要逐台补() {
        val index = AccountDeviceImport.addressIndex(
            listOf(
                AccountDevice(id = "d1", name = "n", addr = "10.0.0.9:9700"),
                AccountDevice(id = "d2", name = "n"),
                AccountDevice(id = "d3", name = "n", endpoints = listOf("192.168.1.5:7000")),
            ),
        )
        assertEquals(mapOf("d1" to "10.0.0.9:9700", "d3" to "192.168.1.5:7000"), index)
        assertEquals(
            listOf("d2", "d4"),
            AccountDeviceImport.missingAddressIds(
                listOf(row("d2"), row("d3"), row("d4"), row("d5", revoked = true)),
                index,
            ),
        )
    }

    // ---- 展示文案 ----

    @Test
    fun 指纹只显示十二位且缺失时说无指纹() {
        val row = AccountDeviceRow(id = "d1", name = "n", pubkeyFingerprint = "sha256:9f2c1a2b3c4d5e6f")
        assertEquals("9f2c1a2b3c4d", row.fingerprintShort)
        assertEquals("9f2c1a2b3c4d", AccountDeviceImport.fingerprintText(row))
        assertEquals("无指纹", AccountDeviceImport.fingerprintText(AccountDeviceRow(id = "d2", name = "n")))
        // 没有 sha256: 前缀也认（个别代理会去掉）。
        assertEquals(
            "abcdef123456",
            AccountDeviceRow(id = "d3", name = "n", pubkeyFingerprint = "abcdef1234567890").fingerprintShort,
        )
    }

    @Test
    fun 最后在线为null说从未连接() {
        val never = AccountDeviceRow(id = "d1", name = "n", lastSeen = null)
        assertEquals("从未连接", AccountDeviceImport.lastSeenText(never))
        val seen = AccountDeviceRow(id = "d2", name = "n", lastSeen = 1_700_000_000_000L)
        assertEquals(
            DeviceFormat.formatLastConnected(1_700_000_000_000L),
            AccountDeviceImport.lastSeenText(seen),
        )
        assertNull(never.lastSeen)
    }

    /** 便于断言的小助手：notImportable 只是 !importable 的读法。 */
    private fun AccountImportPlan.notImportable(): Boolean = !importable
}
