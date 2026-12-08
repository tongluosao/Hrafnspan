package com.hrafnspan.mobile

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.widget.Toast
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import top.yukonga.miuix.kmp.icon.MiuixIcons
import top.yukonga.miuix.kmp.icon.extended.ChevronBackward
import com.hrafnspan.mobile.ui.skin.SkinMode
import com.hrafnspan.mobile.ui.skin.TextRole
import com.hrafnspan.mobile.ui.skin.currentSkin
import com.hrafnspan.mobile.ui.skin.rememberSkinMode
import com.hrafnspan.mobile.ui.theme.OrSpacing
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** 设置页：播放默认值、网络、外观、会话默认开关、输入、日志；每个开关改完立即落盘，与会话页共用同一批键。 */
@Composable
fun SettingsScreen(
    settings: SettingsStore,
    devices: DeviceStore,
    account: AccountStore,
    theme: String,
    onTheme: (String) -> Unit,
    onRecentsCleared: () -> Unit,
    onOpenScreenShare: () -> Unit,
    onOpenHost: () -> Unit,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    // 皮肤状态直接从 SharedPreferences 读，改完立刻落盘 + 触发重组——全局立即换皮，不用重启。
    val skinMode = rememberSkinMode()
    var defaults by remember { mutableStateOf(settings.load()) }
    var pickDecoder by remember { mutableStateOf(false) }
    var pickTheme by remember { mutableStateOf(false) }
    var pickSkin by remember { mutableStateOf(false) }
    var pickPort by remember { mutableStateOf(false) }
    var pickRace by remember { mutableStateOf(false) }
    var pickRelay by remember { mutableStateOf(false) }
    var presenceUrl by remember { mutableStateOf(settings.presenceUrl()) }
    var pickPresence by remember { mutableStateOf(false) }
    var pickPunch by remember { mutableStateOf(false) }
    // 正在改类型的那一条（null = 没打开）：存 IP 而不是整个条目，改完按 IP 就地替换，顺序不动。
    var punchEdit by remember { mutableStateOf<String?>(null) }
    // 手填出口只在高级选项里出现：正常网络一个都不用填，默认收起免得误导。
    var advancedOpen by remember { mutableStateOf(false) }
    // STUN 探测是阻塞调用（几秒超时）；同一个 STUN 只探一次，探测期间不重复发起。
    var probing by remember { mutableStateOf(false) }
    var probeNote by remember { mutableStateOf<String?>(null) }
    var pickConnection by remember { mutableStateOf(false) }
    var confirmClear by remember { mutableStateOf(false) }
    var confirmClearCache by remember { mutableStateOf(false) }
    // cache 体积与日志分开算：清缓存不该动 filesDir 里的日志，两个数字也会不同步。
    var cacheBytes by remember { mutableStateOf(LogBundleExport.cacheSize(context)) }
    // 日志体积每次进出设置页读一次文件长度就够了；导出/清空后立刻刷新。
    var logSize by remember { mutableStateOf(LogExporter.size(context)) }
    var logNote by remember { mutableStateOf<String?>(null) }
    val scope = rememberCoroutineScope()
    val logPath = remember(context) { context.filesDir.absolutePath + "/" + LogExport.LOG_NAME }
    val toast: (String) -> Unit = { message ->
        Toast.makeText(context, message, Toast.LENGTH_SHORT).show()
    }
    val copyLogPath: () -> Unit = {
        val manager = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
        manager.setPrimaryClip(ClipData.newPlainText("日志路径", logPath))
        toast("已复制日志路径")
    }
    val clearLog: () -> Unit = {
        scope.launch {
            val result = withContext(Dispatchers.IO) { LogExporter.clear(context) }
            logSize = LogExporter.size(context)
            logNote = result.message
            toast(result.message)
        }
    }
    // 导出日志包：filesDir 日志 + 最近 logcat，打包后开分享面板；IO 线程做，主线程只 startActivity。
    val shareBundle: () -> Unit = {
        scope.launch {
            val result = withContext(Dispatchers.IO) { LogBundleExport.build(context) }
            if (result == null) {
                val empty = LogExport.emptyMessage()
                logNote = empty
                toast(empty)
            } else {
                logSize = LogExporter.size(context)
                cacheBytes = LogBundleExport.cacheSize(context)
                val note = if (result.logcatNote.startsWith("logcat 未包含")) {
                    result.message + "；" + result.logcatNote
                } else {
                    result.message
                }
                logNote = note
                try {
                    context.startActivity(LogBundleExport.share(context, result.file))
                } catch (e: Exception) {
                    val failed = "分享面板打不开：" + (e.message ?: "未知原因")
                    logNote = failed
                    toast(failed)
                }
            }
        }
    }
    // 不想走分享面板时，直接把同一个 zip 落到「下载/Hrafnspan」。
    val saveBundle: () -> Unit = {
        scope.launch {
            val result = withContext(Dispatchers.IO) {
                LogBundleExport.build(context)?.let { LogBundleExport.saveToDownloads(context, it) }
            }
            if (result == null) {
                val empty = LogExport.emptyMessage()
                logNote = empty
                toast(empty)
            } else {
                cacheBytes = LogBundleExport.cacheSize(context)
                logNote = result.message
                toast(result.message)
            }
        }
    }

    // 出口地址自动探测：进设置页或改 STUN 后自动跑一次，结果只做展示，失败原因写在行下面。
    val runProbe: () -> Unit = {
        if (!probing) {
            probing = true
            probeNote = null
            scope.launch {
                val found = withContext(Dispatchers.IO) { RelayConfig.probe(defaults) }
                val at = System.currentTimeMillis()
                probing = false
                if (found.isNullOrBlank()) {
                        // 公共 STUN 常被运营商拦，而中继自带的 :3478 通；提示里必须给这条出路。
                    probeNote = "没拿到公网地址：STUN 没响应。有的运营商会拦公共 STUN，" +
                        "可把 STUN 换成中继服务器地址（端口默认 3478）"
                } else {
                    defaults = defaults.copy(probeAddr = found, probeAt = at)
                    settings.setProbe(found, at)
                }
            }
        }
    }
    // key 是 STUN 配置：进页面探一次，改了 STUN 自动再探一次；同一 key 内不会重复。
    LaunchedEffect(defaults.stunServer) {
        if (defaults.stunServer.isNotBlank()) runProbe()
    }

    // 返回键回设备列表，而不是把整个 Activity 结束掉。
    BackHandler { onBack() }

    val skin = currentSkin()
    skin.AppScaffold(
        title = "设置",
        subtitle = "",
        navigation = {
                skin.IconButton(
                    icon = MiuixIcons.ChevronBackward,
                    contentDescription = "返回",
                    onClick = onBack,
                    modifier = Modifier,
                    enabled = true,
                )
            },
        actions = {},
        // 平板上限到 900dp 居中：一行拉满 1200dp 读得累，顶栏跟着一起收窄。
        maxWidth = 900.dp,
    ) { inner ->
        Box(modifier = Modifier.padding(inner).fillMaxSize()) {
            LazyColumn(
                modifier = Modifier.fillMaxSize(),
                contentPadding = PaddingValues(start = OrSpacing.lg, end = OrSpacing.lg, top = OrSpacing.sm, bottom = OrSpacing.lg),
                verticalArrangement = Arrangement.spacedBy(OrSpacing.md),
            ) {
                // 一级只有五组（连接 / 输入 / 画质 / 界面 / 账号），组内再用小节标题分层。
                item { SettingGroup("连接", "") }

                // 接入方式放最上面：它决定首页从哪一页开始；切换只写 connection.mode 一项。
                item { SettingSection(text = "接入方式") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = SessionDefaults.connectionModeLabel(defaults.connectionMode),
                            summary = if (defaults.connectionMode == SessionDefaults.CONNECTION_ACCOUNT) {
                                "从账号设备列表连接"
                            } else {
                                "扫码或输入连接码"
                            },
                            modifier = Modifier.fillMaxWidth(),
                            endActions = { SettingAction(text = "切换") },
                            onClick = { pickConnection = true },
                        )
                    }
                }


                item { SettingSection(text = "网络") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "默认端口",
                            summary = defaults.port.toString(),
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickPort = true },
                        )
                        SettingDivider()
                        // 连接策略只影响连接码多候选的拨号；改完立刻下发到 Rust，不用重开会话。
                        SettingRow(
                            title = "连接策略",
                            summary = SessionDefaults.connectRaceLabel(defaults.connectRace),
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickRace = true },
                        )
                        SettingDivider()
                        // 中继：手机与电脑不在同一网段时的唯一通路，不填就只能同一网段。
                        SettingRow(
                            title = "中继服务器",
                            summary = relaySummary(defaults),
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickRelay = true },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "设备地址服务",
                            summary = if (presenceUrl.isEmpty()) "未设置" else "已设置",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickPresence = true },
                        )
                    }
                }

                // 出口地址独立成组：它跟着网络环境变，与中继那种填一次就不动的参数分开。
                item { SettingSection(text = "出口地址") }
                item {
                    SettingNote(
                        text = "自动向 STUN 问一次本机在 NAT 后的公网地址，只做展示、不需要你操作。" +
                            "打洞时实际用的是会话自己的套接字观测到的映射，这里的端口仅代表" +
                            "「此刻从哪条出口出去」。",
                        modifier = Modifier.padding(horizontal = OrSpacing.xs),
                    )
                }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "当前出口",
                            summary = when {
                                probing -> "检测中…"
                                probeNote != null -> probeNote.orEmpty()
                                else -> PunchAddrs.probeSummary(
                                    defaults.probeAddr,
                                    defaults.probeAt,
                                    System.currentTimeMillis(),
                                )
                            },
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }

                // 高级选项默认收起：正常网络一个都不用填；端口永远由程序补齐，用户只补另一条出口 IP。
                item {
                    SettingCard() {
                        SettingRow(
                            title = "高级选项",
                            summary = "",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingAction(text = if (advancedOpen) "收起" else "展开")
                            },
                            onClick = { advancedOpen = !advancedOpen },
                        )
                        if (advancedOpen) {
                            SettingDivider()
                            SettingRow(
                                title = "强制公网打洞",
                                summary = "调试用 · 仅公网候选，打洞失败即报错；下次连接生效",
                                modifier = Modifier.fillMaxWidth(),
                                endActions = {
                                    SettingSwitch(
                                        checked = defaults.punchOnly,
                                        onCheckedChange = {
                                            defaults = defaults.copy(punchOnly = it)
                                            settings.setPunchOnly(it)
                                        },
                                    )
                                },
                            )
                            SettingDivider()
                            SettingRow(
                                title = "本机其他公网 IP",
                                summary = defaults.punchExtra.size.toString() + " 条",
                                modifier = Modifier.fillMaxWidth(),
                                endActions = {
                                    SettingAction(text = "管理")
                                },
                                onClick = { pickPunch = true },
                            )
                            SettingDivider()
                            SettingRow(
                                title = "仅使用物理网络设备",
                                summary = "优先使用 Wi-Fi 或网线；系统 VPN 可能仍生效",
                                modifier = Modifier.fillMaxWidth(),
                                endActions = {
                                    SettingSwitch(
                                        checked = defaults.punchPhysicalOnly,
                                        onCheckedChange = {
                                            defaults = defaults.copy(punchPhysicalOnly = it)
                                            settings.setPunchPhysicalOnly(it)
                                            RelayConfig.applyPhysicalOnly(defaults)
                                            toast(if (it) "已开启：打洞只走物理网卡" else "已关闭")
                                        },
                                    )
                                },
                            )
                        }
                    }
                }

                item { SettingGroup("输入", "") }
                item { SettingSection(text = "会话默认") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "声音",
                            summary = "",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.audioOn,
                                    onCheckedChange = {
                                        defaults = defaults.copy(audioOn = it)
                                        settings.setAudioOn(it)
                                        toast("已保存")
                                    },
                                )
                            },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "麦克风",
                            summary = "",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.micOn,
                                    onCheckedChange = {
                                        defaults = defaults.copy(micOn = it)
                                        settings.setMicOn(it)
                                        toast("已保存")
                                    },
                                )
                            },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "剪贴板同步",
                            summary = "",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.clipboardSync,
                                    onCheckedChange = {
                                        defaults = defaults.copy(clipboardSync = it)
                                        settings.setClipboardSync(it)
                                        toast("已保存")
                                    },
                                )
                            },
                        )
                    }
                }

                // 输入单独成组：这两项会改变手指/笔的语义，放在「会话默认」后面单列更醒目。
                item { SettingSection(text = "触摸与手写笔") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "多指触摸直通",
                            summary = "手指按 Windows 原生触摸上报（多指、按住拖、双指缩放），不再是鼠标语义；" +
                                "被控端不支持时自动退回鼠标",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.rawTouch,
                                    onCheckedChange = {
                                        defaults = defaults.copy(rawTouch = it)
                                        settings.setRawTouch(it)
                                        toast(if (it) "已开启：下次触摸按原生多点上报" else "已关闭：回到鼠标语义")
                                    },
                                )
                            },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "手写笔直通",
                            summary = "压感、倾斜、橡皮擦一起送到被控端（适合 OneNote 之类）；关着时笔按手指处理",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.stylusPassthrough,
                                    onCheckedChange = {
                                        defaults = defaults.copy(stylusPassthrough = it)
                                        settings.setStylusPassthrough(it)
                                        toast(if (it) "已开启：笔按压感上报" else "已关闭：笔按手指处理")
                                    },
                                )
                            },
                        )
                    }
                }

                // 这两项都是「本机当被控端」相关，单独成组，不混进「会话默认」。
                item { SettingSection(text = "本机被控") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "共享本机屏幕",
                            summary = "采集 + AVC 编码到私有文件，不连接电脑；最长 30 秒",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = onOpenScreenShare,
                        )
                        SettingDivider()
                        SettingRow(
                            title = "让电脑控制本机",
                            summary = "电脑连上来看本机屏幕、操作鼠标与键盘；需要无障碍权限。音频不上行",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = onOpenHost,
                        )
                    }
                }

                item { SettingSection(text = "连接行为") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "断线自动重连",
                            summary = if (defaults.autoReconnect) {
                                "断开后自动重试，0.8 秒起退避、最多 8 秒一次"
                            } else {
                                "断开后停在会话页，状态行提示「自动重连已关闭」"
                            },
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.autoReconnect,
                                    onCheckedChange = {
                                        defaults = defaults.copy(autoReconnect = it)
                                        settings.setAutoReconnect(it)
                                        toast("已保存")
                                    },
                                )
                            },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "重连提示",
                            summary = "",
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }

                item { SettingGroup("画质", "") }

                item { SettingSection(text = "画质默认值") }
                item {
                    SettingCard() {
                        // 帧率/码率用滑块而非预设档：区间放宽到 1–120 fps、0.5–100 Mbps 后预设已盖不住。
                        Column(
                            Modifier.fillMaxWidth()
                                .padding(horizontal = OrSpacing.sm, vertical = OrSpacing.xs),
                        ) {
                            FpsSliderRow(
                                value = defaults.fps,
                                onValueChange = { defaults = defaults.copy(fps = QualityScale.clampFps(it)) },
                                onValueChangeFinished = {
                                    settings.setFps(defaults.fps)
                                    toast("已保存 " + defaults.fps + " fps")
                                },
                                modifier = Modifier.fillMaxWidth(),
                            )
                            KbpsSliderRow(
                                value = defaults.kbps,
                                onValueChange = { defaults = defaults.copy(kbps = QualityScale.clampKbps(it)) },
                                onValueChangeFinished = {
                                    settings.setKbps(defaults.kbps)
                                    toast("已保存 " + QualityScale.kbpsLabel(defaults.kbps))
                                },
                                modifier = Modifier.fillMaxWidth(),
                            )
                        }
                        SettingDivider()
                        SettingRow(
                            title = "解码方式",
                            summary = SessionDefaults.decoderLabel(defaults.decoder),
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickDecoder = true },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "加密传输 (TLS)",
                            summary = "首次连接会记录证书指纹",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.tls,
                                    onCheckedChange = {
                                        defaults = defaults.copy(tls = it)
                                        settings.setTls(it)
                                        toast("已保存")
                                    },
                                )
                            },
                        )
                    }
                }

                // 外观单独成组：它不只是「画质」，入口页和设置页都跟着它换配色。
                item { SettingGroup("界面", "") }

                item { SettingSection(text = "外观与状态行") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "主题",
                            summary = SessionDefaults.themeLabel(theme),
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickTheme = true },
                        )
                        SettingDivider()
                        // 皮肤换的是「用哪套组件库画」，主题换的是「深色还是浅色」，两件事互不干扰。
                        SettingRow(
                            title = "皮肤",
                            summary = skinMode.value.label,
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { pickSkin = true },
                        )
                        SettingDivider()
                        // 会话状态行第二行（线路 / RTT / 帧延迟）：默认开，关掉后会话页整行不出现。
                        SettingRow(
                            title = "会话状态行显示线路与时延",
                            summary = if (defaults.statusMetrics) {
                                "串流时状态行多一行：P2P/中继 · RTT · 帧延迟"
                            } else {
                                "已关闭：只显示帧率与丢帧"
                            },
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                SettingSwitch(
                                    checked = defaults.statusMetrics,
                                    onCheckedChange = {
                                        defaults = defaults.copy(statusMetrics = it)
                                        settings.setStatusMetrics(it)
                                        toast(if (it) "已显示线路与时延" else "已关闭线路与时延")
                                    },
                                )
                            },
                        )
                    }
                }
                item { SettingGroup("账号", "") }
                item { SettingSection(text = "数据") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "清空最近连接",
                            summary = "清掉地址历史（" + devices.recents().size + " 条），不删设备卡片",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = {
                                devices.clearRecents()
                                onRecentsCleared()
                                toast("已清空最近连接")
                            },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "清除账号会话",
                            summary = account.load()?.let { "已登录 " + it.email + "；清除后需重新登录" }
                                ?: "当前未登录",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = {
                                account.clear()
                                toast("已清除账号会话，下次进账号页需重新登录")
                            },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "清空应用缓存",
                            summary = "当前 " + LogExport.formatSize(cacheBytes) + "（含历史日志包，不动日志本体）",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { confirmClearCache = true },
                        )
                    }
                }

                item { SettingSection(text = "日志") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "日志文件",
                            summary = "当前 " + LogExport.formatSize(logSize),
                            modifier = Modifier.fillMaxWidth(),
                        )
                        SettingDivider()
                        SettingRow(
                            title = "导出日志（zip，含最近 logcat）",
                            summary = "",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = shareBundle,
                        )
                        SettingDivider()
                        SettingRow(
                            title = "保存日志包到「下载」",
                            summary = "直接落到 " + LogExport.DISPLAY_DIR + "，不需要存储权限（Android 10+）",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = saveBundle,
                        )
                        SettingDivider()
                        SettingRow(
                            title = "清空日志",
                            summary = "清空后无法恢复",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = { confirmClear = true },
                        )
                        SettingDivider()
                        SettingRow(
                            title = "日志路径",
                            summary = logPath,
                            modifier = Modifier.fillMaxWidth(),
                            endActions = { SettingAction(text = "复制") },
                            onClick = copyLogPath,
                        )
                    }
                }
                logNote?.let { note ->
                    item {
                        SettingNote(
                            text = note,
                            color = currentSkin().palette().accent,
                            modifier = Modifier.padding(horizontal = OrSpacing.xs),
                        )
                    }
                }

                item { SettingSection(text = "关于") }
                item {
                    SettingCard() {
                        SettingRow(
                            title = "版本",
                            summary = BuildConfig.VERSION_NAME + "（versionCode " + BuildConfig.VERSION_CODE + "）",
                            modifier = Modifier.fillMaxWidth(),
                        )
                        SettingDivider()
                        SettingRow(
                            title = "设备",
                            summary = android.os.Build.MODEL + " / " + android.os.Build.MANUFACTURER,
                            modifier = Modifier.fillMaxWidth(),
                        )
                        SettingDivider()
                        SettingRow(
                            title = "系统",
                            summary = "Android " + android.os.Build.VERSION.RELEASE
                                + "（API " + android.os.Build.VERSION.SDK_INT + "）",
                            modifier = Modifier.fillMaxWidth(),
                        )
                        SettingDivider()
                        SettingRow(
                            title = "协议",
                            summary = "v1 · 视频 AVC/HEVC · 原始帧 · 输入 SendInput",
                            modifier = Modifier.fillMaxWidth(),
                        )
                        SettingDivider()
                        SettingRow(
                            title = "许可证",
                            summary = "AGPL-3.0",
                            modifier = Modifier.fillMaxWidth(),
                        )
                    }
                }

                item {
                    SettingCard() {
                        SettingRow(
                            title = "恢复默认设置",
                            summary = "60 fps · 8 Mbps · 硬解 · TLS 开 · 端口 9700 · 声音开 · 麦克风关 · " +
                                "剪贴板同步开 · 外观跟随系统 · 连接模式配对",
                            modifier = Modifier.fillMaxWidth(),
                            onClick = {
                                defaults = settings.resetToDefaults()
                                presenceUrl = settings.presenceUrl()
                                toast("已恢复默认设置")
                            },
                        )
                    }
                }

                item {
                    SettingNote(
                        text = "设置只影响新开的会话；已经在跑的那一屏请回会话页里单独调整。",
                        modifier = Modifier.padding(horizontal = OrSpacing.xs),
                    )
                }
            }

            // 选择弹窗同样要留在 Scaffold 里，才能挂上弹窗宿主。
            if (pickPresence) {
                PresenceDialog(
                    initial = presenceUrl,
                    onSave = { value ->
                        if (settings.setPresenceUrl(value)) {
                            presenceUrl = settings.presenceUrl()
                            pickPresence = false
                            true
                        } else false
                    },
                    onDismiss = { pickPresence = false },
                )
            }
            ConnectionModeDialog(
                show = pickConnection,
                selected = defaults.connectionMode,
                onPick = {
                    defaults = defaults.copy(connectionMode = it)
                    settings.setConnectionMode(it)
                    toast(
                        if (it == SessionDefaults.CONNECTION_ACCOUNT) {
                            "已切换到账号模式"
                        } else {
                            "已切换到配对模式"
                        },
                    )
                    pickConnection = false
                },
                onDismiss = { pickConnection = false },
            )
            ThemeDialog(
                show = pickTheme,
                selected = theme,
                onPick = {
                    onTheme(it)
                    settings.setTheme(it)
                    toast("已保存")
                    pickTheme = false
                },
                onDismiss = { pickTheme = false },
            )
            SkinDialog(
                show = pickSkin,
                selected = skinMode.value,
                onPick = {
                    // 只写状态：状态 setter 自己写盘，SkinHost 收到新值就地重组换皮。
                    skinMode.value = it
                    pickSkin = false
                },
                onDismiss = { pickSkin = false },
            )
            DecoderDialog(
                show = pickDecoder,
                selected = defaults.decoder,
                onPick = {
                    defaults = defaults.copy(decoder = it)
                    settings.setDecoder(it)
                    toast("已保存")
                    pickDecoder = false
                },
                onDismiss = { pickDecoder = false },
            )
            ConnectRaceDialog(
                show = pickRace,
                selected = defaults.connectRace,
                onPick = { value ->
                    // 先落盘（下次启动仍按它下发），再立刻下发（这一秒开的会话就按新档拨号）。
                    defaults = defaults.copy(connectRace = value)
                    settings.setConnectRace(value)
                    val rc = ConnectRace.apply(value)
                    toast(
                        if (rc == 0) {
                            "已保存：" + SessionDefaults.connectRaceLabel(value)
                        } else {
                            "已保存，但下发失败 rc=" + rc + "（重启 App 后重试）"
                        },
                    )
                    pickRace = false
                },
                onDismiss = { pickRace = false },
            )
            RelayDialog(
                show = pickRelay,
                defaults = defaults,
                onSave = { addr, room, stun, alt ->
                    defaults = defaults.copy(
                        relayAddr = SessionDefaults.normalizeRelayAddr(addr),
                        relayRoom = room.trim(),
                        stunServer = stun.trim(),
                        stunAlt = alt.trim(),
                    )
                    settings.setRelay(addr, room, stun, alt)
                    val rc = RelayConfig.apply(defaults)
                    toast(
                        if (rc == 0) "已保存" else "已保存，但下发失败 rc=" + rc + "（重启 App 后重试）",
                    )
                    pickRelay = false
                },
                onDismiss = { pickRelay = false },
            )
            PunchDialog(
                show = pickPunch,
                entries = defaults.punchExtra,
                onAdd = { value ->
                    val next = defaults.punchExtra + value
                    defaults = defaults.copy(punchExtra = next)
                    settings.setPunchExtra(next)
                    val rc = RelayConfig.apply(defaults)
                    toast(
                        if (rc == 0) {
                            "已添加 " + value
                        } else {
                            "已添加，但下发失败 rc=" + rc + "（重启 App 后重试）"
                        },
                    )
                },
                onRemove = { value ->
                    val next = defaults.punchExtra.filter { it != value }
                    defaults = defaults.copy(punchExtra = next)
                    settings.setPunchExtra(next)
                    RelayConfig.apply(defaults)
                    toast("已删除 " + value)
                },
                // 点条目本身打开类型选择；选完 PunchDialog 仍开着，下面的列表跟着重组刷新。
                onEditNat = { punchEdit = it },
                onDismiss = { pickPunch = false },
            )
            PunchNatDialog(
                target = punchEdit,
                onPick = { kind ->
                    val target = punchEdit
                    if (target != null) {
                        // 就地换后缀：不删不加，位置与其它条目都不动。
                        val next = PunchAddrs.setNat(defaults.punchExtra, target, kind)
                        defaults = defaults.copy(punchExtra = next)
                        settings.setPunchExtra(next)
                        val rc = RelayConfig.apply(defaults)
                        toast(
                            if (rc == 0) {
                                "已改为 " + kind.label
                            } else {
                                "已改为 " + kind.label + "，但下发失败 rc=" + rc
                            },
                        )
                    }
                    punchEdit = null
                },
                onDismiss = { punchEdit = null },
            )
            PortDialog(
                show = pickPort,
                selected = defaults.port,
                onPick = {
                    defaults = defaults.copy(port = it)
                    settings.setPort(it)
                    toast("已保存")
                    pickPort = false
                },
                onDismiss = { pickPort = false },
            )
            SettingDialog(
                show = confirmClear,
                title = "清空日志",
                summary = "当前 " + LogExport.formatSize(logSize),
                onDismissRequest = { confirmClear = false },
                largeScreen = false,
            ) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingNote(text = "清空后不可恢复。需要留档时先「导出到下载」，再清空。")
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                        horizontalArrangement = Arrangement.End,
                    ) {
                        SettingTextButton(text = "取消", onClick = { confirmClear = false })
                        Row(modifier = Modifier.padding(start = OrSpacing.sm)) {
                            SettingPrimaryButton(
                                text = "清空",
                                onClick = {
                                    confirmClear = false
                                    clearLog()
                                },
                            )
                        }
                    }
                }
            }

            SettingDialog(
                show = confirmClearCache,
                title = "清空应用缓存",
                summary = "当前 " + LogExport.formatSize(cacheBytes),
                onDismissRequest = { confirmClearCache = false },
                largeScreen = false,
            ) {
                Column(modifier = Modifier.fillMaxWidth()) {
                    SettingNote(text = "会删掉 cache（含历史日志包）。files 里的日志本体与设置不受影响。")
                    Row(
                        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                        horizontalArrangement = Arrangement.End,
                    ) {
                        SettingTextButton(text = "取消", onClick = { confirmClearCache = false })
                        Row(modifier = Modifier.padding(start = OrSpacing.sm)) {
                            SettingPrimaryButton(
                                text = "清空",
                                onClick = {
                                    confirmClearCache = false
                                    scope.launch {
                                        val freed = withContext(Dispatchers.IO) { LogBundleExport.clearCache(context) }
                                        cacheBytes = LogBundleExport.cacheSize(context)
                                        toast("已清空缓存（释放 " + LogExport.formatSize(freed) + "）")
                                    }
                                },
                            )
                        }
                    }
                }
            }
        }
    }
}

