package com.hrafnspan.mobile

/** MediaCodec reports coded dimensions (e.g. 1088 rows); its inclusive crop is the visible image. */
object DecodedCrop {
    @JvmStatic
    fun visibleSize(width: Int, height: Int, left: Int, top: Int, right: Int, bottom: Int): IntArray {
        if (width <= 0 || height <= 0 || left < 0 || top < 0 || right < left || bottom < top ||
            right >= width || bottom >= height) return intArrayOf(width, height)
        return intArrayOf(right - left + 1, bottom - top + 1)
    }
}
