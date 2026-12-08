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
import androidx.compose.material3.Button
import androidx.compose.material3.DividerDefaults
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton as M3IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton as M3TextButton
import androidx.compose.material3.TextField
import androidx.compose.material3.TextFieldDefaults
import androidx.compose.material3.TopAppBar
import androidx.compose.material3.TopAppBarDefaults
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import com.hrafnspan.mobile.ui.theme.OrColors
import com.hrafnspan.mobile.ui.theme.OrRadius
import com.hrafnspan.mobile.ui.theme.OrSpacing
import com.hrafnspan.mobile.ui.theme.OrTheme
import top.yukonga.miuix.kmp.theme.MiuixTheme
import top.yukonga.miuix.kmp.theme.darkColorScheme
import top.yukonga.miuix.kmp.theme.lightColorScheme
import androidx.compose.runtime.remember

/**
 * Material3 皮肤：OrTheme + MaterialTheme，与 Miuix 版同一套信息结构，只换 Material 标度。
 * 它是可选项，验收标准只需能编译、切换不崩、不白屏。
 */
object MaterialSkin : Skin {

    override val name: String = "Material3"

    @Composable
    override fun ProvideTheme(dark: Boolean, content: @Composable () -> Unit) {
        val colors = remember(dark) { if (dark) darkColorScheme() else lightColorScheme() }
        // Material3 唱主角（OrTheme 就是 MaterialTheme），MiuixTheme 垫在内层避免缺 Local。
        OrTheme(dark = dark) {
            MiuixTheme(colors = colors) { content() }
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
        Scaffold(
            topBar = {
                TopAppBar(
                    title = {
                        Column {
                            Text(title, style = MaterialTheme.typography.titleLarge)
                            if (subtitle.isNotBlank()) {
                                Text(
                                    text = subtitle,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                            }
                        }
                    },
                    navigationIcon = { navigation?.invoke() },
                    actions = { actions() },
                    colors = TopAppBarDefaults.topAppBarColors(
                        containerColor = MaterialTheme.colorScheme.background,
                    ),
                )
            },
            containerColor = MaterialTheme.colorScheme.background,
        ) { inner -> content(inner) }
    }

    @Composable
    override fun Card(
        modifier: Modifier,
        onClick: (() -> Unit)?,
        onLongClick: (() -> Unit)?,
        content: @Composable ColumnScope.() -> Unit,
    ) {
        val click = if (onClick == null && onLongClick == null) {
            Modifier
        } else {
            Modifier.materialCombinedClick(onClick, onLongClick)
        }
        Surface(
            modifier = modifier.then(click),
            shape = RoundedCornerShape(OrRadius.card),
            // 浅色下 surface 与 background 几乎同色，用 surfaceVariant 半透明保住卡片边界。
            color = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.5f),
            tonalElevation = 1.dp,
        ) {
            Column { content() }
        }
    }

    @Composable
    override fun PrimaryButton(text: String, onClick: () -> Unit, modifier: Modifier, enabled: Boolean) {
        Button(onClick = onClick, modifier = modifier, enabled = enabled) {
            Text(text, style = MaterialTheme.typography.labelLarge, maxLines = 1)
        }
    }

    @Composable
    override fun SecondaryButton(text: String, onClick: () -> Unit, modifier: Modifier, enabled: Boolean) {
        Button(
            onClick = onClick,
            modifier = modifier,
            enabled = enabled,
            colors = androidx.compose.material3.ButtonDefaults.buttonColors(
                containerColor = MaterialTheme.colorScheme.surfaceVariant,
                contentColor = MaterialTheme.colorScheme.onSurface,
            ),
        ) {
            Text(text, style = MaterialTheme.typography.labelLarge, maxLines = 1)
        }
    }

    @Composable
    override fun TextButton(text: String, onClick: () -> Unit, modifier: Modifier) {
        M3TextButton(onClick = onClick, modifier = modifier) {
            Text(text, style = MaterialTheme.typography.labelLarge)
        }
    }

    @Composable
    override fun IconButton(
        icon: ImageVector,
        contentDescription: String?,
        onClick: () -> Unit,
        modifier: Modifier,
        enabled: Boolean,
    ) {
        M3IconButton(onClick = onClick, modifier = modifier, enabled = enabled) {
            Icon(imageVector = icon, contentDescription = contentDescription)
        }
    }

    @Composable
    override fun Icon(icon: ImageVector, tint: Color?, modifier: Modifier) {
        Icon(imageVector = icon, contentDescription = null, modifier = modifier, tint = tint ?: Color.Unspecified)
    }

    @Composable
    override fun FloatingToolbar(modifier: Modifier, content: @Composable RowScope.() -> Unit) {
        Surface(
            modifier = modifier,
            shape = RoundedCornerShape(28.dp),
            color = MaterialTheme.colorScheme.surfaceContainerHigh,
            tonalElevation = 4.dp,
            shadowElevation = 4.dp,
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(OrSpacing.sm),
                content = content,
            )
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
        Row(
            modifier = modifier
                .fillMaxWidth()
                .then(if (onClick == null) Modifier else Modifier.clickable(onClick = onClick))
                .padding(horizontal = OrSpacing.lg, vertical = OrSpacing.md),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            leading?.let {
                it()
                Spacer(Modifier.width(OrSpacing.md))
            }
            Column(Modifier.weight(1f)) {
                Text(title, style = MaterialTheme.typography.bodyLarge)
                if (summary.isNotBlank()) {
                    Text(
                        text = summary,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            trailing?.let {
                Spacer(Modifier.width(OrSpacing.sm))
                it()
            }
        }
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
            Text(label, fontSize = 11.sp, color = color, maxLines = 1)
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
        SingleChoiceSegmentedButtonRow(modifier = modifier) {
            options.forEachIndexed { index, label ->
                SegmentedButton(
                    selected = index == selected,
                    onClick = { onSelect(index) },
                    enabled = !disabled.contains(index),
                    shape = SegmentedButtonDefaults.itemShape(index = index, count = options.size),
                    label = { Text(label, fontSize = 12.sp, maxLines = 1) },
                )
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
        Slider(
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
                Text(title, style = MaterialTheme.typography.bodyLarge)
                if (hint.isNotBlank()) {
                    Text(
                        text = hint,
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
            Spacer(Modifier.width(OrSpacing.sm))
            Switch(checked = checked, onCheckedChange = onCheckedChange, modifier = Modifier, enabled = true)
        }
    }

    /** 裸开关：与 Miuix 皮肤共用同一份自绘实现，保证换肤后同尺寸、同强调色。 */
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
        if (!show) return
        Box(
            Modifier
                .fillMaxSize()
                .background(Color(0xCC000000))
                .clickable(onClick = onDismiss),
            contentAlignment = Alignment.Center,
        ) {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = OrSpacing.xxl)
                    .pointerInput(Unit) { detectTapGestures { } },
                shape = RoundedCornerShape(OrRadius.card),
                color = MaterialTheme.colorScheme.surface,
                tonalElevation = 3.dp,
            ) {
                Column(Modifier.padding(OrSpacing.xl)) {
                    Text(title, style = MaterialTheme.typography.titleMedium)
                    if (summary.isNotBlank()) {
                        Text(
                            text = summary,
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.padding(top = 2.dp),
                        )
                    }
                    Spacer(Modifier.height(OrSpacing.sm))
                    content()
                }
            }
        }
    }

    @Composable
    override fun Hint(text: String, modifier: Modifier) {
        Surface(
            modifier = modifier.fillMaxWidth(),
            shape = RoundedCornerShape(OrRadius.chip),
            color = MaterialTheme.colorScheme.surfaceVariant,
        ) {
            Text(
                text = text,
                style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.padding(horizontal = OrSpacing.md, vertical = OrSpacing.sm),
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
        val scheme = MaterialTheme.colorScheme
        val style = when (role) {
            TextRole.TITLE -> MaterialTheme.typography.titleMedium
            TextRole.SUBTITLE -> MaterialTheme.typography.titleSmall
            TextRole.BODY -> MaterialTheme.typography.bodyMedium
            TextRole.CAPTION -> MaterialTheme.typography.labelSmall
            TextRole.MONO -> MaterialTheme.typography.bodySmall.copy(fontFamily = FontFamily.Monospace)
        }
        val tint = color ?: when (role) {
            TextRole.CAPTION -> scheme.onSurfaceVariant
            TextRole.MONO -> scheme.onSurfaceVariant
            else -> scheme.onSurface
        }
        if (align == null) {
            Text(
                text = text,
                style = style,
                color = tint,
                modifier = modifier,
                maxLines = maxLines,
                overflow = overflow,
            )
        } else {
            Text(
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
        Column(modifier = modifier.fillMaxWidth().padding(top = OrSpacing.sm, bottom = OrSpacing.xs)) {
            Text(
                text = text,
                style = MaterialTheme.typography.labelLarge,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            if (hint.isNotBlank()) {
                Text(
                    text = hint,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.75f),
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
        TextField(
            value = value,
            onValueChange = onValueChange,
            modifier = modifier.fillMaxWidth(),
            label = { Text(label, style = MaterialTheme.typography.bodySmall) },
            singleLine = singleLine,
            keyboardOptions = KeyboardOptions(keyboardType = keyboardType),
            textStyle = MaterialTheme.typography.bodyMedium,
            colors = TextFieldDefaults.colors(
                focusedContainerColor = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
                unfocusedContainerColor = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
            ),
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
        // 与 Miuix 侧同一信息结构：遮点 + 右侧显隐按钮。
        Row(modifier = modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            TextField(
                value = value,
                onValueChange = onValueChange,
                modifier = Modifier.weight(1f),
                label = { Text(label, style = MaterialTheme.typography.bodySmall) },
                singleLine = true,
                keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Password),
                textStyle = MaterialTheme.typography.bodyMedium,
                visualTransformation = if (visible) {
                    VisualTransformation.None
                } else {
                    PasswordVisualTransformation()
                },
                // 与 InputField 同一组底色（surfaceVariant 45%），否则并排像另一个控件。
                colors = TextFieldDefaults.colors(
                    focusedContainerColor = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
                    unfocusedContainerColor = MaterialTheme.colorScheme.surfaceVariant.copy(alpha = 0.45f),
                ),
            )
            Spacer(Modifier.width(4.dp))
            M3TextButton(onClick = onToggleVisible) {
                Text(
                    text = if (visible) "隐藏" else "显示",
                    style = MaterialTheme.typography.labelLarge,
                )
            }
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
        val scheme = MaterialTheme.colorScheme
        val container = when {
            !enabled -> scheme.surfaceVariant.copy(alpha = 0.5f)
            danger -> scheme.error.copy(alpha = 0.16f)
            active -> scheme.tertiaryContainer
            containerColor != Color.Unspecified -> containerColor
            else -> scheme.surfaceVariant
        }
        val content = when {
            !enabled -> scheme.onSurfaceVariant.copy(alpha = 0.5f)
            danger -> scheme.error
            active -> scheme.onTertiaryContainer
            else -> scheme.onSurface
        }
        Text(
            text = label,
            fontSize = 12.sp,
            color = content,
            maxLines = 1,
            textAlign = TextAlign.Center,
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
        // 上限取实际可用高度而非 Configuration：横屏浮层里它报竖屏高度，算出上限会顶出屏幕。
        val requestedCap = maxHeight
        BoxWithConstraints(
            modifier = Modifier
                .fillMaxSize()
                .background(OrColors.overlayScrim)
                .clickable(onClick = onDismiss),
            contentAlignment = if (atTop) Alignment.TopCenter else Alignment.BottomCenter,
        ) {
            val cap = minOf(requestedCap, this.maxHeight * 0.92f)
            Surface(
                modifier = Modifier
                    .widthIn(max = 760.dp)
                    .fillMaxWidth()
                    .padding(top = if (atTop) 56.dp else 0.dp)
                    .heightIn(max = cap)
                    .pointerInput(Unit) { detectTapGestures { } },
                shape = RoundedCornerShape(topStart = OrRadius.sheet, topEnd = OrRadius.sheet),
                color = MaterialTheme.colorScheme.surface,
                tonalElevation = 3.dp,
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
        // 与 Miuix 的 PullToRefresh 行为对齐；指示器用默认样式。
        PullToRefreshBox(
            isRefreshing = isRefreshing,
            onRefresh = onRefresh,
            modifier = modifier,
        ) {
            content()
        }
    }

    @Composable
    override fun Divider(modifier: Modifier) {
        HorizontalDivider(modifier = modifier, color = DividerDefaults.color)
    }

    @Composable
    override fun palette(): SkinPalette {
        val scheme = MaterialTheme.colorScheme
        return SkinPalette(
            background = scheme.background,
            surface = scheme.surface,
            onSurface = scheme.onSurface,
            muted = scheme.onSurfaceVariant,
            accent = scheme.primary,
            onAccent = scheme.onPrimary,
            outline = scheme.outline,
            danger = scheme.error,
            tertiary = scheme.onTertiaryContainer,
        )
    }
}

/** Card 的可点变体（点击 / 长按）。 */
@OptIn(ExperimentalFoundationApi::class)
private fun Modifier.materialCombinedClick(onClick: (() -> Unit)?, onLongClick: (() -> Unit)?): Modifier =
    this.combinedClickable(
        onClickLabel = "打开",
        onLongClickLabel = if (onLongClick == null) null else "更多操作",
        onLongClick = onLongClick,
        onClick = { onClick?.invoke() },
    )
