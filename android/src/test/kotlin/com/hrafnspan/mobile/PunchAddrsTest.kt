package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 「额外出口 IP」的校验、去重与持久化编码。
 *
 * 这些用例都跑在纯 JVM 上：PunchAddrs 刻意不碰 android.jar，就是为了让
 * 「哪些写法该被拒绝」能在不装 APK 的情况下被钉死。
 *
 * 最核心的一条：只填 IP，不填端口。端口是 NAT 为打洞套接字分配的，用户在界面上
 * 既看不到也猜不到，所以任何带端口的写法都必须被拦下来并解释清楚。
 */
class PunchAddrsTest {

    private fun ok(raw: String): String = (PunchAddrs.check(raw) as PunchAddrs.Check.Ok).value

    private fun bad(raw: String): String = (PunchAddrs.check(raw) as PunchAddrs.Check.Bad).message

    @Test
    fun 合法的IPv4被归一化() {
        assertEquals("1.2.3.4", ok(" 1.2.3.4 "))
        // 前导零收敛：否则 "001.002.003.004" 会和 "1.2.3.4" 变成两条。
        assertEquals("1.2.3.4", ok("001.002.003.004"))
        assertEquals("203.0.113.7", ok("203.0.113.7"))
    }

    @Test
    fun 合法的IPv6被归一化() {
        // 裸 IPv6 在「只填 IP」之后不再有端口歧义，可以直接收。
        assertEquals("2408:8207::1", ok("2408:8207::1"))
        // 大小写归一，否则同一个地址会以两种写法各占一条名额。
        assertEquals("2408:8207::abcd", ok("2408:8207::ABCD"))
        // 照 URL 习惯加的方括号也认，但归一化时去掉。
        assertEquals("::1", ok("[::1]"))
        assertEquals("::1", ok("[::1]").let { it })
        assertTrue(bad("2001:db8::1::2").contains("IPv6"))
    }

    @Test
    fun 带端口被拒绝并说明端口不用填() {
        // 用户按老格式写 ip:port 时必须明确告诉他端口由程序补齐，而不是报「格式错」。
        assertTrue(bad("1.2.3.4:51234").contains("不要端口"))
        assertTrue(bad("[2408:8207::1]:51234").contains("不要端口"))
        assertEquals(PunchAddrs.PORT_UNNEEDED, bad("1.2.3.4:80"))
    }

    @Test
    fun 域名与空值被拒绝() {
        assertTrue(bad("example.com").contains("域名"))
        assertTrue(bad("").contains("填一个 IP"))
        assertTrue(bad("   ").contains("填一个 IP"))
        assertTrue(bad("1.2.3.256").contains("四段"))
        assertTrue(bad("1.2.3").contains("四段"))
        assertTrue(bad("1.2.3.4.5").contains("四段"))
    }

    @Test
    fun 重复项被去重并保留首次出现顺序() {
        assertEquals(
            listOf("1.2.3.4", "5.6.7.8"),
            PunchAddrs.sanitize(listOf("1.2.3.4", "5.6.7.8", " 001.002.003.004")),
        )
        // 语义相同但写法不同的 IPv6（::1 与 0:0:0:0:0:0:0:1）不做展开去重：
        // 只收敛大小写与前导零，避免为了「文本归并」写一套完整的 IPv6 压缩算法。
        assertEquals(
            listOf("::1", "0:0:0:0:0:0:0:1"),
            PunchAddrs.sanitize(listOf("::1", "0:0:0:0:0:0:0:1")),
        )
        // 旧版本落盘的 ip:port 会被读盘侧过滤掉，不会变成拨不通的候选。
        assertEquals(
            listOf("1.2.3.4"),
            PunchAddrs.sanitize(listOf("1.2.3.4:5000", "1.2.3.4")),
        )
    }

    @Test
    fun 超过六条被拒绝并给出指定提示() {
        val six = (1..6).map { "10.0.0." + it }
        val result = PunchAddrs.add(six, "10.0.0.7")
        assertTrue(result is PunchAddrs.Check.Bad)
        assertEquals(PunchAddrs.MAX_MESSAGE, (result as PunchAddrs.Check.Bad).message)
        assertEquals("最多 6 条，自动候选已占 2 条", PunchAddrs.MAX_MESSAGE)
        // 落盘侧同样只留 6 条：手改 SharedPreferences 塞 8 条也不会下发 8 条。
        val eight = (1..8).map { "10.0.0." + it }
        assertEquals(6, PunchAddrs.sanitize(eight).size)
        // 还有空位时照常收下。
        assertEquals("10.0.0.7", (PunchAddrs.add(six.dropLast(1), "10.0.0.7") as PunchAddrs.Check.Ok).value)
    }

