package com.hrafnspan.mobile

import com.google.zxing.BarcodeFormat
import com.google.zxing.BinaryBitmap
import com.google.zxing.DecodeHintType
import com.google.zxing.LuminanceSource
import com.google.zxing.MultiFormatReader
import com.google.zxing.PlanarYUVLuminanceSource
import com.google.zxing.RGBLuminanceSource
import com.google.zxing.common.HybridBinarizer

/** 二维码解码：zxing（com.google.zxing:core，Apache-2.0，纯 JVM）。刻意不引 ML Kit / Play Services——一条连接码用 zxing 就够，多引一个按机型下发模型的大包既没必要，也没法在 JVM 单测里跑。
 *  两个入口都不碰 Android 类型：[decodeYuv] 吃相机 YUV_420_888 的 Y 平面、[decodeArgb] 吃 Bitmap 的 ARGB 像素，共用同一套 zxing 解码。 */
object QrDecoder {

    /** 只找二维码：限制格式能省掉一堆无用的 tryHarder 分支。 */
    private fun hints(): Map<DecodeHintType, Any> {
        val hints = HashMap<DecodeHintType, Any>(4)
        hints[DecodeHintType.POSSIBLE_FORMATS] = listOf(BarcodeFormat.QR_CODE)
        hints[DecodeHintType.TRY_HARDER] = true
        return hints
    }

    /** ARGB 像素（Bitmap.getPixels 的格式）→ 文本；没解出来返回 null。 */
    fun decodeArgb(pixels: IntArray, width: Int, height: Int): String? {
        if (width <= 0 || height <= 0) return null
        if (pixels.size < width * height) return null
        return decodeSource(RGBLuminanceSource(width, height, pixels))
    }

    /** YUV_420_888 的 Y 平面 → 文本。[rowStride] 不能漏：CameraX 给的行跨距常常比宽大（16/32 字节对齐），把 rowStride 当成宽度解码图像会逐行斜掉、永远解不出来；行数按实际长度取，宁可少解底部几行也不要越界。 */
    fun decodeYuv(y: ByteArray, width: Int, height: Int, rowStride: Int = width): String? {
        if (width <= 0 || height <= 0 || rowStride < width) return null
        if (y.size < rowStride) return null
        val rows = minOf(height, y.size / rowStride)
        if (rows <= 0) return null
        val source = PlanarYUVLuminanceSource(
            y,
            rowStride,
            rows,
            0,
            0,
            width,
            rows,
            false,
        )
        return decodeSource(source)
    }

    private fun decodeSource(source: LuminanceSource): String? {
        // MultiFormatReader 有状态（复用上一次的识别结果），每次新建，别在多个线程间共享。
        val reader = MultiFormatReader()
        return try {
            reader.setHints(hints())
            reader.decodeWithState(BinaryBitmap(HybridBinarizer(source)))?.text
        } catch (e: Exception) {
            // NotFoundException / FormatException / ChecksumException 都只是「这一帧/这张图没解出来」，预览流每秒调用几十次，不能当异常抛给调用方。
            null
        } finally {
            reader.reset()
        }
    }
}