/** 连接模式单选（配对 / 账号）：两个模式共用同一 identity 与设备列表，文案要说清「只换入口不换设备」。 */
@Composable
private fun ConnectionModeDialog(
    show: Boolean,
    selected: String,
    onPick: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val options = listOf(
        SessionDefaults.CONNECTION_PAIR to "配对模式",
        SessionDefaults.CONNECTION_ACCOUNT to "账号模式",
    )
    SettingDialog(
        show = show,
        title = "连接模式",
        onDismissRequest = onDismiss,
        largeScreen = false,
    ) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                options.forEachIndexed { index, (value, label) ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = label,
                        summary = if (value == SessionDefaults.CONNECTION_PAIR) {
                            "扫码或输入连接码"
                        } else {
                            "从账号设备列表连接"
                        },
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (SessionDefaults.normalizeConnectionMode(selected) == value) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(value) },
                    )
                }
            }
            Row(
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                horizontalArrangement = Arrangement.End,
            ) {
                SettingTextButton(text = "取消", onClick = onDismiss)
            }
        }
    }
}

/** 解码方式单选；不复用 ChoiceDialog 是因为那边选项是 Int，这里是字符串常量。 */
@Composable
private fun DecoderDialog(
    show: Boolean,
    selected: String,
    onPick: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val options = listOf(
        SessionDefaults.DECODER_HARDWARE to "硬件解码（默认）",
        SessionDefaults.DECODER_AUTO to "自动回退",
        SessionDefaults.DECODER_SOFTWARE to "软件解码",
    )
    SettingDialog(show = show, title = "解码方式", onDismissRequest = onDismiss, largeScreen = false) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                options.forEachIndexed { index, (value, label) ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = label,
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (SessionDefaults.normalizeDecoder(selected) == value) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(value) },
                    )
                }
            }
        }
    }
}

