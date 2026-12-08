package com.hrafnspan.mobile

import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.TimeZone

/** 日志导出的纯逻辑：文件名、体积文案、结果摘要。与 Android API 无关、能在纯 JVM 上测（文件名错一位、体积少一个数量级，用户拿到的就是废文件）；真正落盘的 MediaStore 调用在 [LogExporter] 里。 */
object LogExport {

    /** Rust 侧日志文件名（Native.initLog 写入 filesDir 下的这个名字）。 */
    const val LOG_NAME = "hrafnspan-mobile.log"

    /** MediaStore 相对路径：系统「下载」目录下的子目录，Android 10+ 不需要存储权限。 */
    const val RELATIVE_DIR = "Download/Hrafnspan"

    /** 给人看的位置文案，与 [RELATIVE_DIR] 一一对应。 */
    const val DISPLAY_DIR = "下载/Hrafnspan"

    /** 导出的 MIME：八位字节流。不用 text/plain 是因为 MediaStore 会按 MIME 补扩展名，`*.log` 会被改成 `*.log.txt`，多一个后缀只会让人怀疑导错了文件。 */
    const val MIME = "application/octet-stream"

    private const val KB = 1024L
    private const val MB = KB * 1024L

    /** 导出文件名带时间戳：同一秒内重复导出也不会在「下载」里堆成系统自动改名的 hrafnspan-mobile (1).log，排查时一眼知道是哪一次。 */
    fun exportFileName(now: Long, zone: TimeZone = TimeZone.getDefault()): String {
        val format = SimpleDateFormat("yyyyMMdd-HHmmss", Locale.US)
        format.timeZone = zone
        return "hrafnspan-" + format.format(Date(now)) + ".log"
    }

    /** 体积文案：B / KB / MB。小于 1 KiB 用字节，避免出现「0.0 KB」这种没信息量的读数。 */
    fun formatSize(bytes: Long): String = when {
        bytes <= 0L -> "0 B"
        bytes < KB -> bytes.toString() + " B"
        bytes < MB -> String.format(Locale.US, "%.1f KB", bytes / KB.toDouble())
        else -> String.format(Locale.US, "%.1f MB", bytes / MB.toDouble())
    }

    /** 导出位置的完整文案：下载/Hrafnspan/hrafnspan-20261126-231012.log。 */
    fun exportLocation(fileName: String): String = DISPLAY_DIR + "/" + fileName

    /** 导出成功后的提示：文件名与大小都要出现，用户才知道去哪儿找、值不值得发。 */
    fun exportSummary(fileName: String, bytes: Long): String =
        "已导出 " + fileName + "（" + formatSize(bytes) + "）到 " + DISPLAY_DIR

    /** 没有日志时的提示：不是错误，先把用户该做什么说清楚。 */
    fun emptyMessage(): String = "还没有日志：先连一次会话或打开一次 App，再来导出"

    /** 清空成功的提示。 */
    fun clearSummary(bytes: Long): String = "已清空日志（" + formatSize(bytes) + "）"

    /** 日志本来就空。 */
    fun clearEmptyMessage(): String = "日志已经是空的"
}