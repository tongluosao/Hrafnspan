package com.hrafnspan.mobile

import android.app.Activity
import android.content.Intent
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.GridItemSpan
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items as gridItems
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.slideInVertically
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalSoftwareKeyboardController
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.hrafnspan.mobile.ui.skin.SkinPalette
import com.hrafnspan.mobile.ui.skin.TextRole
import com.hrafnspan.mobile.ui.skin.currentSkin
import com.hrafnspan.mobile.ui.theme.OrColors
import com.hrafnspan.mobile.ui.theme.OrSpacing
import top.yukonga.miuix.kmp.icon.MiuixIcons
import top.yukonga.miuix.kmp.icon.extended.Add
import top.yukonga.miuix.kmp.icon.extended.Contacts
import top.yukonga.miuix.kmp.icon.extended.More
import top.yukonga.miuix.kmp.icon.extended.Edit
import top.yukonga.miuix.kmp.icon.extended.ScreenMirroring
import top.yukonga.miuix.kmp.icon.extended.SearchDevice
import top.yukonga.miuix.kmp.icon.extended.Settings
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** 首页的设备列表、扫码、连接码输入与设备管理入口。 */
@Composable
fun DeviceListScreen(
    devices: List<Device>,
    defaults: SessionDefaults,
    onConnect: (Device) -> Unit,
    onAdd: (name: String, addr: String, fps: Int, kbps: Int, tls: Boolean, pair: String) -> Unit,
    onRename: (Device, String) -> Unit,
    // 配对码可事后改：从连接码/账号导入的卡片可能没有配对码，连不上时用户不该被迫删了重建。
    onSetPair: (Device, String) -> Unit,
    onDelete: (Device) -> Unit,
    onOpenSettings: () -> Unit,
    // 账号模式入口：账号登录后按服务端设备列表会合，不走连接码也不手抄 IP。
    onOpenAccount: () -> Unit = {},
    // 连接码：把「设备指纹 + 候选地址 + 60 秒窗口」换成一次拨号，不同网段（无广播可扫）时唯一不依赖服务器的会合方式。
    onLinkCodeConnect: (name: String, addr: String, fingerprint: String, code: String) -> Unit,
    onScanCode: (String, String?) -> Unit,
    // 局域网发现一轮扫描结束后把结果交给父层并进列表（只修已有设备的地址，不新增）。
    onDiscoveryScan: (List<Discovered>) -> Unit = {},
    // 结果面板里点「连接」：先落设备（新增/换地址）再进会话，复用列表卡片的 onConnect 语义，不另写一套连接逻辑。
    onDiscoveryConnect: (Discovered) -> Unit = {},
    // 从 adb/分享直达的连接码失败时，入口页唯一能显示反馈的地方。
    notice: String? = null,
    onDismissNotice: () -> Unit = {},
    // 每次回前台 +1：回到入口页重探一次在线状态，否则卡片会一直挂着离开那一刻的绿点。
    refreshKey: Int = 0,
    accountSection: (@Composable () -> Unit)? = null,
) {
    val skin = currentSkin()
    var showAdd by remember { mutableStateOf(false) }
    var showLinkCode by remember { mutableStateOf(false) }
    var showDiscover by remember { mutableStateOf(false) }
    var menuTarget by remember { mutableStateOf<Device?>(null) }
    var renameTarget by remember { mutableStateOf<Device?>(null) }
    var pairTarget by remember { mutableStateOf<Device?>(null) }
    var deleteTarget by remember { mutableStateOf<Device?>(null) }
    val context = LocalContext.current
    val scanLauncher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val code = result.data?.getStringExtra(QrScanActivity.EXTRA_CODE)
        if (result.resultCode == Activity.RESULT_OK && !code.isNullOrBlank()) {
            val pair = result.data?.getStringExtra(QrScanActivity.EXTRA_PAIR_CODE)?.takeIf(QrPayload::isPairCode)
            onScanCode(code, pair)
        }
    }

    // 手动「刷新」：list 不变时也要能重探，所以单独一个 tick 参与探测 key。
    var probeTick by remember { mutableStateOf(0) }
    // device.id -> 这一轮是否连得通；还没探到的设备没有条目。
    var alive by remember { mutableStateOf<Map<String, Boolean?>>(emptyMap()) }
    var probing by remember { mutableStateOf(false) }
    // 刚点下「连接」的设备：会话页起来之前给 1.5 秒的琥珀色反馈。
    var connectingId by remember { mutableStateOf<String?>(null) }

    // 同一台设备只画一次：最近连接置顶后，它在「全部设备」里也不能再出现。
    val shown = DeviceStore.dedupeByFingerprint(devices)
    val nameCounts = shown.groupingBy(DeviceFormat::title).eachCount()
    // 最近连接单独置顶：这两张卡的存在意义就是「跳过找设备、跳过连接码，一点就进会话」。
    val recent = DeviceStore.recentCards(shown)
    val others = shown.filterNot { device -> recent.any { it.id == device.id } }

    val probeKey = shown.map { it.id to it.addr }
    LaunchedEffect(probeKey, refreshKey, probeTick) {
        if (shown.isEmpty()) {
            alive = emptyMap()
            probing = false
            return@LaunchedEffect
        }
        probing = true
        alive = emptyMap()
        // 并行走：8 台设备各等 600ms 串起来要 5 秒，用户会以为界面卡死。
        alive = coroutineScope {
            shown.map { device -> async { device.id to probeAddr(device.addr) } }.awaitAll().toMap()
        }
        probing = false
    }
    LaunchedEffect(connectingId) {
        if (connectingId != null) {
            delay(1500)
            connectingId = null
        }
    }

    fun stateOf(device: Device): LinkState = when {
        connectingId == device.id -> LinkState.Connecting
        alive[device.id] == true -> LinkState.Online
        alive[device.id] == false -> LinkState.Offline
        else -> LinkState.Unknown
    }

    fun connect(device: Device) {
        if (connectingId == device.id) return
        // 先给反馈再跳：onConnect 里要构造 SessionRequest、起 Activity，慢的时候能感到「点了没反应」。
        connectingId = device.id
        onConnect(device)
    }

    skin.AppScaffold(
        title = "我的设备",
        subtitle = "",
        navigation = null,
        // 顶栏只放标题，动作下沉到底部工具栏；例外是「发现设备」——一次性查询，不该跟常驻动作抢层级。
        actions = {
            skin.IconButton(
                icon = MiuixIcons.SearchDevice,
                contentDescription = "发现设备",
                onClick = { showDiscover = true },
                modifier = Modifier,
                enabled = true,
            )
        },
    ) { inner ->
        Box(modifier = Modifier.padding(inner).fillMaxSize()) {
            Column(modifier = Modifier.fillMaxSize()) {
                // 下拉刷新：列表顶部往下拉就重探一遍在线状态（probeTick 参与探测 key）。
                skin.PullRefresh(
                    isRefreshing = probing,
                    onRefresh = { probeTick++ },
                    modifier = Modifier.weight(1f).fillMaxWidth(),
                ) {
                // 自适应网格：手机一列（<520dp），平板两列；固定一列会让平板中间挤一条窄带、两边大片空白。
                LazyVerticalGrid(
                    columns = GridCells.Adaptive(minSize = 520.dp),
                    modifier = Modifier.fillMaxWidth(),
                    // 底部留出悬浮工具栏的高度，否则最后一张卡片会被压住滚不出来。
                    contentPadding = PaddingValues(
                        start = 12.dp,
                        end = 12.dp,
                        top = 4.dp,
                        bottom = 88.dp,
                    ),
                    // 卡片间距 12dp：再密就看不出卡片边界，再疏一屏放不下三台。
                    verticalArrangement = Arrangement.spacedBy(OrSpacing.md),
                    horizontalArrangement = Arrangement.spacedBy(OrSpacing.md),
                ) {
                    if (accountSection != null) {
                        item(key = "account-devices", span = { GridItemSpan(maxLineSpan) }) {
                            accountSection()
                        }
                    }
                    if (shown.isEmpty()) {
                        if (accountSection == null) {
                            item(span = { GridItemSpan(maxLineSpan) }) { EmptyDevices() }
                        }
                    } else {
                        if (recent.isNotEmpty()) {
                            item(span = { GridItemSpan(maxLineSpan) }) { SectionHeader("最近连接") }
                            // 只有一台时占整行：孤零零一张靠左、右边空一半，看着像没加载出来。
                            gridItems(
                                items = recent,
                                key = { "recent-" + it.id },
                                span = { if (recent.size == 1) GridItemSpan(maxLineSpan) else GridItemSpan(1) },
                            ) { device ->
                                DeviceRow(
                                    device = device,
                                    state = stateOf(device),
                                    probing = probing,
                                    showAddress = nameCounts.getValue(DeviceFormat.title(device)) > 1,
                                    onClick = { connect(device) },
                                    onOpenMenu = { menuTarget = device },
                                )
                            }
                        }
                        if (others.isNotEmpty()) {
                            item(span = { GridItemSpan(maxLineSpan) }) { SectionHeader(if (accountSection != null) "已配对设备" else "全部设备") }
                            gridItems(
                                items = others,
                                key = { "device-" + it.id },
                                span = { if (others.size == 1) GridItemSpan(maxLineSpan) else GridItemSpan(1) },
                            ) { device ->
                                DeviceRow(
                                    device = device,
                                    state = stateOf(device),
                                    probing = probing,
                                    showAddress = nameCounts.getValue(DeviceFormat.title(device)) > 1,
                                    onClick = { connect(device) },
                                    onOpenMenu = { menuTarget = device },
                                )
                            }
                        }
                    }
                }
                }
            }

            // 底部悬浮工具栏：主次动作都在这里；放在 Box 直接子层才拿得到 BottomCenter 对齐，进场从下方 24dp 滑入 + 淡入。
            var toolbarIn by remember { mutableStateOf(false) }
            LaunchedEffect(Unit) { toolbarIn = true }
            AnimatedVisibility(
                visible = toolbarIn,
                enter = fadeIn(tween(220)) +
                    slideInVertically(tween(280, easing = FastOutSlowInEasing)) { it / 2 },
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .padding(bottom = OrSpacing.md),
            ) {
            skin.FloatingToolbar(modifier = Modifier) {
                skin.PrimaryButton(
                    text = "扫码",
                    onClick = { scanLauncher.launch(Intent(context, QrScanActivity::class.java)) },
                    modifier = Modifier,
                    enabled = true,
                )
                skin.SecondaryButton(
                    text = "手动连接",
                    onClick = { showLinkCode = true },
                    modifier = Modifier,
                    enabled = true,
                )
                skin.IconButton(
                    icon = MiuixIcons.Add,
                    contentDescription = "添加地址",
                    onClick = { showAdd = true },
                    modifier = Modifier,
                    enabled = true,
                )
                skin.IconButton(
                    icon = MiuixIcons.Contacts,
                    contentDescription = "账号",
                    onClick = onOpenAccount,
                    modifier = Modifier,
                    enabled = true,
                )
                skin.IconButton(
                    icon = MiuixIcons.Settings,
                    contentDescription = "设置",
                    onClick = onOpenSettings,
                    modifier = Modifier,
                    enabled = true,
                )
            }
            }

            // 弹窗必须留在 Scaffold 内部：Miuix 的 OverlayDialog 挂到最近一层脚手架的弹窗宿主，放外面就永远画不出来。
            AddDeviceDialog(
                show = showAdd,
                defaults = defaults,
                onDismiss = { showAdd = false },
                onConfirm = { name, addr, fps, kbps, tls, pair ->
                    onAdd(name, addr, fps, kbps, tls, pair)
                    showAdd = false
                },
            )
            DiscoverDialog(
                show = showDiscover,
                devices = devices,
                onDismiss = { showDiscover = false },
                onScan = onDiscoveryScan,
                onConnect = { item ->
                    showDiscover = false
                    onDiscoveryConnect(item)
                },
            )
            LinkCodeDialog(
                show = showLinkCode,
                devices = devices,
                onDismiss = { showLinkCode = false },
                onConnect = { name, addr, fp, code ->
                    showLinkCode = false
                    onLinkCodeConnect(name, addr, fp, code)
                },
            )

            DeviceMenuDialog(
                device = menuTarget,
                onDismiss = { menuTarget = null },
                onRename = { target ->
                    menuTarget = null
                    renameTarget = target
                },
                onSetPair = { target ->
                    menuTarget = null
                    pairTarget = target
                },
                onDelete = { target ->
                    menuTarget = null
                    deleteTarget = target
                },
            )
            RenameDialog(
                device = renameTarget,
                onDismiss = { renameTarget = null },
                onConfirm = { target, name ->
                    onRename(target, name)
                    renameTarget = null
                },
            )
            PairDialog(
                device = pairTarget,
                onDismiss = { pairTarget = null },
                onConfirm = { target, code ->
                    onSetPair(target, code)
                    pairTarget = null
                },
            )
            DeleteDialog(
                device = deleteTarget,
                onDismiss = { deleteTarget = null },
                onConfirm = { target ->
                    onDelete(target)
                    deleteTarget = null
                },
            )
            // 连接码直达失败（坏码/过期/重放）：标题固定，正文用原生层给的中文原因。
            skin.Dialog(
                show = notice != null,
                title = "连接码不可用",
                summary = "",
                onDismiss = onDismissNotice,
            ) {
                skin.Label(
                    text = notice ?: "",
                    role = TextRole.BODY,
                    color = null,
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                    horizontalArrangement = Arrangement.End,
                ) {
                    skin.TextButton(text = "知道了", onClick = onDismissNotice, modifier = Modifier)
                }
            }
        }
    }
}

