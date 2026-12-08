package com.hrafnspan.mobile.ui.skin

import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.util.Log
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.RowScope
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp

/**
 * 皮肤抽象层：入口页与会话浮层只通过 [Skin] 原语画界面，业务概念（设备、会话状态）不进这一层。
 * [MiuixSkin] 是默认主用的 HyperOS 观感实现，[MaterialSkin] 是可选 Material3 实现。
 */

/** 外观模式，持久化在 [SKIN_KEY]，默认 [SkinMode.MIUIX]；深浅色由主题单独管理。 */
enum class SkinMode(val key: String, val label: String, val summary: String) {
    MIUIX("miuix", "Miuix", "小米 HyperOS 风格：卡片列表 + 大圆角 + 主色实心按钮"),
    MATERIAL3("material3", "Material3", "Material3 观感：标准卡片与胶囊按钮，信息结构同 Miuix");

    companion object {
        /** 未知或空值一律落回 [SkinMode.MIUIX]。 */
        fun of(raw: String?): SkinMode = entries.firstOrNull { it.key == raw } ?: MIUIX
    }
}

/** 与 HomeActivity 共用的 prefs 文件名；皮肤键独立于 SessionStore 的那些键。 */
const val SKIN_PREFS_NAME = "hrafnspan"

/** 持久化键，值取 [SkinMode.key]。 */
const val SKIN_KEY = "ui.skin"

/** 读取/切换皮肤模式：set 时同步写 SharedPreferences，切换无需重启 Activity。 */
@Composable
fun rememberSkinMode(): MutableState<SkinMode> {
    val context = LocalContext.current
    val prefs = remember(context) {
        context.getSharedPreferences(SKIN_PREFS_NAME, Context.MODE_PRIVATE)
    }
    // 进程内单例：所有调用点必须共享同一个 State，否则切换后各页皮肤不一致。
    return remember(prefs) {
        processSkinState ?: PersistedSkinState(SkinMode.of(prefs.getString(SKIN_KEY, null)), prefs)
            .also { processSkinState = it }
    }
}

/** [rememberSkinMode] 的进程级单例（只在主线程读写）。 */
private var processSkinState: MutableState<SkinMode>? = null

/** 写穿到 SharedPreferences 的 [MutableState]；读走 Compose 快照，保证重组正确触发。 */
private class PersistedSkinState(
    initial: SkinMode,
    private val prefs: SharedPreferences,
) : MutableState<SkinMode> {
    private val backing = mutableStateOf(initial)

    override var value: SkinMode
        get() = backing.value
        set(newValue) {
            backing.value = newValue
            prefs.edit().putString(SKIN_KEY, newValue.key).apply()
        }

    override fun component1(): SkinMode = value

    override fun component2(): (SkinMode) -> Unit = { value = it }
}

/** 模式对应的皮肤实现；默认一律 Miuix，Material3 属可选项。 */
@Composable
fun SkinMode.resolve(context: Context): Skin = when (this) {
    SkinMode.MIUIX -> MiuixSkin
    SkinMode.MATERIAL3 -> MaterialSkin
}

/** 仅日志：记录本机是否为 MIUI/HyperOS，便于排查外观问题。 */
fun logMiuiLikeOnce() {
    Log.i("Hrafnspan", "系统外观：MIUI/HyperOS=" + isMiuiLike() + "，默认皮肤 Miuix")
}

/** MIUI / HyperOS 判定：厂商名 + 系统属性双保险（属性反射失败不影响结果）。 */
fun isMiuiLike(): Boolean {
    if (Build.MANUFACTURER.equals("Xiaomi", ignoreCase = true)) return true
    val props = arrayOf(
        "ro.miui.ui.version.name",
        "ro.mi.os.version.name",
        "ro.miui.ui.version.code",
    )
    for (name in props) {
        if (!readSystemProperty(name).isNullOrBlank()) return true
    }
    return false
}

/** 读 android.os.SystemProperties（隐藏 API）：拿不到就返回 null，绝不让外观探测影响启动。 */
private fun readSystemProperty(name: String): String? = try {
    val cls = Class.forName("android.os.SystemProperties")
    val get = cls.getMethod("get", String::class.java)
    (get.invoke(null, name) as? String)?.takeIf { it.isNotBlank() }
} catch (t: Throwable) {
    null
}

