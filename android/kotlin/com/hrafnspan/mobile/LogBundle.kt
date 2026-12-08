package com.hrafnspan.mobile

import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/** 日志包的纯逻辑：文件名、zip 里放什么、清单长什么样。不碰 Android API，单测用临时目录就能验证「导出的包能不能解开、内容对不对」；真正读 logcat、写 cache、走 FileProvider 的部分在 [LogBundleExport]。 */
object LogBundle {

    /** zip 文件名前缀：与单文件日志的 hrafnspan- 区分，收到的人一眼知道这是整包。 */
    const val ZIP_PREFIX = "hrafnspan-logs-"

    /** 包里的固定条目名。 */
    const val ENTRY_LOG = "hrafnspan-mobile.log"
    const val ENTRY_LOGCAT = "logcat.txt"
    const val ENTRY_MANIFEST = "manifest.txt"

    /** 一个待写入 zip 的条目；[note] 只用于清单（例如「logcat 被系统限制，已跳过」）。 */
    data class Entry(val name: String, val bytes: ByteArray, val note: String = "")

    /** 导出清单需要的事实，全部由调用方传进来，方便单测断言。 */
    data class Manifest(
        val exportedAt: String,
        val appVersion: String,
        val versionCode: Int,
        val device: String,
        val android: String,
        val entries: List<Entry>,
    )

    /** zip 名带秒级时间戳：同一秒内重复导出也不会互相覆盖。 */
    fun zipFileName(now: Long, zone: TimeZone = TimeZone.getDefault()): String {
        val format = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US)
        format.timeZone = zone
        return ZIP_PREFIX + format.format(Date(now)) + ".zip"
    }

    /** 写 zip，返回落盘字节数；条目名重复时自动加 -2/-3 后缀——zip 不允许同名条目，直接写会让后者覆盖前者，用户以为导出了两份 logcat，实际只剩一份。 */
    @Throws(IOException::class)
    fun buildZip(target: File, entries: List<Entry>): Long {
        target.parentFile?.mkdirs()
        val used = HashSet<String>()
        ZipOutputStream(FileOutputStream(target)).use { zip ->
            for (entry in entries) {
                var name = entry.name
                var index = 2
                while (!used.add(name)) {
                    val dot = entry.name.lastIndexOf('.')
                    name = if (dot > 0) {
                        entry.name.substring(0, dot) + "-" + index + entry.name.substring(dot)
                    } else {
                        entry.name + "-" + index
                    }
                    index++
                }
                zip.putNextEntry(ZipEntry(name))
                zip.write(entry.bytes)
                zip.closeEntry()
            }
        }
        return if (target.isFile) target.length() else 0L
    }

    /** 清单文本：谁、什么时候、哪个版本、包里有什么，以及被跳过的部分为什么跳过。 */
    fun manifestText(manifest: Manifest): String {
        val out = StringBuilder()
        out.append("Hrafnspan 安卓日志包\n")
        out.append("导出时间: ").append(manifest.exportedAt).append('\n')
        out.append("应用版本: ").append(manifest.appVersion)
            .append(" (").append(manifest.versionCode).append(")\n")
        out.append("设备: ").append(manifest.device).append('\n')
        out.append("系统: ").append(manifest.android).append('\n')
        out.append("\n条目:\n")
        for (entry in manifest.entries) {
            out.append("- ").append(entry.name)
                .append(" (").append(entry.bytes.size).append(" 字节)")
            if (entry.note.isNotEmpty()) out.append("：").append(entry.note)
            out.append('\n')
        }
        return out.toString()
    }

    /** logcat 被系统限制时的说明：包照常可发，收件人要知道少了什么。 */
    fun logcatSkippedNote(reason: String): String = "logcat 未包含：" + reason
}
