package com.hrafnspan.mobile

import android.app.Activity
import android.content.Context
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import androidx.core.view.WindowCompat
import top.yukonga.miuix.kmp.basic.Button
import top.yukonga.miuix.kmp.basic.ButtonDefaults
import top.yukonga.miuix.kmp.basic.Card
import top.yukonga.miuix.kmp.basic.Scaffold
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.basic.TextButton
import top.yukonga.miuix.kmp.basic.TextField
import top.yukonga.miuix.kmp.theme.MiuixTheme
import top.yukonga.miuix.kmp.theme.darkColorScheme
import top.yukonga.miuix.kmp.theme.lightColorScheme

/** 被控端（实验）页：让电脑连上来看本机屏幕并把鼠标注入进来。授权流程必须由 Activity 发起；真正的采集、编码、监听全在 [HostService] 里，所以转屏/退到后台不会打断被控。页面上要能验收：配对码、监听端口、fps/码率、已注入次数，以及「收到 (x,y) → 换算 (X,Y)」的逐条调试日志。 */
class HostActivity : ComponentActivity() {

    private lateinit var projectionManager: MediaProjectionManager

    private var pendingPort = HostService.DEFAULT_PORT
    private var pendingNoAuth = false

    private val consent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            val (width, height) = screenSize()
            HostService.start(this, result.resultCode, data, width, height, pendingPort, pendingNoAuth)
        } else {
            HostState.update {
                it.copy(phase = HostPhase.IDLE, message = "已取消录屏授权，未开始被控")
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        projectionManager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val settings = SettingsStore(SharedPrefsStore(getSharedPreferences(HomeActivity.PREFS_NAME, Context.MODE_PRIVATE)))
        HostState.update { it.copy(port = loadPort(this), inputReady = RemoteInputService.connected) }
        setContent {
            var themeMode by remember { mutableStateOf(settings.load().theme) }
            val dark = when (themeMode) {
                SessionDefaults.THEME_DARK -> true
                SessionDefaults.THEME_LIGHT -> false
                else -> isSystemInDarkTheme()
            }
            val colors = remember(dark) { if (dark) darkColorScheme() else lightColorScheme() }
            MiuixTheme(colors = colors) {
                WindowCompat.getInsetsController(window, window.decorView).apply {
                    isAppearanceLightStatusBars = !dark
                    isAppearanceLightNavigationBars = !dark
                }
                val state by HostState.state.collectAsState()
                HostScreen(
                    state = state,
                    onStart = { port, noAuth ->
                        pendingPort = port
                        pendingNoAuth = noAuth
                        savePort(this, port)
                        consent.launch(projectionManager.createScreenCaptureIntent())
                    },
                    onStop = { HostService.stop(this) },
                    onOpenAccessibility = { RemoteInputService.openSettings(this) },
                    onClearLog = { HostState.clearLog() },
                    onPort = { port -> HostState.update { it.copy(port = port) } },
                    onBack = { finish() },
                )
            }
        }
    }

    private fun screenSize(): Pair<Int, Int> {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val bounds = windowManager.currentWindowMetrics.bounds
            return Pair(bounds.width(), bounds.height())
        }
        val metrics = resources.displayMetrics
        return Pair(metrics.widthPixels, metrics.heightPixels)
    }

    companion object {
        private const val PREFS = "hrafnspan_host"
        private const val KEY_PORT = "port"

        fun loadPort(context: Context): Int {
            val value = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)
                .getInt(KEY_PORT, HostLogic.DEFAULT_PORT)
            return if (value in HostLogic.MIN_PORT..HostLogic.MAX_PORT) value else HostLogic.DEFAULT_PORT
        }

        private fun savePort(context: Context, port: Int) {
            context.getSharedPreferences(PREFS, Context.MODE_PRIVATE).edit().putInt(KEY_PORT, port).apply()
        }
    }
}

