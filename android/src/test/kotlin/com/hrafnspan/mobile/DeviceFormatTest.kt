package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** 入口页的文本格式化与地址校验（与 UI 框架无关，纯 JVM 测）。 */
class DeviceFormatTest {
    @Test fun Windows会话地址保存角色但卡片只显示IP() {
        assertEquals("session://[2001:db8::1]:9800", DeviceFormat.normalizeAddress("SESSION://[2001:db8::1]:9800"))
        assertEquals("2001:db8::1", DeviceFormat.displayHost("session://[2001:db8::1]:9800"))
        assertEquals("127.0.0.1" to 19639, DeviceFormat.tcpProbeTarget("session://127.0.0.1:19639"))
    }
    @Test fun UDP卡片不误用TCP探测且加密TCP正确去掉协议前缀() {
        assertNull(DeviceFormat.tcpProbeTarget("quic://10.0.0.5:9800"))
        assertNull(DeviceFormat.tcpProbeTarget("UDP://10.0.0.5:9800"))
        assertEquals("10.0.0.5" to 9800,DeviceFormat.tcpProbeTarget("tls://10.0.0.5:9800"))
        assertEquals("2001:db8::1" to 9800,DeviceFormat.tcpProbeTarget("tcp://[2001:db8::1]:9800"))
    }

    @Test fun 跨网传输前缀保留并且卡片不显示协议和端口() {
        assertEquals("quic://10.0.0.5:9800", DeviceFormat.normalizeAddress("quic://10.0.0.5:9800"))
        assertEquals("quic://[2001:db8::1]:9800", DeviceFormat.normalizeAddress("quic://[2001:db8::1]:9800"))
        assertEquals("10.0.0.5", DeviceFormat.displayHost("quic://10.0.0.5:9800"))
        assertEquals("2001:db8::1", DeviceFormat.displayHost("quic://[2001:db8::1]:9800"))
    }

    @Test fun 卡片仅显示实际对端IP并保留拨号端口与IPv6方括号() {
        val device = Device("i", "书房", "10.0.0.5:9700", 60, 8000, true, "", 0,
            peerHost = "8.8.8.8")
        assertEquals("8.8.8.8 · 从未连接", DeviceFormat.subtitle(device, now))
        assertEquals("2001:db8::1", DeviceFormat.displayHost("[2001:db8::1]:9700"))
        assertEquals("2001:db8::1", DeviceFormat.displayHost("2001:db8::1"))
        assertEquals("[2001:db8::1]:9700", DeviceFormat.normalizeAddress("[2001:db8::1]:9700"))
        assertEquals("10.0.0.5:9700", device.addr)
    }

    private val now = 1_700_000_000_000L

    @Test
    fun 最近连接文案按时间分档() {
        assertEquals("从未连接", DeviceFormat.formatLastConnected(0L, now))
        assertEquals("刚刚", DeviceFormat.formatLastConnected(now - 5_000L, now))
        assertEquals("3 分钟前", DeviceFormat.formatLastConnected(now - 3 * 60_000L, now))
        assertEquals("2 小时前", DeviceFormat.formatLastConnected(now - 2 * 3_600_000L, now))
        assertEquals("3 天前", DeviceFormat.formatLastConnected(now - 3 * 86_400_000L, now))
        // 超过七天改用具体日期：跨周以后「几天前」已经不好估算。
        val dated = DeviceFormat.formatLastConnected(now - 10 * 86_400_000L, now)
        assertTrue("应为 yyyy-MM-dd HH:mm：" + dated, Regex("""\d{4}-\d{2}-\d{2} \d{2}:\d{2}""").matches(dated))
    }

    @Test
    fun 未来时间不显示负数() {
        assertEquals("刚刚", DeviceFormat.formatLastConnected(now + 60_000L, now))
    }

    @Test
    fun 卡片副标题是地址加最近连接() {
        val device = Device("i", "客厅", "10.0.0.5:9700", 60, 8000, true, "", 0L)
        assertEquals("10.0.0.5 · 从未连接", DeviceFormat.subtitle(device, now))
    }

    @Test
    fun 合法地址被规范化() {
        assertEquals("10.0.0.5:9700", DeviceFormat.normalizeAddress(" 10.0.0.5:9700 "))
        assertEquals("127.0.0.1:9700", DeviceFormat.normalizeAddress("127.0.0.1:09700"))
        assertEquals("my-pc.local:9760", DeviceFormat.normalizeAddress("my-pc.local:9760"))
    }

    @Test
    fun 缺端口或端口越界的地址被拒绝() {
        assertNull(DeviceFormat.normalizeAddress(""))
        assertNull(DeviceFormat.normalizeAddress("   "))
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5"))
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5:"))
        assertNull(DeviceFormat.normalizeAddress(":9700"))
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5:0"))
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5:70000"))
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5:abc"))
        assertNull(DeviceFormat.normalizeAddress("10.0 0.5:9700"))
    }

    @Test
    fun 只填主机时补默认端口() {
        assertEquals("10.0.0.5:9500", DeviceFormat.normalizeAddress("10.0.0.5", 9500))
        assertEquals("my-pc.local:9700", DeviceFormat.normalizeAddress(" my-pc.local ", 9700))
        // 显式写了端口就以用户写的为准。
        assertEquals("10.0.0.5:1234", DeviceFormat.normalizeAddress("10.0.0.5:1234", 9500))
        // 默认端口非法/为 0 时退回旧行为：必须显式写端口。
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5", 0))
        assertNull(DeviceFormat.normalizeAddress("10.0.0.5", 70000))
        assertNull(DeviceFormat.normalizeAddress("10.0 0.5", 9700))
    }

    @Test
    fun 有默认端口时提示里带上端口() {
        assertEquals("地址要写成 host:port（只填 IP 时用默认端口 9700）", DeviceFormat.addressError("10.0 0.5", 9700))
        assertNull(DeviceFormat.addressError("10.0.0.5", 9700))
        // 没有默认端口时保持原来的提示与旧测试一致。
        assertEquals(
            "地址要写成 host:port，例如 192.168.1.10:9700",
            DeviceFormat.addressError("10.0.0.5"),
        )
    }

    @Test
    fun 校验提示是中文且区分空与格式错() {
        assertEquals("地址不能为空", DeviceFormat.addressError("  "))
        assertEquals("地址要写成 host:port，例如 192.168.1.10:9700", DeviceFormat.addressError("10.0.0.5"))
        assertNull(DeviceFormat.addressError("10.0.0.5:9700"))
    }

    @Test
    fun 标题优先实名其次对端设备名最后地址() {
        val base = Device("i", "10.0.0.5:9700", "10.0.0.5:9700", 60, 8000, true, "", 0L)
        // 只填了地址：标题就是地址，不能显示成空。
        assertEquals("10.0.0.5", DeviceFormat.title(base))
        // 握手后对端自报的设备名接管标题。
        assertEquals("书房电脑", DeviceFormat.title(base.copy(peerName = "书房电脑")))
        // 用户改过名：压住对端自报的名字，重命名不会被下次连接悄悄改回去。
        assertEquals("客厅", DeviceFormat.title(base.copy(name = "客厅", peerName = "书房电脑")))
    }
}
