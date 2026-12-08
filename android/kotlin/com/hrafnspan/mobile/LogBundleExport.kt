package com.hrafnspan.mobile

import android.content.ClipData
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.util.Log
import androidx.core.content.FileProvider
import java.io.ByteArrayOutputStream
import java.io.File
import java.io.FileInputStream
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.TimeUnit

/** 一次打包的结果：zip 在哪、多大、logcat 有没有进来。 */
data class LogBundleResult(
    val file: File,
    val bytes: Long,
    val logcatNote: String,
    val message: String,
)

/** 把会话日志 + 最近 logcat 打成一个 zip 放 cache，再用 FileProvider 分享出去：FileProvider 只暴露 CACHE 这一条路径，cache 里的包随时可清，也不会把正在写的日志文件交出去；分享用 ACTION_SEND + FLAG_GRANT_READ_URI_PERMISSION，不需要任何存储权限。 */
object LogBundleExport {

    private const val TAG = "Hrafnspan"
    private const val CACHE_DIR = "log-exports"
    private const val AUTHORITY_SUFFIX = ".fileprovider"

    /** FileProvider 的 authority：与 AndroidManifest 里的 applicationId.fileprovider 对应。 */
    fun authority(context: Context): String = context.packageName + AUTHORITY_SUFFIX

    fun exportDir(context: Context): File = File(context.cacheDir, CACHE_DIR)

    /** cache 目录（整个 cacheDir，不只是日志包）的当前体积，设置页用来显示。 */
    fun cacheSize(context: Context): Long = dirSize(context.cacheDir)

    private fun dirSize(dir: File): Long {
        if (!dir.exists()) return 0L
        if (dir.isFile) return dir.length()
        val children = dir.listFiles() ?: return 0L
        var sum = 0L
        for (child in children) sum += dirSize(child)
        return sum
    }

    /** 清空 cache（含历史日志包），返回释放的字节数；日志本体在 filesDir，不受影响。 */
    fun clearCache(context: Context): Long {
        val before = cacheSize(context)
        deleteChildren(context.cacheDir)
        val after = cacheSize(context)
        Log.i(TAG, "已清空应用缓存 before=" + before + " after=" + after)
        return (before - after).coerceAtLeast(0L)
    }

    private fun deleteChildren(dir: File) {
        val children = dir.listFiles() ?: return
        for (child in children) {
            runCatching {
                if (child.isDirectory) child.deleteRecursively() else child.delete()
            }.onFailure { Log.w(TAG, "清理缓存失败 " + child.name + "：" + it.message) }
        }
    }

    /** 打包。返回 null 表示日志与 logcat 都空，没有可导出的内容。 */
    fun build(context: Context, now: Long = System.currentTimeMillis()): LogBundleResult? {
        val logFile = LogExporter.logFile(context)
        val logBytes = if (logFile.isFile) logFile.length() else 0L
        val logcat = recentLogcat()
        if (logBytes <= 0L && logcat.bytes == null) {
            return null
        }
        val entries = ArrayList<LogBundle.Entry>()
        if (logBytes > 0L) {
            entries.add(LogBundle.Entry(LogBundle.ENTRY_LOG, logFile.readBytes()))
        }
        if (logcat.bytes != null) {
            entries.add(LogBundle.Entry(LogBundle.ENTRY_LOGCAT, logcat.bytes, logcat.note))
        }
        val manifest = LogBundle.Manifest(
            exportedAt = SimpleDateFormat("yyyy-MM-dd HH:mm:ss", Locale.US).format(Date(now)),
            appVersion = BuildConfig.VERSION_NAME,
            versionCode = BuildConfig.VERSION_CODE,
            device = Build.MODEL + " (" + Build.MANUFACTURER + ")",
            android = "Android " + Build.VERSION.RELEASE + " / API " + Build.VERSION.SDK_INT,
            entries = entries,
        )
        entries.add(
            LogBundle.Entry(
                LogBundle.ENTRY_MANIFEST,
                LogBundle.manifestText(manifest).toByteArray(Charsets.UTF_8),
            ),
        )
        val file = File(exportDir(context), LogBundle.zipFileName(now))
        val bytes = try {
            LogBundle.buildZip(file, entries)
        } catch (e: Exception) {
            Log.w(TAG, "打包日志失败：" + e.message)
            return null
        }
        pruneOldExports(context)
        val note = if (logcat.bytes == null) LogBundle.logcatSkippedNote(logcat.note) else logcat.note
        val message = "已生成 " + file.name + "（" + LogExport.formatSize(bytes) + "）"
        Log.i(TAG, "日志包已生成 name=" + file.name + " bytes=" + bytes + " logcat=" + note)
        return LogBundleResult(file, bytes, note, message)
    }

