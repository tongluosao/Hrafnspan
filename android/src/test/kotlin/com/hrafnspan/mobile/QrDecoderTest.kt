package com.hrafnspan.mobile

import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.common.BitMatrix
import com.google.zxing.qrcode.QRCodeWriter
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 解码链路的 JVM 单测：用 zxing 的 QRCodeWriter **现场画一张**含连接码的图，再解回来。
 *
 * 这一条用例的价值在于：它证明「二维码 → 亮度 → zxing → 文本」真的通，
 * 不依赖相机、不依赖设备，也不依赖任何预置的图片文件。
 * 相机路径（Y 平面）与图片路径（ARGB）各测一次，因为行跨距（rowStride）是
 * 真机上最容易踩的一脚：把 rowStride 当宽度解码时图像会逐行斜掉，永远解不出来。
 */
class QrDecoderTest {

    /** 与真实码同长度（~100 字符）的连接码形态文本：短码测不出模块密度问题。 */
    private val linkCode =
        "OR1-K3M7Q-2XJ5B-8ZP4T-9QW2N-4RT6Y-7UJ2K-5MN8P-3QR9S-6TV1W-2XY4Z-8AB5C-3DE7"

    /** 用 QRCodeWriter 画一张 size×size 的二维码，返回黑白 BitMatrix。 */
    private fun qrMatrix(text: String, size: Int = 300): BitMatrix {
        val hints = HashMap<EncodeHintType, Any>()
        // 留 2 格静区：静区太小 zxing 的定位图形会吸到画面边缘，真机拍屏也更容易失败。
        hints[EncodeHintType.MARGIN] = 2
        return QRCodeWriter().encode(text, BarcodeFormat.QR_CODE, size, size, hints)
    }

    /** BitMatrix → ARGB 像素（Bitmap.getPixels 的排列：自上而下逐行）。 */
    private fun toArgb(matrix: BitMatrix): IntArray {
        val pixels = IntArray(matrix.width * matrix.height)
        for (y in 0 until matrix.height) {
            for (x in 0 until matrix.width) {
                pixels[y * matrix.width + x] = if (matrix.get(x, y)) 0xFF000000.toInt() else 0xFFFFFFFF.toInt()
            }
        }
        return pixels
    }

    @Test
    fun decodes_generated_300px_qr_code_from_argb() {
        val matrix = qrMatrix(linkCode, 300)
        assertEquals(300, matrix.width)
        val text = QrDecoder.decodeArgb(toArgb(matrix), matrix.width, matrix.height)
        assertEquals(linkCode, text)
        // 解出来的东西必须能过二维码这一层的清洗，才算「扫码 → 连接码」闭环。
        assertEquals(linkCode, QrPayload.codeOrNull(text!!))
    }

    @Test
    fun decodes_y_plane_with_padded_row_stride() {
        // 模拟 CameraX 的 Y 平面：行跨距比宽大 16 字节（对齐填充），填充值故意写成中灰，
        // 解码器必须只读每行前 width 个字节。
        val matrix = qrMatrix(linkCode, 300)
        val width = matrix.width
        val height = matrix.height
        val rowStride = width + 16
        val y = ByteArray(rowStride * height) { 0x80.toByte() }
        for (row in 0 until height) {
            for (col in 0 until width) {
                y[row * rowStride + col] = if (matrix.get(col, row)) 0x00 else 0xFF.toByte()
            }
        }
        assertEquals(linkCode, QrDecoder.decodeYuv(y, width, height, rowStride))
    }

    @Test
    fun decodes_short_realistic_code() {
        // 真实连接码最短也可能只有 60~70 字符，模块更大，同样要能解。
        val short = "OR1-AEAGY-HGFYL-7KQ2M-3XJ5B"
        val matrix = qrMatrix(short, 300)
        assertEquals(short, QrDecoder.decodeArgb(toArgb(matrix), matrix.width, matrix.height))
    }

    @Test
    fun returns_null_on_blank_image_and_bad_input() {
        // 纯白图里没有二维码：返回 null 而不是抛异常（预览流每秒几十帧，异常会打断相机）。
        val blank = IntArray(300 * 300) { 0xFFFFFFFF.toInt() }
        assertNull(QrDecoder.decodeArgb(blank, 300, 300))
        // 参数不合法同样只返回 null。
        assertNull(QrDecoder.decodeArgb(IntArray(0), 0, 0))
        assertNull(QrDecoder.decodeYuv(ByteArray(0), 10, 10, 10))
        assertNull(QrDecoder.decodeYuv(ByteArray(100), 20, 5, 4))
    }

    @Test
    fun qr_payload_rejects_non_link_code_qr() {
        // 扫到一张不是连接码的二维码：解得出文本，但清洗层必须拒绝，不能拿去拨号。
        val matrix = qrMatrix("https://example.com/hello", 300)
        val text = QrDecoder.decodeArgb(toArgb(matrix), matrix.width, matrix.height)
        assertEquals("https://example.com/hello", text)
        assertNull(QrPayload.codeOrNull(text.orEmpty()))
    }
}