/** 外观单选：跟随系统 / 深色 / 浅色。 */
@Composable
private fun ThemeDialog(
    show: Boolean,
    selected: String,
    onPick: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val options = listOf(
        SessionDefaults.THEME_SYSTEM to "跟随系统",
        SessionDefaults.THEME_DARK to "深色（适合长时间看画面）",
        SessionDefaults.THEME_LIGHT to "浅色（白天或强光下更清楚）",
    )
    SettingDialog(show = show, title = "外观", onDismissRequest = onDismiss, largeScreen = false) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                options.forEachIndexed { index, (value, label) ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = label,
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (SessionDefaults.normalizeTheme(selected) == value) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(value) },
                    )
                }
            }
        }
    }
}

/** 皮肤单选：Miuix / Material3；写 ui.skin，改完立刻换组件库。 */
@Composable
private fun SkinDialog(
    show: Boolean,
    selected: SkinMode,
    onPick: (SkinMode) -> Unit,
    onDismiss: () -> Unit,
) {
    SettingDialog(show = show, title = "皮肤", onDismissRequest = onDismiss, largeScreen = false) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                SkinMode.entries.forEachIndexed { index, mode ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = mode.label,
                        summary = mode.summary,
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (selected == mode) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(mode) },
                    )
                }
            }
            SettingNote(
                text = "切换立即生效，不用重启。深浅色由上面的「主题」决定，与皮肤无关。",
                modifier = Modifier.padding(top = OrSpacing.sm),
            )
        }
    }
}

