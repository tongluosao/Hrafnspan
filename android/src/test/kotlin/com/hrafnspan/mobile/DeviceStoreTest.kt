package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** 设备列表的数据逻辑：不碰 Android，直接在 JVM 上跑。 */
class DeviceStoreTest {

    @Test fun 新地址的同一签名身份沿用画质与设备名称() {
        val store = newStore()
        val fingerprint = "ab".repeat(8)
        val old = Device("stable", "书房电脑", "quic://10.0.0.5:9700", 90, 32000, true, "", 0,
            fingerprint = fingerprint, trustedAt = 100, peerHost = "10.0.0.5")
        store.save(listOf(old))
        store.pushRecent(old.addr)
        val result = store.upsertLinkCode("", "quic://8.8.8.8:9800", "ABAB-ABAB", fingerprintHex = fingerprint)
        assertEquals(1, result.size)
        assertEquals(old.id, result.single().id)
        assertEquals(old.name, result.single().name)
        assertEquals(90, result.single().fps)
        assertEquals(32000, result.single().kbps)
        assertEquals("", result.single().peerHost)
        assertEquals("quic://8.8.8.8:9800", result.single().addr)
        assertEquals(1, store.load().size)
        assertEquals(listOf("quic://8.8.8.8:9800"), store.recents())
    }

    @Test fun 配对后仅允许相同已确认身份更新实际地址() {
        val store = newStore()
        val old = Device("stable", "书房", "quic://8.8.8.8:9800", 90, 32000, true, "", 0,
            fingerprint = "ab".repeat(8), trustedAt = 100)
        store.save(listOf(old))
        store.pushRecent(old.addr)
        assertFalse(store.recordResolvedAddress(old.addr, "quic://10.0.0.5:9800", "cd".repeat(8)))
        assertEquals(old, store.load().single())
        assertTrue(store.recordResolvedAddress(old.addr, "quic://10.0.0.5:9800", old.fingerprint))
        assertEquals(old.copy(addr = "quic://10.0.0.5:9800"), store.load().single())
        assertEquals(listOf("quic://10.0.0.5:9800"), store.recents())
    }

    @Test fun 实际地址替换时占位名同步迁移而自定名称保持() {
        val store = newStore()
        val old = Device("placeholder", "quic://8.8.8.8:9800", "quic://8.8.8.8:9800", 60, 8000, true, "", 0,
            fingerprint = "ab".repeat(8), trustedAt = 100, peerName = "书房")
        store.save(listOf(old))
        assertTrue(store.recordResolvedAddress(old.addr, "quic://10.0.0.5:9800", old.fingerprint))
        val moved = store.load().single()
        assertEquals(moved.addr,moved.name)
        assertEquals("书房", DeviceFormat.title(moved))
        assertEquals("书房", DeviceFormat.title(moved.copy(name=old.addr)))
    }

    @Test fun 短指纹相同不能合并到其他地址() {
        val store = newStore()
        val old = Device("stable", "书房", "10.0.0.5:9700", 90, 32000, true, "", 0,
            fingerprint = "ab".repeat(8), trustedAt = 100)
        store.save(listOf(old))
        val result = store.upsertLinkCode("", "8.8.8.8:9800", "ABAB-ABAB",
            fingerprintHex = "cd".repeat(8))
        assertEquals(2, result.size)
        assertEquals(old, result.first())
    }

    @Test fun 实际连接IP仅写入已确认的同一设备且中继会清除旧直连IP() {
        val prefs = MapPrefsStore()
        val store = DeviceStore(prefs)
        val device = Device("one", "书房", "10.0.0.5:9700", 60, 8000, true, "", 0,
            fingerprint = "ab".repeat(8), trustedAt = 100)
        store.save(listOf(device))
        store.recordPeerHost(device.addr, "cd".repeat(8), "8.8.8.8")
        assertEquals("", store.load().single().peerHost)
        store.recordPeerHost(device.addr, device.fingerprint, "8.8.8.8")
        assertEquals("8.8.8.8", DeviceStore(prefs).load().single().peerHost)
        store.recordPeerHost(device.addr, device.fingerprint, "relay.invalid:9802")
        assertEquals("8.8.8.8", store.load().single().peerHost)
        store.recordPeerHost(device.addr, device.fingerprint, "198.18.0.5")
        assertEquals("198.18.0.5", DeviceFormat.deviceHost(store.load().single()))
        store.recordPeerHost(device.addr, device.fingerprint, "")
        assertEquals(device, DeviceStore(prefs).load().single())
    }