    @Test
    fun 新增时重复项单独提示() {
        val result = PunchAddrs.add(listOf("1.2.3.4"), "1.2.3.4")
        assertEquals("这条已经在列表里了", (result as PunchAddrs.Check.Bad).message)
    }

    @Test
    fun JSON编码解码往返() {
        val list = listOf("1.2.3.4", "2408:8207::1")
        val text = PunchAddrs.encode(list)
        assertEquals("[\"1.2.3.4\",\"2408:8207::1\"]", text)
        assertEquals(list, PunchAddrs.decode(text))
        // 坏 JSON / 非字符串元素不抛：按空或跳过处理。
        assertEquals(emptyList<String>(), PunchAddrs.decode("[{oops"))
        assertEquals(emptyList<String>(), PunchAddrs.decode("{\"a\":1}"))
        assertEquals(listOf("1.2.3.4"), PunchAddrs.decode("[\"1.2.3.4:80\",\"1.2.3.4\",42]"))
        assertEquals(emptyList<String>(), PunchAddrs.decode(""))
        assertEquals("[]", PunchAddrs.encode(emptyList()))
    }

    @Test
    fun csv与探测结果展示() {
        assertEquals("1.2.3.4,5.6.7.8", PunchAddrs.csv(listOf("1.2.3.4", "5.6.7.8")))
        assertEquals("", PunchAddrs.csv(emptyList()))
        // STUN 探测回来的是观测到的映射，带端口；它不是用户输入，展示时原样保留。
        assertEquals("183.134.225.13:6123", PunchAddrs.normalizeProbe(" 183.134.225.13:6123 "))
        assertEquals(null, PunchAddrs.normalizeProbe("183.134.225.13"))
        assertEquals(null, PunchAddrs.normalizeProbe("183.134.225.13:0"))
        val now = 1_700_000_000_000L
        assertEquals("未检测", PunchAddrs.probeSummary("", 0L, now))
        assertEquals("183.134.225.13:6123 · 3 分钟前", PunchAddrs.probeSummary("183.134.225.13:6123", now - 180_000L, now))
        assertEquals("183.134.225.13:6123 · 刚刚", PunchAddrs.probeSummary("183.134.225.13:6123", now - 5_000L, now))
        assertEquals("183.134.225.13:6123 · 2 小时前", PunchAddrs.probeSummary("183.134.225.13:6123", now - 7_200_000L, now))
        // 时间是 0 或倒流（改过系统时间）时只显示地址，不显示算错的「几分钟前」。
        assertEquals("1.2.3.4:80", PunchAddrs.probeSummary("1.2.3.4:80", 0L, now))
        assertEquals("1.2.3.4:80", PunchAddrs.probeSummary("1.2.3.4:80", now + 10_000L, now))
    }

    @Test
    fun NAT类型按条目保存与往返() {
        // 用户可以在高级选项里为每条出口选 NAT1-4 或自动（默认）。
        val added = PunchAddrs.add(emptyList(), "203.0.113.7", PunchAddrs.NatType.NAT4)
        assertEquals("203.0.113.7#nat4", (added as PunchAddrs.Check.Ok).value)
        assertEquals(PunchAddrs.NatType.NAT4, PunchAddrs.entryNat("203.0.113.7#nat4"))
        assertEquals("203.0.113.7", PunchAddrs.entryIp("203.0.113.7#nat4"))
        // auto 不写后缀，旧值形态保持干净。
        val auto = PunchAddrs.add(emptyList(), "203.0.113.8")
        assertEquals("203.0.113.8", (auto as PunchAddrs.Check.Ok).value)
        assertEquals(PunchAddrs.NatType.AUTO, PunchAddrs.entryNat("203.0.113.8"))

        // 落盘 → 读盘 → 下发：类型不能在中途丢。
        val list = listOf("203.0.113.7#nat4", "203.0.113.8", "2001:db8::9#nat2")
        assertEquals(list, PunchAddrs.decode(PunchAddrs.encode(list)))
        assertEquals("203.0.113.7#nat4,203.0.113.8,2001:db8::9#nat2", PunchAddrs.csv(list))
    }