/** 连接策略单选：错峰（默认）/ 并行 / 串行；这一层只管画，下发到 Rust 由调用点做。 */
@Composable
private fun ConnectRaceDialog(
    show: Boolean,
    selected: String,
    onPick: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    val options = listOf(
        SessionDefaults.RACE_STAGGER,
        SessionDefaults.RACE_PARALLEL,
        SessionDefaults.RACE_SERIAL,
    )
    val current = SessionDefaults.normalizeConnectRace(selected)
    SettingDialog(
        show = show,
        title = "连接策略",
        summary = "连接码里有多个候选地址时的拨号方式；单地址直连不受影响",
        onDismissRequest = onDismiss,
        largeScreen = false,
    ) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                options.forEachIndexed { index, value ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = SessionDefaults.connectRaceLabel(value),
                        summary = SessionDefaults.connectRaceSummary(value),
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (current == value) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(value) },
                    )
                }
            }
            SettingNote(
                text = "三档都不改变连接码的安全语义：握手后照样核对对端设备指纹。" +
                    "串行只在排障时用，它等价于改动前的逐个拨号。",
                modifier = Modifier.padding(top = OrSpacing.sm),
            )
        }
    }
}


/** 中继一行的说明：没配（只能同一网段）、配了不打洞（全走中继）、配了带 STUN（先试直连）。 */
private fun relaySummary(d: SessionDefaults): String {
    val addr = SessionDefaults.normalizeRelayAddr(d.relayAddr)
    if (addr.isEmpty() || d.relayRoom.isBlank()) {
        return "未设置 · 只能在同一局域网直连（手机走流量时连不上）"
    }
    return if (d.stunServer.isBlank()) {
        addr + " · 房间 " + d.relayRoom + " · 全流量经中继（未配 STUN）"
    } else {
        addr + " · 房间 " + d.relayRoom + " · 先试打洞直连，失败回退中继"
    }
}