/** 卡片左侧状态徽标的三态。 */
private enum class LinkState { Connecting, Online, Offline, Unknown }

/** 入口页在线探测：一次 600ms 的 TCP 连接尝试（复用局域网发现会把跨网段/关广播的设备误判成离线）；不发应用层字节。 */
private suspend fun probeAddr(addr: String, timeoutMs: Int = 600): Boolean? = withContext(Dispatchers.IO) {
    val (host, port) = DeviceFormat.tcpProbeTarget(addr) ?: return@withContext null
    try {
        java.net.Socket().use { socket ->
            socket.connect(java.net.InetSocketAddress(host, port), timeoutMs)
            true
        }
    } catch (t: Throwable) {
        false
    }
}

/** 单台设备列表项：名称（身份）→ 状态与最近连接（当下）→ 地址与参数（细节）；指纹收进「更多」。 */
@Composable
private fun DeviceRow(
    device: Device,
    state: LinkState,
    probing: Boolean,
    showAddress: Boolean,
    onClick: () -> Unit,
    onOpenMenu: () -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Card(
        modifier = Modifier.fillMaxWidth(),
        onClick = onClick,
        onLongClick = onOpenMenu,
    ) {
        Row(
            // 内边距照 Miuix 列表项（横向 16dp），与别处对齐。
            modifier = Modifier.fillMaxWidth().padding(
                start = 16.dp,
                end = 12.dp,
                top = 12.dp,
                bottom = 12.dp,
            ),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            // 桌面缩略图：有上次连上时缓存的真画面就用真的，没有就画图标占位。
            val ctx = LocalContext.current.applicationContext
            val thumb = remember(device.addr, ctx) { DeviceThumbCache.load(ctx, device.addr) }
            DeviceThumb(state = state, bitmap = thumb, modifier = Modifier)
            Spacer(Modifier.width(12.dp))
            Column(modifier = Modifier.weight(1f)) {
                skin.Label(
                    text = DeviceFormat.title(device),
                    role = TextRole.TITLE,
                    color = palette.onSurface,
                    modifier = Modifier.fillMaxWidth(),
                    maxLines = 1,
                )
                val status = statusLabel(state, probing)
                skin.Label(
                    text = if (showAddress) listOf(status, DeviceFormat.deviceHost(device))
                        .filter(String::isNotBlank).joinToString(" · ") else status,
                    role = TextRole.BODY,
                    color = if (state == LinkState.Online) stateColor(state) else palette.muted,
                    modifier = Modifier.fillMaxWidth(),
                    maxLines = 1,
                )
            }
            Spacer(Modifier.width(8.dp))
            // 行尾一组动作：主按钮 + 更多菜单，⋮ 与「连接」同一基线，不夹在标题行里。
            Row(verticalAlignment = Alignment.CenterVertically) {
                skin.PrimaryButton(
                    // 连接中把文案换掉：按钮是这次点击唯一的即时反馈，比转圈便宜也更稳。
                    text = if (state == LinkState.Connecting) "连接中" else "连接",
                    onClick = onClick,
                    // 宽度交给 Miuix（inset 16×2 + 两个汉字 ≈ 76dp），高度用默认 40dp。
                    modifier = Modifier,
                    enabled = state != LinkState.Connecting,
                )
                skin.IconButton(
                    icon = MiuixIcons.More,
                    contentDescription = "更多操作",
                    onClick = onOpenMenu,
                    modifier = Modifier,
                    enabled = true,
                )
            }
        }
    }
}