    private fun newStore(prefs: MapPrefsStore = MapPrefsStore()) = DeviceStore(prefs)

    @Test fun 显示设置随设备身份保存且不显示代理虚拟地址() {
        val prefs = MapPrefsStore()
        val store = DeviceStore(prefs)
        val fingerprint = "ab".repeat(8)
        val old = Device("stable", "书房", "198.18.0.0:9500", 60, 8000, true, "", 0,
            fingerprint = fingerprint, trustedAt = 100)
        store.save(listOf(old))
        assertEquals("", DeviceFormat.deviceHost(old))
        store.recordDisplayPreferences(fingerprint, "displaymode:2560:1600:120", 150)
        assertTrue(store.recordResolvedAddress(old.addr, "quic://8.8.8.8:9800", fingerprint))
        val restored = DeviceStore(prefs).displayPreferences(fingerprint)!!
        assertEquals("displaymode:2560:1600:120", restored.displayMode)
        assertEquals(150, restored.displayScale)
        assertEquals("8.8.8.8", DeviceFormat.deviceHost(restored))
    }

    @Test
    fun 新连接地址不会遮住同一设备已保存的显示设置() {
        val store = newStore()
        val fingerprint = "ab".repeat(8)
        store.trustAddr("10.0.0.5:9500", fingerprint, at = 100L)
        store.recordDisplayPreferences(fingerprint, "displaymode:2560:1600:120", 150)
        val old = store.load().single()
        store.save(listOf(old.copy(id = "new", addr = "10.1.0.7:9500", displayMode = "", displayScale = 0), old))
        assertEquals("displaymode:2560:1600:120", store.displayPreferences(fingerprint)?.displayMode)
        assertEquals(150, store.displayPreferences(fingerprint)?.displayScale)
        store.trustAddr(old.addr, "cd".repeat(8), at = 200L)
        assertEquals("", store.findByAddr(old.addr)?.displayMode)
        assertEquals(0, store.findByAddr(old.addr)?.displayScale)
    }

    @Test
    fun 删除已配对设备会立即清除本机信任和最近连接() {
        val prefs = MapPrefsStore()
        val store = newStore(prefs)
        val target = Device("one", "test", "10.0.0.5:9500", 60, 8000, true, "old-code", 123,
            fingerprint = "ab".repeat(8), trustedAt = 100, presenceTrust = "12".repeat(48))
        val other = target.copy(id = "two", addr = "10.0.0.6:9500",
            fingerprint = "cd".repeat(8), presenceTrust = "34".repeat(48))
        store.save(listOf(target, other))
        store.pushRecent(target.addr)
        store.pushRecent(other.addr)

        assertEquals(listOf(other), store.delete(target.id))
        val reopened = newStore(prefs)
        assertEquals(listOf(other), reopened.load())
        assertEquals(listOf(other.addr), reopened.recents())
    }

    @Test
    fun 会话画质跨存储实例保存且保留身份和其他设备偏好() {
        val prefs = MapPrefsStore()
        val store = newStore(prefs)
        val device = Device("one", "书房", "10.0.0.5:9500", 30, 4000, true, "pair", 123L,
            fingerprint = "ab".repeat(8), trustedAt = 100L, presenceTrust = "12".repeat(48))
        val other = device.copy(id = "two", addr = "10.0.0.6:9500", kbps = 6000,
            fingerprint = "cd".repeat(8))
        store.save(listOf(device, other))
        assertTrue(store.recordQuality(" 10.0.0.5:9500 ", 120, 20000))
        val reopened = newStore(prefs)
        assertEquals(device.copy(fps = 120, kbps = 20000), reopened.findByAddr(device.addr))
        assertEquals(other, reopened.findByAddr(other.addr))
        assertFalse(reopened.recordQuality("10.0.0.7:9500", 60, 8000))
        assertEquals(2, reopened.load().size)
    }

    @Test
    fun encode与decode往返保留全部字段() {
        val device = Device("id-1", "书房电脑", "10.0.0.5:9700", 60, 8000, true, "246810", 1_700_000_000_000L)
        val text = DeviceStore.encode(listOf(device))
        assertEquals(listOf(device), DeviceStore.decode(text))
    }