@Composable
private fun PresenceDialog(initial: String, onSave: (String) -> Boolean, onDismiss: () -> Unit) {
    var address by remember { mutableStateOf(initial) }
    var invalid by remember { mutableStateOf(false) }
    SettingDialog(
        show = true,
        title = "设备地址服务",
        summary = "换网络后查找已配对设备，留空关闭",
        onDismissRequest = onDismiss,
        largeScreen = false,
    ) {
        Column(Modifier.fillMaxWidth()) {
            SettingInput(
                value = address,
                onValueChange = { address = it; invalid = false },
                label = "https://",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            if (invalid) {
                SettingNote(text = "请输入有效的服务器地址", color = currentSkin().palette().danger)
            }
            Row(Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
                SettingTextButton(text = "取消", onClick = onDismiss)
                Row(Modifier.padding(start = OrSpacing.sm)) {
                    SettingPrimaryButton(text = "保存", onClick = { invalid = !onSave(address) })
                }
            }
        }
    }
}

/** 中继设置：地址 / 房间 / STUN；三个都留空 = 纯直连，只填一半保存时就被拦下。 */
@Composable
private fun RelayDialog(
    show: Boolean,
    defaults: SessionDefaults,
    onSave: (String, String, String, String) -> Unit,
    onDismiss: () -> Unit,
) {
    var addr by remember(defaults.relayAddr) { mutableStateOf(defaults.relayAddr) }
    var room by remember(defaults.relayRoom) { mutableStateOf(defaults.relayRoom) }
    var stun by remember(defaults.stunServer) { mutableStateOf(defaults.stunServer) }
    var alt by remember(defaults.stunAlt) { mutableStateOf(defaults.stunAlt) }
    var error by remember { mutableStateOf<String?>(null) }
    SettingDialog(show = show, title = "中继服务器", onDismissRequest = onDismiss, largeScreen = false) {
        Column(
            modifier = Modifier.fillMaxWidth()
                .verticalScroll(rememberScrollState()),
        ) {
            SettingNote(
                text = "手机走流量、电脑走宽带时直连打不通，需要一台两端都能连上的中继" +
                    "（hrafnspan-relay --listen 0.0.0.0:9802）。中继不解密，画面仍由端到端 TLS 保护。",
            )
            SettingInput(
                value = addr,
                onValueChange = { addr = it.trim(); error = null },
                label = "中继地址 host:port",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
            SettingInput(
                value = room,
                onValueChange = { room = it.trim(); error = null },
                label = "房间名（两端必须一致）",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
            SettingInput(
                value = stun,
                onValueChange = { stun = it.trim() },
                label = "STUN 服务器（端口默认 3478，留空 = 不打洞）",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
            SettingInput(
                value = alt,
                onValueChange = { alt = it.trim() },
                label = "备用 STUN（端口默认 3478，可留空）",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
            error?.let {
                SettingNote(
                    text = it,
                    color = currentSkin().palette().danger,
                    modifier = Modifier.padding(top = OrSpacing.xs),
                )
            }
            Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
                SettingTextButton(text = "取消", onClick = onDismiss)
                Row(modifier = Modifier.padding(start = OrSpacing.sm)) {
                    SettingPrimaryButton(
                        text = "保存",
                        onClick = {
                            val a = SessionDefaults.normalizeRelayAddr(addr)
                            when {
                                a.isEmpty() && room.isBlank() -> onSave("", "", stun, alt)
                                a.isEmpty() -> error = "填了房间名就要给中继地址"
                                room.isBlank() -> error = "填了中继地址就要给房间名（两端必须一致）"
                                !a.contains(':') -> error = "地址要带端口，例如 1.2.3.4:9802"
                                else -> onSave(a, room, stun, alt)
                            }
                        },
                    )
                }
            }
        }
    }
}

/** 「额外出口 IP」：逐条列出 + 删除，底部输入框校验后追加；只收 IP（端口由 Rust 按 STUN 同族映射补齐）。
 *  点条目本身打开 NAT 类型弹窗；校验统一走 PunchAddrs.add，避免读盘与输入两套规则漂移。 */
@Composable
private fun PunchDialog(
    show: Boolean,
    entries: List<String>,
    onAdd: (String) -> Unit,
    onRemove: (String) -> Unit,
    onEditNat: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    // 以 show 为 key：每次重新打开都从空输入框开始，不残留上一次的错误提示。
    var text by remember(show) { mutableStateOf("") }
    var error by remember(show) { mutableStateOf<String?>(null) }
    // 每条出口自带 NAT 类型：NAT4 的端口随目的变化，程序只公布预测端口。
    var nat by remember(show) { mutableStateOf(PunchAddrs.NatType.AUTO) }
    SettingDialog(
        show = show,
        title = "本机其他公网 IP",
        summary = "填写本机公网 IP，并选择 NAT 类型。无需端口，最多 " + PunchAddrs.MAX_ENTRIES + " 条",
        onDismissRequest = onDismiss,
        largeScreen = false,
    ) {
        Column(
            modifier = Modifier.fillMaxWidth()
                .verticalScroll(rememberScrollState()),
        ) {
            SettingCard() {
                if (entries.isEmpty()) {
                    SettingRow(
                        title = "还没有额外出口",
                        summary = "单出口网络不需要填：自动候选已经够用",
                        modifier = Modifier.fillMaxWidth(),
                    )
                } else {
                    entries.forEachIndexed { index, addr ->
                        if (index > 0) SettingDivider()
                        val kind = PunchAddrs.entryNat(addr)
                        SettingRow(
                            title = PunchAddrs.entryIp(addr) + "（" + kind.label + "）",
                            summary = kind.hint + " · 点这里改类型",
                            modifier = Modifier.fillMaxWidth(),
                            endActions = {
                                // 「删除」自己吃掉点击，不会顺带弹出改类型（按钮命中优先于外层 onClick）。
                                SettingTextButton(text = "删除", onClick = { onRemove(addr) })
                            },
                            onClick = { onEditNat(addr) },
                        )
                    }
                }
            }
            SettingSection(text = "这个出口前面的 NAT")
            SettingCard() {
                PunchAddrs.NatType.entries.forEachIndexed { index, kind ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = kind.label,
                        summary = kind.hint,
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (nat == kind) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { nat = kind },
                    )
                }
            }
            SettingInput(
                value = text,
                onValueChange = {
                    text = it.trim()
                    error = null
                },
                label = "IP（例如 203.0.113.7 或 2001:db8::1）",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
            error?.let {
                SettingNote(
                    text = it,
                    color = currentSkin().palette().danger,
                    modifier = Modifier.padding(top = OrSpacing.xs),
                )
            }
            Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
                SettingTextButton(text = "关闭", onClick = onDismiss)
                Row(modifier = Modifier.padding(start = OrSpacing.sm)) {
                    SettingPrimaryButton(
                        text = "添加",
                        onClick = {
                            when (val checked = PunchAddrs.add(entries, text, nat)) {
                                is PunchAddrs.Check.Bad -> error = checked.message
                                is PunchAddrs.Check.Ok -> {
                                    error = null
                                    text = ""
                                    nat = PunchAddrs.NatType.AUTO
                                    onAdd(checked.value)
                                }
                            }
                        },
                    )
                }
            }
        }
    }
}

/** 改一条已有出口的 NAT 类型；单选行文案取 PunchAddrs.NatType.label/hint，与添加时共用同一份字符串。 */
@Composable
private fun PunchNatDialog(
    target: String?,
    onPick: (PunchAddrs.NatType) -> Unit,
    onDismiss: () -> Unit,
) {
    val ip = PunchAddrs.entryIp(target)
    val current = PunchAddrs.entryNat(target)
    SettingDialog(
        show = target != null,
        title = "改 NAT 类型",
        summary = if (ip.isEmpty()) "" else ip + " · 选完立即生效，顺序不变",
        onDismissRequest = onDismiss,
        largeScreen = false,
    ) {
        Column(
            modifier = Modifier.fillMaxWidth()
                .verticalScroll(rememberScrollState()),
        ) {
            SettingCard() {
                PunchAddrs.NatType.entries.forEachIndexed { index, kind ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = kind.label,
                        summary = kind.hint,
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (current == kind) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(kind) },
                    )
                }
            }
            Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
                SettingTextButton(text = "取消", onClick = onDismiss)
            }
        }
    }
}

