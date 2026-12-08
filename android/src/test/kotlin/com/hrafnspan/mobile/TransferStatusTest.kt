package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 状态行解析（P1-11 续传提示的界面侧）。
 *
 * Rust 侧把 resume_from 放在第七段；第六段之前的老格式必须继续可用——
 * 升级过程中 App 与 so 版本可能短暂不一致，状态行不能因此变空白。
 */
class TransferStatusTest {

    @Test
    fun 七段状态行解析出续传起点() {
        val st = TransferStatus.parse("1|0|a_b_c.bin|4200|10000||4200")!!
        assertTrue(st.active)
        assertEquals("a_b_c.bin", st.name)
        assertEquals(4200L, st.sent)
        assertEquals(10000L, st.total)
        assertEquals(4200L, st.resumeFrom)
        assertEquals(42, st.percent)
        assertTrue(st.resumed)
        assertEquals("  继续传输 42%（已跳过 4.1 KB）", st.resumeLabel())
    }

    @Test
    fun 六段老格式按从头传处理() {
        val st = TransferStatus.parse("1|0|a_b_c.bin|0|10000||")!!
        assertEquals(0L, st.resumeFrom)
        assertEquals("", st.resumeLabel())
        assertEquals(0, st.percent)
    }

    @Test
    fun 第七段坏值不影响其余字段() {
        // so 版本旧/字段被截断时不能整行丢弃：按 0 处理，状态行照常显示。
        val st = TransferStatus.parse("1|0|n|10|100||oops")!!
        assertEquals(0L, st.resumeFrom)
        assertEquals(10, st.percent)
    }

    @Test
    fun 坏数据返回null() {
        assertNull(TransferStatus.parse(null))
        assertNull(TransferStatus.parse(""))
        assertNull(TransferStatus.parse("1|0|n|10|100"))
        assertNull(TransferStatus.parse("1|0|n|abc|100||0"))
        assertNull(TransferStatus.parse("1|0|n|10|abc||0"))
    }

    @Test
    fun 百分比夹在0到100之间() {
        assertEquals(100, TransferStatus.parse("1|1|n|100|100||0")!!.percent)
        assertEquals(100, TransferStatus.parse("1|1|n|120|100||0")!!.percent)
        assertEquals(0, TransferStatus.parse("1|1|n|0|0||0")!!.percent)
        assertEquals(0, TransferStatus.parse("1|1|n|5|0||0")!!.percent)
    }

    @Test
    fun 字节数对人读() {
        assertEquals("512 B", TransferStatus.formatBytes(512))
        assertEquals("10.0 KB", TransferStatus.formatBytes(10240))
        assertEquals("4.1 KB", TransferStatus.formatBytes(4200))
        assertEquals("1.0 MB", TransferStatus.formatBytes(1024L * 1024L))
    }
}
