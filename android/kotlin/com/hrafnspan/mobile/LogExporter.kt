package com.hrafnspan.mobile

import android.content.ContentValues
import android.content.Context
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.util.Log
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream

/** 一次导出的结果：成功与否、落到哪、多大，界面直接拿它提示，不再自己拼字符串。 */
data class LogExportResult(
    val ok: Boolean,
    val fileName: String,
    val bytes: Long,
    val location: String,
    val message: String,
)

/** 一次清空的结果。 */
data class LogClearResult(val ok: Boolean, val bytes: Long, val message: String)

/** 把 filesDir 下的会话日志导出到系统「下载」目录，并支持清空：走 MediaStore.Downloads（Android 10+），不申请任何存储权限——用 RELATIVE_PATH 让系统替我们建目录，写之前先标 IS_PENDING=1，中途失败不会在「下载」里留下半个文件。 */
object LogExporter {

    private const val TAG = "Hrafnspan"

    /** 日志文件路径（与 Native.initLog 的落点一致）。 */
    fun logFile(context: Context): File = File(context.filesDir, LogExport.LOG_NAME)

    /** 当前日志体积；文件不存在算 0。 */
    fun size(context: Context): Long = logFile(context).let { if (it.isFile) it.length() else 0L }

    fun export(context: Context, now: Long = System.currentTimeMillis()): LogExportResult {
        val file = logFile(context)
        val bytes = if (file.isFile) file.length() else 0L
        if (bytes <= 0L) {
            return LogExportResult(false, "", 0L, LogExport.DISPLAY_DIR, LogExport.emptyMessage())
        }
        val name = LogExport.exportFileName(now)
        val location = LogExport.exportLocation(name)
        // minSdk 是 26，8.x 上没有免权限的公共目录写入口：不申请存储权限就只能如实说明。
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            return LogExportResult(
                false, name, bytes, location,
                "导出到「下载」需要 Android 10 及以上；当前系统可以先复制日志路径",
            )
        }
        val resolver = context.contentResolver
        var uri: Uri? = null
        try {
            val values = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, name)
                put(MediaStore.MediaColumns.MIME_TYPE, LogExport.MIME)
                put(MediaStore.MediaColumns.RELATIVE_PATH, LogExport.RELATIVE_DIR)
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                ?: return LogExportResult(
                    false, name, bytes, location,
                    "系统没有为「下载」目录返回可写位置，请稍后重试",
                )
            FileInputStream(file).use { input ->
                val out = resolver.openOutputStream(uri)
                    ?: return LogExportResult(
                        false, name, bytes, location,
                        "打开「下载」写入通道失败，请稍后重试",
                    )
                out.use { input.copyTo(it) }
            }
            resolver.update(
                uri,
                ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) },
                null,
                null,
            )
            // 名字以系统实际落盘为准：MediaStore 可能按 MIME 补/改扩展名，提示里写真实文件名，用户才不会在「下载」里找不到。
            val actualName = actualDisplayName(resolver, uri) ?: name
            val actualLocation = LogExport.exportLocation(actualName)
            Log.i(TAG, "日志已导出 name=" + actualName + " bytes=" + bytes)
            return LogExportResult(
                true, actualName, bytes, actualLocation,
                LogExport.exportSummary(actualName, bytes),
            )
        } catch (e: Exception) {
            uri?.let { runCatching { resolver.delete(it, null, null) } }
            Log.w(TAG, "日志导出失败：" + e.message)
            return LogExportResult(
                false, name, bytes, location,
                "导出失败：" + (e.message ?: "未知原因"),
            )
        }
    }

    /** 读回系统落盘后的文件名；查询失败就用调用方给的名字，不影响导出本身。 */
    private fun actualDisplayName(
        resolver: android.content.ContentResolver,
        uri: Uri,
    ): String? = try {
        resolver.query(uri, arrayOf(MediaStore.MediaColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor -> if (cursor.moveToFirst()) cursor.getString(0) else null }
    } catch (e: Exception) {
        null
    }

    /** 清空日志：截断而不是删除文件——Rust 侧的日志句柄是常开的，删掉文件后它的后续写入会落到不存在的 inode 上，新日志就再也看不到了。 */
    fun clear(context: Context): LogClearResult {
        val file = logFile(context)
        val before = if (file.isFile) file.length() else 0L
        if (before <= 0L) {
            return LogClearResult(false, 0L, LogExport.clearEmptyMessage())
        }
        return try {
            FileOutputStream(file, false).use { }
            Log.i(TAG, "日志已清空 bytes=" + before)
            LogClearResult(true, before, LogExport.clearSummary(before))
        } catch (e: Exception) {
            Log.w(TAG, "清空日志失败：" + e.message)
            LogClearResult(false, 0L, "清空失败：" + (e.message ?: "未知原因"))
        }
    }
}