@Composable
private fun HostScreen(
    state: HostUiState,
    onStart: (Int, Boolean) -> Unit,
    onStop: () -> Unit,
    onOpenAccessibility: () -> Unit,
    onClearLog: () -> Unit,
    onPort: (Int) -> Unit,
    onBack: () -> Unit,
) {
    BackHandler { onBack() }
    var portText by remember {
        mutableStateOf(if (state.port > 0) state.port.toString() else HostLogic.DEFAULT_PORT.toString())
    }
    var noAuth by remember { mutableStateOf(false) }
    val port = HostLogic.parsePort(portText)
    val portOk = port != null
    Scaffold(
        topBar = {
            SmallTopAppBar(
                title = "被控端",
                subtitle = "电脑连上来 → 看本机屏幕 + 注入鼠标",
                navigationIcon = { TextButton(text = "返回", onClick = onBack) },
            )
        },
    ) { inner ->
        Box(
            modifier = Modifier
                .padding(inner)
                .fillMaxSize()
                .background(MiuixTheme.colorScheme.background),
        ) {
            Column(
                modifier = Modifier
                    .fillMaxSize()
                    .verticalScroll(rememberScrollState())
                    .padding(PaddingValues(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 24.dp)),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(text = phaseLabel(state.phase), style = MiuixTheme.textStyles.title2)
                        if (state.pairCode.isNotEmpty() && !state.noAuth) {
                            Text(text = "配对码 " + state.pairCode, style = MiuixTheme.textStyles.title2)
                        }
                        Text(
                            text = "监听端口 " + state.port + " · " + state.width + "x" + state.height,
                            style = MiuixTheme.textStyles.body2,
                        )
                        Text(
                            text = "编码 " + state.frames + " 帧 · " + String.format("%.1f", state.fps) +
                                " fps · " + String.format("%.2f", state.mbps) + " Mbps · 丢帧 " + state.dropped,
                            style = MiuixTheme.textStyles.body2,
                        )
                        Text(
                            text = "控制端 " + state.clients + " 条 · 已注入 " + state.injected + " 次",
                            style = MiuixTheme.textStyles.body2,
                        )
                        if (state.screenOff) {
                            Text(
                                text = "屏幕已锁定：系统暂停镜像，解锁后自动恢复（不假装还在推流）",
                                style = MiuixTheme.textStyles.body2,
                            )
                        }
                        Spacer(modifier = Modifier.height(4.dp))
                        Text(text = state.message, style = MiuixTheme.textStyles.body2)
                    }
                }

                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(text = "启动参数", style = MiuixTheme.textStyles.title3)
                        TextField(
                            value = portText,
                            onValueChange = { text ->
                                portText = HostLogic.sanitizePortInput(text)
                                HostLogic.parsePort(portText)?.let { onPort(it) }
                            },
                            label = "监听端口 1-65535（默认 9710）",
                            useLabelAsPlaceholder = true,
                            singleLine = true,
                            modifier = Modifier.fillMaxWidth(),
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            top.yukonga.miuix.kmp.basic.Switch(
                                checked = noAuth,
                                onCheckedChange = { noAuth = it },
                                enabled = !state.running,
                            )
                            Spacer(modifier = Modifier.width(10.dp))
                            Text(text = "跳过配对码校验", style = MiuixTheme.textStyles.body2)
                        }
                        if (noAuth) {
                            Text(
                                text = "不安全：任何能连上本机端口的电脑都能看到屏幕、操作鼠标和键盘。请只在可信网络里打开。",
                                style = MiuixTheme.textStyles.footnote1,
                                color = MiuixTheme.colorScheme.error,
                            )
                        }
                        if (!portOk) {
                            Text(
                                text = "端口要在 1-65535 之间",
                                style = MiuixTheme.textStyles.footnote1,
                                color = MiuixTheme.colorScheme.error,
                            )
                        }
                        Row(modifier = Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                            Button(
                                onClick = { if (portOk) onStart(port!!, noAuth) },
                                enabled = !state.running && portOk,
                                colors = ButtonDefaults.buttonColorsPrimary(),
                            ) {
                                Text("开始被控")
                            }
                            Spacer(modifier = Modifier.width(12.dp))
                            Button(onClick = onStop, enabled = state.running) {
                                Text("停止")
                            }
                        }
                    }
                }

                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(text = "输入注入", style = MiuixTheme.textStyles.title3)
                        Text(
                            text = if (state.inputReady) {
                                "无障碍服务已开启：鼠标点击/拖动/滚轮会注入到本机屏幕"
                            } else {
                                "还没有开启无障碍服务：能看屏幕，但鼠标点了没反应"
                            },
                            style = MiuixTheme.textStyles.body2,
                        )
                        Text(
                            text = "为什么需要无障碍：普通应用没有注入输入的权限，只有无障碍服务是" +
                                "「用户点一下同意就能用」的路径；它不读取屏幕内容，只下发手势。",
                            style = MiuixTheme.textStyles.footnote1,
                        )
                        Text(
                            text = "M5 边界：只注入触摸（点击/拖动/滚轮）与返回键；键盘文字、其他按键、" +
                                "音频上行都不支持。",
                            style = MiuixTheme.textStyles.footnote1,
                        )
                        Row(modifier = Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                            Button(onClick = onOpenAccessibility, enabled = !state.inputReady) {
                                Text("去开启无障碍")
                            }
                            Spacer(modifier = Modifier.width(12.dp))
                            TextButton(text = "清空日志", onClick = onClearLog)
                        }
                    }
                }

                if (state.logLines.isNotEmpty()) {
                    Card(modifier = Modifier.fillMaxWidth()) {
                        Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(text = "运行日志", style = MiuixTheme.textStyles.title3)
                            state.logLines.forEach { line ->
                                Text(text = line, style = MiuixTheme.textStyles.footnote1)
                            }
                        }
                    }
                }
            }
        }
    }
}

private fun phaseLabel(phase: HostPhase): String = when (phase) {
    HostPhase.IDLE -> "未启动"
    HostPhase.LISTENING -> "监听中：等电脑连接"
    HostPhase.STREAMING -> "推流中"
    HostPhase.ERROR -> "出错"
}