/** 卡片左侧的桌面缩略图占位：Native 只有连上后的 pollFrame，没有预览通道，所以画屏幕轮廓 + 状态色，不假装是截图。 */
@Composable
private fun DeviceThumb(state: LinkState, bitmap: android.graphics.Bitmap? = null, modifier: Modifier) {
    val skin = currentSkin()
    val palette = skin.palette()
    // 48dp 见方、圆角 14dp：对齐 Miuix 列表里的方形小圆角块。
    val box = modifier.size(48.dp).clip(RoundedCornerShape(14.dp)).background(palette.surface)
    if (bitmap != null) {
        Image(
            bitmap = bitmap.asImageBitmap(),
            contentDescription = null,
            contentScale = ContentScale.Crop,
            modifier = box,
        )
        return
    }
    Box(modifier = box, contentAlignment = Alignment.Center) {
        skin.Icon(
            icon = MiuixIcons.ScreenMirroring,
            tint = stateColor(state).copy(alpha = 0.55f),
            modifier = Modifier.size(24.dp),
        )
    }
}

/** 三态文案；第一轮探测还没回来时说「检测中」，否则所有卡片会先闪一下「离线」。 */
private fun statusLabel(state: LinkState, probing: Boolean): String = when (state) {
    LinkState.Connecting -> "连接中"
    LinkState.Online -> "在线"
    LinkState.Offline -> if (probing) "检测中" else "离线"
    LinkState.Unknown -> if (probing) "检测中" else "待连接"
}