    @Test
    fun 地址服务身份只属于已确认的设备指纹() {
        val store = newStore()
        val addr = "10.0.0.5:9700"
        val first = "ab".repeat(8)
        val changed = "cd".repeat(8)
        val certificate = "12".repeat(48)
        store.trustAddr(addr, first, at = 100L)
        store.recordPresenceTrust(addr, changed, certificate)
        assertEquals("", store.findByAddr(addr)?.presenceTrust)
        store.recordPresenceTrust(addr, first, certificate)
        assertEquals(certificate, store.findByAddr(addr)?.presenceTrust)
        assertTrue(store.findByAddr(addr)?.tls == true)
        store.trustAddr(addr, changed, at = 200L)
        assertEquals("", store.findByAddr(addr)?.presenceTrust)
    }

    @Test
    fun 连接码短指纹往返保留() {
        val device = Device("id-2", "连接码 AB12-CD34", "10.0.0.9:9711", 30, 4000, false, "", 1_700_000_000_001L, "AB12-CD34")
        assertEquals("AB12-CD34", DeviceStore.decode(DeviceStore.encode(listOf(device))).single().fp)
    }

    @Test
    fun 用连接码连过一次会把指纹记到同地址的设备上() {
        val store = newStore()
        val first = store.upsertLinkCode("连接码 AB12-CD34", "10.0.0.9:9711", "AB12-CD34", at = 1000L)
        assertEquals(1, first.size)
        assertEquals("AB12-CD34", first.single().fp)
        assertEquals(1000L, first.single().lastConnectedAt)

        // 同一地址再来一次（比如重新生成连接码）：不新增设备，只更新指纹与时间。
        val second = store.upsertLinkCode("连接码 FFFF-0000", "10.0.0.9:9711", "FFFF-0000", at = 2000L)
        assertEquals(1, second.size)
        assertEquals("FFFF-0000", second.single().fp)
        assertEquals(2000L, second.single().lastConnectedAt)
        assertEquals("连接码 FFFF-0000", second.single().name)
    }

    @Test
    fun 手填的设备没有指纹且用连接码连过之后补上() {
        val store = newStore()
        store.save(store.load() + Device("manual", "书房", "10.0.0.9:9711", 30, 4000, false, "", 0L))
        assertEquals("", store.load().single().fp)
        val list = store.upsertLinkCode("连接码 AB12-CD34", "10.0.0.9:9711", "AB12-CD34", at = 5L)
        assertEquals("manual", list.single().id)
        assertEquals("AB12-CD34", list.single().fp)
    }

    @Test
    fun 空地址的连接码不会往列表里塞垃圾() {
        val store = newStore()
        assertEquals(emptyList<Device>(), store.upsertLinkCode("x", "   ", "AB12-CD34"))
        assertEquals(emptyList<Device>(), store.load())
    }

    @Test
    fun 用过的连接码跨进程记着且过期后自动失效() {
        val store = newStore()
        val code = "OR1-AAAAA-BBBBB"
        assertEquals(false, store.isCodeUsed(code, nowSec = 1000))
        store.markCodeUsed(code, expiresAtSec = 1060, nowSec = 1000)
        assertEquals(true, store.isCodeUsed(code, nowSec = 1001))
        // 过期之后不再拦：用户重新生成的码是新的，老记录只留到它自己的到期时间。
        assertEquals(false, store.isCodeUsed(code, nowSec = 1060))
    }

    @Test
    fun 用过的连接码最多留十六条按到期时间淘汰() {
        val store = newStore()
        for (i in 1..20) {
            store.markCodeUsed("OR1-CODE-" + i, expiresAtSec = 10_000L + i, nowSec = 9000)
        }
        val kept = store.usedCodes(nowSec = 9000)
        assertEquals(DeviceStore.MAX_USED_CODES, kept.size)
        // 留的是到期最晚的那批：先过期的不该挤掉还能用的记录。
        assertEquals(true, kept.containsKey("OR1-CODE-20"))
        assertEquals(false, kept.containsKey("OR1-CODE-1"))
    }

