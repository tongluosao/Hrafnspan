package com.hrafnspan.mobile.ui.skin

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.hrafnspan.mobile.ui.theme.OrColors
import com.hrafnspan.mobile.ui.theme.OrRadius
import com.hrafnspan.mobile.ui.theme.OrSpacing
import com.hrafnspan.mobile.ui.theme.OrTheme
import top.yukonga.miuix.kmp.basic.BasicComponent as MiuixBasicComponent
import top.yukonga.miuix.kmp.basic.Button as MiuixButton
import top.yukonga.miuix.kmp.basic.ButtonDefaults as MiuixButtonDefaults
import top.yukonga.miuix.kmp.basic.Card as MiuixCard
import androidx.compose.ui.input.nestedscroll.nestedScroll
import top.yukonga.miuix.kmp.basic.FloatingToolbar as MiuixFloatingToolbar
import top.yukonga.miuix.kmp.basic.MiuixScrollBehavior
import top.yukonga.miuix.kmp.basic.HorizontalDivider as MiuixDivider
import top.yukonga.miuix.kmp.basic.Icon as MiuixIcon
import top.yukonga.miuix.kmp.basic.IconButton as MiuixIconButton
import top.yukonga.miuix.kmp.basic.PullToRefresh as MiuixPullToRefresh
import top.yukonga.miuix.kmp.basic.Scaffold as MiuixScaffold
import top.yukonga.miuix.kmp.basic.Slider as MiuixSlider
import top.yukonga.miuix.kmp.basic.SmallTitle as MiuixSmallTitle
import top.yukonga.miuix.kmp.basic.TopAppBar as MiuixTopAppBar
import top.yukonga.miuix.kmp.basic.Text as MiuixText
import top.yukonga.miuix.kmp.basic.TextButton as MiuixTextButton
import top.yukonga.miuix.kmp.basic.TextField as MiuixTextField
import top.yukonga.miuix.kmp.overlay.OverlayDialog as MiuixOverlayDialog
import top.yukonga.miuix.kmp.theme.MiuixTheme
import top.yukonga.miuix.kmp.theme.darkColorScheme
import top.yukonga.miuix.kmp.theme.lightColorScheme

/**
 * Miuix 皮肤（miuix-ui 0.9.5-rc01）：本项目主用外观。
 *
 * 写法固定：卡片 = `MiuixCard { MiuixBasicComponent }`，主按钮 = `MiuixButton + buttonColorsPrimary()`，弹窗 = `MiuixOverlayDialog(largeScreen = false)`（大屏判定限高，横屏裁掉底部按钮）。
 */
object MiuixSkin : Skin {

    override val name: String = "Miuix"

    @Composable
    override fun ProvideTheme(dark: Boolean, content: @Composable () -> Unit) {
        val colors = remember(dark) { if (dark) darkColorScheme() else lightColorScheme() }
        // Miuix 唱主角；OrTheme 垫在里层，保证 Material3 组件（若有）也能拿到 Local 而不崩。
        MiuixTheme(colors = colors) {
            OrTheme(dark = dark) { content() }
        }
    }

    @Composable
    override fun AppScaffold(
        title: String,
        subtitle: String,
        navigation: (@Composable () -> Unit)?,
        actions: @Composable RowScope.() -> Unit,
        maxWidth: Dp,
        content: @Composable (PaddingValues) -> Unit,
    ) {
        val nav = navigation
        // 大标题靠 ScrollBehavior 驱动，不接 nestedScroll 只会画一条收起的居中标题。
        val scrollBehavior = MiuixScrollBehavior()
        // 限宽时顶栏跟内容一起收窄：只收内容会变成「标题贴左边、卡片在中间」的错位。
        Box(
            modifier = Modifier.fillMaxSize(),
            contentAlignment = Alignment.TopCenter,
        ) {
        Box(
            modifier = if (maxWidth == Dp.Unspecified) {
                Modifier.fillMaxSize()
            } else {
                Modifier.fillMaxHeight().widthIn(max = maxWidth)
            },
        ) {
        if (nav == null) {
            MiuixScaffold(
                topBar = {
                    // 大标题 + 副标题，左对齐，随内容滚动收起（Miuix 标准标题形态）。
                    MiuixTopAppBar(
                        title = title,
                        subtitle = subtitle,
                        scrollBehavior = scrollBehavior,
                        actions = actions,
                    )
                },
            ) { inner ->
                Box(Modifier.fillMaxSize().nestedScroll(scrollBehavior.nestedScrollConnection)) {
                    content(inner)
                }
            }
        } else {
            MiuixScaffold(
                topBar = {
                    MiuixTopAppBar(
                        title = title,
                        subtitle = subtitle,
                        navigationIcon = { nav() },
                        scrollBehavior = scrollBehavior,
                        actions = actions,
                    )
                },
            ) { inner ->
                Box(Modifier.fillMaxSize().nestedScroll(scrollBehavior.nestedScrollConnection)) {
                    content(inner)
                }
            }
        }
        }
        }
    }

