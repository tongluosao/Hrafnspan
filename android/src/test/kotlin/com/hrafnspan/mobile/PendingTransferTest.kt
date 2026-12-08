package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.nio.file.Files

/**
 * 未完成传输的记录格式与存取。
 *
 * 这里守的是一条底线：升级/断电/被系统杀掉之后，用户点「继续」时拿到的路径与
 * 进度必须还是他刚才那份文件的——所以转义、版本号、坏行跳过都要有测试。
 */
class PendingTransferTest {

    private fun rec(
        kind: String = PendingTransfer.KIND_FILE,
        local: String = "/data/user/0/com.hrafnspan.mobile/files/up.bin",
        dir: String = "",
        name: String = "up.bin",
        sent: Long = 12_845_056L,
        total: Long = 67_108_864L,
        ts: Long = 1_700_000_000_000L,
    ) = PendingTransfer(kind, local, dir, name, sent, total, ts)

    @Test
    fun 一条记录编码后能原样解回() {
        val t = rec()
        val back = PendingTransfer.decode(t.encode())!!
        assertEquals(t, back)
    }

    @Test
    fun 路径里的竖线换行反斜杠都被转义() {
        // 真机上文件名可以带竖线（Windows 侧不允许，但从剪贴板/SAF 来的路径谁都可能拼出来），
        // 换行则常见于被控端的怪目录名。不转义的话整条记录会被拆错。
        val t = rec(
            local = "/sdcard/a|b\\c\nnew.bin",
            dir = "sub|dir",
            name = "a|b\nc.bin",
        )
        val line = t.encode()
        assertFalse("一条记录里不能出现裸换行", line.contains('\n'))
        assertEquals(t, PendingTransfer.decode(line)!!)
    }

    @Test
    fun 未知版本与坏数字的行被丢弃() {
        assertNull(PendingTransfer.decode(""))
        assertNull(PendingTransfer.decode(null))
        assertNull(PendingTransfer.decode("2|file|/a|/b|c|1|2|3"))
        assertNull(PendingTransfer.decode("1|file|/a|/b|c|oops|2|3"))
        assertNull(PendingTransfer.decode("1|file|/a"))
    }

    @Test
    fun 多行里坏行不影响其它条并按时倒序() {
        val old = rec(name = "old.bin", ts = 100L)
        val fresh = rec(name = "fresh.bin", ts = 900L)
        val text = listOf(old.encode(), "垃圾行", fresh.encode()).joinToString("\n")
        val list = PendingTransfer.decodeAll(text)
        assertEquals(2, list.size)
        assertEquals("fresh.bin", list[0].name)
        assertEquals("old.bin", list[1].name)
        assertTrue(PendingTransfer.decodeAll(null).isEmpty())
    }

    @Test
    fun 最多保留二十条() {
        val many = (1..30).map { rec(name = "f$it.bin", ts = it.toLong()) }
        val text = PendingTransfer.encodeAll(many)
        val back = PendingTransfer.decodeAll(text)
        assertEquals(PendingTransfer.MAX_RECORDS, back.size)
        // 留最新的一批：时间戳 30 那条必须在，1 那条必须不在。
        assertEquals(30L, back[0].updatedAtMs)
        assertTrue(back.none { it.updatedAtMs == 1L })
    }

    @Test
    fun 进度文案按方向区分收发() {
        assertEquals("已发 12.3 MiB / 64.0 MiB", rec().progressText())
        assertEquals("已收 12.3 MiB / 64.0 MiB", rec(kind = PendingTransfer.KIND_PULL).progressText())
        // 拉取还没收到 FileStart：总大小未知，不能编一个数字出来。
        assertEquals("已收 0.0 MiB（大小待确认）",
            rec(kind = PendingTransfer.KIND_PULL, sent = 0L, total = 0L).progressText())
    }

    @Test
    fun 类型标签与MiB格式() {
        assertEquals("文件上传", rec().kindLabel())
        assertEquals("目录上传", rec(kind = PendingTransfer.KIND_DIR).kindLabel())
        assertEquals("下载", rec(kind = PendingTransfer.KIND_PULL).kindLabel())
        assertEquals("64.0 MiB", PendingTransfer.formatMiB(67_108_864L))
        assertEquals("0.0 MiB", PendingTransfer.formatMiB(-5L))
    }

