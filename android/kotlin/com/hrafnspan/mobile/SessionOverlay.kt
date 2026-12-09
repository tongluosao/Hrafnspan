package com.hrafnspan.mobile

import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.ExperimentalAnimationApi
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.sizeIn
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Slider
import androidx.compose.material3.SliderDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import com.hrafnspan.mobile.ui.skin.SkinHost
import com.hrafnspan.mobile.ui.skin.TextRole
import com.hrafnspan.mobile.ui.skin.currentSkin
import com.hrafnspan.mobile.ui.skin.rememberSkinMode
import com.hrafnspan.mobile.ui.theme.OrColors
import com.hrafnspan.mobile.ui.theme.OrRadius
import com.hrafnspan.mobile.ui.theme.OrSpacing
import com.hrafnspan.mobile.ui.theme.OrTheme
import kotlinx.coroutines.delay
import kotlin.math.roundToInt

/** 会话页浮层（叠在视频上）：顶部胶囊 + 底部状态行 + 按需面板；空白处触摸落回下面那块 SurfaceView。 */
object SessionUi {
    /** 会话页 -> 原生层的动作回调；由 MainActivity 注册。 */
    fun interface SessionAct {
        fun onAction(id: String)
    }

    var act: SessionAct? = null

    /** 底部状态文字（不含指示点）。 */
    var statusText by mutableStateOf("")
    /** 指示点颜色：0 正常、1 降级、2 中断。 */
    var stateColor by mutableStateOf(2)
    var workerActive by mutableStateOf(false)
    /** 信息面板正文（原生层拼好，等宽显示）。 */
    var infoText by mutableStateOf("")
    /** 整页浮层是否收起。 */
    var hidden by mutableStateOf(false)
    var interaction by mutableStateOf(0L)
    /** 当前面板：空串表示没有。 */
    private var activePanel by mutableStateOf("")
    var panel: String
        get() = activePanel
        set(value) {
            if (activePanel == value) return
            activePanel = value
            act?.onAction("panel_changed")
        }

    var touchpad by mutableStateOf(false)
    var kbd by mutableStateOf(false)
    var mouse by mutableStateOf(false)
    var showRemoteCursor by mutableStateOf(true)
    var mods by mutableStateOf(0)
    var micOn by mutableStateOf(false)
    var soundOn by mutableStateOf(true)
    var clipOn by mutableStateOf(true)
    var typing by mutableStateOf(false)
    var fps by mutableStateOf(60)
    var kbps by mutableStateOf(8000)
    var encoderText by mutableStateOf("")
    var savedDisplaySettings by mutableStateOf(false)
    var displayModeIssue by mutableStateOf("")
    var displayRequestPending by mutableStateOf(false)
    var scaleOutput by mutableStateOf(-1)
    var scaleCurrent by mutableStateOf(100)
    var scaleChoices by mutableStateOf(listOf<Int>())
    var scaleLoading by mutableStateOf(false)
    var scaleSaving by mutableStateOf(false)
    var scaleError by mutableStateOf("")
    /** 用户选的编码：h264 / raw（原生层每拍同步）。 */
    var codec by mutableStateOf(SessionDefaults.CODEC_H264)
    /** 原生层实际在跑的编码：h264 / raw；空串表示还没连上（切换中也可能短暂不一致）。 */
    var codecActual by mutableStateOf("")
    /** 对端编码能力位图（bit0=H.264 / bit1=裸 BGRA / bit2=H.265），由 Native.codecCaps 每拍同步。 */
    var codecCaps by mutableStateOf(3)
    /** 传输进度：会话页每拍（500 ms）推上来；transferActive 为 false 时其余字段是上次的结论或空串。 */
    var transferActive by mutableStateOf(false)
    /** 正在传的文件名（或目录里当前那一个）。 */
    var transferName by mutableStateOf("")
    /** 百分比；-1 表示总大小还没拿到（刚接上，进度不确定）。 */
    var transferPercent by mutableStateOf(-1)
    /** 已传 / 总量，例如 "3.2 MB / 12.0 MB"。 */
    var transferBytes by mutableStateOf("")
    /** 速率，例如 "1.2 MB/s"；速率还没测出来时为空串。 */
    var transferSpeed by mutableStateOf("")
    /** 剩余时间，例如 "还剩 8 秒"；速率不可信时为空串（不编数字）。 */
    var transferEta by mutableStateOf("")
    /** 失败原因（已经是人话，不是异常栈）；空串表示没有失败。 */
    var transferError by mutableStateOf("")
    /** 队列位置，例如「第 2/5 个」；单个文件传输时为空串。 */
    var transferQueue by mutableStateOf("")
    /** 传输中是否给「取消排队」按钮：只有批量队列为 true（单文件没有中途掐断的能力）。 */
    var transferCanCancel by mutableStateOf(false)

    /** 是否在录制（原生层每拍同步）。 */
    var recOn by mutableStateOf(false)
    /** 录制时长文字（"00:12（含声音）"），没在录时是空串。 */
    var recText by mutableStateOf("")
    /** 上一次录像是否已存进相册（决定「回放录像」是否露出）。 */
    var canPlay by mutableStateOf(false)

    /** 被控端显示器列表，每项「序号<TAB>紧凑标签」（原生层拼好，避免 Compose 解析设备名）。 */
    var outputs by mutableStateOf(listOf<String>())
    /** 模式表，每项「屏号<TAB>宽<TAB>高<TAB>刷新率<TAB>是否当前」。 */
    var modes by mutableStateOf(listOf<String>())
    var originalModes by mutableStateOf(listOf<String>())
    var virtualDisplayActive by mutableStateOf(false)
    /** 显示器面板里当前选中的屏号（默认 0，进来先看主屏）。 */
    var selectedOutput by mutableStateOf(0)

    /** 被控端是否声明能改显示模式（CAP_DISPLAY_MODE）：模式表非空推不出能改，缺能力位时界面必须禁用。 */
    var canSetDisplayMode by mutableStateOf(true)

    /** 连接阶段（ConnectStage 的 code，-1 表示原生层未上报）：Java 侧每 500 ms 推进来，这里只负责画。 */
    var stageCode by mutableStateOf(-1)
    /** 阶段文案（Rust 的 SessionStage::detail，例如「正在握手」）。 */
    var stageDetail by mutableStateOf("")
    /** 从本次连接开始算起的毫秒数（遮罩上显示「已等待 N 秒」）。 */
    var stageElapsedMs by mutableStateOf(0L)
    /** 本次连接开始的本机时钟（毫秒）；0 表示还没开始。遮罩的「已等待」按它实时算。 */
    var connectStartedAtMs by mutableStateOf(0L)
    /** 第一帧真正画上屏的本机时钟（毫秒）；0 表示还没有画面。 */
    var firstFrameAtMs by mutableStateOf(0L)
    /** 会话状态：0 空闲 / 1 连接中 / 2 串流 / 3 已关闭 / 4 出错（与 Rust 的 STATE_* 同值）。 */
    var connState by mutableStateOf(0)
    /** 用户刚点了换编码：过渡期间只说「正在切换编码」，不重播连接步骤、更不清屏。 */
    var switchingCodec by mutableStateOf(false)
    /** 最近一次错误（连接遮罩里显示一行）。 */
    var connError by mutableStateOf("")
    /** 状态行第二行：线路 / RTT / 帧间隔 / 实测码率 /（丢包 / FEC / 抖动）（原生层拼好；空串表示设置里关掉了）。 */
    var metricsText by mutableStateOf("")