/** 三态颜色：与浮层状态行共用同一组 OrColors，在线 / 连接中 / 离线一眼可辨。 */
private fun stateColor(state: LinkState): Color = when (state) {
    LinkState.Connecting -> OrColors.connecting
    LinkState.Online -> OrColors.online
    LinkState.Offline -> OrColors.offline
    LinkState.Unknown -> OrColors.offline
}

/** 「更多」弹窗的副标题：地址 + 已确认的指纹短码（身份信息收在这里，不进卡片正文）。 */
private fun menuSummary(device: Device): String {
    val trust = DeviceTrust.shortHex(device.fingerprint)
    return if (trust.isEmpty()) device.addr + " · 身份未验证" else device.addr + " · 指纹 " + trust
}

/** 分组标题：比正文小一号，像列表的分节而不是另一张卡片。 */
@Composable
private fun SectionHeader(title: String, hint: String = "") {
    currentSkin().SectionTitle(text = title, hint = hint, modifier = Modifier.fillMaxWidth())
}

/** 空态：插图 + 文案 + 主按钮。插图用 Canvas 画，不引图片资源（深浅色都跟着皮肤走）。 */
@Composable
private fun EmptyDevices() {
    val skin = currentSkin()
    val palette = skin.palette()
    Column(
        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xl, bottom = OrSpacing.sm),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        EmptyIllustration(palette = palette, modifier = Modifier.size(144.dp))
        skin.Label(
            text = "还没有设备",
            role = TextRole.SUBTITLE,
            color = palette.onSurface,
            modifier = Modifier,
        )
        Spacer(Modifier.height(OrSpacing.sm))
        skin.Label(
            text = "扫描电脑「本机被控」里的二维码。",
            role = TextRole.BODY,
            color = palette.muted,
            modifier = Modifier.fillMaxWidth().padding(horizontal = OrSpacing.lg),
            align = TextAlign.Center,
        )
    }
}

