package com.hrafnspan.mobile

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** 断线重连的判定语义：默认开、用户断开不重连、已排队不重复排、关掉就停。 */
class ReconnectPolicyTest {

    @Test
    fun 默认开启自动重连() {
        assertTrue(ReconnectPolicy.DEFAULT_ENABLED)
        assertTrue(ReconnectPolicy.shouldRetry(true, false, false))
    }

    @Test
    fun 关掉开关后不再重试() {
        assertFalse(ReconnectPolicy.shouldRetry(false, false, false))
        // 关掉时即使还没有排任务，也不该重试——开关是唯一依据。
        assertFalse(ReconnectPolicy.shouldRetry(false, true, false))
    }

    @Test
    fun 用户主动断开与已排队都不重复重试() {
        assertFalse(ReconnectPolicy.shouldRetry(true, true, false))
        assertFalse(ReconnectPolicy.shouldRetry(true, false, true))
    }

    @Test
    fun 关闭后的提示说清下一步() {
        val notice = ReconnectPolicy.disabledNotice()
        assertTrue(notice, notice.contains("已断开"))
        assertTrue(notice, notice.contains("自动重连已关闭"))
        assertTrue(notice, notice.contains("设置"))
    }
}