    @Test
    fun 没有设备时序列化成空数组() {
        assertEquals("[]", DeviceStore.encode(emptyList()))
        assertEquals(emptyList<Device>(), DeviceStore.decode("[]"))
        assertEquals(emptyList<Device>(), DeviceStore.decode(null))
        assertEquals(emptyList<Device>(), DeviceStore.decode("   "))
    }

    @Test
    fun 坏数据一律降级成空表() {
        // 截断、非数组、纯文本：都不该让入口页崩掉，只当没有设备。
        assertEquals(emptyList<Device>(), DeviceStore.decode("[{\"addr\":\"a:1\""))
        assertEquals(emptyList<Device>(), DeviceStore.decode("{\"addr\":\"a:1\"}"))
        assertEquals(emptyList<Device>(), DeviceStore.decode("not json at all"))
        assertEquals(emptyList<Device>(), DeviceStore.decode("[{\"addr\":\"a:1\"}] trailing"))
    }

    @Test
    fun 名称里的转义字符与中文往返不变() {
        val name = "引号\"反斜杠\\换行\n制表\t控制\u0001 中文🙂"
        val text = DeviceStore.encode(listOf(Device("i", name, "a:1", 30, 4000, false, "", 0L)))
        assertEquals(name, DeviceStore.decode(text).single().name)
    }

    @Test
    fun 没地址的行丢掉且同地址只留最近连过的一条() {
        val text = """
            [
              {"id":"a","addr":"10.0.0.5:9700","lastConnectedAt":100},
              {"id":"b","addr":"10.0.0.5:9700","lastConnectedAt":900},
              {"id":"c","name":"没有地址"}
            ]
        """.trimIndent()
        val decoded = DeviceStore.decode(text)
        assertEquals(1, decoded.size)
        assertEquals("b", decoded.single().id)
        assertEquals(900L, decoded.single().lastConnectedAt)
    }

    @Test
    fun 缺字段用默认值补齐() {
        val decoded = DeviceStore.decode("[{\"addr\":\"1.2.3.4:9700\"}]").single()
        assertEquals("1.2.3.4:9700", decoded.name)
        assertEquals(SessionDefaults.DEFAULTS.fps, decoded.fps)
        assertEquals(SessionDefaults.DEFAULTS.kbps, decoded.kbps)
        assertEquals(SessionDefaults.DEFAULTS.tls, decoded.tls)
        assertEquals(0L, decoded.lastConnectedAt)
    }

    @Test
    fun 新增设备落盘且名字为空时回退成地址() {
        val prefs = MapPrefsStore()
        val store = newStore(prefs)
        val list = store.add("", " 10.0.0.9:9700 ", 30, 4000, false, "112233")
        val device = list.single()
        assertEquals("10.0.0.9:9700", device.addr)
        assertEquals("10.0.0.9:9700", device.name)
        assertEquals(30, device.fps)
        assertEquals(4000, device.kbps)
        assertFalse(device.tls)
        assertEquals("112233", device.pair)
        // 落盘的是 JSON 数组，重新建一个 store 也能读出来。
        assertTrue(prefs.snapshot()[DeviceStore.KEY_DEVICES] is String)
        assertEquals(list, newStore(prefs).load())
    }

    @Test
    fun 同地址不重复添加而是更新原条() {
        val store = newStore()
        val first = store.add("客厅", "a:1", 60, 8000, true).single()
        val second = store.add("客厅（新名字）", "a:1", 30, 12000, false).single()
        assertEquals(1, store.load().size)
        assertEquals(first.id, second.id)
        assertEquals("客厅（新名字）", second.name)
        assertEquals(30, second.fps)
        assertEquals(12000, second.kbps)
    }

    @Test
    fun 帧率与码率会被夹到合法区间() {
        val device = newStore().add("怪值", "a:1", 0, 1_000_000, true).single()
        assertEquals(SessionDefaults.MIN_FPS, device.fps)
        assertEquals(SessionDefaults.MAX_KBPS, device.kbps)
        val low = newStore().add("怪值2", "a:2", 9999, 0, true).single()
        assertEquals(SessionDefaults.MAX_FPS, low.fps)
        assertEquals(SessionDefaults.MIN_KBPS, low.kbps)
    }

    @Test
    fun 编辑设备改名改地址() {
        val store = newStore()
        val device = store.add("旧名字", "a:1", 60, 8000, true, "").single()
        val updated = store.update(device.id, "新名字", "b:2", 30, 4000, false, "99").single()
        assertEquals("新名字", updated.name)
        assertEquals("b:2", updated.addr)
        assertEquals(30, updated.fps)
        assertFalse(updated.tls)
        assertEquals("99", updated.pair)
    }

