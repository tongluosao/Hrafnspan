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
import androidx.compose.foundation.Canvas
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
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.unit.dp
import kotlin.random.Random
import androidx.core.view.WindowCompat
import top.yukonga.miuix.kmp.basic.Button
import top.yukonga.miuix.kmp.basic.ButtonDefaults
import top.yukonga.miuix.kmp.basic.Card
import top.yukonga.miuix.kmp.basic.Scaffold
import top.yukonga.miuix.kmp.basic.SmallTopAppBar
import top.yukonga.miuix.kmp.basic.Text
import top.yukonga.miuix.kmp.basic.TextButton
import top.yukonga.miuix.kmp.theme.MiuixTheme
import top.yukonga.miuix.kmp.theme.darkColorScheme
import top.yukonga.miuix.kmp.theme.lightColorScheme

/** 屏幕共享（实验）页：请求 MediaProjection 授权，交给前台服务采集+编码，页面只显示统计。授权对话框必须由 Activity 发起；采集与页面生命周期解耦后，转屏/退到后台都不会打断 30 秒的本地验证。 */
class ScreenCaptureActivity : ComponentActivity() {

    private lateinit var projectionManager: MediaProjectionManager

    private val consent = registerForActivityResult(ActivityResultContracts.StartActivityForResult()) { result ->
        val data = result.data
        if (result.resultCode == Activity.RESULT_OK && data != null) {
            val (width, height) = screenSize()
            ScreenCaptureService.start(this, result.resultCode, data, width, height)
        } else {
            ScreenCaptureState.update {
                it.copy(phase = CapturePhase.IDLE, message = "已取消录屏授权，未开始采集")
            }
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        projectionManager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        val settings = SettingsStore(SharedPrefsStore(getSharedPreferences(HomeActivity.PREFS_NAME, Context.MODE_PRIVATE)))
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
                val state by ScreenCaptureState.state.collectAsState()
                var pattern by remember { mutableStateOf(false) }
                if (pattern) {
                    TestPatternScreen(
                        state = state,
                        onHide = { pattern = false },
                        onStop = {
                            ScreenCaptureService.stop(this)
                            pattern = false
                        },
                    )
                } else {
                    ScreenCaptureScreen(
                        state = state,
                        onStart = { consent.launch(projectionManager.createScreenCaptureIntent()) },
                        onStop = { ScreenCaptureService.stop(this) },
                        onPattern = { pattern = true },
                        onBack = { finish() },
                    )
                }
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
}

@Composable
private fun ScreenCaptureScreen(
    state: ScreenCaptureUiState,
    onStart: () -> Unit,
    onStop: () -> Unit,
    onPattern: () -> Unit,
    onBack: () -> Unit,
) {
    BackHandler { onBack() }
    Scaffold(
        topBar = {
            SmallTopAppBar(
                title = "屏幕共享",
                subtitle = "本机采集 → AVC → 私有文件",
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
                        Text(text = state.statsLine, style = MiuixTheme.textStyles.body1)
                        Text(
                            text = state.firstFrameLine + " · 关键帧 " + state.keyFrames +
                                " · 已运行 " + (state.elapsedMs / 1000) + " 秒",
                            style = MiuixTheme.textStyles.body2,
                        )
                        if (state.screenOff) {
                            Text(text = "屏幕已锁定：采集可能暂停，解锁后继续", style = MiuixTheme.textStyles.body2)
                        }
                        Spacer(modifier = Modifier.height(4.dp))
                        Text(text = state.message, style = MiuixTheme.textStyles.body2)
                    }
                }

                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(text = "目标参数", style = MiuixTheme.textStyles.title3)
                        Text(
                            text = "AVC · 30 fps · 8 Mbps · 关键帧 2 秒 · 最多 30 秒自动停止",
                            style = MiuixTheme.textStyles.body2,
                        )
                        Text(
                            text = "文件：" + (state.filePath.ifBlank { "授权后创建 screen-test.h264" }),
                            style = MiuixTheme.textStyles.body2,
                        )
                        Text(
                            text = "大小：" + ScreenCaptureConfig.megaBytes(state.fileBytes) + " MB" +
                                " · 编码输出 " + ScreenCaptureConfig.megaBytes(state.bytes) + " MB",
                            style = MiuixTheme.textStyles.body2,
                        )
                        Row(modifier = Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                            Button(
                                onClick = onStart,
                                enabled = !state.running,
                                colors = ButtonDefaults.buttonColorsPrimary(),
                            ) {
                                Text("开始共享")
                            }
                            Spacer(modifier = Modifier.width(12.dp))
                            Button(onClick = onStop, enabled = state.running) {
                                Text("停止")
                            }
                            if (BuildConfig.DEBUG) {
                                Spacer(modifier = Modifier.width(8.dp))
                                TextButton(text = "测试图案", onClick = onPattern)
                            }
                        }
                    }
                }

                Card(modifier = Modifier.fillMaxWidth()) {
                    Column(modifier = Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(text = "这一步只验证采集与编码", style = MiuixTheme.textStyles.title3)
                        Text(
                            text = "画面只在本机编码并写入应用私有目录，不连接电脑、不会上传。停止后可以 adb pull " +
                                "该文件，用 AVC 解析检查 SPS/PPS/IDR、帧数与码率。",
                            style = MiuixTheme.textStyles.body2,
                        )
                        Text(
                            text = "每次开始都要重新授权：Android 14+ 的录屏令牌一次性有效。锁屏会暂停画面，解屏继续。",
                            style = MiuixTheme.textStyles.body2,
                        )
                    }
                }
            }
        }
    }
}

