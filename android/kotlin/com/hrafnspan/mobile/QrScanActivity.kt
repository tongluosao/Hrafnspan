package com.hrafnspan.mobile

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.graphics.BitmapFactory
import android.net.Uri
import android.os.Bundle
import android.provider.Settings
import android.util.Log
import android.util.Size
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.Camera
import androidx.camera.core.CameraSelector
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.ImageProxy
import androidx.camera.core.Preview
import androidx.camera.core.resolutionselector.ResolutionSelector
import androidx.camera.core.resolutionselector.ResolutionStrategy
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.content.ContextCompat
import java.io.File
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean

/** 扫码连接页：相机 Y 平面 / PNG 像素 → [QrDecoder]（zxing）→ [QrPayload] → setResult 给入口页，走已有的连接码路径（LinkCodes.parse → SessionRequest.linkcode → Rust connectCode）。
 *  Android 侧只做「前缀 + 清洗」：CRC、60 秒时限与重放缓存都在 Rust，这里预先 parse 一次会白占重放额度。qrFile 入口（adb --es qrFile）不开相机、走同一条链路。 */
class QrScanActivity : ComponentActivity() {

    /** 页面底部的一行提示：识别成功/失败都写这里，不弹 Toast（扫码时手是腾不出来的）。 */
    private var status by mutableStateOf("把被控端的二维码放进框里")

    /** 权限被拒：换成说明面板，永远留着「去设置」与返回两条出口。 */
    private var permissionDenied by mutableStateOf(false)

    /** 相机起不来时的原因（无摄像头/被别的应用占用），同样给一条退路。 */
    private var cameraError by mutableStateOf<String?>(null)

    private var torchAvailable by mutableStateOf(false)
    private var torchOn by mutableStateOf(false)

    /** 权限到手才置真：它同时是「画预览」与「绑相机」的开关。 */
    private var cameraArmed by mutableStateOf(false)

    /** qrFile 模式：不开相机、不申请权限。 */
    private var fileMode = false

    /** 已经识别出码并准备返回：后续帧全部丢弃，避免重复回调。 */
    private var delivered = false

    /** 相机只绑一次：权限回调与重组都可能再次触发绑定，重复绑定会多出一个分析线程。 */
    private var cameraBinding = false

    private lateinit var previewView: PreviewView
    private var cameraProvider: ProcessCameraProvider? = null
    private var boundCamera: Camera? = null
    private var analyzer: ExecutorService? = null

    /** 解码串行化：分析线程每帧都会来，同一时刻只允许一个解码在跑。 */
    private val decoding = AtomicBoolean(false)

    /** 上一帧解码的时间：满速解码纯属浪费电，150 ms 一帧已经足够快。 */
    private var lastDecodeAt = 0L

