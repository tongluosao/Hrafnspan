package com.hrafnspan.mobile.ui.theme

import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp

/**
 * 设计 token：颜色 / 圆角 / 间距的唯一出处，界面只允许引用这里。
 *
 * 深色优先：会话浮层永远叠在视频上，只能是深色。
 */
object OrSpacing {
    val xs = 4.dp
    val sm = 8.dp
    val md = 12.dp
    val lg = 16.dp
    val xl = 20.dp
    val xxl = 28.dp
}

/** 圆角梯度：控件 < 卡片 < 面板。字符串里别写死 dp，一律引用这里。 */
object OrRadius {
    val xs = 8.dp
    val chip = 12.dp
    val card = 16.dp
    val sheet = 24.dp
    /** 胶囊：足够大，等价于「完全圆角」。 */
    val pill = 999.dp
}

/** elevation 克制：卡片 1dp，浮层面板 8dp；再大就会在视频上糊出一圈灰边。 */
object OrElevation {
    val card = 1.dp
    val panel = 8.dp
}

/** 语义色：不进 Material3 ColorScheme 的那些（状态灯、浮层底、等宽底）。 */
object OrColors {
    /** 在线（TCP 探测通过）。 */
    val online = Color(0xFF52D08A)
    /** 连接中（会话启动中）。 */
    val connecting = Color(0xFFE9B44C)
    /** 离线（探测失败或未探测）。 */
    val offline = Color(0xFF8A93A3)
    /** 浮层面板底（深色半透明，压视频上仍可读）。 */
    val overlayPanel = Color(0xF2131519)
    /** 浮层次级底（状态条、输入框）。 */
    val overlayPanelSoft = Color(0xE60C0E12)
    /** 浮层描边（1dp 半透明白）。 */
    val overlayStroke = Color(0x33FFFFFF)
    /** 面板遮罩：只压 40%，保留画面主体。 */
    val overlayScrim = Color(0x66000000)
}

private val DarkScheme = darkColorScheme(
    // 品牌色 #6D7CFF：深浅两侧都以原色作 primary，不用 M3 默认蓝。
    primary = Color(0xFF6D7CFF),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFF2C3168),
    onPrimaryContainer = Color(0xFFDDE1FF),
    secondary = Color(0xFFB9C0DA),
    onSecondary = Color(0xFF232838),
    secondaryContainer = Color(0xFF2B3145),
    onSecondaryContainer = Color(0xFFD9DEF5),
    // 选中态取同一色系的浅一档，与 primary（可点按动作）区分。
    tertiary = Color(0xFF9AA4FF),
    onTertiary = Color(0xFF141A47),
    tertiaryContainer = Color(0xFF2E3363),
    onTertiaryContainer = Color(0xFFE3E6FF),
    background = Color(0xFF0D0F13),
    onBackground = Color(0xFFE6EAF0),
    surface = Color(0xFF14171D),
    onSurface = Color(0xFFE6EAF0),
    surfaceVariant = Color(0xFF1E232B),
    onSurfaceVariant = Color(0xFF9AA3B2),
    outline = Color(0xFF39404B),
    outlineVariant = Color(0xFF262C35),
    error = Color(0xFFFF8A80),
    onError = Color(0xFF3A0A08),
    errorContainer = Color(0xFF5C1A16),
    onErrorContainer = Color(0xFFFFDAD6),
    scrim = Color(0xFF000000),
)

private val LightScheme = lightColorScheme(
    primary = Color(0xFF6D7CFF),
    onPrimary = Color(0xFFFFFFFF),
    primaryContainer = Color(0xFFDDE1FF),
    onPrimaryContainer = Color(0xFF141A47),
    secondary = Color(0xFF565E71),
    onSecondary = Color(0xFFFFFFFF),
    secondaryContainer = Color(0xFFDDE2F8),
    onSecondaryContainer = Color(0xFF131827),
    tertiary = Color(0xFF5462E8),
    onTertiary = Color(0xFFFFFFFF),
    tertiaryContainer = Color(0xFFE0E3FF),
    onTertiaryContainer = Color(0xFF1A1D42),
    background = Color(0xFFF6F7FA),
    onBackground = Color(0xFF14181E),
    surface = Color(0xFFFFFFFF),
    onSurface = Color(0xFF14181E),
    surfaceVariant = Color(0xFFECEEF4),
    onSurfaceVariant = Color(0xFF5A6270),
    outline = Color(0xFFC3C9D4),
    outlineVariant = Color(0xFFDDE1E9),
    error = Color(0xFFB3261E),
    onError = Color(0xFFFFFFFF),
    errorContainer = Color(0xFFF9DEDC),
    onErrorContainer = Color(0xFF410E0B),
    scrim = Color(0xFF000000),
)

private val OrShapes = Shapes(
    small = RoundedCornerShape(OrRadius.chip),
    medium = RoundedCornerShape(OrRadius.card),
    large = RoundedCornerShape(OrRadius.sheet),
)

/**
 * 项目统一的 Material3 主题。
 *
 * 只包 [MaterialTheme]；Miuix 组件读自己的 MiuixTheme，两者独立互不覆盖。
 */
@Composable
fun OrTheme(dark: Boolean = true, content: @Composable () -> Unit) {
    MaterialTheme(
        colorScheme = if (dark) DarkScheme else LightScheme,
        shapes = OrShapes,
        content = content,
    )
}