    @Composable
    override fun Card(
        modifier: Modifier,
        onClick: (() -> Unit)?,
        onLongClick: (() -> Unit)?,
        content: @Composable ColumnScope.() -> Unit,
    ) {
        if (onClick == null && onLongClick == null) {
            MiuixCard(modifier = modifier, cornerRadius = OrRadius.card) { content() }
        } else {
            MiuixCard(
                modifier = modifier,
                cornerRadius = OrRadius.card,
                onClick = onClick,
                onLongPress = onLongClick,
            ) { content() }
        }
    }

    @Composable
    override fun PrimaryButton(text: String, onClick: () -> Unit, modifier: Modifier, enabled: Boolean) {
        // 尺寸/内边距/字重一律用 Miuix 默认（MinHeight 40dp、InsideMargin 16×13、
        // textStyles.button），不要自行压缩高度。
        MiuixButton(
            onClick = onClick,
            modifier = modifier,
            enabled = enabled,
            colors = MiuixButtonDefaults.buttonColorsPrimary(),
        ) {
            MiuixText(text = text, style = MiuixTheme.textStyles.button, maxLines = 1)
        }
    }

    @Composable
    override fun SecondaryButton(text: String, onClick: () -> Unit, modifier: Modifier, enabled: Boolean) {
        MiuixButton(
            onClick = onClick,
            modifier = modifier,
            enabled = enabled,
            colors = MiuixButtonDefaults.buttonColors(),
        ) {
            MiuixText(text = text, style = MiuixTheme.textStyles.button, maxLines = 1)
        }
    }

    @Composable
    override fun TextButton(text: String, onClick: () -> Unit, modifier: Modifier) {
        MiuixTextButton(text = text, onClick = onClick, modifier = modifier)
    }

    @Composable
    override fun IconButton(
        icon: ImageVector,
        contentDescription: String?,
        onClick: () -> Unit,
        modifier: Modifier,
        enabled: Boolean,
    ) {
        // 尺寸（40dp）与圆角走 IconButtonDefaults，手写 size 会与文字按钮对不齐。
        MiuixIconButton(onClick = onClick, modifier = modifier, enabled = enabled) {
            MiuixIcon(
                imageVector = icon,
                contentDescription = contentDescription,
                modifier = Modifier.size(24.dp),
            )
        }
    }

    @Composable
    override fun Icon(icon: ImageVector, tint: Color?, modifier: Modifier) {
        MiuixIcon(imageVector = icon, contentDescription = null, modifier = modifier, tint = tint ?: Color.Unspecified)
    }

