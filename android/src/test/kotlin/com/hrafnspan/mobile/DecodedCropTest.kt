package com.hrafnspan.mobile

import org.junit.Assert.assertArrayEquals
import org.junit.Test

class DecodedCropTest {
    @Test fun 对齐到1088行的编码仍按1080行显示和换算输入() {
        assertArrayEquals(intArrayOf(1920,1080), DecodedCrop.visibleSize(1920,1088,0,0,1919,1079))
        assertArrayEquals(intArrayOf(2560,1600), DecodedCrop.visibleSize(2560,1600,0,0,2559,1599))
    }

    @Test fun 缺少裁剪或非法裁剪不会猜测或产生负尺寸() {
        assertArrayEquals(intArrayOf(1920,1088), DecodedCrop.visibleSize(1920,1088,0,0,1919,1087))
        assertArrayEquals(intArrayOf(1920,1088), DecodedCrop.visibleSize(1920,1088,-1,0,1920,1079))
        assertArrayEquals(intArrayOf(1920,1088), DecodedCrop.visibleSize(1920,1088,100,0,50,1079))
    }
}