    @Test
    fun NAT类型可以写在条目里也可以由参数给() {
        val inline = PunchAddrs.check("203.0.113.7#nat3")
        assertEquals("203.0.113.7#nat3", (inline as PunchAddrs.Check.Ok).value)
        // 显式参数优先，避免界面选择与手输后缀打架。
        val explicit = PunchAddrs.check("203.0.113.7#nat3", PunchAddrs.NatType.NAT1)
        assertEquals("203.0.113.7#nat1", (explicit as PunchAddrs.Check.Ok).value)
        val bad = PunchAddrs.check("203.0.113.7#nat9")
        assertTrue((bad as PunchAddrs.Check.Bad).message.contains("未知的 NAT 类型"))
    }

    @Test
    fun 同一IP不同类型不占两个名额() {
        val result = PunchAddrs.add(listOf("203.0.113.7#nat4"), "203.0.113.7", PunchAddrs.NatType.AUTO)
        assertEquals("这条已经在列表里了", (result as PunchAddrs.Check.Bad).message)
    }

    @Test
    fun 端口保持类型往返() {
        // 分流出口/静态映射：公网端口等于本机端口，Rust 侧据此走 LocalOnly。
        val added = PunchAddrs.add(emptyList(), "39.185.147.24", PunchAddrs.NatType.PRESERVE)
        assertEquals("39.185.147.24#preserve", (added as PunchAddrs.Check.Ok).value)
        assertEquals(PunchAddrs.NatType.PRESERVE, PunchAddrs.entryNat("39.185.147.24#preserve"))
        assertEquals("39.185.147.24", PunchAddrs.entryIp("39.185.147.24#preserve"))
        // 三端文案必须逐字一致。
        assertEquals("端口保持", PunchAddrs.NatType.PRESERVE.label)
        assertEquals("公网端口等于本机端口（分流出口/静态映射）", PunchAddrs.NatType.PRESERVE.hint)
        assertEquals("同时按本地端口与观测端口试", PunchAddrs.NatType.AUTO.hint)
        // 契约里 Rust 也认 #5 的数字写法；读盘时归一到 #preserve，落盘只有一种形态。
        assertEquals("203.0.113.9#preserve", (PunchAddrs.check("203.0.113.9#5") as PunchAddrs.Check.Ok).value)
        // 落盘 → 读盘 → 下发：端口保持不能在途中被降级成 auto。
        val list = listOf("39.185.147.24#preserve", "203.0.113.8")
        assertEquals(list, PunchAddrs.decode(PunchAddrs.encode(list)))
        assertEquals("39.185.147.24#preserve,203.0.113.8", PunchAddrs.csv(list))
    }

    @Test
    fun 就地改类型不改顺序也不丢条目() {
        val before = listOf("39.185.147.24#nat4", "203.0.113.8", "2001:db8::9#nat2", "10.0.0.1#nat1")
        val after = PunchAddrs.setNat(before, "39.185.147.24", PunchAddrs.NatType.PRESERVE)
        // 只换后缀：位置、其它条目、条数全不变（删了重加会把这条挪到末尾）。
        assertEquals(
            listOf("39.185.147.24#preserve", "203.0.113.8", "2001:db8::9#nat2", "10.0.0.1#nat1"),
            after,
        )
        assertEquals(4, after.size)
        // 改回自动时后缀被摘掉，仍然是同一格，不会变成第二条。
        assertEquals(
            listOf("39.185.147.24", "203.0.113.8"),
            PunchAddrs.setNat(listOf("39.185.147.24#nat4", "203.0.113.8"), "39.185.147.24", PunchAddrs.NatType.AUTO),
        )
        // 大小写不同的 IPv6 按同一个 IP 处理（sanitize 已归一）。
        assertEquals(
            listOf("2001:db8::1#preserve"),
            PunchAddrs.setNat(listOf("2001:DB8::1#nat4"), "2001:db8::1", PunchAddrs.NatType.PRESERVE),
        )
        // 不在列表里的 IP 原样返回：纯函数，不抛也不新增。
        assertEquals(
            listOf("203.0.113.8"),
            PunchAddrs.setNat(listOf("203.0.113.8"), "203.0.113.9", PunchAddrs.NatType.PRESERVE),
        )
    }
}
