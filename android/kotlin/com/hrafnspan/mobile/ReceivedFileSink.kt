package com.hrafnspan.mobile

import android.content.ContentValues
import android.content.Context
import android.content.pm.PackageManager
import android.media.MediaScannerConnection
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.util.Log
import java.io.File
import java.io.FileInputStream
import java.io.FileOutputStream

/** 一次「收到的文件落到哪」的结果：界面拿它拼 Toast 与状态行，不再自己猜系统改没改名。 */
data class ReceivedFileResult(
    val ok: Boolean,
    /** 系统里实际落盘的文件名（同名时 MediaStore 会改成「name (1).bin」这类）。 */
    val fileName: String,
    val bytes: Long,
    /** 给人看的一句话，成功失败都直接显示。 */
    val message: String,
    /** API 28 及以下没有写外部存储的权限：调用方先申请权限，拿到后再调一次。 */
    val needsPermission: Boolean,
)

/** 把「从被控端下载」收到的文件落到用户看得见的地方：接收端把字节写在 App 私有目录（filesDir/recv），那个目录在系统「文件」里既看不到也打不开，等于下载完什么也没发生。
 *  Android 10+ 往「下载」集合插入不需要任何存储权限；API 28 及以下只能写公共目录并要求 WRITE_EXTERNAL_STORAGE，没给权限时如实返回，由界面申请后再进来一次。 */
object ReceivedFileSink {

    private const val TAG = "Hrafnspan"

    /** 「下载」集合根目录：系统「文件」应用的「下载」里一眼能看到，不用再进子目录。 */
    const val DISPLAY_DIR = "下载"

    /** 陌生扩展名一律按八位字节流：避免 MediaStore 按 MIME 给文件名补后缀。 */
    private const val MIME_FALLBACK = "application/octet-stream"