/** 当前生效的皮肤，由 [SkinHost] 提供；默认 Miuix，漏包 [SkinHost] 也不会崩。 */
val LocalSkin = staticCompositionLocalOf<Skin> { MiuixSkin }

/** 取当前皮肤：业务页面只该通过它拿原语，不要直接引用 [MiuixSkin] / [MaterialSkin]。 */
@Composable
fun currentSkin(): Skin = LocalSkin.current

/** 皮肤宿主：解析模式 → 挂主题 → 提供 [LocalSkin]；模式变化引起重组，无需重建 Activity。 */
@Composable
fun SkinHost(mode: SkinMode, dark: Boolean, content: @Composable () -> Unit) {
    val context = LocalContext.current
    val skin = mode.resolve(context)
    CompositionLocalProvider(LocalSkin provides skin) {
        skin.ProvideTheme(dark = dark) { content() }
    }
}

/** 文本层级：两套皮肤各自映射到自己的排版标度（Miuix textStyles / M3 typography）。 */
enum class TextRole { TITLE, SUBTITLE, BODY, CAPTION, MONO }

/** 语义色板：只给自绘处（空态插图、浮层底、状态点）用，业务不要从这里挑按钮颜色。 */
data class SkinPalette(
    val background: Color,
    val surface: Color,
    val onSurface: Color,
    val muted: Color,
    val accent: Color,
    val onAccent: Color,
    val outline: Color,
    val danger: Color,
    val tertiary: Color,
)

/**
 * 皮肤原语集合：参数一律显式，两套实现逐项对齐签名；可选能力用可空回调（null = 不渲染）。
 */
interface Skin {
    /** 用在日志与设置页文案里，说明当前生效的是哪一套。 */
    val name: String

    /** 挂上本皮肤主题：两套实现都同时挂 MiuixTheme 与 MaterialTheme，顺序决定谁是主角。 */
    @Composable
    fun ProvideTheme(dark: Boolean, content: @Composable () -> Unit)

    /** 页面脚手架：顶栏（标题/副标题/返回/动作）+ 内容区（带 inset padding）。 */
    @Composable
    fun AppScaffold(
        title: String,
        subtitle: String,
        navigation: (@Composable () -> Unit)?,
        actions: @Composable RowScope.() -> Unit,
        // 宽屏上限（顶栏与内容一起限）；Dp.Unspecified = 吃满宿主宽度。
        // 放在 content 之前，调用点才能继续用尾随 lambda。
        maxWidth: Dp = Dp.Unspecified,
        content: @Composable (PaddingValues) -> Unit,
    )

    /** 卡片容器；onClick/onLongClick 为 null 时不可点。 */
    @Composable
    fun Card(
        modifier: Modifier,
        onClick: (() -> Unit)?,
        onLongClick: (() -> Unit)?,
        content: @Composable ColumnScope.() -> Unit,
    )

    @Composable
    fun PrimaryButton(
        text: String,
        onClick: () -> Unit,
        modifier: Modifier,
        enabled: Boolean = true,
    )

    @Composable
    fun SecondaryButton(
        text: String,
        onClick: () -> Unit,
        modifier: Modifier,
        enabled: Boolean = true,
    )

    @Composable
    fun TextButton(text: String, onClick: () -> Unit, modifier: Modifier)

    /** 纯图标按钮（Miuix 40dp 见方）；不画底色，图标一律走这里。 */
    @Composable
    fun IconButton(
        icon: ImageVector,
        contentDescription: String?,
        onClick: () -> Unit,
        modifier: Modifier,
        enabled: Boolean = true,
    )

    /** 单色图标（跟 [IconButton] 同一套尺寸观，只是不接点击）。 */
    @Composable
    fun Icon(icon: ImageVector, tint: Color?, modifier: Modifier)

    /** 悬浮底部工具栏（Miuix FloatingToolbar）：顶栏只留标题，主次动作放这里。 */
    @Composable
    fun FloatingToolbar(modifier: Modifier, content: @Composable RowScope.() -> Unit)

    /** 列表项（不画底色，交给外层 Card）：标题 + 摘要 + 前/后槽位。 */
    @Composable
    fun ListItem(
        title: String,
        summary: String,
        modifier: Modifier,
        leading: (@Composable () -> Unit)?,
        trailing: (@Composable () -> Unit)?,
        onClick: (() -> Unit)?,
    )

    /** 徽标：可选圆点 + 文案，整体胶囊底。 */
    @Composable
    fun Badge(label: String, color: Color, dot: Boolean, modifier: Modifier)

