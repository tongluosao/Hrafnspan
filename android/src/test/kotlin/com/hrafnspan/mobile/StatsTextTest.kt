package com.hrafnspan.mobile

import org.junit.Assert.assertTrue
import org.junit.Assert.assertFalse
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/**
 * 状态行/信息面板的「数值 → 文案」规则。
 *
 * 这些断言对应 A-WEAKNET 报告里三条现场问题：抖动被当成毫秒显示（7889 ms）、
 * 丢包 0 也占着状态行、面板写死握手时的目标码率。规则收在 StatsText 的纯函数里，
 * 界面只负责用「 · 」串起来，所以这里能脱离 Android 直接测。
 */
class StatsTextTest {
    @Test fun 实际对端IP字段支持IPv6且显式清空中继路径() {
        assertEquals("2001:db8::1", StatsText.parse("peer_host=2001:db8::1 target=8000").peerHost)
        assertEquals("", StatsText.parse("peer_host=-").peerHost)
        assertNull(StatsText.parse("target=8000").peerHost)
    }
    @Test fun 采集暂停标志进入恢复提示且旧快照默认关闭() {
        assertTrue(StatsText.parse("capture_wait=1 target=8000").captureWaiting)
        assertFalse(StatsText.parse("target=8000").captureWaiting)
        assertFalse(StatsText.parse("capture_wait=0").captureWaiting)
    }

    @Test
    fun 编码回执区分实际值与未生效的请求且兼容旧端() {
        assertEquals("", StatsText.parse("target=8000").encoderLabel())
        val ok = StatsText.parse("requested=20000 applied=20000 requested_fps=60 applied_fps=60")
        assertEquals("编码：60 fps · 20.0 Mbps", ok.encoderLabel())
        val failed = StatsText.parse("requested=20000 applied=8000 requested_fps=60 applied_fps=30")
        assertEquals("编码：30 fps · 8.0 Mbps · 目标 20.0 Mbps · 帧率调整未生效", failed.encoderLabel())
        val adapted = StatsText.parse("requested=20000 applied=5000 requested_fps=60 applied_fps=60")
        assertEquals("编码：60 fps · 5.0 Mbps · 目标 20.0 Mbps", adapted.encoderLabel())
    }
    @Test
    fun parsesFullNativeLine() {
        val s = StatsText.parse("loss=0.5 fec=3 gap=9 mbps=3.14 jitter=7889 target=1088 queue=2")
        assertEquals(0.5, s.lossPct, 1e-9)
        assertEquals(3L, s.fec)
        assertEquals(9L, s.gap)
        assertEquals(3.14, s.mbps, 1e-9)
        assertEquals(7889L, s.jitterUs)
        assertEquals(1088, s.targetKbps)
        assertEquals(2, s.queue)
    }

    @Test
    fun missingFieldsFallBackToZeroAndHideLabels() {
        // 老 .so 只有前五段：target/queue 缺了就当「不知道」，不能崩也不能编数字。
        val old = StatsText.parse("loss=0.0 fec=0 gap=0 mbps=0.0 jitter=0")
        assertEquals(0, old.targetKbps)
        assertEquals(0, old.queue)
        assertNull(old.mbpsLabel())
        assertNull(old.lossLabel())
        assertNull(old.fecLabel())
        assertNull(old.jitterLabel())

        // 空串 / 坏字段：不抛异常。
        assertNull(StatsText.parse("").mbpsLabel())
        assertNull(StatsText.parse("loss=abc mbps=x").lossLabel())
    }

    @Test
    fun lossZeroIsHiddenAndNonZeroIsShown() {
        assertNull("没有丢包就不占状态行", StatsText.parse("loss=0.0").lossLabel())
        // 0.04% 四舍五入是 0.0%：显示出来等于「有丢包但看起来是 0」，不如不显示。
        assertNull(StatsText.parse("loss=0.04").lossLabel())
        assertEquals("丢包 0.5%", StatsText.parse("loss=0.5").lossLabel())
        assertEquals("丢包 8.3%", StatsText.parse("loss=8.33").lossLabel())
        assertEquals("丢包 100.0%", StatsText.parse("loss=100").lossLabel())
    }

    @Test
    fun fecZeroIsHidden() {
        assertNull(StatsText.parse("fec=0").fecLabel())
        assertEquals("FEC 恢复 12", StatsText.parse("fec=12").fecLabel())
    }

    @Test
    fun jitterMicrosecondsBecomeMilliseconds() {
        // 现场：7889 (µs) 被直接当 ms 打印成「7889 ms」，实际是 7.9 ms。
        assertEquals("抖动 7.9 ms", StatsText.parse("jitter=7889").jitterLabel())
        assertEquals("抖动 4.2 ms", StatsText.parse("jitter=4200").jitterLabel())
        assertEquals("抖动 1.0 ms", StatsText.parse("jitter=1049").jitterLabel())
        assertNull("没有样本就不显示", StatsText.parse("jitter=0").jitterLabel())
        assertEquals(7.889, StatsText.jitterMs(7889), 1e-9)
    }

    @Test
    fun measuredBitrateKeepsTwoDecimals() {
        assertEquals("实测 3.14 Mbps", StatsText.parse("mbps=3.14").mbpsLabel())
        assertEquals("实测 0.99 Mbps", StatsText.parse("mbps=0.99").mbpsLabel())
        assertNull("还没收到帧（0.0）不冒充码率", StatsText.parse("mbps=0.0").mbpsLabel())
    }

    @Test
    fun targetFollowsAbrAndFallsBackWhenAbsent() {
        // ABR 目标：d 格实测从 4000 压到 1088，面板必须跟着走。
        assertEquals("目标 1.09 Mbps（自适应）", StatsText.parse("target=1088").targetLabel())
        assertEquals("目标 4 Mbps（自适应）", StatsText.parse("target=4000").targetLabel())
        assertNull("target=0 = 没有自适应，界面只显示实测", StatsText.parse("target=0").targetLabel())
    }

    @Test
    fun kbpsLabelKeepsWholeNumbersShort() {
        assertEquals("4 Mbps", StatsText.kbpsLabel(4000))
        assertEquals("1.09 Mbps", StatsText.kbpsLabel(1088))
        assertEquals("不限制", StatsText.kbpsLabel(0))
    }
}
