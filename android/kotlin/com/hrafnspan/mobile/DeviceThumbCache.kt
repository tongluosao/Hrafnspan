package com.hrafnspan.mobile

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import java.io.File

/** 设备卡片上的桌面缩略图缓存：手机侧没有「连上之前先取一帧被控端画面」的接口（Native 里只有连上后的 pollFrame），所以唯一诚实的来源是「上次连上时的第一张稳定画面」——会话页在首个关键帧解出来、帧数过 30 之后用 PixelCopy 抓一张小的存进私有目录，首页按地址读回来；没连过的设备读不到，卡片退回轮廓占位，不假装是截图。
 *  键用地址而不是指纹（没连过的设备没有指纹，地址又是卡片主键、改备注不影响）；存 JPEG 而不是 PNG——480px 宽一帧约 20 KB 而 PNG 要 200 KB 以上，这里只要一个印象，不需要无损。 */
object DeviceThumbCache {
    private const val DIR = "device-thumbs"
    /** 7 天不用就当作过期：桌面壁纸/分辨率早变了，留着一张旧图会误导。 */
    private const val MAX_AGE_MS = 7L * 24 * 3600 * 1000
    private const val MAX_WIDTH = 480

    private fun fileName(addr: String): String {
        val safe = addr.trim().replace(Regex("[^A-Za-z0-9._-]"), "_")
        return (if (safe.isEmpty()) "unknown" else safe) + ".jpg"
    }

    fun file(context: Context, addr: String): File = File(File(context.filesDir, DIR), fileName(addr))

    /** 读缩略图；没有、太大、过期、解码失败都返回 null（调用方回落占位图）。 */
    fun load(context: Context, addr: String): Bitmap? {
        if (addr.isBlank()) return null
        val f = file(context, addr)
        if (!f.isFile) return null
        if (System.currentTimeMillis() - f.lastModified() > MAX_AGE_MS) return null
        return runCatching { BitmapFactory.decodeFile(f.absolutePath) }.getOrNull()
    }

    /** 存缩略图：先写临时文件再改名，避免半张图被首页读到。 */
    fun save(context: Context, addr: String, bitmap: Bitmap) {
        if (addr.isBlank() || bitmap.width <= 0 || bitmap.height <= 0) return
        runCatching {
            val dir = File(context.filesDir, DIR)
            if (!dir.isDirectory && !dir.mkdirs()) return
            val target = file(context, addr)
            val scaled = if (bitmap.width <= MAX_WIDTH) {
                bitmap
            } else {
                Bitmap.createScaledBitmap(
                    bitmap,
                    MAX_WIDTH,
                    Math.max(1, bitmap.height * MAX_WIDTH / bitmap.width),
                    true,
                )
            }
            val tmp = File(dir, target.name + ".tmp")
            tmp.outputStream().use { out ->
                scaled.compress(Bitmap.CompressFormat.JPEG, 85, out)
            }
            if (scaled !== bitmap) scaled.recycle()
            if (target.exists()) target.delete()
            tmp.renameTo(target)
        }
    }
}
