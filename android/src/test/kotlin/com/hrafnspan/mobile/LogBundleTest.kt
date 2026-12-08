package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File
import java.io.FileInputStream
import java.nio.file.Files
import java.util.TimeZone
import java.util.zip.ZipInputStream

/** 日志包纯逻辑：文件名、zip 可解、条目内容与清单文案。 */
class LogBundleTest {

    @Test
    fun zip文件名带时间戳与zip后缀() {
        assertEquals(
            "hrafnspan-logs-19700101-000000.zip",
            LogBundle.zipFileName(0L, TimeZone.getTimeZone("UTC")),
        )
        assertEquals(
            "hrafnspan-logs-20240102-030405.zip",
            LogBundle.zipFileName(1_704_164_645_000L, TimeZone.getTimeZone("UTC")),
        )
    }

    @Test
    fun 打包后的zip能解开且内容一致() {
        val dir = Files.createTempDirectory("logbundle").toFile()
        try {
            val target = File(dir, "bundle.zip")
            val bytes = LogBundle.buildZip(
                target,
                listOf(
                    LogBundle.Entry(LogBundle.ENTRY_LOG, "会话日志".toByteArray(Charsets.UTF_8)),
                    LogBundle.Entry(LogBundle.ENTRY_LOGCAT, "01-01 00:00:00 I/Test: hi".toByteArray(Charsets.UTF_8)),
                ),
            )
            assertTrue("zip 应有内容", bytes > 0L)
            assertEquals(bytes, target.length())
            val entries = readZip(target)
            assertEquals(setOf(LogBundle.ENTRY_LOG, LogBundle.ENTRY_LOGCAT), entries.keys)
            assertEquals("会话日志", entries[LogBundle.ENTRY_LOG])
            assertTrue(entries[LogBundle.ENTRY_LOGCAT]!!.contains("I/Test"))
        } finally {
            dir.deleteRecursively()
        }
    }

    @Test
    fun 重名条目自动加序号不互相覆盖() {
        val dir = Files.createTempDirectory("logbundle").toFile()
        try {
            val target = File(dir, "dup.zip")
            LogBundle.buildZip(
                target,
                listOf(
                    LogBundle.Entry("log.txt", "a".toByteArray()),
                    LogBundle.Entry("log.txt", "b".toByteArray()),
                ),
            )
            val entries = readZip(target)
            // zip 不允许同名条目：第二份必须换个名字，否则用户以为有两份实际只剩一份。
            assertEquals(2, entries.size)
            assertEquals(setOf("log.txt", "log-2.txt"), entries.keys)
            assertEquals("a", entries["log.txt"])
            assertEquals("b", entries["log-2.txt"])
        } finally {
            dir.deleteRecursively()
        }
    }

    @Test
    fun 清单写清版本设备与跳过的logcat原因() {
        val manifest = LogBundle.Manifest(
            exportedAt = "2026-11-27 04:00:00",
            appVersion = "0.1.9",
            versionCode = 10,
            device = "Xiaomi Pad 5 (Xiaomi)",
            android = "Android 15 / API 35",
            entries = listOf(
                LogBundle.Entry(LogBundle.ENTRY_LOG, ByteArray(2048), "会话日志"),
                LogBundle.Entry(LogBundle.ENTRY_LOGCAT, ByteArray(0), LogBundle.logcatSkippedNote("系统拒绝")),
            ),
        )
        val text = LogBundle.manifestText(manifest)
        assertTrue(text, text.contains("0.1.9"))
        assertTrue(text, text.contains("Xiaomi Pad 5"))
        assertTrue(text, text.contains("Android 15"))
        assertTrue(text, text.contains("hrafnspan-mobile.log (2048 字节)"))
        assertTrue(text, text.contains("logcat 未包含：系统拒绝"))
    }

    private fun readZip(file: File): Map<String, String> {
        val out = LinkedHashMap<String, String>()
        ZipInputStream(FileInputStream(file)).use { zip ->
            while (true) {
                val entry = zip.nextEntry ?: break
                out[entry.name] = zip.readBytes().toString(Charsets.UTF_8)
                zip.closeEntry()
            }
        }
        return out
    }
}