/** 空态插图：一块被控端屏幕、一部手机、中间三个传输点。 */
@Composable
private fun EmptyIllustration(palette: SkinPalette, modifier: Modifier = Modifier) {
    val line = palette.outline
    val accent = palette.accent
    val remote = palette.tertiary
    Canvas(modifier) {
        val w = size.width
        val h = size.height
        val screenW = w * 0.64f
        val screenH = screenW * 0.60f
        val screenX = w * 0.02f
        val screenY = h * 0.22f
        val screenRadius = CornerRadius(w * 0.055f)
        drawRoundRect(
            color = accent.copy(alpha = 0.12f),
            topLeft = Offset(screenX, screenY),
            size = Size(screenW, screenH),
            cornerRadius = screenRadius,
        )
        drawRoundRect(
            color = line,
            topLeft = Offset(screenX, screenY),
            size = Size(screenW, screenH),
            cornerRadius = screenRadius,
            style = Stroke(width = w * 0.012f),
        )
        // 屏幕里的两行「内容」，暗示这是一台正在显示的电脑。
        drawRoundRect(
            color = accent.copy(alpha = 0.38f),
            topLeft = Offset(screenX + w * 0.05f, screenY + h * 0.07f),
            size = Size(screenW * 0.50f, h * 0.028f),
            cornerRadius = CornerRadius(h * 0.014f),
        )
        drawRoundRect(
            color = line.copy(alpha = 0.75f),
            topLeft = Offset(screenX + w * 0.05f, screenY + h * 0.13f),
            size = Size(screenW * 0.34f, h * 0.024f),
            cornerRadius = CornerRadius(h * 0.012f),
        )
        // 手机（控制端）。
        val phoneW = w * 0.19f
        val phoneH = phoneW * 1.85f
        val phoneX = w - phoneW - w * 0.02f
        val phoneY = h * 0.16f
        val phoneRadius = CornerRadius(w * 0.045f)
        drawRoundRect(
            color = remote.copy(alpha = 0.12f),
            topLeft = Offset(phoneX, phoneY),
            size = Size(phoneW, phoneH),
            cornerRadius = phoneRadius,
        )
        drawRoundRect(
            color = remote.copy(alpha = 0.8f),
            topLeft = Offset(phoneX, phoneY),
            size = Size(phoneW, phoneH),
            cornerRadius = phoneRadius,
            style = Stroke(width = w * 0.012f),
        )
        // 中间三个传输点：屏幕右缘到手机左缘之间均分。
        val gapStart = screenX + screenW + w * 0.02f
        val gapEnd = phoneX - w * 0.02f
        val dotW = w * 0.022f
        if (gapEnd - dotW > gapStart) {
            val span = gapEnd - dotW - gapStart
            for (i in 0..2) {
                drawRoundRect(
                    color = accent.copy(alpha = 0.55f),
                    topLeft = Offset(gapStart + span * i / 2f, phoneY + phoneH * 0.5f - h * 0.008f),
                    size = Size(dotW, h * 0.016f),
                    cornerRadius = CornerRadius(h * 0.008f),
                )
            }
        }
    }
}

/** 校验连接码、自动选择候选地址，然后发起连接。 */
@Composable
private fun LinkCodeDialog(
    show: Boolean,
    devices: List<Device>,
    onDismiss: () -> Unit,
    onConnect: (name: String, addr: String, fingerprint: String, code: String) -> Unit,
) {
    val skin = currentSkin()
    val keyboard = LocalSoftwareKeyboardController.current
    var text by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }

    fun connect() {
        keyboard?.hide()
        val code = LinkCodes.normalize(text)
        when (val parsed = LinkCodes.parse(code)) {
            is LinkCodeParse.Fail -> error = parsed.message
            is LinkCodeParse.Ok -> {
                val info = parsed.info
                val conflict = devices.firstOrNull { device ->
                    device.fp.isNotBlank() &&
                        info.endpoints.any {
                            it.substringAfter("://").equals(device.addr.substringAfter("://"), ignoreCase = true)
                        } &&
                        LinkCodes.fingerprintMismatch(device.fp, info.fingerprint)
                }
                if (conflict != null) {
                    error = "设备指纹与已配对的「" + DeviceFormat.title(conflict) + "」不符。"
                    return
                }
                val address = info.endpoints.getOrNull(LinkCodes.pick(info.endpoints, LinkCodes.localIpv4s()))
                    ?: info.endpoints.firstOrNull()
                if (address == null) {
                    error = "连接码没有可用地址"
                    return
                }
                onConnect("", address, info.fingerprint, code)
            }
        }
    }

    skin.Dialog(show = show, title = "手动连接", summary = "", onDismiss = onDismiss) {
        // Some Android skins overlay the bottom of the dialog with the keyboard.
        Row(modifier = Modifier.fillMaxWidth().padding(bottom = OrSpacing.sm), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.sm))
            skin.PrimaryButton(
                text = "连接",
                onClick = { connect() },
                modifier = Modifier,
                enabled = text.isNotBlank(),
            )
        }
        skin.InputField(
            value = text,
            onValueChange = { text = it; error = null },
            label = "输入或粘贴连接码",
            singleLine = false,
            keyboardType = KeyboardType.Text,
            modifier = Modifier.fillMaxWidth().heightIn(min = 56.dp, max = 120.dp),
        )
        error?.let {
            skin.Label(
                text = it,
                role = TextRole.BODY,
                color = skin.palette().danger,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xs),
            )
        }
    }
}