    @Test
    fun 本地文件没了或大小变了就不能续() {
        val tmp = Files.createTempFile("hrafnspan-pending", ".bin").toFile()
        try {
            tmp.writeBytes(ByteArray(100))
            val ok = rec(local = tmp.absolutePath, total = 100L)
            assertTrue(ok.localStillValid())
            // 大小对不上：内容换了，拿旧偏移续会把对端写成两份拼起来。
            assertFalse(ok.copy(total = 200L).localStillValid())
            assertFalse(ok.copy(localPath = tmp.absolutePath + ".gone").localStillValid())
            // 拉取方向看的是对端与落盘，本地还没生成也算有效。
            assertTrue(ok.copy(kind = PendingTransfer.KIND_PULL, localPath = "/nope").localStillValid())
        } finally {
            tmp.delete()
        }
    }

    @Test
    fun 目录记录要求本地目录还在() {
        val dir = Files.createTempDirectory("hrafnspan-pending-dir").toFile()
        try {
            val t = rec(kind = PendingTransfer.KIND_DIR, local = dir.absolutePath, name = "tt")
            assertTrue(t.localStillValid())
            assertFalse(t.copy(localPath = File(dir, "nope").absolutePath).localStillValid())
        } finally {
            dir.delete()
        }
    }

    @Test
    fun 同一份传输反复记录只有一条() {
        val prefs = MapPrefsStore()
        val clock = longArrayOf(1_000L)
        val store = PendingTransferStore(prefs) { clock[0] }
        val t = store.begin(PendingTransfer.KIND_FILE, "/a/up.bin", "", "up.bin", 1024L)
        store.begin(PendingTransfer.KIND_FILE, "/a/up.bin", "", "up.bin", 1024L)
        assertEquals(1, store.count())
        clock[0] = 2_000L
        val next = store.update(t, 512L, 1024L)
        assertEquals(1, store.count())
        assertEquals(512L, store.list()[0].sent)
        assertEquals(2_000L, next.updatedAtMs)
        store.remove(next)
        assertEquals(0, store.count())
        // 清空后不能留下空字符串键：getString 会返回 "" 而不是缺省值的实现会把它当一条记录。
        assertNull(prefs.snapshot()[PendingTransferStore.KEY])
    }

    @Test
    fun 拉取进度到齐后文件名与路径一起更新且不留旧身份() {
        val prefs = MapPrefsStore()
        var clock = 1_000L
        val store = PendingTransferStore(prefs) { clock }
        val t = store.begin(PendingTransfer.KIND_PULL, "/data/files/recv/guess.bin",
            "/srv/data/real.bin", "guess.bin", 0L)
        clock = 2_000L
        val next = store.updatePull(t, "real.bin", "/data/files/recv/real.bin", 4096L, 8192L)
        assertEquals(1, store.count())
        assertEquals("real.bin", store.list()[0].name)
        assertEquals("/data/files/recv/real.bin", store.list()[0].localPath)
        assertEquals(4096L, store.list()[0].sent)
        assertEquals(8192L, store.list()[0].total)
        assertEquals(2_000L, next.updatedAtMs)
        // 名字为空时沿用旧名，不要把记录变成空名字。
        assertEquals("real.bin", store.updatePull(next, "", "", 8192L, 8192L).name)
    }

    @Test
    fun 不同传输各自一条且按新到旧排列() {
        val prefs = MapPrefsStore()
        var clock = 1_000L
        val store = PendingTransferStore(prefs) { clock }
        store.begin(PendingTransfer.KIND_FILE, "/a/one.bin", "", "one.bin", 10L)
        clock = 2_000L
        store.begin(PendingTransfer.KIND_PULL, "/data/files/recv", "/srv/two.bin", "two.bin", 20L)
        assertEquals(2, store.count())
        assertEquals("two.bin", store.list()[0].name)
        store.clear()
        assertEquals(0, store.count())
    }
}