/** 默认端口：常用端口一键选也可手填；默认 9700（与冒烟脚本、入口页提示一致）。 */
@Composable
private fun PortDialog(
    show: Boolean,
    selected: Int,
    onPick: (Int) -> Unit,
    onDismiss: () -> Unit,
) {
    var text by remember(selected) { mutableStateOf(selected.toString()) }
    var error by remember(selected) { mutableStateOf<String?>(null) }
    val presets = listOf(9700, 9500, 9443, 8443)
    SettingDialog(show = show, title = "默认端口", onDismissRequest = onDismiss, largeScreen = false) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                presets.forEachIndexed { index, port ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = port.toString() + if (port == SessionDefaults.DEFAULT_PORT) "（默认）" else "",
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (SessionDefaults.normalizePort(selected) == port) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(port) },
                    )
                }
            }
            SettingInput(
                value = text,
                onValueChange = {
                    text = it.filter { c -> c.isDigit() }.take(5)
                    error = null
                },
                label = "自定义端口 1-65535",
                useLabelAsPlaceholder = true,
                singleLine = true,
                modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
            )
            error?.let {
                SettingNote(
                    text = it,
                    color = currentSkin().palette().danger,
                    modifier = Modifier.padding(top = OrSpacing.xs),
                )
            }
            Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
                SettingTextButton(text = "取消", onClick = onDismiss)
                Row(modifier = Modifier.padding(start = OrSpacing.sm)) {
                    SettingPrimaryButton(
                        text = "保存",
                        onClick = {
                            val port = text.toIntOrNull()
                            if (port == null || port !in SessionDefaults.MIN_PORT..SessionDefaults.MAX_PORT) {
                                error = "端口要在 1-65535 之间"
                            } else {
                                onPick(port)
                            }
                        },
                    )
                }
            }
        }
    }
}