/** 添加设备表单：一律走 skin.Dialog（Miuix 固定 largeScreen = false），否则横屏手机上被限高裁掉底部按钮。 */
@Composable
private fun AddDeviceDialog(
    show: Boolean,
    defaults: SessionDefaults,
    onDismiss: () -> Unit,
    onConfirm: (name: String, addr: String, fps: Int, kbps: Int, tls: Boolean, pair: String) -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    var name by remember { mutableStateOf("") }
    var addr by remember { mutableStateOf("") }
    var fps by remember { mutableStateOf(defaults.fps.toString()) }
    var kbps by remember { mutableStateOf(defaults.kbps.toString()) }
    var tls by remember { mutableStateOf(defaults.tls) }
    var pair by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }

    skin.Dialog(show = show, title = "添加设备", summary = "", onDismiss = onDismiss) {
        skin.InputField(
            value = addr,
            onValueChange = {
                addr = it.trim()
                error = null
            },
            label = "地址 host:port；只填 IP 时用默认端口 " + defaults.port,
            singleLine = true,
            keyboardType = KeyboardType.Uri,
            modifier = Modifier.fillMaxWidth(),
        )
        Spacer(Modifier.height(OrSpacing.sm))
        skin.InputField(
            value = name,
            onValueChange = { name = it },
            label = "名称（可选，默认用地址）",
            singleLine = true,
            keyboardType = KeyboardType.Text,
            modifier = Modifier.fillMaxWidth(),
        )
        Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm)) {
            Column(modifier = Modifier.weight(1f)) {
                skin.Label(
                    text = "帧率 fps",
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier.fillMaxWidth(),
                )
                skin.InputField(
                    value = fps,
                    onValueChange = { fps = it.filter { c -> c.isDigit() }.take(3) },
                    label = "",
                    singleLine = true,
                    keyboardType = KeyboardType.Number,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xs),
                )
            }
            Spacer(Modifier.width(OrSpacing.md))
            Column(modifier = Modifier.weight(1f)) {
                skin.Label(
                    text = "码率 kbps",
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier.fillMaxWidth(),
                )
                skin.InputField(
                    value = kbps,
                    onValueChange = { kbps = it.filter { c -> c.isDigit() }.take(6) },
                    label = "",
                    singleLine = true,
                    keyboardType = KeyboardType.Number,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xs),
                )
            }
        }
        skin.SwitchRow(
            title = "加密传输 (TLS)",
            hint = "首次连接会在日志里留下被控端证书指纹",
            checked = tls,
            onCheckedChange = { tls = it },
            modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
        )
        skin.InputField(
            value = pair,
            onValueChange = { pair = it.trim() },
            label = "配对码（可选）",
            singleLine = true,
            keyboardType = KeyboardType.Number,
            modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
        )
        error?.let {
            skin.Label(
                text = it,
                role = TextRole.CAPTION,
                color = palette.danger,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xs),
            )
        }
        Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.sm))
            skin.PrimaryButton(
                text = "保存",
                onClick = {
                    val problem = DeviceFormat.addressError(addr, defaults.port)
                    if (problem != null) {
                        error = problem
                    } else {
                        val cleanAddr = DeviceFormat.normalizeAddress(addr, defaults.port) ?: addr.trim()
                        onConfirm(
                            name.trim(),
                            cleanAddr,
                            fps.toIntOrNull() ?: defaults.fps,
                            kbps.toIntOrNull() ?: defaults.kbps,
                            tls,
                            pair.trim(),
                        )
                        // 保存后清空表单，下次打开是干净的。
                        addr = ""
                        name = ""
                        pair = ""
                        error = null
                    }
                },
                modifier = Modifier,
                enabled = true,
            )
        }
    }
}

/** 长按 / 「更多」打开的菜单：重命名、配对码、删除。 */
@Composable
private fun DeviceMenuDialog(
    device: Device?,
    onDismiss: () -> Unit,
    onRename: (Device) -> Unit,
    onSetPair: (Device) -> Unit,
    onDelete: (Device) -> Unit,
) {
    val skin = currentSkin()
    skin.Dialog(
        show = device != null,
        title = device?.let { DeviceFormat.title(it) } ?: "",
        summary = device?.let { menuSummary(it) } ?: "",
        onDismiss = onDismiss,
    ) {
        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            skin.ListItem(
                title = "重命名",
                summary = "改显示名",
                modifier = Modifier.fillMaxWidth(),
                leading = null,
                trailing = null,
                onClick = { device?.let(onRename) },
            )
            skin.Divider(modifier = Modifier.fillMaxWidth())
            skin.ListItem(
                // 「配对码」是密码而不是设备编号：这是用户最容易误解的一项，副标题只报状态。
                title = "配对码",
                summary = device?.let { if (it.pair.isBlank()) "未设置" else "已设置" } ?: "",
                modifier = Modifier.fillMaxWidth(),
                leading = null,
                trailing = null,
                onClick = { device?.let(onSetPair) },
            )
            skin.Divider(modifier = Modifier.fillMaxWidth())
            skin.ListItem(
                title = "删除设备",
                summary = "",
                modifier = Modifier.fillMaxWidth(),
                leading = null,
                trailing = null,
                onClick = { device?.let(onDelete) },
            )
        }
        skin.PrimaryButton(
            text = "取消",
            onClick = onDismiss,
            modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
            enabled = true,
        )
    }
}