    @Test
    fun 编辑时改成别人的地址会吞并对方那条() {
        val store = newStore()
        val a = store.add("A", "a:1", 60, 8000, true).first { it.name == "A" }
        store.add("B", "b:2", 60, 8000, true)
        val list = store.update(a.id, "A2", "b:2", 60, 8000, true, "")
        assertEquals(1, list.size)
        assertEquals("A2", list.single().name)
        assertEquals("b:2", list.single().addr)
    }

    @Test
    fun 删除设备不会因为最近连接而复活() {
        val prefs = MapPrefsStore()
        val store = newStore(prefs)
        val device = store.add("客厅", "a:1", 60, 8000, true).single()
        store.markConnected(device.id)
        assertTrue(store.recents().contains("a:1"))

        store.delete(device.id)
        assertEquals(emptyList<Device>(), store.load())
        // 重新建 store 模拟重启：藏起来的最近连接不该把它带回来。
        assertEquals(emptyList<Device>(), newStore(prefs).load())
        assertFalse(store.recents().contains("a:1"))
    }

    @Test
    fun 连接成功后刷新最近连接时间并推进最近连接() {
        val store = newStore()
        val device = store.add("客厅", "a:1", 60, 8000, true).single()
        assertEquals(0L, device.lastConnectedAt)

        val list = store.markConnected(device.id, 1_234L)
        assertEquals(1_234L, list.single().lastConnectedAt)
        assertEquals(listOf("a:1"), store.recents())
    }

    @Test
    fun 最近连接最多并进八条且重复启动不再增加() {
        val prefs = MapPrefsStore()
        // 旧入口页留下的十条地址（新→旧）。
        prefs.putString(
            DeviceStore.KEY_RECENTS,
            (1..10).joinToString(",") { "10.0.0.$it:9700" },
        )
        val store = newStore(prefs)
        val first = store.load()
        assertEquals(DeviceStore.MAX_RECENT_IMPORTS, first.size)
        // 并进来的地址仍然按「最近」保留，超出的被清掉，不会下次又冒出来。
        assertEquals(DeviceStore.MAX_RECENT_IMPORTS, store.recents().size)
        assertEquals(first.size, newStore(prefs).load().size)
    }

    @Test
    fun 最近连接里已在列表中的地址不重复添加() {
        val prefs = MapPrefsStore()
        val store = newStore(prefs)
        val device = store.add("客厅", "a:1", 60, 8000, true).single()
        prefs.putString(DeviceStore.KEY_RECENTS, "a:1,b:2")
        val list = newStore(prefs).load()
        assertEquals(2, list.size)
        assertEquals(1, list.count { it.addr == "a:1" })
        assertNotNull(list.firstOrNull { it.addr == device.addr })
    }

    @Test
    fun 地址直连会记进设备列表并刷新时间() {
        val store = newStore()
        val defaults = SessionDefaults(fps = 30, kbps = 12000, tls = false)
        val created = store.touch(" 9.9.9.9:9700 ", defaults, at = 777L).single()
        assertEquals("9.9.9.9:9700", created.addr)
        assertEquals(30, created.fps)
        assertEquals(12000, created.kbps)
        assertFalse(created.tls)
        assertEquals(777L, created.lastConnectedAt)

        val again = store.touch("9.9.9.9:9700", defaults, at = 888L).single()
        assertEquals(created.id, again.id)
        assertEquals(888L, again.lastConnectedAt)
        assertEquals(1, store.load().size)
    }

    @Test
    fun 最近连接卡片只取真连过的且按时间倒序() {
        val a = Device("a", "A", "a:1", 60, 8000, true, "", 100L)
        val b = Device("b", "B", "b:2", 60, 8000, true, "", 300L)
        val c = Device("c", "C", "c:3", 60, 8000, true, "", 0L)
        val d = Device("d", "D", "d:4", 60, 8000, true, "", 200L)
        val cards = DeviceStore.recentCards(listOf(a, b, c, d))
        assertEquals(listOf("b", "d", "a"), cards.map { it.id })
        // 从没连过的设备不能出现在「最近连接」里，否则就是随机顺序。
        assertEquals(emptyList<Device>(), DeviceStore.recentCards(listOf(c)))
        assertEquals(2, DeviceStore.recentCards(listOf(a, b, c, d), limit = 2).size)
        // 时间相同按名字排，列表不会因为无关操作跳来跳去。
        val t1 = Device("x", "B", "x:1", 60, 8000, true, "", 500L)
        val t2 = Device("y", "A", "y:2", 60, 8000, true, "", 500L)
        assertEquals(listOf("y", "x"), DeviceStore.recentCards(listOf(t1, t2)).map { it.id })
    }

