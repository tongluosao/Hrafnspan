package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** 发现结果的解析规则：一行一台、按地址去重、坏行跳过。 */
class DiscoveryTest {
    @Test fun 发现更新保留Windows会话角色() {
        val fp = "ab".repeat(8)
        val saved = device("root", "工作电脑", "session://192.168.5.20:9700", fingerprint = fp)
        val merged = mergeDiscovery(listOf(saved), listOf(Discovered("工作电脑", "192.168.5.21:9700", fp)))
        assertEquals("session://192.168.5.21:9700", merged.devices.single().addr)
    }

    @Test fun 发现更新保留已确认的QUIC协议和画质并且不反复改写地址() {
        val fp = "ab".repeat(8)
        val device = Device("known", "书房", "quic://10.0.0.5:9800", 90, 32000, true, "", 1,
            fingerprint = fp, trustedAt = 100)
        val found = listOf(Discovered("书房", "10.0.0.6:9800", fp))
        val result = mergeDiscovery(listOf(device), found)
        assertEquals("quic://10.0.0.6:9800", result.devices.single().addr)
        assertEquals(90, result.devices.single().fps)
        assertEquals(32000, result.devices.single().kbps)
        assertTrue(result.matches.single().addrChanged)
        val again = mergeDiscovery(result.devices, found)
        assertEquals(result.devices, again.devices)
        assertFalse(again.matches.single().addrChanged)
        assertEquals("known", matchDiscovery(result.devices, found).single().deviceId)
    }

    @Test
    fun parses_name_and_address() {
        val list = parseDiscover("书房\t192.168.1.7:9500\nlab\t10.0.0.3:9600\n")
        assertEquals(2, list.size)
        assertEquals("书房", list[0].name)
        assertEquals("192.168.1.7:9500", list[0].addr)
        assertEquals("lab", list[1].name)
    }

    @Test
    fun empty_text_means_no_devices() {
        assertTrue(parseDiscover("").isEmpty())
        assertTrue(parseDiscover("   ").isEmpty())
    }

    @Test
    fun skips_lines_without_tab_or_bad_port() {
        val text = "no-tab-line\n\nname\t1.2.3.4:99999\ngood\t1.2.3.4:9500\n"
        val list = parseDiscover(text)
        assertEquals(1, list.size)
        assertEquals("good", list[0].name)
    }

    @Test
    fun dedups_by_address() {
        val list = parseDiscover("a\t1.1.1.1:9500\nb\t1.1.1.1:9500\n")
        assertEquals(1, list.size)
        assertEquals("a", list[0].name)
    }

    @Test
    fun empty_name_falls_back_to_address() {
        val list = parseDiscover("\t1.1.1.1:9500\n")
        assertEquals(1, list.size)
        assertEquals("1.1.1.1:9500", list[0].name)
    }

    @Test
    fun trims_whitespace_and_normalizes_port() {
        val list = parseDiscover("  dev  \t 192.168.0.5:09500 \n")
        assertEquals(1, list.size)
        assertEquals("dev", list[0].name)
        assertEquals("192.168.0.5:9500", list[0].addr)
    }

    // ---- 扫描结果合并：按指纹更新地址（「被控端换 IP 还能连」的核心） ----

    private val FP = "aabbccddeeff0011"

    private fun device(
        id: String,
        name: String,
        addr: String,
        fingerprint: String = "",
        peerName: String = "",
    ): Device = Device(
        id = id,
        name = name,
        addr = addr,
        fps = 60,
        kbps = 8000,
        tls = true,
        pair = "",
        lastConnectedAt = 0L,
        fingerprint = fingerprint,
        peerName = peerName,
    )

    @Test
    fun parses_optional_fingerprint_column() {
        val list = parseDiscover("dev\t192.168.5.11:9700\t" + FP + "\n")
        assertEquals(1, list.size)
        assertEquals(FP, list[0].fp)
        // 指纹列不合法（不是 8 字节）时忽略它，行本身仍然可用。
        val bad = parseDiscover("dev\t192.168.5.11:9700\tnot-a-fingerprint\n")
        assertEquals(1, bad.size)
        assertEquals("", bad[0].fp)
    }