/** 重命名：只改名字，地址与画质原样保留。 */
@Composable
private fun RenameDialog(
    device: Device?,
    onDismiss: () -> Unit,
    onConfirm: (Device, String) -> Unit,
) {
    val skin = currentSkin()
    // 预填「当前显示的名字」而不是 Device.name：后者没命名时存的是地址，与卡片上 DeviceFormat.title 的回落不一致。
    var text by remember(device?.id) {
        mutableStateOf(device?.let { DeviceFormat.title(it) } ?: "")
    }
    skin.Dialog(show = device != null, title = "重命名设备", summary = "", onDismiss = onDismiss) {
        skin.InputField(
            value = text,
            onValueChange = { text = it },
            label = "设备名称",
            singleLine = true,
            keyboardType = KeyboardType.Text,
            modifier = Modifier.fillMaxWidth(),
        )
        Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.sm))
            skin.PrimaryButton(
                text = "保存",
                onClick = {
                    val target = device
                    if (target != null) {
                        val newName = text.trim().ifBlank { target.addr }
                        onConfirm(target, newName)
                    }
                },
                modifier = Modifier,
                enabled = true,
            )
        }
    }
}

/** 删除确认：顺带说明「最近连接」里的同地址也会一起清掉，避免用户以为删不干净。 */
@Composable
private fun DeleteDialog(device: Device?, onDismiss: () -> Unit, onConfirm: (Device) -> Unit) {
    val skin = currentSkin()
    skin.Dialog(
        show = device != null,
        title = "删除设备",
        summary = device?.let { DeviceFormat.title(it) + "（" + it.addr + "）" } ?: "",
        onDismiss = onDismiss,
    ) {
        skin.Label(
            text = "从本机设备列表和最近连接中移除。",
            role = TextRole.CAPTION,
            color = skin.palette().muted,
            modifier = Modifier.fillMaxWidth(),
        )
        Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.sm))
            skin.PrimaryButton(
                text = "删除",
                onClick = { device?.let(onConfirm) },
                modifier = Modifier,
                enabled = true,
            )
        }
    }
}


/** 配对码编辑：被控端开了鉴权时首次连接要输一次的密码（不是设备编号）；留空保存 = 清除。 */
@Composable
private fun PairDialog(device: Device?, onDismiss: () -> Unit, onConfirm: (Device, String) -> Unit) {
    val skin = currentSkin()
    val palette = skin.palette()
    var text by remember(device?.id) { mutableStateOf(device?.pair ?: "") }
    skin.Dialog(
        show = device != null,
        title = "配对码",
        summary = device?.let { it.name + "（" + it.addr + "）" } ?: "",
        onDismiss = onDismiss,
    ) {
        skin.InputField(
            value = text,
            onValueChange = { text = it.filter { c -> c.isDigit() }.take(16) },
            label = "被控端面板上显示的配对码（留空表示不使用）",
            singleLine = true,
            keyboardType = KeyboardType.NumberPassword,
            modifier = Modifier.fillMaxWidth(),
        )
        skin.Label(
            text = "配对码只有在被控端开启鉴权时才需要；填过一次后本机会记住证书指纹，下次通常不再问。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
        )
        Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.sm))
            skin.PrimaryButton(
                text = "保存",
                onClick = {
                    val target = device
                    if (target != null) onConfirm(target, text.trim())
                },
                modifier = Modifier,
                enabled = true,
            )
        }
    }
}

/** 扫描窗口：被控端默认每 2 秒广播一次，1.8 秒至少收得到一个信标，又不至于让人干等。 */
private const val DISCOVERY_TIMEOUT_MS = 1800

/** 局域网发现面板：扫描本身阻塞（UDP 收 1.8 秒 + /24 单播探测），必须放 IO 线程否则 ANR。
 *  「取消」只表示不采用结果：JNI 没法从 Kotlin 打断，[nativeBusy] 期间「重新扫描」置灰，免得抢不到 UDP 47980 拿到假空列表。 */