    @Test
    fun 显示顺序是最近连过的在前() {
        val store = newStore()
        val a = store.add("A", "a:1", 60, 8000, true).first { it.name == "A" }
        val b = store.add("B", "b:2", 60, 8000, true).first { it.name == "B" }
        store.add("C", "c:3", 60, 8000, true)
        store.markConnected(b.id, 200L)
        val sorted = DeviceStore.sortedForDisplay(store.load())
        assertEquals("B", sorted.first().name)
        assertEquals("A", sorted[1].name)
        assertEquals(3, sorted.size)
        assertNotNull(a)
    }

    @Test
    fun 设备名往返保留() {
        val device = Device(
            "id-3", "10.0.0.5:9700", "10.0.0.5:9700", 60, 8000, true, "", 5L,
            peerName = "书房电脑",
        )
        assertEquals("书房电脑", DeviceStore.decode(DeviceStore.encode(listOf(device))).single().peerName)
    }

    @Test
    fun 同一指纹的多条记录只留一条并合并最新时间与名字() {
        val hex = "829c8be811223344"
        val older = Device("a", "10.0.0.9:9711", "10.0.0.9:9711", 30, 4000, false, "", 100L, "AB12-CD34", hex, 100L)
        val newer = Device("b", "书房电脑", "10.0.0.9:9700", 60, 8000, true, "246810", 900L, "", hex, 0L)
        val merged = DeviceStore.dedupeByFingerprint(listOf(older, newer)).single()
        // 地址与画质取最近连过的那条。
        assertEquals("10.0.0.9:9700", merged.addr)
        assertEquals(60, merged.fps)
        assertEquals(900L, merged.lastConnectedAt)
        // 名字取「人给的那个」，空字段由另一条补上。
        assertEquals("书房电脑", merged.name)
        assertEquals("246810", merged.pair)
        assertEquals("AB12-CD34", merged.fp)
        // 信任只认第一次建立的时间，不会被较新的未信任记录抹掉。
        assertEquals(100L, merged.trustedAt)
    }

    @Test
    fun 没有指纹的记录不会被并成一台() {
        val a = Device("a", "A", "a:1", 60, 8000, true, "", 0L)
        val b = Device("b", "B", "b:2", 60, 8000, true, "", 0L)
        assertEquals(2, DeviceStore.dedupeByFingerprint(listOf(a, b)).size)
    }

    @Test
    fun 对端设备名按指纹写进对应记录() {
        val store = newStore()
        val hex = "829c8be811223344"
        store.save(listOf(Device("a", "10.0.0.9:9711", "10.0.0.9:9711", 30, 4000, false, "", 0L, "", hex, 1L)))
        // 地址变了（换端口）：指纹才是身份，名字仍然落到同一条记录上。
        store.recordPeerName("10.0.0.9:9700", hex, " 书房电脑 ")
        val device = store.load().single()
        assertEquals("书房电脑", device.peerName)
        assertEquals("10.0.0.9:9711", device.addr)
        // 名字不覆盖用户设置的名字。
        assertEquals("10.0.0.9:9711", device.name)
    }

    @Test
    fun 没有指纹的设备名按地址回落() {
        val store = newStore()
        store.save(listOf(Device("a", "10.0.0.9:9711", "10.0.0.9:9711", 30, 4000, false, "", 0L)))
        store.recordPeerName("10.0.0.9:9711", "", "客厅")
        assertEquals("客厅", store.load().single().peerName)
    }

    @Test
    fun 陌生地址的设备名不落盘() {
        val store = newStore()
        assertEquals(emptyList<Device>(), store.recordPeerName("1.2.3.4:9700", "", "幽灵"))
        assertEquals(emptyList<Device>(), store.load())
    }
}