    /**
     * 分段选择（互斥的少量选项）：disabled 下标画成灰色且不可点（能力缺失须看得见但选不了），
     * 原因文案由调用方放在控件下方。
     */
    @Composable
    fun Segmented(
        options: List<String>,
        selected: Int,
        onSelect: (Int) -> Unit,
        modifier: Modifier,
        disabled: Set<Int> = emptySet(),
    )

    /** 滑块行：拖动只回调 onValueChange，松手回调 onValueChangeFinished。 */
    @Composable
    fun SliderRow(
        value: Float,
        range: ClosedFloatingPointRange<Float>,
        steps: Int,
        onValueChange: (Float) -> Unit,
        onValueChangeFinished: () -> Unit,
        modifier: Modifier,
    )

    /** 开关行：左标题+说明，右开关。 */
    @Composable
    fun SwitchRow(
        title: String,
        hint: String,
        checked: Boolean,
        onCheckedChange: (Boolean) -> Unit,
        modifier: Modifier,
    )

    /** 裸开关（不带标题行）：与 [SwitchRow] 同尺寸同强调色，换肤后行尾不跳动。 */
    @Composable
    fun Switch(
        checked: Boolean,
        onCheckedChange: (Boolean) -> Unit,
        modifier: Modifier,
        enabled: Boolean,
    )

    /** 模态确认/表单对话框；内容（输入框、按钮行）由调用方给。 */
    @Composable
    fun Dialog(
        show: Boolean,
        title: String,
        summary: String,
        onDismiss: () -> Unit,
        content: @Composable ColumnScope.() -> Unit,
    )

    /** 长按说明气泡。 */
    @Composable
    fun Hint(text: String, modifier: Modifier)

    // ---- 支撑原语 ----

    /** 文本。color 为 null 时用该层级默认色；maxLines 缺省不截断，align 为 null 时跟随布局。 */
    @Composable
    fun Label(
        text: String,
        role: TextRole,
        color: Color?,
        modifier: Modifier,
        maxLines: Int = Int.MAX_VALUE,
        align: TextAlign? = null,
        overflow: TextOverflow = TextOverflow.Clip,
    )

    /** 分组标题（列表里的小标题 + 可选说明）。 */
    @Composable
    fun SectionTitle(text: String, hint: String, modifier: Modifier)

    /** 单行/多行输入框。 */
    @Composable
    fun InputField(
        value: String,
        onValueChange: (String) -> Unit,
        label: String,
        singleLine: Boolean,
        keyboardType: KeyboardType,
        modifier: Modifier,
    )

    /** 密码输入框：按 [visible] 遮点或明文，显隐状态由调用方持有。 */
    @Composable
    fun PasswordField(
        value: String,
        onValueChange: (String) -> Unit,
        label: String,
        visible: Boolean,
        onToggleVisible: () -> Unit,
        modifier: Modifier,
    )

    /** 动作胶囊：会话浮层与设置面板里的可点小按钮（长按出说明）。 */
    @Composable
    fun Pill(
        label: String,
        active: Boolean,
        danger: Boolean,
        enabled: Boolean,
        onClick: () -> Unit,
        onLongClick: (() -> Unit)?,
        modifier: Modifier,
        /** 底色覆盖（[Color.Unspecified] = 皮肤默认 surfaceVariant）；胶囊会与容器同色时由调用方显式指定。 */
        containerColor: Color = Color.Unspecified,
    )

    /**
     * 底部面板：遮罩 + 贴底卡片。atTop = true 改贴顶部——浮层窗口是 adjustNothing，
     * Compose 拿不到 IME inset，贴底会被软键盘盖住。
     */
    @Composable
    fun Sheet(
        onDismiss: () -> Unit,
        maxHeight: Dp,
        atTop: Boolean = false,
        content: @Composable ColumnScope.() -> Unit,
    )

    /** 下拉刷新容器：两套皮肤各用自家控件；空态只要仍是可滚动容器，下拉依然可用。 */
    @Composable
    fun PullRefresh(
        isRefreshing: Boolean,
        onRefresh: () -> Unit,
        modifier: Modifier,
        content: @Composable () -> Unit,
    )

    @Composable
    fun Divider(modifier: Modifier)

    /** 当前主题下的语义色（只在皮肤实现内部与少数自绘处使用）。 */
    @Composable
    fun palette(): SkinPalette
}