@Composable
private fun DiscoverDialog(
    show: Boolean,
    devices: List<Device>,
    onDismiss: () -> Unit,
    onScan: (List<Discovered>) -> Unit,
    onConnect: (Discovered) -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    val scope = rememberCoroutineScope()

    var scanning by remember { mutableStateOf(false) }
    // 原生扫描是否仍占着 UDP 端口（含「取消后还没返回」的那段）。
    var nativeBusy by remember { mutableStateOf(false) }
    var scanned by remember { mutableStateOf(false) }
    var found by remember { mutableStateOf<List<Discovered>>(emptyList()) }
    // 扫描开始那一刻的列表快照：结论基于「更新前」的地址，否则父层刚修好地址就会被说成「已在列表」。
    var snapshot by remember { mutableStateOf<List<Device>>(emptyList()) }
    var scanJob by remember { mutableStateOf<Job?>(null) }

    fun startScan() {
        if (scanning || nativeBusy) return
        snapshot = devices
        found = emptyList()
        scanned = false
        scanning = true
        nativeBusy = true
        scanJob = scope.launch {
            try {
                val text = withContext(Dispatchers.IO) {
                    // 原生层失败（无网络权限/端口被占）按「没扫到」处理，一次扫描不该把页面炸掉。
                    runCatching { Native.discover(DISCOVERY_TIMEOUT_MS) }.getOrDefault("")
                }
                if (!isActive) return@launch
                val list = parseDiscover(text)
                found = list
                scanned = true
                // 先交给父层落库（修已有设备的地址），面板只负责展示。
                onScan(list)
            } finally {
                scanning = false
                nativeBusy = false
            }
        }
    }

    // 打开就扫一轮；关闭或页面销毁时取消协程——结果不会再回写，也不会拖住返回键。
    LaunchedEffect(show) {
        if (show) startScan() else scanJob?.cancel()
    }
    DisposableEffect(show) {
        onDispose { scanJob?.cancel() }
    }

    // 比对结论来自扫描前的快照：命中已有设备 → 标「已在列表」；地址变了 → 标「已更新地址」。
    val rows = remember(found, snapshot) { matchDiscovery(snapshot, found) }
    // 走了保守匹配就如实说明，别让用户以为每台都是按指纹认出来的。
    val conservative = rows.any { it.by == DiscoveryMatchBy.NAME_SUBNET }

    skin.Dialog(
        show = show,
        title = "发现设备",
        summary = "同一网段 · 扫描 1.8 秒",
        onDismiss = onDismiss,
    ) {
        when {
            scanning -> skin.Label(
                text = "正在扫描局域网…",
                role = TextRole.BODY,
                color = palette.muted,
                modifier = Modifier.fillMaxWidth(),
            )

            found.isEmpty() -> skin.Label(
                text = "没有发现设备。确认被控端启动时带了 --discover on、两端在同一网段" +
                    "（部分路由器会隔离无线客户端）；防火墙需要放行 UDP 47980。",
                role = TextRole.CAPTION,
                color = palette.muted,
                modifier = Modifier.fillMaxWidth(),
            )

            else -> rows.forEach { row ->
                skin.Card(
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                    onClick = null,
                    onLongClick = null,
                ) {
                    Column(
                        // 内边距与设备卡片一致（16/12/12/12）：面板里的行和列表卡片看起来是同一套东西。
                        modifier = Modifier.fillMaxWidth().padding(
                            start = 16.dp,
                            end = 12.dp,
                            top = 12.dp,
                            bottom = 12.dp,
                        ),
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(modifier = Modifier.weight(1f)) {
                                skin.Label(
                                    text = row.found.name,
                                    role = TextRole.TITLE,
                                    color = palette.onSurface,
                                    modifier = Modifier.fillMaxWidth(),
                                    maxLines = 1,
                                )
                                skin.Label(
                                    text = row.found.addr,
                                    role = TextRole.MONO,
                                    color = palette.muted,
                                    modifier = Modifier.fillMaxWidth(),
                                    maxLines = 1,
                                )
                            }
                            Spacer(Modifier.width(OrSpacing.md))
                            skin.PrimaryButton(
                                text = "连接",
                                onClick = { onConnect(row.found) },
                                modifier = Modifier,
                                enabled = true,
                            )
                        }
                        // 用户最关心的两件事：是不是已经有了？地址是不是刚被修过？单独占一行，否则会被「连接」按钮挤断。
                        val note = when {
                            row.addrChanged -> "已在列表 · 地址已更新（原 " + row.listedAddr + "）"
                            row.listed -> "已在列表"
                            else -> ""
                        }
                        if (note.isNotEmpty()) {
                            skin.Label(
                                text = note,
                                role = TextRole.CAPTION,
                                color = if (row.addrChanged) palette.accent else palette.tertiary,
                                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xs),
                            )
                        }
                    }
                }
            }
        }

        if (conservative && found.isNotEmpty()) {
            skin.Label(
                text = "信标里没有设备指纹：本次按「名称 + 同网段」保守匹配，候选不唯一时不更新地址。",
                role = TextRole.CAPTION,
                color = palette.muted,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
        }

        Row(
            modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
            horizontalArrangement = Arrangement.End,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            skin.TextButton(text = "关闭", onClick = onDismiss, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.sm))
            if (scanning) {
                skin.TextButton(
                    text = "取消",
                    onClick = {
                        scanJob?.cancel()
                        scanning = false
                    },
                    modifier = Modifier,
                )
            } else {
                skin.PrimaryButton(
                    text = "重新扫描",
                    onClick = { startScan() },
                    modifier = Modifier,
                    enabled = !nativeBusy,
                )
            }
        }
    }
}
