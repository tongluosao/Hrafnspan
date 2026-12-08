package com.hrafnspan.mobile.ui.skin

import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import com.hrafnspan.mobile.ui.theme.OrRadius

/**
 * 两套皮肤共用的开关：自绘固定 44×26，颜色全取主题 token，深浅两套对比度一致。
 * 不用 Miuix / M3 原生 Switch：前者配色无法注入项目色，后者尺寸与 Miuix 不一致（44×26 vs 52×32）。
 */
@Composable
fun OrSwitch(
    checked: Boolean,
    onCheckedChange: (Boolean) -> Unit,
    modifier: Modifier,
    enabled: Boolean,
) {
    val scheme = MaterialTheme.colorScheme
    val alpha = if (enabled) 1f else 0.45f
    val shape = RoundedCornerShape(OrRadius.pill)
    val trackColor = if (checked) scheme.primary else scheme.surfaceVariant
    val thumbColor = if (checked) scheme.onPrimary else scheme.onSurfaceVariant
    val borderColor = if (checked) scheme.primary else scheme.outline
    // 打开时滑块滑到右端：轨道 44dp - 左右各 2dp 内边距 - 滑块 20dp = 20dp。
    val knobOffset by animateDpAsState(
        targetValue = if (checked) 20.dp else 0.dp,
        animationSpec = tween(durationMillis = 160),
        label = "or-switch-knob",
    )
    Box(
        modifier = modifier
            .size(width = 44.dp, height = 26.dp)
            .clip(shape)
            .background(trackColor.copy(alpha = alpha))
            .border(width = 1.dp, color = borderColor.copy(alpha = alpha), shape = shape)
            .toggleable(
                value = checked,
                enabled = enabled,
                role = Role.Switch,
                onValueChange = onCheckedChange,
            )
            .padding(horizontal = 2.dp, vertical = 3.dp),
    ) {
        Box(
            modifier = Modifier
                .offset(x = knobOffset)
                .size(20.dp)
                .clip(CircleShape)
                .background(thumbColor.copy(alpha = alpha)),
        )
    }
}
