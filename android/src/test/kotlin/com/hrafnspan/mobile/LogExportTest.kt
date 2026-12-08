package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.util.TimeZone

/** 日志导出的纯逻辑：文件名、体积、提示文案（不碰 Android API）。 */
class LogExportTest {

    private val utc: TimeZone = TimeZone.getTimeZone("UTC")

    @Test
    fun 导出文件名是本地时间戳加log后缀() {
        assertEquals("hrafnspan-19700101-000000.log", LogExport.exportFileName(0L, utc))
        // 2024-01-02T03:04:05Z：秒级时间戳要落在文件名里，同一秒内的重复导出另算。
        assertEquals("hrafnspan-20240102-030405.log", LogExport.exportFileName(1_704_164_645_000L, utc))
    }

    @Test
    fun 体积文案按B到KB到MB分档() {
        assertEquals("0 B", LogExport.formatSize(0L))
        assertEquals("0 B", LogExport.formatSize(-5L))
        assertEquals("512 B", LogExport.formatSize(512L))
        // 1023 仍用字节：显示「1.0 KB」会让 900 字节和 1100 字节看起来一样大。
        assertEquals("1023 B", LogExport.formatSize(1023L))
        assertEquals("1.0 KB", LogExport.formatSize(1024L))
        assertEquals("1.5 KB", LogExport.formatSize(1536L))
        assertEquals("1.0 MB", LogExport.formatSize(1024L * 1024L))
        assertEquals("5.0 MB", LogExport.formatSize(5L * 1024L * 1024L))
    }

    @Test
    fun 导出摘要里必须同时有文件名和大小() {
        val text = LogExport.exportSummary("hrafnspan-20240102-030405.log", 2048L)
        assertTrue(text, text.contains("hrafnspan-20240102-030405.log"))
        assertTrue(text, text.contains("2.0 KB"))
        assertTrue(text, text.contains(LogExport.DISPLAY_DIR))
        assertEquals("下载/Hrafnspan/hrafnspan-x.log", LogExport.exportLocation("hrafnspan-x.log"))
    }

    @Test
    fun 空日志与清空各有独立提示() {
        assertTrue(LogExport.emptyMessage().contains("还没有日志"))
        assertEquals("已清空日志（1.0 KB）", LogExport.clearSummary(1024L))
        assertTrue(LogExport.clearEmptyMessage().contains("已经是空的"))
    }
}