    /** 是否整屏盖住：只在「还没有可信画面」时盖；换编码例外，只出一条顶部提示条。 */
    val showFullMask: Boolean
        get() = !switchingCodec && (connState == 1 || connState == 3 || connState == 4 || (connState == 2 && !pictureReady))

    /** 是否已有可信画面：判据是解码器真送了一帧上屏而非阶段号（透传解码器下阶段号会停在启动画面），阶段号仅作兜底。 */
    val pictureReady: Boolean
        get() = firstFrameAtMs > 0 || stageCode >= ConnectStage.FIRST_FRAME

    /** 首连/指纹变化的确认弹窗内容，null 表示没有；安全确认不做「点空白关闭」。 */
    var trustPrompt by mutableStateOf<TrustPrompt?>(null)
    var pairPrompt by mutableStateOf<PairPrompt?>(null)

    /** 会话页判定完指纹后调用：弹出确认框（首连或指纹变化共用一套界面）。 */
    fun askTrust(prompt: TrustPrompt) {
        trustPrompt = prompt
    }

    /** 关闭确认框（用户点了按钮，或连接已经断开）。 */
    fun clearTrust() {
        trustPrompt = null
    }

    fun send(id: String) {
        interaction++
        act?.onAction(id)
    }

    fun togglePanel(name: String) {
        interaction++
        panel = if (panel == name) "" else name
        if (panel.isNotEmpty()) hidden = false
    }
}

class PairPrompt(val rejected: Boolean, val submit: Submit) {
    fun interface Submit {
        fun onCodeEntered(code: String)
    }
}

/** 把浮层装进一个 ComposeView；由 Java 侧在 onCreate 里调用。 */
fun installOverlay(view: ComposeView) {
    view.setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnViewTreeLifecycleDestroyed)
    view.setContent {
        // 浮层固定深色（跟系统浅色主题会在白天变成白板）；皮肤跟随设置页选择。
        val skinMode = rememberSkinMode()
        SkinHost(mode = skinMode.value, dark = true) { SessionOverlay() }
    }
}

@Composable
fun SessionOverlay() {
    val prefs = LocalContext.current.getSharedPreferences("hrafnspan", 0)
    var autoHide by remember { mutableStateOf(prefs.getBoolean("overlay.autoHide", true)) }
    val waitSeconds = prefs.getInt("overlay.waitSeconds", 5).coerceIn(2, 15)
    LaunchedEffect(SessionUi.panel) { if (SessionUi.panel.isNotEmpty()) SessionUi.hidden = false }
    LaunchedEffect(SessionUi.hidden, SessionUi.panel, SessionUi.interaction, autoHide, SessionUi.typing,
        SessionUi.connState, SessionUi.trustPrompt, SessionUi.pairPrompt) {
        if (autoHide && !SessionUi.hidden && SessionUi.panel.isEmpty() && !SessionUi.typing &&
            SessionUi.connState == 2 && SessionUi.trustPrompt == null && SessionUi.pairPrompt == null) {
            delay(waitSeconds * 1000L)
            SessionUi.hidden = true
        }
    }
    Box(Modifier.fillMaxSize()) {
        if (SessionUi.hidden) {
            FloatingBall()
        } else {
            StatusPill(Modifier.align(Alignment.BottomCenter))
        }
        PanelHost()
        if (!SessionUi.hidden) CapsuleBar(Modifier.align(Alignment.TopCenter))
        if (SessionUi.showFullMask || SessionUi.switchingCodec) {
            ConnectionProgress(Modifier.align(Alignment.Center))
        }
        SessionUi.trustPrompt?.let { TrustDialog(it) }
        SessionUi.pairPrompt?.let { SessionPairDialog(it) }
    }
    // Settings may change while the overlay remains mounted.
    LaunchedEffect(SessionUi.panel, SessionUi.interaction) {
        autoHide = prefs.getBoolean("overlay.autoHide", true)
    }
}

@Composable
private fun SessionPairDialog(prompt: PairPrompt) {
    val skin = currentSkin()
    var code by remember(prompt) { mutableStateOf("") }
    val cancel = { SessionUi.send("disconnect") }
    Dialog(onDismissRequest = cancel) {
        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            Column(Modifier.verticalScroll(rememberScrollState()).padding(OrSpacing.lg)) {
                skin.Label(
                    text = if (prompt.rejected) "配对码未通过" else "需要配对码",
                    role = TextRole.TITLE,
                    color = null,
                    modifier = Modifier.fillMaxWidth(),
                )
                skin.Label(
                    text = "在电脑「本机被控 → 手动连接」查看。",
                    role = TextRole.BODY,
                    color = skin.palette().muted,
                    modifier = Modifier.fillMaxWidth().padding(vertical = OrSpacing.sm),
                )
                skin.InputField(
                    value = code,
                    onValueChange = { code = it.filter { digit -> digit in '0'..'9' }.take(8) },
                    label = "8 位配对码",
                    singleLine = true,
                    keyboardType = KeyboardType.NumberPassword,
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                    horizontalArrangement = Arrangement.spacedBy(OrSpacing.sm, Alignment.End),
                ) {
                    skin.TextButton(text = "取消", onClick = cancel, modifier = Modifier)
                    skin.PrimaryButton(
                        text = "配对并连接",
                        onClick = { prompt.submit.onCodeEntered(code) },
                        modifier = Modifier,
                        enabled = code.length == 8,
                    )
                }
            }
        }
    }
}

/** A compact non-modal indicator shared by first connection and recovery. */
@Composable
private fun ConnectionProgress(modifier: Modifier) {
    val skin = currentSkin()
    val terminal = SessionUi.connState == 3 || (SessionUi.connState == 4 && !SessionUi.workerActive)
    val title = when {
        terminal -> SessionUi.connError.ifEmpty { "连接已结束" }
        SessionUi.switchingCodec -> "正在切换编码"
        SessionUi.connError.isNotEmpty() && SessionUi.connState != 1 -> SessionUi.connError
        SessionUi.firstFrameAtMs > 0 -> "正在重新连接"
        SessionUi.connState == 2 -> "正在等待画面"
        else -> SessionUi.stageDetail.ifEmpty { "正在连接" }
    }
    Surface(modifier.widthIn(max = 300.dp).padding(12.dp),
        shape = RoundedCornerShape(18.dp), color = OrColors.overlayPanel) {
        Column(Modifier.width(276.dp).padding(horizontal = 16.dp, vertical = 10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                skin.Label(title, TextRole.BODY, Color.White, Modifier.weight(1f), maxLines = 2)
                skin.TextButton(if (terminal) "返回" else "取消", { SessionUi.send("disconnect") }, Modifier)
            }
            if (!terminal) LinearProgressIndicator(Modifier.fillMaxWidth().height(2.dp),
                color = skin.palette().accent, trackColor = skin.palette().outline)
        }
    }
}

/** 换编码提示条：只说「正在切换编码」，不盖画面（用户要看着最后一帧对照）。 */
@Composable
private fun SwitchingCodecBanner(modifier: Modifier) {
    OverlayBanner("正在切换编码 · " + SessionDefaults.codecLabel(SessionUi.codec), modifier)
}

