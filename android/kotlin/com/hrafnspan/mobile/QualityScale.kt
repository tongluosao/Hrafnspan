package com.hrafnspan.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import com.hrafnspan.mobile.ui.skin.TextRole
import com.hrafnspan.mobile.ui.skin.currentSkin
import kotlin.math.exp
import kotlin.math.ln
import kotlin.math.roundToInt

/** 画质两档（帧率 / 码率）的取值范围与滑块换算：设置页的「默认画质」与串流内抽屉必须给出同一区间、同一手感，所以区间与换算只留这一份（[SessionDefaults.MIN_FPS] / [SessionDefaults.MAX_FPS] 是唯一数据源）。
 *  码率用对数刻度：0.5 Mbps 到 100 Mbps 跨两个数量级，线性滑块会把 1–10 Mbps 压成不到 10% 的行程，调参全挤在右端。 */
object QualityScale {
    const val MIN_FPS = SessionDefaults.MIN_FPS
    const val MAX_FPS = SessionDefaults.MAX_FPS
    const val MIN_KBPS = SessionDefaults.MIN_KBPS
    const val MAX_KBPS = SessionDefaults.MAX_KBPS

    /** 帧率取值只有 1..120 这些整数，滑块中间的档位数。 */
    const val FPS_STEPS = MAX_FPS - MIN_FPS - 1

    private val LOG_MIN = ln(MIN_KBPS.toFloat())
    private val LOG_MAX = ln(MAX_KBPS.toFloat())

    fun clampFps(value: Int): Int = SessionDefaults.clampFps(value)

    fun clampKbps(value: Int): Int = SessionDefaults.clampKbps(value)

    /** kbps → 0..1（对数刻度上的位置）。 */
    fun kbpsToSlider(kbps: Int): Float {
        val v = clampKbps(kbps).toFloat()
        return ((ln(v) - LOG_MIN) / (LOG_MAX - LOG_MIN)).coerceIn(0f, 1f)
    }

    /** 0..1 → kbps：按对数插值后吸附到整齐的档位（小码率细、大码率粗）。 */
    fun sliderToKbps(position: Float): Int {
        val raw = exp(LOG_MIN + position.coerceIn(0f, 1f) * (LOG_MAX - LOG_MIN))
        val step = when {
            raw < 2_000f -> 50
            raw < 10_000f -> 100
            else -> 500
        }
        return clampKbps((raw / step).roundToInt() * step)
    }

    /** 码率的展示文案：整数 Mbps 就不带小数，其余保留一位。 */
    fun kbpsLabel(kbps: Int): String {
        require(kbps >= 0) { "kbps 不能为负：$kbps" }
        return when {
            kbps % 1000 == 0 -> (kbps / 1000).toString() + " Mbps"
            kbps < 10_000 -> String.format(java.util.Locale.US, "%.1f Mbps", kbps / 1000.0)
            else -> (kbps / 1000).toString() + " Mbps"
        }
    }
}

/** 一条「标题 + 当前值 + 滑块 + 区间」的画质行：皮肤原语拼装，设置页与串流抽屉共用，换肤后两处的滑块手感、字重、强调色一致。 */
@Composable
fun QualitySliderRow(
    title: String,
    valueLabel: String,
    value: Float,
    range: ClosedFloatingPointRange<Float>,
    steps: Int,
    onValueChange: (Float) -> Unit,
    onValueChangeFinished: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    Column(modifier.fillMaxWidth()) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            skin.Label(text = title, role = TextRole.BODY, color = null, modifier = Modifier, maxLines = 1)
            skin.Label(
                text = valueLabel,
                role = TextRole.BODY,
                color = palette.accent,
                modifier = Modifier,
                maxLines = 1,
            )
        }
        skin.SliderRow(
            value = value,
            range = range,
            steps = steps,
            onValueChange = onValueChange,
            onValueChangeFinished = onValueChangeFinished,
            modifier = Modifier.fillMaxWidth(),
        )
    }
}

/** 帧率行：1–120 fps 线性整数。 */
@Composable
fun FpsSliderRow(
    value: Int,
    onValueChange: (Int) -> Unit,
    onValueChangeFinished: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val fps = QualityScale.clampFps(value)
    QualitySliderRow(
        title = "帧率",
        valueLabel = fps.toString() + " fps",
        value = fps.toFloat(),
        range = QualityScale.MIN_FPS.toFloat()..QualityScale.MAX_FPS.toFloat(),
        steps = QualityScale.FPS_STEPS,
        onValueChange = { onValueChange(QualityScale.clampFps(it.roundToInt())) },
        onValueChangeFinished = onValueChangeFinished,
        modifier = modifier,
    )
}

/** 码率行：0.5–100 Mbps，对数刻度。 */
@Composable
fun KbpsSliderRow(
    value: Int,
    onValueChange: (Int) -> Unit,
    onValueChangeFinished: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val kbps = QualityScale.clampKbps(value)
    QualitySliderRow(
        title = "码率",
        valueLabel = QualityScale.kbpsLabel(kbps),
        value = QualityScale.kbpsToSlider(kbps),
        range = 0f..1f,
        steps = 0,
        onValueChange = { onValueChange(QualityScale.sliderToKbps(it)) },
        onValueChangeFinished = onValueChangeFinished,
        modifier = modifier,
    )
}
