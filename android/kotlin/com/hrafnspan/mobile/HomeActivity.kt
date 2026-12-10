package com.hrafnspan.mobile

import android.content.Context
import android.content.Intent
import android.os.Bundle
import android.util.Log
import android.view.MotionEvent
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.compose.foundation.background
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.widthIn
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.FastOutSlowInEasing
import androidx.compose.animation.core.tween
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.ui.graphics.toArgb
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.unit.dp
import androidx.core.view.WindowCompat
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import com.hrafnspan.mobile.ui.skin.SkinHost
import com.hrafnspan.mobile.ui.skin.currentSkin
import com.hrafnspan.mobile.ui.skin.rememberSkinMode

/** 入口页：设备列表 + 设置页，全部走 Miuix。会话页（MainActivity）仍是手写 SurfaceView + 原生控件——那里每毫秒都在拷帧，不进 Compose 组合/测量流程。
 *  数据面只有一处写入口：这个类的 [devices] / [settings]，两个 Store 负责落 SharedPreferences。 */
class HomeActivity : ComponentActivity() {

    private lateinit var devices: DeviceStore
    private lateinit var settings: SettingsStore
    private lateinit var account: AccountStore
    private lateinit var accountDevices: AccountDevicePrefs

    /** 入口页的失败提示（连接码坏/过期/重放）：这条路径发生在 onCreate，没有别的界面渠道，只写日志用户会以为「点了没反应」；null 表示没有提示。 */
    private var linkCodeNotice by mutableStateOf<String?>(null)

    /** 回到前台就 +1，入口页据此重探设备在线状态；自己重写 onResume 而不是用 LocalLifecycleOwner（当前 Compose 版本里那个 API 已搬走）。 */
    private var resumeTick by mutableIntStateOf(0)
    private var isForeground by mutableStateOf(false)

    override fun onStart() {
        super.onStart()
        isForeground = true
    }

    override fun onStop() {
        isForeground = false
        super.onStop()
    }

    override fun onResume() {
        super.onResume()
        resumeTick++
    }