/** 单选弹窗：帧率/码率共用，选中项用对勾标出来。 */
@Composable
private fun ChoiceDialog(
    show: Boolean,
    title: String,
    options: List<Int>,
    selected: Int,
    label: (Int) -> String,
    onPick: (Int) -> Unit,
    onDismiss: () -> Unit,
) {
    // 同上：大屏判定下 Miuix 会把弹窗限高到窗口 2/3，横屏手机选项一多就裁掉底部，这里走底部弹出。
    SettingDialog(show = show, title = title, onDismissRequest = onDismiss, largeScreen = false) {
        Column(modifier = Modifier.fillMaxWidth()) {
            SettingCard() {
                options.forEachIndexed { index, option ->
                    if (index > 0) SettingDivider()
                    SettingRow(
                        title = label(option),
                        modifier = Modifier.fillMaxWidth(),
                        endActions = {
                            if (option == selected) {
                                SettingAction(text = "已选")
                            }
                        },
                        onClick = { onPick(option) },
                    )
                }
            }
            Row(modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md), horizontalArrangement = Arrangement.End) {
                SettingTextButton(text = "取消", onClick = onDismiss)
            }
        }
    }
}
// ---- 皮肤原语薄封装：设置页不直连 Miuix，换肤跟着变，行高/分隔线/强调色只剩皮肤一个来源 ----