    private val permissionLauncher =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            if (granted) {
                permissionDenied = false
                cameraArmed = true
            } else {
                permissionDenied = true
                status = "没有相机权限，扫不了码"
                Log.w(TAG, "相机权限被拒绝")
            }
        }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // adb 入口：--es qrFile（绝对路径，或相对 filesDir——与 MainActivity 的 sendFile/sendTree 同一套约定）
        val qrFile = intent.getStringExtra(EXTRA_QR_FILE)
        fileMode = !qrFile.isNullOrBlank()

        previewView = PreviewView(this).apply {
            implementationMode = PreviewView.ImplementationMode.COMPATIBLE
            scaleType = PreviewView.ScaleType.FILL_CENTER
        }
        Log.i(TAG, "扫码页启动 qrFile=" + (qrFile ?: "no"))

        if (fileMode) {
            decodeFile(qrFile!!)
        }

        setContent {
            LaunchedEffect(Unit) {
                if (!fileMode) askCameraPermission()
            }
            LaunchedEffect(cameraArmed) {
                if (cameraArmed && !fileMode) bindCamera()
            }
            QrScanScreen(
                status = status,
                showsPreview = cameraArmed && !fileMode,
                showsFrame = cameraArmed && !fileMode,
                permissionDenied = permissionDenied,
                cameraError = cameraError,
                torchAvailable = torchAvailable,
                torchOn = torchOn,
                preview = previewView,
                onTorch = { toggleTorch() },
                onRequestPermission = { askCameraPermission() },
                onOpenSettings = { openAppSettings() },
                onBack = { finish() },
            )
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        // 分析线程必须显式收掉：它持有 Activity 的引用，泄漏了会在后台一直解码。
        analyzer?.shutdown()
        analyzer = null
        cameraProvider?.unbindAll()
        cameraProvider = null
        boundCamera = null
    }

    // ---------------- 权限与相机 ----------------

    private fun askCameraPermission() {
        if (ContextCompat.checkSelfPermission(this, Manifest.permission.CAMERA) ==
            PackageManager.PERMISSION_GRANTED
        ) {
            permissionDenied = false
            cameraArmed = true
        } else {
            permissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    private fun bindCamera() {
        if (cameraBinding) return
        cameraBinding = true
        val future = ProcessCameraProvider.getInstance(this)
        future.addListener({
            val provider = try {
                future.get()
            } catch (e: Exception) {
                Log.w(TAG, "相机服务不可用", e)
                cameraError = "相机服务不可用（" + (e.message ?: "未知原因") + "）"
                cameraBinding = false
                return@addListener
            }
            cameraProvider = provider

            val preview = Preview.Builder().build()
            preview.setSurfaceProvider(previewView.surfaceProvider)

            // 720p 就够：二维码解的是模块不是细节；满屏 1080p 上纯软件 zxing 会明显掉帧。
            val resolution = ResolutionSelector.Builder()
                .setResolutionStrategy(
                    ResolutionStrategy(
                        Size(1280, 720),
                        ResolutionStrategy.FALLBACK_RULE_CLOSEST_HIGHER_THEN_LOWER,
                    )
                )
                .build()
            val analysis = ImageAnalysis.Builder()
                .setResolutionSelector(resolution)
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()
            analyzer?.shutdown()
            analyzer = Executors.newSingleThreadExecutor().also { pool ->
                analysis.setAnalyzer(pool) { image -> analyze(image) }
            }

            // 后置优先：扫被控端屏幕时用它；没有后置（少数平板）才退前置。
            val useBack = provider.hasCamera(CameraSelector.DEFAULT_BACK_CAMERA)
            val selector = if (useBack) CameraSelector.DEFAULT_BACK_CAMERA else CameraSelector.DEFAULT_FRONT_CAMERA
            try {
                provider.unbindAll()
                val camera = provider.bindToLifecycle(this, selector, preview, analysis)
                boundCamera = camera
                torchAvailable = camera.cameraInfo.hasFlashUnit()
                cameraError = null
                status = if (torchAvailable) "把被控端的二维码放进框里" else "把被控端的二维码放进框里（无手电筒）"
                Log.i(
                    TAG,
                    "相机就绪 back=" + useBack + " torch=" + torchAvailable,
                )
            } catch (e: Exception) {
                Log.w(TAG, "相机绑定失败", e)
                cameraError = "相机启动失败（" + (e.message ?: "未知原因") + "），可以返回后手动粘贴连接码"
                cameraBinding = false
            }
        }, ContextCompat.getMainExecutor(this))
    }

    private fun toggleTorch() {
        val camera = boundCamera ?: return
        if (!torchAvailable) return
        val next = !torchOn
        camera.cameraControl.enableTorch(next)
        torchOn = next
        Log.i(TAG, "手电筒 -> " + next)
    }

    // ---------------- 相机帧 ----------------

    /** ImageAnalysis 回调（跑在单线程 [analyzer] 上）；只取 Y 平面——二维码是黑白的，色度平面没用，转 RGB 只是多拷两次内存。 */
    private fun analyze(image: ImageProxy) {
        if (delivered || !decoding.compareAndSet(false, true)) {
            image.close()
            return
        }
        try {
            val now = System.currentTimeMillis()
            if (now - lastDecodeAt < DECODE_INTERVAL_MS) return
            lastDecodeAt = now
            val plane = image.planes[0]
            val buffer = plane.buffer
            val y = ByteArray(buffer.remaining())
            buffer.get(y)
            val text = QrDecoder.decodeYuv(y, image.width, image.height, plane.rowStride) ?: return
            runOnUiThread {
                acceptDecoded(text)
            }
        } catch (e: Exception) {
            // 单帧解码失败不该影响预览：记录后让下一帧继续。
            Log.w(TAG, "扫码帧解码失败", e)
        } finally {
            decoding.set(false)
            image.close()
        }
    }

    // ---------------- qrFile（自动化入口） ----------------

    /** 从图片解码：与相机共用 [QrDecoder] + [QrPayload]，只是像素来源换成 PNG；无人值守环境里相机预览无法被脚本验证。 */
    private fun decodeFile(rawPath: String) {
        val path = if (rawPath.startsWith("/")) File(rawPath) else File(filesDir, rawPath)
        status = "正在解码 " + path.name + " …"
        Thread({
            val text = try {
                if (!path.isFile) {
                    Log.w(TAG, "扫码文件不存在 path=" + path.absolutePath)
                    null
                } else {
                    val bitmap = BitmapFactory.decodeFile(path.absolutePath)
                    if (bitmap == null) {
                        Log.w(TAG, "扫码文件不是可解码的图片 path=" + path.absolutePath)
                        null
                    } else {
                        val w = bitmap.width
                        val h = bitmap.height
                        val pixels = IntArray(w * h)
                        bitmap.getPixels(pixels, 0, w, 0, 0, w, h)
                        bitmap.recycle()
                        Log.i(TAG, "扫码文件已解码为像素 path=" + path.absolutePath + " w=" + w + " h=" + h)
                        QrDecoder.decodeArgb(pixels, w, h)
                    }
                }
            } catch (e: Throwable) {
                Log.w(TAG, "扫码文件读取失败", e)
                null
            }
            runOnUiThread {
                if (text == null) {
                    status = "这张图里没有可用的二维码：" + path.name
                    Log.w(TAG, "扫码文件解码失败 path=" + path.absolutePath)
                } else {
                    acceptDecoded(text)
                }
            }
        }, "qr-file-decode").start()
    }

    // ---------------- 回传 ----------------

    private fun acceptDecoded(text: String) {
        if (delivered) return
        val connection = QrPayload.connectionOrNull(text)
        if (connection == null) {
            status = "请对准 Hrafnspan 被控端的连接二维码"
            return
        }
        deliver(connection)
    }

    /** 识别成功：回传给调用方；没有调用方（adb 直启）就走入口页已有的连接码入口。
     *  只回传码本身、不在这里拨号：已用码去重、指纹冲突检查、/24 选路、SessionRequest 那一整套重写必然漂移。 */
    private fun deliver(connection: QrPayload.Connection) {
        if (delivered) return
        delivered = true
        val caller = callingActivity
        val pairCode = connection.pairCode
        // 含凭据的扫码结果只交给 Hrafnspan。其他应用不能通过启动扫码页取得它。
        if (caller != null && caller.packageName != packageName) {
            finish()
            return
        }
        status = "已识别，正在连接…"
        Log.i(TAG, "扫码成功，已识别连接码，含配对码=" + (pairCode != null))
        if (caller == null) {
            // 没有调用方在等 result：交给入口页的连接码入口（同一个 startFromLinkCode）。
            Log.i(TAG, "扫码成功，无调用方，转交入口页连接")
            startActivity(Intent(this, HomeActivity::class.java).apply {
                putExtra("linkcode", connection.linkCode)
                if (pairCode != null) putExtra(EXTRA_PAIR_CODE, pairCode)
            })
        } else {
            setResult(RESULT_OK, Intent().apply {
                putExtra(EXTRA_CODE, connection.linkCode)
                if (pairCode != null) putExtra(EXTRA_PAIR_CODE, pairCode)
            })
        }
        finish()
    }

    private fun openAppSettings() {
        val intent = Intent(
            Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
            Uri.fromParts("package", packageName, null),
        )
        try {
            startActivity(intent)
        } catch (e: Exception) {
            Log.w(TAG, "打不开应用设置页", e)
            status = "请到「系统设置 → 应用 → Hrafnspan → 权限」里允许相机"
        }
    }

    companion object {
        private const val TAG = "Hrafnspan"

        /** 回传码用的 extra（入口页只认这一个键）。 */
        const val EXTRA_CODE = "qrCode"
        const val EXTRA_PAIR_CODE = "scannedPairCode"

        /** 自动化入口：--es qrFile <绝对路径或相对 filesDir>，给了就不开相机。 */
        const val EXTRA_QR_FILE = "qrFile"

        /** 相机帧解码节流：150 ms 一帧，够快也不费电。 */
        private const val DECODE_INTERVAL_MS = 150L
    }
}

/** 扫码页界面：预览铺满 + 取景框 + 底部状态与按钮 + 两种降级面板；刻意不套 Miuix，浮层只用半透明黑 + 白字（与会话页浮层同一套配色）。 */
@Composable
private fun QrScanScreen(
    status: String,
    showsPreview: Boolean,
    showsFrame: Boolean,
    permissionDenied: Boolean,
    cameraError: String?,
    torchAvailable: Boolean,
    torchOn: Boolean,
    preview: PreviewView,
    onTorch: () -> Unit,
    onRequestPermission: () -> Unit,
    onOpenSettings: () -> Unit,
    onBack: () -> Unit,
) {
    Box(modifier = Modifier.fillMaxSize().background(Color.Black)) {
        if (showsPreview) {
            AndroidView(factory = { preview }, modifier = Modifier.fillMaxSize())
        }
        if (showsFrame) {
            Box(
                modifier = Modifier
                    .align(Alignment.Center)
                    .size(240.dp)
                    .border(2.dp, Color.White.copy(alpha = 0.85f), RoundedCornerShape(18.dp)),
            )
        }

        Column(
            modifier = Modifier.align(Alignment.BottomCenter).fillMaxWidth().padding(20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(
                text = status,
                color = Color.White,
                fontSize = 15.sp,
                fontWeight = FontWeight.Medium,
            )
            Spacer(modifier = Modifier.height(6.dp))
            Text(
                text = "登录被控端后打开「连接码」二维码，整块放进框里即可",
                color = Color.White.copy(alpha = 0.7f),
                fontSize = 12.sp,
            )
            Spacer(modifier = Modifier.height(14.dp))
            Row(horizontalArrangement = Arrangement.Center) {
                if (torchAvailable) {
                    Button(
                        onClick = onTorch,
                        colors = ButtonDefaults.buttonColors(
                            containerColor = Color.White.copy(alpha = 0.18f),
                            contentColor = Color.White,
                        ),
                    ) {
                        Text(if (torchOn) "关手电筒" else "开手电筒")
                    }
                    Spacer(modifier = Modifier.width(10.dp))
                }
                Button(
                    onClick = onBack,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = Color.White.copy(alpha = 0.18f),
                        contentColor = Color.White,
                    ),
                ) {
                    Text("返回")
                }
            }
        }

        if (permissionDenied) {
            OverlayPanel {
                Text(
                    text = "扫不了码：没有相机权限",
                    color = Color.White,
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Spacer(modifier = Modifier.height(10.dp))
                Text(
                    text = "去系统设置里允许 Hrafnspan 使用相机，再回来重试；现在也可以返回入口页手动粘贴连接码。",
                    color = Color.White.copy(alpha = 0.85f),
                    fontSize = 13.sp,
                )
                Spacer(modifier = Modifier.height(16.dp))
                Row {
                    Button(
                        onClick = onOpenSettings,
                        colors = ButtonDefaults.buttonColors(
                            containerColor = Color(0xFF3B82F6),
                            contentColor = Color.White,
                        ),
                    ) {
                        Text("去设置里允许相机")
                    }
                    Spacer(modifier = Modifier.width(10.dp))
                    Button(
                        onClick = onRequestPermission,
                        colors = ButtonDefaults.buttonColors(
                            containerColor = Color.White.copy(alpha = 0.18f),
                            contentColor = Color.White,
                        ),
                    ) {
                        Text("重新申请")
                    }
                }
                Spacer(modifier = Modifier.height(4.dp))
                TextButton(onClick = onBack) {
                    Text("返回", color = Color.White.copy(alpha = 0.8f))
                }
            }
        }

        cameraError?.let { reason ->
            OverlayPanel {
                Text(
                    text = "相机不可用",
                    color = Color.White,
                    fontSize = 16.sp,
                    fontWeight = FontWeight.SemiBold,
                )
                Spacer(modifier = Modifier.height(10.dp))
                Text(text = reason, color = Color.White.copy(alpha = 0.85f), fontSize = 13.sp)
                Spacer(modifier = Modifier.height(16.dp))
                Button(
                    onClick = onBack,
                    colors = ButtonDefaults.buttonColors(
                        containerColor = Color.White.copy(alpha = 0.18f),
                        contentColor = Color.White,
                    ),
                ) {
                    Text("返回入口页")
                }
            }
        }
    }
}

/** 半透明圆角面板：权限/相机故障时把说明压在预览上方，不另起一页。 */
@Composable
private fun OverlayPanel(content: @Composable () -> Unit) {
    Box(modifier = Modifier.fillMaxSize().background(Color.Black.copy(alpha = 0.72f))) {
        Column(
            modifier = Modifier
                .align(Alignment.Center)
                .padding(24.dp)
                .widthIn(max = 520.dp)
                .background(Color(0xFF1F1F22), RoundedCornerShape(18.dp))
                .padding(20.dp),
        ) {
            content()
        }
    }
}