    override fun dispatchTouchEvent(event: MotionEvent): Boolean {
        if (SessionReturnTouchGuard.blocks(event.downTime)) return true
        return super.dispatchTouchEvent(event)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val prefs = SharedPrefsStore(getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE))
        devices = DeviceStore(prefs)
        settings = SettingsStore(prefs)
        account = AccountStore(prefs)
        // 账号设备的本地别名/隐藏：与账号会话共用一份 SharedPreferences，但键各自独立。
        accountDevices = AccountDevicePrefs(prefs)
        // 连接码在 Rust 侧解析并打 event="linkcode_parsed"，而日志出口本来要等会话页启动才初始化；不在这里先开，粘贴连接码这条路径的日志会整个丢掉。
        Native.initLog(filesDir.absolutePath)
        // 连接策略要在进程启动时就下发：设置里改过「串行/并行」后，冷启动直接连连接码也得按那一档走；下发失败（旧 .so）只记日志，不挡启动。
        ConnectRace.send(settings)
        // 中继/打洞同理：手机走蜂窝连宽带上的电脑，冷启动就要生效，否则点开卡片还是按直连去拨，必然超时。
        RelayConfig.send(settings)
        // 外部入口（adb / 分享）带 addr 时先落一台设备：省得用户再手填一次地址。
        intent?.getStringExtra("addr")?.let { raw ->
            DeviceFormat.normalizeAddress(raw)?.let { addr ->
                devices.touch(addr, settings.load())
            }
        }
        // 连接码入口（adb 冒烟 / 分享进）：解析 → 挑一个同网段候选 → 直接开会话；linkCode 与 linkcode 两种拼法都认。
        (intent?.getStringExtra("linkcode") ?: intent?.getStringExtra("linkCode"))
            ?.let { raw ->
                val pair = intent.getStringExtra(QrScanActivity.EXTRA_PAIR_CODE)?.takeIf(QrPayload::isPairCode)
                startFromLinkCode(raw, pair)
            }
        setContent {
            // 外观以设置为准：system 时才看系统深色模式，窄屏/宽屏共用同一套配色。
            var themeMode by remember { mutableStateOf(settings.load().theme) }
            val dark = when (themeMode) {
                SessionDefaults.THEME_DARK -> true
                SessionDefaults.THEME_LIGHT -> false
                else -> isSystemInDarkTheme()
            }
            // 皮肤宿主：由 ui.skin 决定画 Miuix 还是 Material3；两套主题同时挂上（主角不同），任何一侧组件都不会因缺 Local 而崩。
            val skinMode = rememberSkinMode()
            SkinHost(mode = skinMode.value, dark = dark) {
                // 按窗口宽度分档：手机/竖屏 760dp 上限，平板放到 1200dp，列表用两列网格吃掉额外宽度（见 DeviceListScreen 的 LazyVerticalGrid）。
                val windowWidth = LocalConfiguration.current.screenWidthDp.dp
                val maxContentWidth = if (windowWidth >= 840.dp) 1200.dp else 760.dp
                // 状态栏/导航栏的底色要跟页面底色一致，图标再跟着底色翻转；皮肤与深浅主题都可能换底色，所以两者都进 key。
                val pageBackground = currentSkin().palette().background
                LaunchedEffect(dark, skinMode.value) {
                    window.statusBarColor = pageBackground.toArgb()
                    window.navigationBarColor = pageBackground.toArgb()
                    WindowCompat.getInsetsController(window, window.decorView).apply {
                        isAppearanceLightStatusBars = !dark
                        isAppearanceLightNavigationBars = !dark
                    }
                }
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .background(currentSkin().palette().background),
                    contentAlignment = Alignment.TopCenter,
                ) {
                    Box(
                        modifier = Modifier
                            .fillMaxHeight()
                            .widthIn(max = maxContentWidth),
                    ) {
                        HomeScreen(
                            devices = devices,
                            settings = settings,
                            account = account,
                            accountDevices = accountDevices,
                            theme = themeMode,
                            refreshTick = resumeTick,
                            isForeground = isForeground,
                            onTheme = { themeMode = it },
                            onStartSession = ::startSession,
                            onScanCode = ::startFromLinkCode,
                            onOpenScreenShare = {
                                startActivity(Intent(this@HomeActivity, ScreenCaptureActivity::class.java))
                            },
                            onOpenHost = {
                                startActivity(Intent(this@HomeActivity, HostActivity::class.java))
                            },
                            notice = linkCodeNotice,
                            onDismissNotice = { linkCodeNotice = null },
                        )
                    }
                }
            }
        }
    }

    /** 连接码直达：Rust 侧解析（含过期/重放判定），这里只挑地址，候选按本机网段优先。 */
    private fun startFromLinkCode(raw: String, pair: String?) {
        when (val parsed = LinkCodes.parse(raw)) {
            is LinkCodeParse.Ok -> {
                val defaults = settings.load()
                val known = devices.load(defaults).firstOrNull { device ->
                    device.addr in parsed.info.endpoints &&
                        DeviceTrust.decide(device.fingerprint, parsed.info.fingerprint8) == TrustDecision.CHANGED
                }
                if (known != null) {
                    linkCodeNotice = "二维码指纹与「${known.name}」不一致。请核对被控电脑。"
                    return
                }
                // 跨进程重放：Rust 的重放缓存随进程消失，这里用落盘的「已用码」兜住。
                val nowSec = System.currentTimeMillis() / 1000L
                val text = LinkCodes.normalize(raw)
                if (devices.isCodeUsed(text, nowSec)) {
                    Log.w("Hrafnspan", "连接码已经用过一次，拒绝重放 fp=" + parsed.info.fingerprint)
                    linkCodeNotice = "连接码已使用，请在被控电脑上换新码。"
                    return
                }
                devices.markCodeUsed(text, nowSec + parsed.info.expiresIn, nowSec)
                val index = LinkCodes.pick(parsed.info.endpoints, LinkCodes.localIpv4s())
                val addr = parsed.info.endpoints.getOrNull(index) ?: parsed.info.endpoints.first()
                // 连接码带完整指纹：Rust 拨号时已核对过对端公钥，直接记成「已信任」，不用再弹首连确认。
                // 名字留空，落库时先用地址占位；握手成功后会话页按指纹把对端自报的设备名写进来。
                val list = devices.upsertLinkCode(
                    "",
                    addr,
                    parsed.info.fingerprint,
                    defaults,
                    fingerprintHex = parsed.info.fingerprint8,
                )
                val target = list.firstOrNull { it.addr == addr }
                if (target == null) {
                    Log.w("Hrafnspan", "连接码解析成功但设备没落库，放弃自动连接 addr=" + addr)
                    return
                }
                Log.i("Hrafnspan", "连接码直达 addr=" + addr + " fp=" + parsed.info.fingerprint)
                // 带上码本身：会话页第一次拨号按码里的候选逐个试并核对指纹，addr 只是选路结果（落库/重连用）。
                startSession(SessionRequest.of(target, defaults).withLinkCode(text, pair))
            }
            is LinkCodeParse.Fail -> {
                Log.w("Hrafnspan", "连接码不可用：" + parsed.message)
                linkCodeNotice = parsed.message
            }
        }
    }

    /** 把 [SessionRequest] 翻译成 MainActivity 的 extras：契约只有这一处，冒烟脚本按同一套取。 */
    private fun startSession(request: SessionRequest) {
        val intent = Intent(this, MainActivity::class.java)
        for ((key, value) in request.extras()) {
            when (value) {
                is Int -> intent.putExtra(key, value)
                is Boolean -> intent.putExtra(key, value)
                is String -> intent.putExtra(key, value)
            }
        }
        request.accountUdp?.let { intent.putExtra("accountUdpToken", AccountUdpHandoff.publish(it)) }
        startActivity(intent)
        // 进会话是整块换屏：横向推移对全屏画面太吵，用淡入淡出。
        overridePendingTransition(android.R.anim.fade_in, android.R.anim.fade_out)
    }

    companion object {
        /** 与会话页共用的 SharedPreferences 文件名（MainActivity 里也是这个）。 */
        const val PREFS_NAME = "hrafnspan"
    }
}