/** 分组标题：等同设备页的 SectionHeader。 */
@Composable
private fun SettingSection(text: String) {
    currentSkin().SectionTitle(text = text, hint = "", modifier = Modifier.fillMaxWidth())
}

@Composable
private fun SettingGroup(text: String, hint: String) {
    // 一级分组也用 Miuix 的 SmallTitle（小号、次要色）：主色大标题一屏五个会跟正文抢注意力。
    currentSkin().SectionTitle(text = text, hint = hint, modifier = Modifier.fillMaxWidth())
}

/** 成组卡片：整宽、不可点（点击意图在各行上）。 */
@Composable
private fun SettingCard(content: @Composable ColumnScope.() -> Unit) {
    currentSkin().Card(
        modifier = Modifier.fillMaxWidth(),
        onClick = null,
        onLongClick = null,
        content = content,
    )
}

/** 行间分隔线：宽度交给皮肤，不写死内边距。 */
@Composable
private fun SettingDivider() {
    currentSkin().Divider(modifier = Modifier.fillMaxWidth())
}

/** 列表行：标题 + 摘要 + 尾部槽位。参数名沿用旧 BasicComponent 写法，调用点无需改写。 */
@Composable
private fun SettingRow(
    title: String,
    summary: String = "",
    modifier: Modifier = Modifier.fillMaxWidth(),
    endActions: (@Composable () -> Unit)? = null,
    onClick: (() -> Unit)? = null,
) {
    currentSkin().ListItem(
        title = title,
        summary = summary,
        modifier = modifier,
        leading = null,
        trailing = endActions,
        onClick = onClick,
    )
}

/** 行尾开关：尺寸与强调色由皮肤统一给，深色下与主色同源。 */
@Composable
private fun SettingSwitch(checked: Boolean, onCheckedChange: (Boolean) -> Unit) {
    currentSkin().Switch(
        checked = checked,
        onCheckedChange = onCheckedChange,
        modifier = Modifier,
        enabled = true,
    )
}

/** 行尾动作文字（切换/展开/收起/复制/已选）：统一强调色，和下拉选中态同一个色。 */
@Composable
private fun SettingAction(text: String) {
    val skin = currentSkin()
    skin.Label(text = text, role = TextRole.CAPTION, color = skin.palette().accent, modifier = Modifier)
}

/** 说明文字：次要色；需要时由调用方给 danger/accent。 */
@Composable
private fun SettingNote(text: String, modifier: Modifier = Modifier, color: Color? = null) {
    val skin = currentSkin()
    skin.Label(
        text = text,
        role = TextRole.CAPTION,
        color = color ?: skin.palette().muted,
        modifier = modifier,
    )
}

/** 文本按钮：取消/关闭/删除一类。 */
@Composable
private fun SettingTextButton(text: String, onClick: () -> Unit) {
    currentSkin().TextButton(text = text, onClick = onClick, modifier = Modifier)
}

/** 主按钮：弹窗底部保存/清空/添加。 */
@Composable
private fun SettingPrimaryButton(text: String, onClick: () -> Unit) {
    currentSkin().PrimaryButton(text = text, onClick = onClick, modifier = Modifier, enabled = true)
}

/** 输入框：KeyboardOptions 换成皮肤认识的 keyboardType，useLabelAsPlaceholder 保留。 */
@Suppress("UNUSED_PARAMETER")
@Composable
private fun SettingInput(
    value: String,
    onValueChange: (String) -> Unit,
    label: String,
    useLabelAsPlaceholder: Boolean = true,
    singleLine: Boolean = true,
    modifier: Modifier = Modifier.fillMaxWidth(),
    keyboardType: KeyboardType = KeyboardType.Text,
) {
    currentSkin().InputField(
        value = value,
        onValueChange = onValueChange,
        label = label,
        singleLine = singleLine,
        keyboardType = keyboardType,
        modifier = modifier,
    )
}

/** 弹窗：参数名沿用旧 OverlayDialog 写法；largeScreen 由皮肤决定形态（这里是底部弹出）。 */
@Suppress("UNUSED_PARAMETER")
@Composable
private fun SettingDialog(
    show: Boolean,
    title: String,
    summary: String = "",
    onDismissRequest: () -> Unit,
    largeScreen: Boolean = false,
    content: @Composable ColumnScope.() -> Unit,
) {
    currentSkin().Dialog(
        show = show,
        title = title,
        summary = summary,
        onDismiss = onDismissRequest,
        content = content,
    )
}