private fun phaseLabel(phase: CapturePhase): String = when (phase) {
    CapturePhase.IDLE -> "未开始"
    CapturePhase.RUNNING -> "共享中"
    CapturePhase.STOPPED -> "已停止"
    CapturePhase.ERROR -> "出错了"
}
/** 调试用全屏噪声：只用来验证「高动态画面下编码器能跑满码率」——真机上切到别的应用后，后台采集帧率会被系统压低，所以必须在自己的前台页里制造画面变化；只在 debug 构建里能点到。 */
@Composable
private fun TestPatternScreen(
    state: ScreenCaptureUiState,
    onHide: () -> Unit,
    onStop: () -> Unit,
) {
    var tick by remember { mutableIntStateOf(0) }
    LaunchedEffect(Unit) {
        while (true) {
            androidx.compose.runtime.withFrameNanos { tick++ }
        }
    }
    Box(modifier = Modifier.fillMaxSize().background(Color.Black)) {
        Canvas(modifier = Modifier.fillMaxSize()) {
            // 整屏都被随机色条覆盖：每个像素都在变，编码器才有足够的熵跑满码率；24 条 rect 的绘制成本很低，不会把 Compose 自己拖到十几帧。
            val rnd = Random(tick)
            val band = size.height / 24f
            for (i in 0..23) {
                val color = Color(0xFF000000.toInt() or rnd.nextInt(0x1000000))
                drawRect(
                    color = color,
                    topLeft = Offset(0f, i * band),
                    size = Size(size.width, band + 1f),
                )
            }
        }
        Column(
            modifier = Modifier
                .align(Alignment.TopStart)
                .padding(12.dp)
                .background(Color.Black.copy(alpha = 0.55f))
                .padding(10.dp),
        ) {
            Text(text = state.statsLine, style = MiuixTheme.textStyles.body2, color = Color.White)
            Text(
                text = state.firstFrameLine + " · 关键帧 " + state.keyFrames,
                style = MiuixTheme.textStyles.body2,
                color = Color.White,
            )
            Row {
                TextButton(text = "回控制页", onClick = onHide)
                TextButton(text = "停止", onClick = onStop)
            }
        }
    }
}