/** 换编码时的顶部提示条。 */
@Composable
private fun OverlayBanner(text: String, modifier: Modifier) {
    val skin = currentSkin()
    Row(
        modifier.padding(top = 64.dp)
            .clip(RoundedCornerShape(OrRadius.pill))
            .background(OrColors.overlayPanelSoft)
            .border(1.dp, OrColors.overlayStroke, RoundedCornerShape(OrRadius.pill))
            .padding(horizontal = 14.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        skin.Label(
            text = text,
            role = TextRole.CAPTION,
            color = Color.White.copy(alpha = 0.9f),
            modifier = Modifier,
            maxLines = 1,
        )
    }
}

/** 面板宿主：所有面板共用「下沿升起/落下」动画；面板互斥，用 AnimatedContent 才有退场动画。 */
@OptIn(ExperimentalAnimationApi::class)
@Composable
private fun PanelHost() {
    AnimatedContent(
        targetState = SessionUi.panel,
        transitionSpec = {
            if (targetState.isNotEmpty()) {
                (slideInVertically(tween(220)) { it / 3 } + fadeIn(tween(160)))
                    .togetherWith(fadeOut(tween(120)))
            } else {
                fadeIn(tween(0)).togetherWith(
                    slideOutVertically(tween(200)) { it / 3 } + fadeOut(tween(160))
                )
            }
        },
        label = "session-panel",
        modifier = Modifier.fillMaxSize(),
    ) { name ->
        when (name) {
            "menu", "keyboard" -> KeyboardSheet()
            "quick" -> QuickActionsSheet()
            // "quality" 是老的自动化入口（adb --es panel quality），和设置面板合并后保留兼容。
            "quality", "settings" -> SettingsSheet()
            "quick-settings" -> SettingsSheet("quick")
            "info" -> InfoSheet()
            "files" -> FilesSheet()
            "displays" -> DisplaySheet()
            // 没有面板时不铺遮罩：空白处的触摸必须落回下面的视频。
            else -> Box(Modifier.fillMaxSize())
        }
    }
}

/** 首连确认 / 指纹变化警告：安全确认必须明确点按钮，所以不用会响应点遮罩关闭的 skin.Dialog。 */
@Composable
private fun TrustDialog(prompt: TrustPrompt) {
    val skin = currentSkin()
    val palette = skin.palette()
    val danger = prompt.changed
    val accent = if (danger) palette.danger else palette.accent
    Box(
        // 铺满屏幕 + 吃掉点击：确认框期间不能操作下面的视频/浮层。
        Modifier.fillMaxSize().background(Color(0xCC000000)).clickable { },
        contentAlignment = Alignment.Center,
    ) {
        skin.Card(
            modifier = Modifier.fillMaxWidth().padding(horizontal = OrSpacing.xxl),
            onClick = null,
            onLongClick = null,
        ) {
            Column(Modifier.padding(horizontal = OrSpacing.lg, vertical = OrSpacing.md)) {
                skin.Label(
                    text = prompt.title,
                    role = TextRole.TITLE,
                    color = if (danger) palette.danger else null,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(OrSpacing.sm))
                skin.Label(
                    text = "设备：" + prompt.name,
                    role = TextRole.BODY,
                    color = null,
                    modifier = Modifier.fillMaxWidth(),
                )
                skin.Label(
                    text = "地址：" + prompt.addr,
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(OrSpacing.sm))
                if (danger) {
                    skin.Label(
                        text = "上次信任的指纹：" + prompt.shortExpected,
                        role = TextRole.CAPTION,
                        color = palette.muted,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
                skin.Label(
                    text = (if (danger) "本次对端指纹：" else "设备指纹：") + prompt.shortActual,
                    role = TextRole.MONO,
                    color = accent,
                    modifier = Modifier.fillMaxWidth(),
                )
                Spacer(Modifier.height(OrSpacing.sm))
                skin.Label(
                    text = if (danger) {
                        "指纹和上次不一致：可能是中间人冒充，也可能是被控端重装/换了身份文件。" +
                            "确认这台设备是你自己的，再继续。"
                    } else {
                        "第一次连这台设备。请和被控端屏幕上显示的指纹对一下，一致才继续。"
                    },
                    role = TextRole.CAPTION,
                    color = if (danger) palette.danger else palette.muted,
                    modifier = Modifier.fillMaxWidth(),
                )
                if (danger) {
                    Spacer(Modifier.height(6.dp))
                    skin.Label(
                        text = prompt.mismatch,
                        role = TextRole.MONO,
                        color = palette.danger,
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
                Spacer(Modifier.height(OrSpacing.md))
                Row(horizontalArrangement = Arrangement.spacedBy(OrSpacing.sm)) {
                    skin.SecondaryButton(
                        text = "取消",
                        onClick = { SessionUi.send("trustno") },
                        modifier = Modifier,
                        enabled = true,
                    )
                    skin.PrimaryButton(
                        text = if (danger) "仍要连接（更新信任）" else "信任并连接",
                        onClick = { SessionUi.send("trustok") },
                        modifier = Modifier,
                        enabled = true,
                    )
                }
            }
        }
    }
}

/** 顶部胶囊：五个常用入口，细线分「菜单/设置」「文件/输入」「断开」三簇；底色固定深色，文字与点击态走皮肤。 */
@Composable
private fun CapsuleBar(modifier: Modifier) {
    Row(
        modifier.padding(top = 10.dp)
            .clip(RoundedCornerShape(OrRadius.pill))
            .background(OrColors.overlayPanel)
            .border(1.dp, OrColors.overlayStroke, RoundedCornerShape(OrRadius.pill))
            .padding(horizontal = 4.dp, vertical = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        BarItem("设置", active = SessionUi.panel == "quality" || SessionUi.panel == "settings") {
            SessionUi.togglePanel("settings")
        }
        BarDivider()
        BarItem("文件", active = SessionUi.panel == "files") { SessionUi.togglePanel("files") }
        BarItem("键盘", active = SessionUi.panel == "keyboard", onClick = { SessionUi.togglePanel("keyboard") })
        BarItem("收起", onClick = { SessionUi.panel = ""; SessionUi.hidden = true })
        BarDivider()
        BarItem("断开", danger = true, onClick = { SessionUi.send("disconnect") })
    }
}

@Composable
private fun BarDivider() {
    Box(
        Modifier.padding(horizontal = 2.dp)
            .width(1.dp)
            .height(16.dp)
            .background(OrColors.overlayStroke)
    )
}

@Composable
private fun BarItem(
    label: String,
    active: Boolean = false,
    danger: Boolean = false,
    spokenLabel: String? = null,
    onClick: () -> Unit,
) {
    val palette = currentSkin().palette()
    val color = when {
        danger -> palette.danger
        active -> palette.accent
        else -> Color.White
    }
    Box(
        Modifier
            .clip(RoundedCornerShape(OrRadius.pill))
            .background(if (active) palette.accent.copy(alpha = 0.18f) else Color.Transparent)
            .clickable(role = Role.Button, onClick = onClick)
            .then(if (spokenLabel == null) Modifier else Modifier.semantics { contentDescription = spokenLabel })
            .sizeIn(minWidth = 48.dp, minHeight = 48.dp)
            .padding(horizontal = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        currentSkin().Label(
            text = label,
            role = TextRole.BODY,
            color = color,
            modifier = Modifier,
            maxLines = 1,
        )
    }
}

@Composable
private fun StatusPill(modifier: Modifier) {
    val skin = currentSkin()
    val palette = skin.palette()
    val dot = when (SessionUi.stateColor) {
        0 -> OrColors.online
        1 -> OrColors.connecting
        else -> palette.danger
    }
    Row(
        modifier.padding(bottom = 16.dp)
            .clip(RoundedCornerShape(OrRadius.pill))
            .background(OrColors.overlayPanelSoft)
            .border(1.dp, OrColors.overlayStroke, RoundedCornerShape(OrRadius.pill))
            .clickable { SessionUi.togglePanel("info") }
            .padding(horizontal = 14.dp, vertical = 7.dp),
        verticalAlignment = Alignment.CenterVertically
    ) {
        Box(Modifier.size(8.dp).clip(CircleShape).background(dot))
        Spacer(Modifier.width(8.dp))
        if (SessionUi.recOn) {
            // 录制中给个红点：录没录上只有这一处能看出来，藏在菜单里等于没提示。
            Box(Modifier.size(7.dp).clip(CircleShape).background(palette.danger))
            Spacer(Modifier.width(6.dp))
            skin.Label(
                text = "REC 录制中 " + SessionUi.recText,
                role = TextRole.CAPTION,
                color = palette.danger,
                modifier = Modifier,
                maxLines = 1,
            )
            Spacer(Modifier.width(8.dp))
        }
        Column(Modifier) {
            skin.Label(
                text = SessionUi.statusText,
                role = TextRole.CAPTION,
                color = Color.White.copy(alpha = 0.86f),
                modifier = Modifier,
                maxLines = 2,
            )
            // 线路/RTT/帧间隔/实测码率/丢包/FEC/抖动：设置里关掉时整行不出现；允许两行，否则丢包与 FEC 会被省略号吃掉。
            if (SessionUi.metricsText.isNotEmpty()) {
                skin.Label(
                    text = SessionUi.metricsText,
                    role = TextRole.CAPTION,
                    color = Color.White.copy(alpha = 0.6f),
                    modifier = Modifier,
                    maxLines = 2,
                )
            }
        }
    }
}

@Composable
private fun FloatingBall() {
    val prefs = LocalContext.current.getSharedPreferences("hrafnspan", 0)
    var x by remember { mutableStateOf(prefs.getFloat("overlay.ballX", 1f).coerceIn(0f, 1f)) }
    var y by remember { mutableStateOf(prefs.getFloat("overlay.ballY", .86f).coerceIn(0f, 1f)) }
    val density = LocalDensity.current
    BoxWithConstraints(Modifier.fillMaxSize()) {
        val diameter = with(density) { 52.dp.toPx() }
        val width = constraints.maxWidth.toFloat().coerceAtLeast(diameter)
        val top = with(density) { 64.dp.toPx() }
        val travel = (constraints.maxHeight - top - diameter - with(density) { 32.dp.toPx() }).coerceAtLeast(1f)
        Box(Modifier.offset { IntOffset((x * width - diameter / 2).roundToInt(), (top + y * travel).roundToInt()) }
            .size(52.dp).clip(CircleShape).background(OrColors.overlayPanel)
            .border(1.dp, OrColors.overlayStroke, CircleShape)
            .semantics { contentDescription = "会话工具，长按快捷操作，可拖动" }
            .pointerInput(width, travel) {
                detectDragGestures(onDragEnd = {
                    x = if (x < .5f) 0f else 1f
                    prefs.edit().putFloat("overlay.ballX", x).putFloat("overlay.ballY", y).apply()
                }) { change, drag ->
                    change.consume()
                    x = (x + drag.x / width).coerceIn(0f, 1f)
                    y = (y + drag.y / travel).coerceIn(0f, 1f)
                }
            }.pointerInput(Unit) {
                detectTapGestures(onTap = { SessionUi.hidden = false; SessionUi.interaction++ },
                    onLongPress = { SessionUi.hidden = false; SessionUi.togglePanel("quick") })
            }, contentAlignment = Alignment.Center) {
            Text("⋮", color = Color.White, fontSize = 24.sp,
                modifier = Modifier.offset(x = if (x > .5f) (-10).dp else 10.dp))
        }
    }
}

@Composable
private fun SheetHeader(title: String, subtitle: String = "", onBack: (() -> Unit)? = null) {
    val skin = currentSkin()
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        if (onBack != null) skin.TextButton("‹", onBack, Modifier)
        Column(Modifier.weight(1f)) {
            skin.Label(
                text = title,
                role = TextRole.TITLE,
                color = null,
                modifier = Modifier.fillMaxWidth(),
            )
            if (subtitle.isNotEmpty()) {
                skin.Label(
                    text = subtitle,
                    role = TextRole.BODY,
                    color = skin.palette().muted,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }
        skin.TextButton(text = "关闭", onClick = { SessionUi.panel = "" }, modifier = Modifier)
    }
    Spacer(Modifier.height(OrSpacing.sm))
}

/** 菜单里的语义分组：一块卡片 + 组标题，代替原来「一屏十七个同样大小的胶囊」。 */
@Composable
private fun ControlGroup(
    title: String,
    subtitle: String = "",
    content: @Composable ColumnScope.() -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Card(
        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
        onClick = null,
        onLongClick = null,
    ) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = OrSpacing.md, vertical = 3.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            skin.Label(
                text = title,
                role = TextRole.CAPTION,
                color = palette.muted,
                modifier = Modifier,
                maxLines = 1,
            )
            if (subtitle.isNotEmpty()) {
                Spacer(Modifier.width(OrSpacing.sm))
                skin.Label(
                    text = subtitle,
                    role = TextRole.CAPTION,
                    color = palette.muted.copy(alpha = 0.7f),
                    modifier = Modifier,
                    maxLines = 1,
                )
            }
        }
        Column(Modifier.fillMaxWidth().padding(horizontal = OrSpacing.xs, vertical = OrSpacing.xs)) {
            content()
        }
    }
}

/** 菜单里的动作胶囊：长按出说明，因为按钮文字只是缩写。 */
@Composable
private fun ActionPill(
    label: String,
    hint: String,
    active: Boolean = false,
    danger: Boolean = false,
    enabled: Boolean = true,
    onClick: () -> Unit,
    onHint: (String) -> Unit,
) {
    currentSkin().Pill(
        label = label,
        active = active,
        danger = danger,
        enabled = enabled,
        onClick = onClick,
        onLongClick = { onHint(hint) },
        modifier = Modifier,
    )
}

/** 长按说明的气泡；3 秒后自己消失，不占常驻空间。 */
@Composable
private fun HintBubble(text: String) {
    currentSkin().Hint(text = text, modifier = Modifier.padding(top = OrSpacing.md))
}

@Composable
private fun HintLine(text: String) {
    currentSkin().Label(
        text = text,
        role = TextRole.CAPTION,
        color = currentSkin().palette().muted,
        modifier = Modifier.padding(top = 6.dp, bottom = 2.dp),
    )
}

/** FlowRow 的公共容器：组内胶囊自动换行，去掉原来固定 3 颗一行造成的右侧空洞。 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun PillFlow(content: @Composable androidx.compose.foundation.layout.FlowRowScope.() -> Unit) {
    FlowRow(
        modifier = Modifier.fillMaxWidth().padding(vertical = 3.dp),
        horizontalArrangement = Arrangement.spacedBy(6.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
        content = content,
    )
}

/** 会话菜单：动作按「用户此刻想干什么」分四组——输入、画面、文件、音频录制。 */
@Composable
private fun KeyboardSheet() {
    val skin = currentSkin()
    skin.Sheet(onDismiss = { SessionUi.panel = "" }, maxHeight = 600.dp) {
        SheetHeader("键盘")
        skin.ListItem("软键盘", "", Modifier.fillMaxWidth(), null, null,
            { SessionUi.panel = ""; SessionUi.send("typing") })
        PillFlow {
            listOf("Ctrl" to 1, "Shift" to 2, "Alt" to 4, "Win" to 8).forEach { (label, mask) ->
                skin.Pill(label, SessionUi.mods and mask != 0, false, true,
                    { SessionUi.send("mod:$mask") }, null, Modifier)
            }
        }
        SettingGroup("快捷键") {
            PillFlow {
                listOf("Esc" to "escape", "Alt+Tab" to "alttab", "Win+D" to "desktop", "Ctrl+C" to "copy",
                    "Ctrl+V" to "paste", "Ctrl+Z" to "undo").forEach { (label, action) ->
                    skin.Pill(label, false, false, true, { SessionUi.send("shortcut:$action") }, null, Modifier)
                }
            }
        }
        val custom = LocalContext.current.getSharedPreferences("hrafnspan", 0)
            .getStringSet("overlay.customShortcuts", emptySet()).orEmpty().sorted().mapNotNull(RemoteShortcut::parse)
        if (custom.isNotEmpty()) PillFlow {
            custom.forEach { shortcut -> skin.Pill(shortcut.label, false, false, true,
                { SessionUi.send("shortcut:custom:${shortcut.label}") }, null, Modifier) }
        }
        skin.ListItem("编辑快捷键", "", Modifier.fillMaxWidth(), null, null, { SessionUi.panel = "quick-settings" })

    }
}

private val quickActions = listOf("shot" to "截图", "record" to "录制", "typing" to "软键盘",
    "shortcut:alttab" to "Alt+Tab", "shortcut:desktop" to "Win+D", "shortcut:escape" to "Esc")

@Composable
private fun QuickActionsSheet() {
    val skin = currentSkin()
    val prefs = LocalContext.current.getSharedPreferences("hrafnspan", 0)
    val selected = prefs.getStringSet("overlay.quickActions", setOf("shot", "typing", "shortcut:alttab")).orEmpty()
    skin.Sheet(onDismiss = { SessionUi.panel = "" }, maxHeight = 360.dp) {
        SheetHeader("快捷操作")
        PillFlow {
            (quickActions + prefs.getStringSet("overlay.customShortcuts", emptySet()).orEmpty().sorted()
                .mapNotNull(RemoteShortcut::parse).map { "shortcut:custom:${it.label}" to it.label })
                .filter { it.first in selected }.forEach { (action, title) ->
                skin.Pill(title, false, false, true,
                    { SessionUi.panel = ""; SessionUi.send(action) }, null, Modifier)
            }
        }
    }
}

/** 会话设置（原画质面板）：帧率分段、码率滑块（松手才下发）、分辨率模式胶囊、音频/剪贴板开关。 */
@Composable
private fun SettingsSheet(initialPage: String = "") {
    LaunchedEffect(Unit) { SessionUi.send("displays") }
    val skin = currentSkin()
    val prefs = LocalContext.current.getSharedPreferences("hrafnspan", 0)
    var page by remember { mutableStateOf(initialPage) }
    var draftKbps by remember(SessionUi.kbps) { mutableStateOf(SessionUi.kbps) }
    var draftFps by remember(SessionUi.fps) { mutableStateOf(SessionUi.fps) }
    var picker by remember { mutableStateOf(false) }
    val titles = linkedMapOf("picture" to "画面与声音", "input" to "输入", "overlay" to "浮层行为",
        "advanced" to "高级设置", "quick" to "悬浮球快捷操作")
    skin.Sheet(onDismiss = { SessionUi.panel = "" }, maxHeight = 680.dp) {
        SheetHeader(if (page == "scale") "Windows 缩放" else titles[page] ?: "设置",
            onBack = if (page.isEmpty()) null else { { page = if (page == "scale") "picture" else "" } })
        when (page) {
            "" -> titles.forEach { (id, title) ->
                skin.ListItem(title, "", Modifier.fillMaxWidth(), null, null, { page = id })
            }
            "picture" -> {
                FpsSliderRow(draftFps, { draftFps = it }, { SessionUi.send("fps:$draftFps") }, Modifier.fillMaxWidth())
                KbpsSliderRow(draftKbps, { draftKbps = it }, { SessionUi.send("kbps:$draftKbps") }, Modifier.fillMaxWidth())
                if (SessionUi.encoderText.isNotEmpty()) skin.Label(SessionUi.encoderText, TextRole.BODY,
                    skin.palette().muted, Modifier.padding(vertical = 8.dp))
                val codes = if (SessionUi.codecCaps and 4 != 0) listOf("h264", "h265") else listOf("h264")
                SettingGroup("编码") {
                    skin.Segmented(codes.map { SessionDefaults.codecLabel(it) }, codes.indexOf(SessionUi.codec).coerceAtLeast(0),
                        { SessionUi.send("codec:" + codes[it]) }, Modifier.fillMaxWidth())
                }
                skin.ListItem("分辨率", ResolutionChoice.currentLabel(SessionUi.modes, selectedOutputIndex()),
                    Modifier.fillMaxWidth(), null, null, { picker = true })
                if (SessionUi.savedDisplaySettings && SessionUi.canSetDisplayMode) {
                    skin.ListItem("套用上次显示设置", "", Modifier.fillMaxWidth(), null, null,
                        { SessionUi.send("applysaveddisplay") })
                }
                WindowsScaleItem { page = "scale" }
                skin.ListItem("显示器", "", Modifier.fillMaxWidth(), null, null,
                    { SessionUi.togglePanel("displays"); SessionUi.send("displays") })
                skin.SwitchRow("声音", "", SessionUi.soundOn, { SessionUi.send("sound") }, Modifier.fillMaxWidth())
                skin.SwitchRow("麦克风", "", SessionUi.micOn, { SessionUi.send("mic") }, Modifier.fillMaxWidth())
            }
            "scale" -> WindowsScaleOptions()
            "input" -> {
                skin.SwitchRow("劫持系统键盘", "", SessionUi.kbd,
                    { SessionUi.send("kbd") }, Modifier.fillMaxWidth())
                skin.SwitchRow("触控板模式", "", SessionUi.touchpad, { SessionUi.send("touchpad") }, Modifier.fillMaxWidth())
                skin.SwitchRow("捕获鼠标", "", SessionUi.mouse, { SessionUi.send("mouse") }, Modifier.fillMaxWidth())
                skin.SwitchRow("显示被控端鼠标", "", SessionUi.showRemoteCursor,
                    { SessionUi.send("remotecursor") }, Modifier.fillMaxWidth())
                skin.ListItem("键盘与快捷键", "", Modifier.fillMaxWidth(), null, null, { SessionUi.panel = "keyboard" })
            }
            "overlay" -> {
                var auto by remember { mutableStateOf(prefs.getBoolean("overlay.autoHide", true)) }
                var wait by remember { mutableStateOf(prefs.getInt("overlay.waitSeconds", 5).coerceIn(2, 15)) }
                skin.SwitchRow("自动收起", "", auto, {
                    auto = !auto; prefs.edit().putBoolean("overlay.autoHide", auto).apply(); SessionUi.interaction++
                }, Modifier.fillMaxWidth())
                skin.Label("等待 $wait 秒", TextRole.BODY, null, Modifier.padding(top = 12.dp))
                Slider(value = wait.toFloat(), onValueChange = { wait = it.roundToInt() }, valueRange = 2f..15f,
                    steps = 12, onValueChangeFinished = {
                        prefs.edit().putInt("overlay.waitSeconds", wait).apply(); SessionUi.interaction++
                    })
            }
            "advanced" -> {
                skin.ListItem("连接诊断", "", Modifier.fillMaxWidth(), null, null, { SessionUi.panel = "info" })
                var punchOnly by remember { mutableStateOf(prefs.getBoolean(SettingsStore.KEY_PUNCH_ONLY, false)) }
                skin.SwitchRow("强制公网打洞", "下次连接生效", punchOnly, {
                    punchOnly = it
                    prefs.edit().putBoolean(SettingsStore.KEY_PUNCH_ONLY, it).apply()
                }, Modifier.fillMaxWidth())
                var metrics by remember { mutableStateOf(prefs.getBoolean(SettingsStore.KEY_STATUS_METRICS, true)) }
                skin.SwitchRow("详细统计", "", metrics, {
                    metrics = it; SessionUi.send("metrics")
                }, Modifier.fillMaxWidth())
                skin.ListItem("撤销配对", "", Modifier.fillMaxWidth(), null, null, { SessionUi.send("revokepairing") })
                skin.ListItem("原始 BGRA", "", Modifier.fillMaxWidth(), null, null, { SessionUi.send("codec:raw") })
            }
            "quick" -> {
                var enabled by remember { mutableStateOf(prefs.getStringSet("overlay.quickActions",
                    setOf("shot", "typing", "shortcut:alttab")).orEmpty().toSet()) }
                var custom by remember { mutableStateOf(prefs.getStringSet("overlay.customShortcuts", emptySet()).orEmpty().toSet()) }
                var input by remember { mutableStateOf("") }
                quickActions.forEach { (action, title) ->
                    skin.SwitchRow(title, "", action in enabled, {
                        enabled = if (action in enabled) enabled - action else enabled + action
                        prefs.edit().putStringSet("overlay.quickActions", enabled).apply()
                    }, Modifier.fillMaxWidth())
                }
                custom.sorted().forEach { label ->
                    val action = "shortcut:custom:$label"
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        skin.SwitchRow(label, "", action in enabled, {
                            enabled = if (action in enabled) enabled - action else enabled + action
                            prefs.edit().putStringSet("overlay.quickActions", enabled).apply()
                        }, Modifier.weight(1f))
                        skin.TextButton("移除", {
                            custom = custom - label; enabled = enabled - action
                            prefs.edit().putStringSet("overlay.customShortcuts", custom)
                                .putStringSet("overlay.quickActions", enabled).apply()
                        }, Modifier)
                    }
                }
                skin.InputField(input, { input = it.take(64) }, "例如 Ctrl+Alt+K", true, KeyboardType.Ascii, Modifier.fillMaxWidth())
                val parsed = RemoteShortcut.parse(input)
                skin.PrimaryButton("添加快捷键", {
                    parsed?.let {
                        custom = custom + it.label; enabled = enabled + "shortcut:custom:${it.label}"
                        prefs.edit().putStringSet("overlay.customShortcuts", custom)
                            .putStringSet("overlay.quickActions", enabled).apply()
                        input = ""
                    }
                }, Modifier.fillMaxWidth(), parsed != null && custom.size < 8)
            }
        }
    }
    if (picker) ResolutionDialog(resolutionChoices(),
        ResolutionChoice.originalMode(SessionUi.originalModes, selectedOutputIndex()),
        { SessionUi.send("followhost"); picker = false },
        { choice -> applyResolution(choice) }, { picker = false },
        SessionUi.virtualDisplayActive)
}

private fun applyResolution(choice: ResolutionChoice) {
    if (choice.controllerNative) SessionUi.send("displaymode:${choice.width}:${choice.height}:${choice.refresh}")
    else SessionUi.send("mode:${selectedOutputIndex()}:${choice.width}:${choice.height}:${choice.refresh}")
}

/** 设置面板里的分组卡片。 */
@Composable
private fun SettingGroup(title: String, hint: String = "", content: @Composable ColumnScope.() -> Unit) {
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Card(
        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
        onClick = null,
        onLongClick = null,
    ) {
        Column(Modifier.fillMaxWidth().padding(horizontal = OrSpacing.sm, vertical = OrSpacing.xs)) {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                skin.Label(
                    text = title,
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier,
                    maxLines = 1,
                )
                if (hint.isNotEmpty()) {
                    Spacer(Modifier.width(OrSpacing.sm))
                    skin.Label(
                        text = hint,
                        role = TextRole.CAPTION,
                        color = palette.muted.copy(alpha = 0.7f),
                        modifier = Modifier,
                        maxLines = 1,
                    )
                }
            }
            Spacer(Modifier.height(6.dp))
            content()
        }
    }
}

/** 模式表解析：序号 / 五段原始字段 / 是否当前。坏行直接丢，网络来的文本不能让它崩面板。 */
private fun currentModes(): List<Triple<Int, List<String>, Boolean>> =
    SessionUi.modes.mapNotNull { line ->
        val p = line.split('\t')
        if (p.size < 5) null else Triple(p[0].toIntOrNull() ?: -1, p, p[4] == "1")
    }

/** 当前采集屏；选中的屏可能已经不在列表里（换了采集屏），退回第一块。 */
private fun selectedOutputIndex(): Int {
    val outs = SessionUi.outputs
    val current = SessionUi.selectedOutput
    if (outs.any { it.substringBefore('\t') == current.toString() }) return current
    return outs.firstOrNull()?.substringBefore('\t')?.toIntOrNull() ?: 0
}

/** 显示器与分辨率面板：改的是被控端真实显示模式（会黑屏几秒），与改自家编码参数的设置面板分开。 */
@Composable
private fun DisplaySheet() {
    LaunchedEffect(Unit) { SessionUi.send("displays") }
    val skin = currentSkin()
    val selected = selectedOutputIndex()
    var picker by remember { mutableStateOf(false) }
    var scalePage by remember { mutableStateOf(false) }
    skin.Sheet(onDismiss = { SessionUi.panel = "" }, maxHeight = 600.dp) {
        if (scalePage) {
            SheetHeader("Windows 缩放", onBack = { scalePage = false })
            WindowsScaleOptions()
            return@Sheet
        }
        SheetHeader("显示器")
        SessionUi.outputs.forEach { line ->
            val fields = line.split('\t')
            val index = fields.getOrNull(0)?.toIntOrNull() ?: return@forEach
            skin.ListItem(fields.getOrNull(1) ?: "显示器 ${index + 1}", "", Modifier.fillMaxWidth(), null,
                if (index == selected) { { skin.Badge("当前", skin.palette().accent, false, Modifier) } } else null,
                { SessionUi.selectedOutput = index; SessionUi.send("display:$index") })
        }
        skin.ListItem("分辨率", ResolutionChoice.currentLabel(SessionUi.modes, selected),
            Modifier.fillMaxWidth(), null, null, { picker = true })
        WindowsScaleItem { scalePage = true }
    }
    if (picker) ResolutionDialog(resolutionChoices(), ResolutionChoice.originalMode(SessionUi.originalModes, selected),
        { SessionUi.send("followhost"); picker = false }, { applyResolution(it) }, { picker = false },
        SessionUi.virtualDisplayActive)
}

@Composable
private fun InfoSheet() {
    val skin = currentSkin()
    skin.Sheet(onDismiss = { SessionUi.panel = "" }, maxHeight = 760.dp) {
        SheetHeader("连接信息")
        skin.Label(
            text = SessionUi.infoText,
            role = TextRole.MONO,
            color = null,
            modifier = Modifier.fillMaxWidth(),
        )
        Spacer(Modifier.height(10.dp))
    }
}

/** 文件与剪贴板面板：上传/下载、发一段文本、传输进度与剪贴板放一起，一次打开完成来回一趟。 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun FilesSheet() {
    val skin = currentSkin()
    val palette = skin.palette()
    // 草稿与提示都放本地 state：面板一关就该忘掉，不必污染 SessionUi 的全局状态。
    var draft by remember { mutableStateOf("") }
    var tip by remember { mutableStateOf("") }
    var focused by remember { mutableStateOf(false) }

    // 提示只活 1.5 秒：LaunchedEffect 以 tip 为 key，换提示自动重开计时。
    LaunchedEffect(tip) {
        if (tip.isNotEmpty()) {
            delay(1500)
            tip = ""
        }
    }

    val sendText = {
        // 只挡「全是空白」的输入，正文原样送出：首尾空格可能是对端要粘的内容。
        if (draft.isNotBlank()) {
            SessionUi.send("sendtext:" + draft)
            // 原生层收尾时会清 panel；这里同一调用栈里立刻写回，面板不闪且输入框与提示还能显示。
            SessionUi.panel = "files"
            tip = "已发送 " + draft.length + " 字"
            draft = ""
        }
    }

    // 本窗口是 adjustNothing，拿不到 IME inset：聚焦时把卡片改贴顶部，键盘占多高都盖不住。
    skin.Sheet(onDismiss = { SessionUi.panel = "" }, maxHeight = 760.dp, atTop = focused) {
        SheetHeader("文件与剪贴板")

        ControlGroup("传文件") {
            // 主入口做成一整行：串流中最常做的是把照片/文档丢给电脑。
            skin.ListItem(
                title = "发送文件",
                summary = "",
                modifier = Modifier.fillMaxWidth(),
                leading = null,
                trailing = null,
                onClick = { SessionUi.send("file") },
            )
            PillFlow {
                ActionPill("发送整个目录", "整棵目录树递归上传", false, onClick = { SessionUi.send("dir") }, onHint = { })
                ActionPill("下载", "把被控端上的文件拉到本机", false, onClick = { SessionUi.send("pull") }, onHint = { })
            }
        }

        ControlGroup("发送一段文本") {
            Row(
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(OrSpacing.sm),
            ) {
                skin.InputField(
                    value = draft,
                    onValueChange = { draft = it },
                    label = "输入要发送的文字",
                    singleLine = true,
                    keyboardType = androidx.compose.ui.text.input.KeyboardType.Text,
                    // 聚焦就换位：键盘弹出前先挪到顶部，用户看不到卡片被键盘盖住那一下。
                    modifier = Modifier.weight(1f).onFocusChanged { focused = it.isFocused },
                )
                skin.PrimaryButton(
                    text = "发送",
                    onClick = { sendText() },
                    modifier = Modifier.height(44.dp),
                    enabled = draft.isNotBlank(),
                )
            }
            if (tip.isNotEmpty()) {
                skin.Label(
                    text = tip,
                    role = TextRole.CAPTION,
                    color = palette.accent,
                    modifier = Modifier.padding(top = 10.dp),
                )
            }
        }

        // 聚焦时只留「传文件 + 发送文本」两段，卡片高度压到键盘上沿以内。
        if (!focused) {
            ControlGroup("传输状态", transferGroupHint()) {
                Box(
                    Modifier.fillMaxWidth()
                        .clip(RoundedCornerShape(OrRadius.chip))
                        .background(palette.surface)
                        .border(1.dp, palette.outline.copy(alpha = 0.6f), RoundedCornerShape(OrRadius.chip))
                        .padding(horizontal = 12.dp, vertical = 10.dp)
                ) {
                    Column(Modifier.fillMaxWidth()) {
                        when {
                            SessionUi.transferActive -> {
                                Row(
                                    Modifier.fillMaxWidth(),
                                    verticalAlignment = Alignment.CenterVertically,
                                ) {
                                    skin.Label(
                                        text = SessionUi.transferName.ifEmpty { "正在传输" },
                                        role = TextRole.BODY,
                                        color = palette.onSurface,
                                        modifier = Modifier.weight(1f),
                                        maxLines = 1,
                                        overflow = TextOverflow.Ellipsis,
                                    )
                                    if (SessionUi.transferQueue.isNotEmpty()) {
                                        skin.Label(
                                            text = SessionUi.transferQueue,
                                            role = TextRole.CAPTION,
                                            color = palette.muted,
                                            modifier = Modifier.padding(end = 8.dp),
                                            maxLines = 1,
                                        )
                                    }
                                    skin.Label(
                                        text = if (SessionUi.transferPercent >= 0) {
                                            SessionUi.transferPercent.toString() + "%"
                                        } else {
                                            "准备中"
                                        },
                                        role = TextRole.MONO,
                                        color = palette.accent,
                                        modifier = Modifier,
                                        maxLines = 1,
                                    )
                                }
                                TransferProgressBar(Modifier.padding(top = 8.dp))
                                // 第二行：已传/总量 · 速率 · 剩余时间，缺哪个就不显示哪个。
                                val detail = listOfNotNull(
                                    SessionUi.transferBytes.ifEmpty { null },
                                    SessionUi.transferSpeed.ifEmpty { null },
                                    SessionUi.transferEta.ifEmpty { null },
                                ).joinToString(" · ")
                                skin.Label(
                                    text = detail,
                                    role = TextRole.CAPTION,
                                    color = palette.muted,
                                    modifier = Modifier.fillMaxWidth().padding(top = 6.dp),
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                                // 取消只停还没开始的那几份：文案说实话，别让用户以为点一下就断了当前文件。
                                if (SessionUi.transferCanCancel) {
                                    skin.TextButton(
                                        text = "取消排队（正在传的这个会传完）",
                                        onClick = { SessionUi.send("transfercancel") },
                                        modifier = Modifier,
                                    )
                                }
                            }
                            SessionUi.transferError.isNotEmpty() -> {
                                skin.Label(
                                    text = "上次传输没成功",
                                    role = TextRole.BODY,
                                    color = palette.onSurface,
                                    modifier = Modifier.fillMaxWidth(),
                                    maxLines = 1,
                                )
                                skin.Label(
                                    text = SessionUi.transferError,
                                    role = TextRole.CAPTION,
                                    color = palette.danger,
                                    modifier = Modifier.fillMaxWidth().padding(top = 4.dp),
                                    maxLines = 2,
                                )
                            }
                            else -> skin.Label(
                                text = "空闲：上传的文件会出现在被控端的接收目录里",
                                role = TextRole.CAPTION,
                                color = palette.muted,
                                modifier = Modifier.fillMaxWidth(),
                                maxLines = 2,
                            )
                        }
                    }
                }
            }

            ControlGroup("剪贴板") {
                PillFlow {
                    // 与设置面板里那颗是同一个 id、同一份状态，开哪边点都一致。
                    ActionPill(
                        if (SessionUi.clipOn) "剪贴板:开" else "剪贴板:关",
                        "两端剪贴板自动互通",
                        SessionUi.clipOn,
                        onClick = { SessionUi.send("clip") },
                        onHint = { },
                    )
                }
            }
        }
        ControlGroup("截图与录制") {
            PillFlow {
                skin.Pill("截图", false, false, true, { SessionUi.send("shot") }, null, Modifier)
                skin.Pill(if (SessionUi.recOn) "停止录制" else "录制", SessionUi.recOn, false, true,
                    { SessionUi.send("record") }, null, Modifier)
                if (SessionUi.canPlay) skin.Pill("上次录像", false, false, true,
                    { SessionUi.send("playrec") }, null, Modifier)
            }
        }
        Spacer(Modifier.height(OrSpacing.md))
    }
}

/** 传输状态分组右上角的一句说明：三种形态各自一句，避免文案与内容重复。 */
private fun transferGroupHint(): String = when {
    SessionUi.transferActive -> "传输中"
    SessionUi.transferError.isNotEmpty() -> "传输失败"
    else -> ""
}

/** 传输进度条：总大小未知（-1）时画一段「不确定」短条，既不假装 0% 也不假装知道进度。 */
@Composable
private fun TransferProgressBar(modifier: Modifier = Modifier) {
    val palette = currentSkin().palette()
    val percent = SessionUi.transferPercent
    val fraction = when {
        percent < 0 -> 0.18f
        percent > 100 -> 1f
        else -> percent / 100f
    }
    Box(
        modifier
            .fillMaxWidth()
            .height(6.dp)
            .clip(RoundedCornerShape(OrRadius.pill))
            .background(palette.outline.copy(alpha = 0.45f))
    ) {
        Box(
            Modifier
                .fillMaxWidth(fraction.coerceIn(0.02f, 1f))
                .height(6.dp)
                .clip(RoundedCornerShape(OrRadius.pill))
                .background(palette.accent)
        )
    }
}

/** 分辨率二级列表：跟随被控端 + 已有模式 + 需要虚拟屏的档位；用对话框以免把抽屉顶出屏幕。 */
@Composable
private fun resolutionChoices(): List<ResolutionChoice> {
    val context = LocalContext.current
    val point = android.graphics.Point()
    @Suppress("DEPRECATION")
    val display = (context.getSystemService(android.content.Context.WINDOW_SERVICE) as android.view.WindowManager)
        .defaultDisplay
    @Suppress("DEPRECATION")
    display.getRealSize(point)
    val refresh = display.refreshRate.takeIf { it.isFinite() }?.roundToInt()?.coerceIn(0, 480) ?: 0
    val output = selectedOutputIndex()
    val modes = if (SessionUi.virtualDisplayActive) SessionUi.originalModes else SessionUi.modes
    val modeOutput = if (SessionUi.virtualDisplayActive)
        ResolutionChoice.originalMode(modes, output)?.output ?: output else output
    return ResolutionChoice.listFor(modes, modeOutput, point.x, point.y, refresh)
}

@Composable
private fun WindowsScaleItem(onOpen: () -> Unit) {
    val output = selectedOutputIndex()
    val summary = if (SessionUi.scaleOutput == output && SessionUi.scaleChoices.isNotEmpty()) {
        "${SessionUi.scaleCurrent}%"
    } else ""
    currentSkin().ListItem("Windows 缩放", summary, Modifier.fillMaxWidth(), null, null, onOpen)
}

@Composable
private fun WindowsScaleOptions() {
    val skin = currentSkin()
    val output = selectedOutputIndex()
    val choices = if (SessionUi.scaleOutput == output) SessionUi.scaleChoices else emptyList()
    val ready = SessionUi.connState == 2 && SessionUi.canSetDisplayMode && !SessionUi.displayRequestPending
    LaunchedEffect(output, ready) {
        if (ready) SessionUi.send("scale:$output:0")
    }
    val message = when {
        SessionUi.connState != 2 -> "连接后可调整缩放"
        !SessionUi.canSetDisplayMode -> "被控端未允许调整显示设置"
        SessionUi.displayRequestPending -> "正在切换显示器模式"
        SessionUi.scaleLoading -> "正在读取 Windows 缩放"
        SessionUi.scaleSaving -> "正在应用缩放"
        SessionUi.scaleError.isNotEmpty() -> SessionUi.scaleError
        choices.isEmpty() -> "当前显示器没有可用的缩放档位"
        else -> ""
    }
    if (message.isNotEmpty()) skin.Label(message, TextRole.BODY, null, Modifier.padding(8.dp))
    if (ready && SessionUi.scaleError.isNotEmpty() && choices.isEmpty()) {
        skin.TextButton("重试", { SessionUi.send("scale:$output:0") }, Modifier.fillMaxWidth())
    }
    choices.forEach { percent ->
        val selected = SessionUi.scaleCurrent == percent
        val onClick = if (ready && !selected && !SessionUi.scaleLoading && !SessionUi.scaleSaving) {
            { SessionUi.send("scale:$output:$percent") }
        } else null
        skin.ListItem("$percent%", "", Modifier.fillMaxWidth(), null,
            if (selected) { { skin.Badge("当前", skin.palette().accent, false, Modifier) } } else null, onClick)
    }
}

@Composable
private fun ResolutionDialog(
    choices: List<ResolutionChoice>,
    original: ResolutionChoice?,
    onFollow: () -> Unit,
    onPick: (ResolutionChoice) -> Unit,
    onDismiss: () -> Unit,
    virtualDisplayActive: Boolean,
) {
    val skin = currentSkin()
    val native = choices.firstOrNull { it.controllerNative }
    var selected by remember { mutableStateOf(choices.firstOrNull { it.current } ?: choices.firstOrNull()) }
    LaunchedEffect(choices) {
        val previous = selected
        val replacement = choices.firstOrNull { it.width == previous?.width && it.height == previous.height }
        if (replacement != null && previous != null) {
            selected = replacement.copy(refresh = previous.refresh)
        } else if (previous == null) {
            selected = choices.firstOrNull { it.current } ?: choices.firstOrNull()
        }
    }
    Dialog(onDismissRequest = onDismiss, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        skin.Card(Modifier.padding(16.dp).widthIn(max = 760.dp).fillMaxWidth(), null, null) {
            Column(Modifier.padding(20.dp)) {
                SheetHeader("分辨率")
                if (SessionUi.displayModeIssue.isNotBlank()) {
                    skin.Label(SessionUi.displayModeIssue, TextRole.BODY, skin.palette().muted,
                        Modifier.padding(bottom = 8.dp))
                }
                Row(Modifier.fillMaxWidth().heightIn(max = 360.dp), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                    Column(Modifier.weight(1.2f).verticalScroll(rememberScrollState())) {
                        skin.ListItem("跟随被控端", original?.let { "${it.width}×${it.height}" } ?: "等待初始分辨率",
                            Modifier.fillMaxWidth(), null, null, if (original != null) onFollow else null)
                        native?.let { choice ->
                            skin.ListItem("跟随本机", "${choice.width}×${choice.height}" +
                                if (choice.refresh > 0) " · ${choice.refresh} Hz" else "", Modifier.fillMaxWidth(), null, null,
                                { if (!SessionUi.displayRequestPending) { selected = choice; onPick(choice) } })
                        }
                        if (virtualDisplayActive) {
                            skin.ListItem("退出虚拟屏", "", Modifier.fillMaxWidth(), null, null, onFollow)
                        }
                        choices.filter { it.onHost && !it.controllerNative }.forEach { choice ->
                            val active = choice.width == selected?.width && choice.height == selected?.height
                            skin.ListItem("${choice.width}×${choice.height}", if (!choice.onHost) "虚拟屏" else "",
                                Modifier.fillMaxWidth(), null,
                                if (active) { { skin.Badge("›", skin.palette().accent, false, Modifier) } } else null,
                                { if (!SessionUi.displayRequestPending) { selected = choice; onPick(choice) } })
                        }
                    }
                    selected?.let { choice ->
                        Column(Modifier.weight(1f).verticalScroll(rememberScrollState())) {
                            skin.Label("刷新率", TextRole.BODY, null, Modifier.padding(8.dp))
                            val modes = if (virtualDisplayActive) SessionUi.originalModes else SessionUi.modes
                            ResolutionChoice.refreshRates(modes, choice).forEach { hz ->
                                skin.ListItem(if (hz > 0) "$hz Hz" else "最高可用", "", Modifier.fillMaxWidth(), null,
                                    if (choice.refresh == hz) { { skin.Badge("✓", skin.palette().accent, false, Modifier) } } else null,
                                    { if (!SessionUi.displayRequestPending) {
                                        val value = choice.copy(refresh = hz); selected = value; onPick(value)
                                    } })
                            }
                        }
                    }
                }
                skin.TextButton("完成", onDismiss, Modifier.fillMaxWidth())
            }
        }
    }
}