    @Test
    fun duplicate_address_with_fingerprint_fills_it_in() {
        // 同一端点从两块网卡广播：按地址去重，但后到的那条带了指纹就补上。
        val list = parseDiscover("a\t1.1.1.1:9500\nb\t1.1.1.1:9500\t" + FP + "\n")
        assertEquals(1, list.size)
        assertEquals("a", list[0].name)
        assertEquals(FP, list[0].fp)
    }

    @Test
    fun merge_updates_address_by_fingerprint() {
        val saved = listOf(device("a", "office-pc", "192.168.5.11:9700", fingerprint = FP))
        val found = parseDiscover("office-pc\t192.168.5.11:9711\t" + FP.uppercase() + "\n")
        val merged = mergeDiscovery(saved, found)
        assertEquals(1, merged.devices.size)
        assertEquals("192.168.5.11:9711", merged.devices[0].addr)
        assertEquals(DiscoveryMatchBy.FINGERPRINT, merged.matches[0].by)
        assertTrue(merged.matches[0].addrChanged)
        // 名字与画质是用户的设置，换地址时不动。
        assertEquals("office-pc", merged.devices[0].name)
        assertEquals(8000, merged.devices[0].kbps)
    }

    @Test
    fun merge_takes_advertised_name_by_fingerprint() {
        // 换名字 + 换端口重启：标题应显示新的自报名，而不是创建时拿地址当的名字。
        // 真机场景：192.168.5.11:9600 → 改名 FP-TEST-77、换端口 9777。
        val saved = listOf(device("a", "192.168.5.11:9600", "192.168.5.11:9600", fingerprint = FP))
        val merged = mergeDiscovery(saved, parseDiscover("FP-TEST-77\t192.168.5.11:9777\t" + FP + "\n"))
        assertEquals(1, merged.devices.size)
        assertEquals("192.168.5.11:9777", merged.devices[0].addr)
        assertEquals("FP-TEST-77", merged.devices[0].peerName)
        // 这条记录的 name 只是创建时拿地址填的占位符：清空它，标题才会回到对端自报名。
        assertEquals("", merged.devices[0].name)
        assertEquals("FP-TEST-77", DeviceFormat.title(merged.devices[0]))
    }

    @Test
    fun merge_clears_stale_address_name_after_port_change() {
        // 迁移路径：地址已经换过、标题却还停在旧地址的记录，再扫到一次就该被修好。
        val saved = listOf(device("a", "192.168.5.11:9600", "192.168.5.11:9777", fingerprint = FP))
        val merged = mergeDiscovery(saved, parseDiscover("FP-TEST-77\t192.168.5.11:9777\t" + FP + "\n"))
        assertEquals("", merged.devices[0].name)
        assertEquals("FP-TEST-77", DeviceFormat.title(merged.devices[0]))
    }

    @Test
    fun fingerprint_match_ignores_renamed_device() {
        // 指纹才是身份：对端改了名字也还是同一台，不能因为名字不同就当新设备。
        val saved = listOf(device("a", "书房", "192.168.5.11:9700", fingerprint = FP))
        val found = parseDiscover("living-room-pc\t192.168.5.11:9800\t" + FP + "\n")
        val merged = mergeDiscovery(saved, found)
        assertEquals(1, merged.devices.size)
        assertEquals("192.168.5.11:9800", merged.devices[0].addr)
        assertEquals(DiscoveryMatchBy.FINGERPRINT, merged.matches[0].by)
        // 用户起的名字压得住对端自报名，但 self-reported 名字照旧更新（详情/标题回落用）。
        assertEquals("书房", DeviceFormat.title(merged.devices[0]))
        assertEquals("living-room-pc", merged.devices[0].peerName)
    }

