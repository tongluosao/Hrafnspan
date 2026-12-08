package com.hrafnspan.mobile

import java.io.ByteArrayOutputStream

/** H.264 Annex-B 的最小解析：数 SPS/PPS/IDR/非 IDR，以及把 MediaCodec 的 AVCC 输出转成 Annex-B。surface 输出默认是 AVCC（每个 NAL 前 4 字节大端长度），而 .h264 文件与 ffprobe/播放器要的是 Annex-B；不引第三方库，几十行的确定性逻辑，JVM 单测可直接覆盖。 */
object H264Nal {

    const val TYPE_NON_IDR = 1
    const val TYPE_IDR = 5
    const val TYPE_SPS = 7
    const val TYPE_PPS = 8

    /** 扫描结果的计数；[totalBytes] 是整个文件的字节数，不是 NAL 负载之和。 */
    data class Counts(
        val sps: Int,
        val pps: Int,
        val idr: Int,
        val nonIdr: Int,
        val other: Int,
        val totalBytes: Int,
    ) {
        val frames: Int get() = idr + nonIdr
        val hasParameterSets: Boolean get() = sps > 0 && pps > 0
    }

    /** 返回 offset 处的起始码长度（4 或 3），不是起始码返回 0。 */
    fun startCodeLength(bytes: ByteArray, offset: Int): Int {
        if (offset < 0 || offset >= bytes.size) return 0
        if (offset + 4 <= bytes.size
            && bytes[offset].toInt() == 0
            && bytes[offset + 1].toInt() == 0
            && bytes[offset + 2].toInt() == 0
            && bytes[offset + 3].toInt() == 1) {
            return 4
        }
        if (offset + 3 <= bytes.size
            && bytes[offset].toInt() == 0
            && bytes[offset + 1].toInt() == 0
            && bytes[offset + 2].toInt() == 1) {
            return 3
        }
        return 0
    }

    /** 数一个 Annex-B 字节串里的 NAL 类型。 */
    fun count(bytes: ByteArray): Counts {
        var sps = 0
        var pps = 0
        var idr = 0
        var nonIdr = 0
        var other = 0
        var i = 0
        while (i < bytes.size) {
            val sc = startCodeLength(bytes, i)
            if (sc == 0) {
                i++
                continue
            }
            val header = i + sc
            if (header < bytes.size) {
                when (bytes[header].toInt() and 0x1F) {
                    TYPE_SPS -> sps++
                    TYPE_PPS -> pps++
                    TYPE_IDR -> idr++
                    TYPE_NON_IDR -> nonIdr++
                    else -> other++
                }
            }
            i = header + 1
        }
        return Counts(sps, pps, idr, nonIdr, other, bytes.size)
    }

    /** 统一成 Annex-B：有的机型 surface 输出直接就是 Annex-B，再按 AVCC 解会把起始码当长度、每帧只剩 1 字节；先看是不是起始码，能认就原样返回。 */
    fun normalizeToAnnexB(src: ByteArray): ByteArray {
        return if (startCodeLength(src, 0) > 0) src else avccToAnnexB(src)
    }

    /** AVCC → Annex-B。遇到长度越界/为 0 就停：坏包不猜，返回已经转好的部分。每帧输出通常 1 个 NAL；SPS/PPS 走 codec-config 分支时本身已是 Annex-B。 */
    fun avccToAnnexB(src: ByteArray): ByteArray {
        val out = ByteArrayOutputStream(src.size + 64)
        var pos = 0
        while (pos + 4 <= src.size) {
            var length = 0
            for (k in 0..3) {
                length = (length shl 8) or (src[pos + k].toInt() and 0xFF)
            }
            if (length <= 0 || pos + 4 + length > src.size) break
            out.write(0)
            out.write(0)
            out.write(0)
            out.write(1)
            out.write(src, pos + 4, length)
            pos += 4 + length
        }
        return out.toByteArray()
    }
}