    /** 把 [src] 发布到系统「下载」，返回可显示的结论；会阻塞到整份文件拷完（几百 MB 也只是顺序 IO），调用方负责放到后台线程。 */
    fun publish(context: Context, src: File, preferredName: String? = null): ReceivedFileResult {
        // 名字优先取「用户在对话框里请求的那个远端文件名」：接收端为了不覆盖旧文件会把落盘名改成「g6-test (1).bin」，直接照抄会让用户看到一个没要过的名字。
        val name = displayNameOf(preferredName, src)
        val bytes = if (src.isFile) src.length() else 0L
        if (bytes <= 0L) {
            return ReceivedFileResult(false, name, 0L, "收到的文件是空的，没有落进「下载」", false)
        }
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            publishToDownloadsCollection(context, src, name, bytes)
        } else {
            publishToPublicDownloads(context, src, name, bytes)
        }
    }

    /** Android 10+：MediaStore.Downloads，先标 IS_PENDING，拷完再清，失败删掉半成品。 */
    private fun publishToDownloadsCollection(
        context: Context,
        src: File,
        name: String,
        bytes: Long,
    ): ReceivedFileResult {
        val resolver = context.contentResolver
        var uri: Uri? = null
        return try {
            val values = ContentValues().apply {
                put(MediaStore.MediaColumns.DISPLAY_NAME, name)
                put(MediaStore.MediaColumns.MIME_TYPE, mimeOf(name))
                put(MediaStore.MediaColumns.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
                put(MediaStore.MediaColumns.IS_PENDING, 1)
            }
            uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
                ?: return ReceivedFileResult(
                    false, name, bytes,
                    "系统没有为「下载」目录返回可写位置，文件留在应用私有目录", false,
                )
            FileInputStream(src).use { input ->
                val out = resolver.openOutputStream(uri)
                    ?: throw java.io.IOException("打开「下载」写入通道失败")
                out.use { input.copyTo(it) }
            }
            resolver.update(
                uri,
                ContentValues().apply { put(MediaStore.MediaColumns.IS_PENDING, 0) },
                null,
                null,
            )
            // 名字以系统落盘为准：同名文件会被改成「name (1).bin」，提示里写真实名字，用户才不会对着一个不存在的文件发呆。
            val actualName = actualDisplayName(resolver, uri) ?: name
            Log.i(TAG, "收到文件 -> 下载 name=" + actualName + " bytes=" + bytes)
            ReceivedFileResult(true, actualName, bytes, "已下载到「" + DISPLAY_DIR + "」：" + actualName, false)
        } catch (e: Exception) {
            uri?.let { runCatching { resolver.delete(it, null, null) } }
            Log.w(TAG, "收到文件落「下载」失败：" + e.message)
            ReceivedFileResult(
                false, name, bytes,
                "收到文件但没写进「下载」：" + (e.message ?: "未知原因") + "（留在应用私有目录）", false,
            )
        }
    }

    /** API 28 及以下：直接写公共「下载」目录，再让媒体库扫一遍，文件管理器才看得见。 */
    private fun publishToPublicDownloads(
        context: Context,
        src: File,
        name: String,
        bytes: Long,
    ): ReceivedFileResult {
        val granted = context.checkSelfPermission(
            android.Manifest.permission.WRITE_EXTERNAL_STORAGE,
        ) == PackageManager.PERMISSION_GRANTED
        if (!granted) {
            return ReceivedFileResult(false, name, bytes, "存进「下载」需要「存储」权限", true)
        }
        val dir = Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS)
        if (!dir.exists() && !dir.mkdirs()) {
            return ReceivedFileResult(false, name, bytes, "找不到系统「下载」目录，文件留在应用私有目录", false)
        }
        var target = File(dir, name)
        var i = 1
        while (target.exists()) {
            target = File(dir, numberedName(name, i))
            i++
        }
        return try {
            FileInputStream(src).use { input ->
                FileOutputStream(target).use { out -> input.copyTo(out) }
            }
            MediaScannerConnection.scanFile(
                context, arrayOf(target.absolutePath), arrayOf(mimeOf(target.name)), null,
            )
            Log.i(TAG, "收到文件 -> 下载 name=" + target.name + " bytes=" + bytes)
            ReceivedFileResult(true, target.name, bytes, "已下载到「" + DISPLAY_DIR + "」：" + target.name, false)
        } catch (e: Exception) {
            Log.w(TAG, "收到文件落「下载」失败：" + e.message)
            ReceivedFileResult(
                false, name, bytes,
                "收到文件但没写进「下载」：" + (e.message ?: "未知原因") + "（留在应用私有目录）", false,
            )
        }
    }

    /** 界面上该用的文件名：优先用远端原名，只取最后一段，空的话退回落盘名。 */
    private fun displayNameOf(preferred: String?, src: File): String {
        val trimmed = preferred?.trim().orEmpty()
        if (trimmed.isNotEmpty()) {
            val cut = maxOf(trimmed.lastIndexOf('/'), trimmed.lastIndexOf('\\'))
            val base = if (cut >= 0) trimmed.substring(cut + 1) else trimmed
            if (base.isNotEmpty()) return base
        }
        return src.name.ifEmpty { "hrafnspan-download" }
    }

    /** 同名文件的备用名，和系统下载器的「name (1).bin」一致。 */
    private fun numberedName(name: String, i: Int): String {
        val dot = name.lastIndexOf('.')
        return if (dot <= 0) {
            name + " (" + i + ")"
        } else {
            name.substring(0, dot) + " (" + i + ")" + name.substring(dot)
        }
    }

    /** 按扩展名猜 MIME；猜不出来就用八位字节流，绝不让系统改文件名。 */
    private fun mimeOf(name: String): String {
        val dot = name.lastIndexOf('.')
        if (dot <= 0 || dot == name.length - 1) return MIME_FALLBACK
        val ext = name.substring(dot + 1).lowercase(java.util.Locale.ROOT)
        return android.webkit.MimeTypeMap.getSingleton().getMimeTypeFromExtension(ext)
            ?: MIME_FALLBACK
    }

    /** 读回系统落盘后的文件名；查询失败就用调用方给的名字，不影响这次下载。 */
    private fun actualDisplayName(
        resolver: android.content.ContentResolver,
        uri: Uri,
    ): String? = try {
        resolver.query(uri, arrayOf(MediaStore.MediaColumns.DISPLAY_NAME), null, null, null)
            ?.use { cursor -> if (cursor.moveToFirst()) cursor.getString(0) else null }
    } catch (e: Exception) {
        null
    }
}