/** 三个落地页的编号：数值大小同时用来判断动画方向（前进/返回）。 */
private const val PAGE_DEVICES = 0
private const val PAGE_SETTINGS = 1
private const val PAGE_ACCOUNT = 2

@Composable
private fun HomeScreen(
    devices: DeviceStore,
    settings: SettingsStore,
    account: AccountStore,
    accountDevices: AccountDevicePrefs,
    theme: String,
    // 每次回前台递增：设备列表据此重探在线状态。
    refreshTick: Int,
    isForeground: Boolean,
    onTheme: (String) -> Unit,
    onStartSession: (SessionRequest) -> Unit,
    onScanCode: (String, String?) -> Unit,
    onOpenScreenShare: () -> Unit,
    onOpenHost: () -> Unit,
    notice: String?,
    onDismissNotice: () -> Unit,
) {
    var defaults by remember { mutableStateOf(settings.load()) }
    var list by remember { mutableStateOf(devices.load(defaults)) }
    var showSettings by remember { mutableStateOf(false) }
    var showAccount by remember { mutableStateOf(false) }

    // 每次回前台重读一次：会话页在后台按指纹写入了对端设备名，入口页不重读就永远看不到。
    LaunchedEffect(refreshTick) {
        defaults = settings.load()
        list = devices.load(defaults)
    }

    // 返回键回主界面：账号页自己没注册 BackHandler，否则按返回直接结束 Activity。
    BackHandler(enabled = !showSettings && showAccount) {
        defaults = settings.load()
        list = devices.load(defaults)
        showAccount = false
    }

    // 页面切换动效：前进时新页从右侧轻推入 + 淡入，返回时反向。
    val page = when {
        showSettings -> PAGE_SETTINGS
        showAccount -> PAGE_ACCOUNT
        else -> PAGE_DEVICES
    }
    val accountScreen: @Composable (Boolean) -> Unit = { inline ->
        AccountScreen(
            store = account,
            defaults = defaults,
            showHomeDevices = inline,
            isForeground = isForeground,
            devicePrefs = accountDevices,
            // 账号设备表没有地址：导入页要知道本机已有哪些地址，才能在勾选前就标出「本机已有」。
            localDevices = { list },
            // 批量导入：只写本地设备表（按地址去重由 DeviceStore.add 负责），不调服务端。
            onImportPicks = { picks ->
                for (pick in picks) {
                    list = devices.add(
                        pick.name,
                        pick.addr,
                        defaults.fps,
                        defaults.kbps,
                        defaults.tls,
                        "",
                        defaults,
                    )
                }
                Log.i(
                    "Hrafnspan",
                    "账号设备批量导入 count=" + picks.size +
                        " addrs=" + picks.joinToString(",") { it.addr },
                )
            },
            onBack = {
                // 账号页可能直接连了一台账号设备；回来时重读列表，卡片立刻可见。
                defaults = settings.load()
                list = devices.load(defaults)
                showAccount = inline
            },
            onConnectAccount = { device, relay ->
                Log.i(
                    "Hrafnspan",
                    "账号一键连接（服务端中继） id=" + device.id + " relay=" + relay.addr +
                        " room=" + relay.room,
                )
                // 账号会话不写本地设备表：中继 room/token 只对这次会话有效，存下来也无法重连。
                onStartSession(SessionRequest.forAccount(device, relay, defaults))
            },
            onConnectAddr = { device, addr ->
                val existing = list.firstOrNull { it.addr == addr }
                if (existing == null) {
                    list = devices.add(device.name, addr, defaults.fps, defaults.kbps, true, "", defaults)
                }
                val target = list.firstOrNull { it.addr == addr }
                if (target != null) {
                    list = devices.markConnected(target.id)
                    onStartSession(
                        SessionRequest.of(target, defaults).copy(
                            tls = true,
                            accountFingerprint = device.identityFingerprint.orEmpty(),
                        ),
                    )
                }
            },
            onConnectUdp = { device, rendezvous, udp ->
                val request = rendezvous.relay?.let { SessionRequest.forAccount(device, it, defaults) }
                    ?: SessionRequest.direct(
                        rendezvous.answerCandidates.firstOrNull() ?: device.connectAddr.orEmpty(),
                        defaults,
                    ).copy(tls = true, accountFingerprint = device.identityFingerprint.orEmpty())
                onStartSession(request.copy(accountUdp = udp))
            },
        )
    }
    AnimatedContent(
        targetState = page,
        transitionSpec = {
            val dir = if (targetState > initialState) 1 else -1
            (fadeIn(tween(220)) + slideInHorizontally(tween(280, easing = FastOutSlowInEasing)) { it / 10 * dir }) togetherWith
                (fadeOut(tween(150)) + slideOutHorizontally(tween(280, easing = FastOutSlowInEasing)) { -it / 14 * dir })
        },
        label = "home-page",
    ) { target ->
    when (target) {
    PAGE_SETTINGS -> {
        SettingsScreen(
            settings = settings,
            devices = devices,
            account = account,
            theme = theme,
            onTheme = onTheme,
            onRecentsCleared = {
                // 清空最近连接后立即重读：返回设备页时列表状态与磁盘一致。
                list = devices.load(defaults)
            },
            onOpenScreenShare = onOpenScreenShare,
            onOpenHost = onOpenHost,
            onBack = {
                // 从设置页回来时重读一次：默认值可能被改过，新建设备要跟着走。
                defaults = settings.load()
                list = devices.load(defaults)
                showSettings = false
            },
        )
    }
    PAGE_ACCOUNT -> accountScreen(false)
    else -> {
        DeviceListScreen(
            devices = list,
            defaults = defaults,
            accountSection = if (account.load() != null || SessionDefaults.landsOnAccount(defaults.connectionMode)) {
                { accountScreen(true) }
            } else null,
            refreshKey = refreshTick,
            notice = notice,
            onDismissNotice = onDismissNotice,
            onScanCode = onScanCode,
            onConnect = { device ->
                // 先记一次连接时间再进会话：会话页崩了也能在列表里看到刚才连过。
                list = devices.markConnected(device.id)
                onStartSession(SessionRequest.of(device, defaults))
            },
            onAdd = { name, addr, fps, kbps, tls, pair ->
                list = devices.add(name, addr, fps, kbps, tls, pair, defaults)
            },
            onLinkCodeConnect = { name, addr, fingerprint, code ->
                // 连接码里带了地址和指纹：先落一台（同地址复用）再进会话，码本身一起传下去。
                list = devices.upsertLinkCode(name, addr, fingerprint, defaults)
                val target = list.firstOrNull { it.addr == addr.trim() }
                if (target != null) {
                    list = devices.markConnected(target.id)
                    onStartSession(SessionRequest.of(target, defaults).withLinkCode(code, null))
                }
            },
            onDiscoveryScan = { found ->
                // 扫描只修地址，不新增：同网段的陌生设备留到用户点「连接」时再落库。
                val before = list.associate { it.id to it.addr }
                list = devices.mergeDiscovered(found, addNew = false, defaults = defaults)
                val updated = list.filter { d -> before[d.id]?.let { it != d.addr } == true }
                Log.i(
                    "Hrafnspan",
                    "发现：扫到 " + found.size + " 台，已在列表 " +
                        found.count { f -> list.any { it.addr == f.addr } } + "，更新地址 " + updated.size,
                )
                // 把「谁换了地址」写清楚：真机验收时这几行就是「换 IP 还能连」的证据。
                for (d in updated) {
                    Log.i(
                        "Hrafnspan",
                        "发现：设备地址更新 " + before[d.id] + " -> " + d.addr + " name=" + DeviceFormat.title(d),
                    )
                }
            },
            onDiscoveryConnect = { item ->
                // 先落设备（新设备新增、老设备换地址），再走与列表卡片完全相同的 markConnected + 会话入口。
                list = devices.mergeDiscovered(listOf(item), addNew = true, defaults = defaults)
                val targetId = matchDiscovery(list, listOf(item)).firstOrNull()?.deviceId
                val target = list.firstOrNull { it.id == targetId }
                if (target != null) {
                    list = devices.markConnected(target.id)
                    Log.i("Hrafnspan", "发现：连接 addr=" + item.addr + " name=" + item.name)
                    onStartSession(SessionRequest.of(target, defaults))
                } else {
                    Log.w("Hrafnspan", "发现：设备落库失败，放弃自动连接 addr=" + item.addr)
                }
            },
            onRename = { device, name ->
                list = devices.update(
                    id = device.id,
                    name = name,
                    addr = device.addr,
                    fps = device.fps,
                    kbps = device.kbps,
                    tls = device.tls,
                    pair = device.pair,
                    defaults = defaults,
                )
            },
            onSetPair = { device, code ->
                // 只改配对码，其余参数原样保留（update 是全量覆盖的接口）。
                list = devices.update(
                    id = device.id,
                    name = device.name,
                    addr = device.addr,
                    fps = device.fps,
                    kbps = device.kbps,
                    tls = device.tls,
                    pair = code,
                    defaults = defaults,
                )
            },
            onDelete = { device -> list = devices.delete(device.id, defaults) },
            onOpenSettings = { showSettings = true },
            onOpenAccount = { showAccount = true },
        )
    }
    }
    }
}