    @Test
    fun merge_keeps_address_when_already_listed() {
        val saved = listOf(device("a", "office-pc", "192.168.5.11:9700", fingerprint = FP))
        val merged = mergeDiscovery(saved, parseDiscover("office-pc\t192.168.5.11:9700\t" + FP + "\n"))
        assertEquals("192.168.5.11:9700", merged.devices[0].addr)
        assertFalse(merged.matches[0].addrChanged)
        assertTrue(merged.matches[0].listed)
    }

    @Test
    fun merge_updates_port_without_fingerprint_by_name_and_subnet() {
        // 当前信标不带指纹：名字相同 + 同一 /24 时保守地认为它是同一台（换端口重启）。
        val saved = listOf(device("a", "office-pc", "192.168.5.11:9700"))
        val merged = mergeDiscovery(saved, parseDiscover("office-pc\t192.168.5.11:9711\n"))
        assertEquals(1, merged.devices.size)
        assertEquals("192.168.5.11:9711", merged.devices[0].addr)
        assertEquals(DiscoveryMatchBy.NAME_SUBNET, merged.matches[0].by)
        assertTrue(merged.matches[0].addrChanged)
    }

    @Test
    fun name_match_uses_peer_name_when_user_name_is_placeholder() {
        // 没命名过的卡片标题是对端自报的名字：换地址后仍然认得出来。
        val saved = listOf(device("a", "192.168.5.11:9700", "192.168.5.11:9700", peerName = "office-pc"))
        val merged = mergeDiscovery(saved, parseDiscover("office-pc\t192.168.5.11:9711\n"))
        assertEquals("192.168.5.11:9711", merged.devices[0].addr)
        assertEquals(DiscoveryMatchBy.NAME_SUBNET, merged.matches[0].by)
    }

    @Test
    fun name_match_refuses_different_subnet() {
        // 换了网段（不同 /24）就不再按名字猜：宁可当成新设备，也不改坏既有卡片。
        val saved = listOf(device("a", "office-pc", "192.168.137.1:9700"))
        val merged = mergeDiscovery(saved, parseDiscover("office-pc\t192.168.5.11:9711\n"))
        assertEquals("192.168.137.1:9700", merged.devices[0].addr)
        assertEquals(DiscoveryMatchBy.NONE, merged.matches[0].by)
    }

    @Test
    fun name_match_refuses_ambiguous_names() {
        val saved = listOf(
            device("a", "office-pc", "192.168.5.20:9700"),
            device("b", "office-pc", "192.168.5.30:9700"),
        )
        val merged = mergeDiscovery(saved, parseDiscover("office-pc\t192.168.5.11:9711\n"))
        assertEquals(2, merged.devices.size)
        assertEquals(DiscoveryMatchBy.NONE, merged.matches[0].by)
    }

    @Test
    fun merge_does_not_add_unknown_devices_unless_connecting() {
        val found = parseDiscover("lab\t192.168.5.40:9700\n")
        // 扫一眼不该往设备列表里塞陌生设备。
        assertEquals(0, mergeDiscovery(emptyList(), found).devices.size)
        val merged = mergeDiscovery(emptyList(), found, addNew = true)
        assertEquals(1, merged.devices.size)
        assertEquals("192.168.5.40:9700", merged.devices[0].addr)
        assertEquals("lab", merged.devices[0].name)
        // 新设备还没连过：不伪造 lastConnectedAt。
        assertEquals(0L, merged.devices[0].lastConnectedAt)
    }

    @Test
    fun moved_address_replaces_stale_card_at_same_address() {
        // 新地址上还挂着一张手填的旧卡：同一 host:port 只能有一条，旧的让位。
        val saved = listOf(
            device("a", "office-pc", "192.168.5.11:9700", fingerprint = FP),
            device("b", "manual", "192.168.5.20:9700"),
        )
        val merged = mergeDiscovery(saved, parseDiscover("office-pc\t192.168.5.20:9700\t" + FP + "\n"))
        assertEquals(1, merged.devices.size)
        assertEquals("a", merged.devices[0].id)
        assertEquals("192.168.5.20:9700", merged.devices[0].addr)
    }
}