    @Composable
    override fun FloatingToolbar(modifier: Modifier, content: @Composable RowScope.() -> Unit) {
        // 圆角 50dp、外留 12/8dp、阴影 4dp 用 FloatingToolbarDefaults，不覆盖。
        // content 是普通 lambda（无 Row 作用域），内容需自己包 Row。
        MiuixFloatingToolbar(modifier = modifier) {
            Row(
                modifier = Modifier.padding(8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) { content() }
        }
    }

    @Composable
    override fun ListItem(
        title: String,
        summary: String,
        modifier: Modifier,
        leading: (@Composable () -> Unit)?,
        trailing: (@Composable () -> Unit)?,
        onClick: (() -> Unit)?,
    ) {
        val lead = leading
        val tail = trailing
        MiuixBasicComponent(
            modifier = modifier,
            title = title,
            summary = summary.ifBlank { null },
            startAction = { lead?.invoke() },
            endActions = { tail?.invoke() },
            onClick = onClick,
        )
    }

    @Composable
    override fun Badge(label: String, color: Color, dot: Boolean, modifier: Modifier) {
        Row(
            modifier = modifier
                .background(color.copy(alpha = 0.14f), RoundedCornerShape(OrRadius.pill))
                .padding(horizontal = 8.dp, vertical = 3.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            if (dot) {
                Box(Modifier.size(6.dp).background(color, CircleShape))
                Spacer(Modifier.width(5.dp))
            }
            MiuixText(
                text = label,
                style = MiuixTheme.textStyles.footnote2,
                color = color,
                maxLines = 1,
            )
        }
    }

    @Composable
    override fun Segmented(
        options: List<String>,
        selected: Int,
        onSelect: (Int) -> Unit,
        modifier: Modifier,
        disabled: Set<Int>,
    ) {
        // 自绘「轨道 + 选中块」分段：Miuix TabRow 按可滚动 tab 条设计，文字一长会挤出高亮块与滚动箭头。
        Row(
            modifier = modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(OrRadius.chip))
                // 轨道用 onSurface 低透明度而非 surfaceVariant：深色下后者与卡片同色，轨道会消失。
                .background(MiuixTheme.colorScheme.onSurface.copy(alpha = 0.07f))
                .padding(3.dp),
            horizontalArrangement = Arrangement.spacedBy(3.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            options.forEachIndexed { index, label ->
                val isSelected = index == selected
                val isDisabled = disabled.contains(index)
                Box(
                    modifier = Modifier
                        .weight(1f)
                        .clip(RoundedCornerShape(OrRadius.chip - 3.dp))
                        .background(
                            if (isSelected) MiuixTheme.colorScheme.primary else Color.Transparent
                        )
                        .clickable(enabled = !isDisabled) { onSelect(index) }
                        .padding(vertical = 9.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    MiuixText(
                        text = label,
                        style = MiuixTheme.textStyles.body2,
                        color = when {
                            // 灰色 = 不可用：能力缺失须看得见但点不动。
                            isDisabled -> MiuixTheme.colorScheme.onSurface.copy(alpha = 0.35f)
                            isSelected -> MiuixTheme.colorScheme.onPrimary
                            else -> MiuixTheme.colorScheme.onSurface
                        },
                        maxLines = 1,
                    )
                }
            }
        }
    }

    @Composable
    override fun SliderRow(
        value: Float,
        range: ClosedFloatingPointRange<Float>,
        steps: Int,
        onValueChange: (Float) -> Unit,
        onValueChangeFinished: () -> Unit,
        modifier: Modifier,
    ) {
        MiuixSlider(
            value = value,
            onValueChange = onValueChange,
            modifier = modifier,
            valueRange = range,
            steps = steps,
            onValueChangeFinished = onValueChangeFinished,
        )
    }

    @Composable
    override fun SwitchRow(
        title: String,
        hint: String,
        checked: Boolean,
        onCheckedChange: (Boolean) -> Unit,
        modifier: Modifier,
    ) {
        Row(
            modifier = modifier.fillMaxWidth().padding(vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                MiuixText(text = title, style = MiuixTheme.textStyles.title4)
                if (hint.isNotBlank()) {
                    MiuixText(
                        text = hint,
                        style = MiuixTheme.textStyles.footnote1,
                        color = MiuixTheme.colorScheme.onSurfaceVariantSummary,
                    )
                }
            }
            Spacer(Modifier.width(OrSpacing.sm))
            Switch(checked = checked, onCheckedChange = onCheckedChange, modifier = Modifier, enabled = true)
        }
    }

    /** 裸开关：走两套皮肤共用的自绘实现，保证换肤后同尺寸、同强调色。 */
    @Composable
    override fun Switch(
        checked: Boolean,
        onCheckedChange: (Boolean) -> Unit,
        modifier: Modifier,
        enabled: Boolean,
    ) {
        OrSwitch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            modifier = modifier,
            enabled = enabled,
        )
    }

    @Composable
    override fun Dialog(
        show: Boolean,
        title: String,
        summary: String,
        onDismiss: () -> Unit,
        content: @Composable ColumnScope.() -> Unit,
    ) {
        // largeScreen = false：Miuix 在大屏判定下会把弹窗限高到窗口 2/3，横屏手机上会裁掉按钮。
        MiuixOverlayDialog(
            show = show,
            title = title,
            summary = summary.ifBlank { null },
            onDismissRequest = onDismiss,
            largeScreen = false,
        ) {
            Column(
                modifier = Modifier
                    .padding(horizontal = OrSpacing.xl)
                    .padding(bottom = OrSpacing.lg),
            ) { content() }
        }
    }

    @Composable
    override fun Hint(text: String, modifier: Modifier) {
        MiuixCard(modifier = modifier.fillMaxWidth(), cornerRadius = OrRadius.chip) {
            MiuixText(
                text = text,
                style = MiuixTheme.textStyles.footnote1,
                color = MiuixTheme.colorScheme.onSurface,
            )
        }
    }

    @Composable
    override fun Label(
        text: String,
        role: TextRole,
        color: Color?,
        modifier: Modifier,
        maxLines: Int,
        align: TextAlign?,
        overflow: TextOverflow,
    ) {
        val styles = MiuixTheme.textStyles
        val scheme = MiuixTheme.colorScheme
        val style = when (role) {
            TextRole.TITLE -> styles.title4
            TextRole.SUBTITLE -> styles.subtitle
            TextRole.BODY -> styles.body2
            TextRole.CAPTION -> styles.footnote1
            TextRole.MONO -> styles.footnote1.copy(fontFamily = FontFamily.Monospace)
        }
        val tint = color ?: when (role) {
            TextRole.TITLE -> scheme.onSurface
            TextRole.SUBTITLE -> scheme.onSurface
            TextRole.BODY -> scheme.onSurface
            TextRole.CAPTION -> scheme.onSurfaceVariantSummary
            TextRole.MONO -> scheme.onSurfaceVariantSummary
        }
        if (align == null) {
            MiuixText(
                text = text,
                style = style,
                color = tint,
                modifier = modifier,
                maxLines = maxLines,
                overflow = overflow,
            )
        } else {
            MiuixText(
                text = text,
                style = style,
                color = tint,
                modifier = modifier,
                maxLines = maxLines,
                overflow = overflow,
                textAlign = align,
            )
        }
    }

    @Composable
    override fun SectionTitle(text: String, hint: String, modifier: Modifier) {
        Column(modifier = modifier.fillMaxWidth().padding(top = OrSpacing.xs)) {
            // 用 Miuix 分组标题，与设置页小标题同一标度。
            MiuixSmallTitle(text = text, insideMargin = PaddingValues(horizontal = OrSpacing.xs))
            if (hint.isNotBlank()) {
                MiuixText(
                    text = hint,
                    style = MiuixTheme.textStyles.footnote2,
                    color = MiuixTheme.colorScheme.onBackgroundVariant,
                    modifier = Modifier.padding(horizontal = OrSpacing.xs),
                )
            }
        }
    }

    @Composable
    override fun InputField(
        value: String,
        onValueChange: (String) -> Unit,
        label: String,
        singleLine: Boolean,
        keyboardType: KeyboardType,
        modifier: Modifier,
    ) {
        MiuixTextField(
            value = value,
            onValueChange = onValueChange,
            label = label,
            useLabelAsPlaceholder = true,
            singleLine = singleLine,
            modifier = modifier.fillMaxWidth(),
            keyboardOptions = KeyboardOptions(keyboardType = keyboardType),
        )
    }

    @Composable
    override fun PasswordField(
        value: String,
        onValueChange: (String) -> Unit,
        label: String,
        visible: Boolean,
        onToggleVisible: () -> Unit,
        modifier: Modifier,
    ) {
        // 显隐按钮独立放右侧，不占 trailingIcon 槽位：文字按钮尺寸与图标槽不匹配，且利于读屏聚焦。
        Row(modifier = modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            MiuixTextField(
                value = value,
                onValueChange = onValueChange,
                label = label,
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.weight(1f),
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                visualTransformation = if (visible) {
                    VisualTransformation.None
                } else {
                    PasswordVisualTransformation()
                },
            )
            Spacer(Modifier.width(4.dp))
            MiuixTextButton(
                text = if (visible) "隐藏" else "显示",
                onClick = onToggleVisible,
                textStyle = MiuixTheme.textStyles.footnote1,
                insideMargin = PaddingValues(horizontal = 8.dp, vertical = 4.dp),
            )
        }
    }

    @OptIn(ExperimentalFoundationApi::class)
    @Composable
    override fun Pill(
        label: String,
        active: Boolean,
        danger: Boolean,
        enabled: Boolean,
        onClick: () -> Unit,
        onLongClick: (() -> Unit)?,
        modifier: Modifier,
        containerColor: Color,
    ) {
        val scheme = MiuixTheme.colorScheme
        val container = when {
            !enabled -> scheme.surfaceVariant.copy(alpha = 0.5f)
            danger -> scheme.error.copy(alpha = 0.16f)
            active -> scheme.tertiaryContainer
            // 调用方显式底色：Miuix 浅色下 surfaceVariant 与卡片同为白，胶囊会看不出可点。
            containerColor != Color.Unspecified -> containerColor
            else -> scheme.surfaceVariant
        }
        val content = when {
            !enabled -> scheme.disabledOnSurface
            danger -> scheme.error
            active -> scheme.onTertiaryContainer
            else -> scheme.onSurface
        }
        MiuixText(
            text = label,
            style = MiuixTheme.textStyles.footnote1,
            color = content,
            maxLines = 1,
            modifier = modifier
                .background(container, RoundedCornerShape(OrRadius.pill))
                .combinedClickable(
                    enabled = enabled,
                    onClickLabel = label,
                    onLongClickLabel = if (onLongClick == null) null else "查看说明",
                    onLongClick = onLongClick,
                    onClick = onClick,
                )
                .padding(horizontal = 12.dp, vertical = 7.dp),
        )
    }

    @Composable
    override fun Sheet(
        onDismiss: () -> Unit,
        maxHeight: Dp,
        atTop: Boolean,
        content: @Composable ColumnScope.() -> Unit,
    ) {
        // 上限按实际可用高度算，不能用 LocalConfiguration.screenHeightDp：强制横屏的浮层里
        // 它仍报竖屏高度，算出的上限会顶出屏幕并裁掉内容。
        val requestedCap = maxHeight
        BoxWithConstraints(
            modifier = Modifier
                .fillMaxSize()
                .background(OrColors.overlayScrim)
                .clickable(onClick = onDismiss),
            contentAlignment = if (atTop) Alignment.TopCenter else Alignment.BottomCenter,
        ) {
            // 顶部模式留出状态栏余量；底部略收，露出一点视频体现「面板浮在画面上」。
            val cap = minOf(requestedCap, this.maxHeight * 0.92f)
            MiuixCard(
                modifier = Modifier
                    .widthIn(max = 760.dp)
                    .fillMaxWidth()
                    .padding(top = if (atTop) 56.dp else 0.dp)
                    .heightIn(max = cap)
                    // 吃掉落在卡片空白处的点击：否则会穿到下面的遮罩，表现成「点一下就自己关了」。
                    .pointerInput(Unit) { detectTapGestures { } },
                cornerRadius = OrRadius.sheet,
                insideMargin = PaddingValues(0.dp),
            ) {
                Column(
                    Modifier
                        .fillMaxWidth()
                        .verticalScroll(rememberScrollState())
                        .padding(
                            start = OrSpacing.lg,
                            end = OrSpacing.lg,
                            top = OrSpacing.lg,
                            bottom = OrSpacing.xl,
                        )
                ) { content() }
            }
        }
    }

    @Composable
    override fun PullRefresh(
        isRefreshing: Boolean,
        onRefresh: () -> Unit,
        modifier: Modifier,
        content: @Composable () -> Unit,
    ) {
        MiuixPullToRefresh(
            isRefreshing = isRefreshing,
            onRefresh = onRefresh,
            modifier = modifier,
        ) {
            content()
        }
    }

    @Composable
    override fun Divider(modifier: Modifier) {
        MiuixDivider(modifier = modifier)
    }

    @Composable
    override fun palette(): SkinPalette {
        val scheme = MiuixTheme.colorScheme
        return SkinPalette(
            background = scheme.background,
            surface = scheme.surface,
            onSurface = scheme.onSurface,
            muted = scheme.onSurfaceVariantSummary,
            accent = scheme.primary,
            onAccent = scheme.onPrimary,
            outline = scheme.outline,
            danger = scheme.error,
            tertiary = scheme.onTertiaryContainer,
        )
    }
}