    /** 只保留最近 5 个包：cache 也该有上限，不能每点一次导出就多几十 MB。 */
    private fun pruneOldExports(context: Context) {
        val files = exportDir(context).listFiles()?.filter { it.isFile }?.sortedByDescending { it.lastModified() }
            ?: return
        files.drop(5).forEach { runCatching { it.delete() } }
    }

    /** 分享意图：FileProvider 的 content URI + 读权限，接收方才能打开。 */
    fun share(context: Context, file: File): Intent {
        val uri: Uri = FileProvider.getUriForFile(context, authority(context), file)
        val send = Intent(Intent.ACTION_SEND).apply {
            type = "application/zip"
            putExtra(Intent.EXTRA_STREAM, uri)
            putExtra(Intent.EXTRA_SUBJECT, "Hrafnspan 日志包 " + file.name)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
            // 部分 ROM 只看 ClipData 给权限，不认 EXTRA_STREAM 上的 flag。
            clipData = ClipData.newRawUri("日志包", uri)
        }
        return Intent.createChooser(send, "分享日志包")
    }

    /** 另存到「下载/Hrafnspan」：不想分享时也能在文件管理器里找到。Android 10+ 免权限。 */
    fun saveToDownloads(context: Context, result: LogBundleResult): LogExportResult {
        val name = result.file.name
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
            return LogExportResult(
                false, name, result.bytes, LogExport.DISPLAY_DIR,
                "保存到「下载」需要 Android 10 及以上；当前系统可以用分享保存",
            )
        }
        val resolver = context.contentResolver
        var uri: Uri? = null
        return try {
            val values = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, name)
                put(MediaStore.MediaColumns.MIME_TYPE, "application/zip")
                put(MediaStore.MediaColumns.RELATIVE_PATH, LogExport.RELATIVE_DIR)
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                ?: return LogExportResult(false, name, result.bytes, LogExport.DISPLAY_DIR, "系统没有为「下载」返回可写位置")
            FileInputStream(result.file).use { input ->
                val out = resolver.openOutputStream(uri)
                    ?: return LogExportResult(false, name, result.bytes, LogExport.DISPLAY_DIR, "打开「下载」写入通道失败")
                out.use { input.copyTo(it) }
            }
            resolver.update(uri, ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) }, null, null)
            Log.i(TAG, "日志包已保存到下载 name=" + name + " bytes=" + result.bytes)
            LogExportResult(
                true, name, result.bytes, LogExport.exportLocation(name),
                "已保存到 " + LogExport.DISPLAY_DIR + "/" + name,
            )
        } catch (e: Exception) {
            uri?.let { runCatching { resolver.delete(it, null, null) } }
            Log.w(TAG, "保存日志包失败：" + e.message)
            LogExportResult(false, name, result.bytes, LogExport.DISPLAY_DIR, "保存失败：" + (e.message ?: "未知原因"))
        }
    }

    /** logcat 抓取结果：拿不到时 bytes 为 null，note 说明原因（包照发）。 */
    data class LogcatCapture(val bytes: ByteArray?, val note: String)

    /** 读最近 maxLines 行 logcat：不依赖 adb，是 App 自己 fork 的。Android 10+ 收紧了跨应用日志读取，普通应用常只看到自己进程甚至被拒绝——那就跳过并在清单里写清楚原因，不把整次导出搞失败。 */
    fun recentLogcat(maxLines: Int = 4000, timeoutMs: Long = 3000L): LogcatCapture {
        var process: Process? = null
        return try {
            val builder = ProcessBuilder("logcat", "-d", "-t", maxLines.toString(), "-v", "threadtime")
            builder.redirectErrorStream(true)
            process = builder.start()
            val out = ByteArrayOutputStream()
            val reader = Thread {
                runCatching { process.inputStream.use { it.copyTo(out) } }
            }.apply { isDaemon = true; start() }
            if (!process.waitFor(timeoutMs, TimeUnit.MILLISECONDS)) {
                process.destroy()
                return LogcatCapture(null, "logcat 读取超时（>" + (timeoutMs / 1000) + " 秒）")
            }
            reader.join(1000)
            val text = out.toString("UTF-8")
            when {
                text.isBlank() -> LogcatCapture(null, "logcat 无输出（系统限制或缓冲为空）")
                text.contains("Permission Denial") || text.contains("not allowed to read") ->
                    LogcatCapture(null, "系统拒绝读取 logcat（Android 10+ 权限限制）")
                else -> LogcatCapture(text.toByteArray(Charsets.UTF_8), "logcat 最近 " + text.lineSequence().count() + " 行")
            }
        } catch (e: Exception) {
            Log.w(TAG, "读取 logcat 失败：" + e.message)
            LogcatCapture(null, "logcat 不可用：" + (e.message ?: "未知原因"))
        } finally {
            runCatching { process?.destroy() }
        }
    }
}
