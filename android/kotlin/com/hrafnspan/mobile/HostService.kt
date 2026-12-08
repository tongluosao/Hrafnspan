package com.hrafnspan.mobile

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.content.res.Configuration
import android.graphics.drawable.Icon
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import android.widget.RemoteViews
import android.accessibilityservice.AccessibilityService
import androidx.core.content.ContextCompat
import java.nio.ByteBuffer
import java.nio.ByteOrder

/** 被控端前台服务：监听 TCP → MediaProjection + MediaCodec(H.264) 推流 → 注入对端输入。Android 10+ 要求 MediaProjection 有可见前台服务，14+ 还要求服务启动时就带 mediaProjection 类型；通知同时是「一键停止被控」的出口。
 *  边界：音频不上行；锁屏后系统停止镜像，这里只发 Notice 告知（客户端应显示「已暂停」而不是断线）；按键只能注入「返回」（无障碍没有别的注入通道），其余记日志并告知控制端。 */
class HostService : Service() {

    private var handle = 0L
    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var encoder: ScreenEncoder? = null
    private var spec: ScreenCaptureConfig.Spec? = null
    private var port = DEFAULT_PORT
    private var noAuth = false
    private var running = false
    private var stopping = false
    private var screenOff = false
    private var receiverRegistered = false
    private var inputBusy = false
    private var injected = 0L
    private var lastNotifyMs = 0L
    private var lastBytes = 0L
    private var lastStatsMs = 0L
    private var mbps = 0.0

    /** 一次按下到抬起的起点，用来区分「点」与「拖」。 */
    private var downX = -1
    private var downY = -1
    private var moveX = 0
    private var moveY = 0

    private val handler = Handler(Looper.getMainLooper())

    /** 编码线程 → native 的搬运缓冲。只在 synchronized(frameBuffer) 里用。 */
    private val frameBuffer = ByteBuffer.allocateDirect(MAX_FRAME)
    /** HostStats 的读取缓冲（48 字节，布局见 host.rs）。 */
    private val statsBuffer = ByteBuffer.allocateDirect(STATS_BYTES).order(ByteOrder.LITTLE_ENDIAN)
    private val inputSlots = IntArray(4)

    private var inputThread: Thread? = null
    private var tickThread: Thread? = null

    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                Intent.ACTION_SCREEN_OFF -> {
                    screenOff = true
                    // 锁屏后系统会停掉镜像：这里如实告知，客户端那边应显示「已暂停」而不是当成断线。
                    notice(1, 1, "屏幕已锁定，采集暂停（解锁后自动继续）")
                    HostState.log("屏幕已锁定：采集暂停")
                    publishState()
                    updateNotification()
                }
                Intent.ACTION_SCREEN_ON -> {
                    screenOff = false
                    notice(0, 2, "屏幕已解锁，采集继续")
                    HostState.log("屏幕已解锁：采集继续")
                    publishState()
                    updateNotification()
                }
            }
        }
    }

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() {
            if (running) {
                handler.post { stopHost("系统结束了屏幕共享授权") }
            }
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_START -> {
                if (running) return START_NOT_STICKY
                val resultCode = intent.getIntExtra(EXTRA_RESULT_CODE, Activity.RESULT_CANCELED)
                val data: Intent? = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                    intent.getParcelableExtra(EXTRA_RESULT_DATA, Intent::class.java)
                } else {
                    @Suppress("DEPRECATION")
                    intent.getParcelableExtra(EXTRA_RESULT_DATA)
                }
                val width = intent.getIntExtra(EXTRA_WIDTH, 0)
                val height = intent.getIntExtra(EXTRA_HEIGHT, 0)
                port = intent.getIntExtra(EXTRA_PORT, DEFAULT_PORT)
                noAuth = intent.getBooleanExtra(EXTRA_NO_AUTH, false)
                startForegroundCompat("正在启动被控端")
                if (resultCode != Activity.RESULT_OK || data == null || width <= 0 || height <= 0) {
                    failHost("没有拿到录屏授权，请重新点「开始被控」")
                    return START_NOT_STICKY
                }
                startHost(resultCode, data, width, height)
            }
            ACTION_STOP -> stopHost("已手动停止")
            else -> if (!running) stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun startHost(resultCode: Int, data: Intent, width: Int, height: Int) {
        val chosen = ScreenCaptureConfig.choose(width, height)
        spec = chosen
        val h = Native.hostNew()
        if (h == 0L) {
            failHost("无法创建被控端对象")
            return
        }
        handle = h
        val rc = Native.hostStart(
            h,
            port,
            chosen.width,
            chosen.height,
            chosen.fps,
            chosen.bitrate / 1000,
            null,
            filesDir.absolutePath,
            noAuth,
        )
        if (rc != 0) {
            failHost("启动监听失败 rc=" + rc + "：" + (Native.hostLastError(h) ?: "端口被占用？"))
            return
        }
        val code = Native.hostPairCode(h) ?: ""
        val manager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        try {
            val p = manager.getMediaProjection(resultCode, data)
                ?: throw IllegalStateException("系统没有返回 MediaProjection")
            projection = p
            // Android 14+：回调必须在 createVirtualDisplay 之前注册。
            p.registerCallback(projectionCallback, handler)
            buildPipeline(chosen)
            running = true
            registerScreenReceiver()
            startThreads()
            publishState()
            updateNotification()
            HostState.update {
                it.copy(
                    port = port,
                    pairCode = code,
                    noAuth = noAuth,
                    phase = HostPhase.LISTENING,
                    screenOff = false,
                    inputReady = RemoteInputService.connected,
                    message = if (noAuth) {
                        "不安全：已关闭配对校验，仅局域网调试"
                    } else {
                        "已开始监听：把配对码告诉电脑那边"
                    },
                )
            }
            HostState.log("被控端已启动 port=" + port + " 尺寸=" + chosen.width + "x" + chosen.height +
                " 配对码=" + (if (noAuth) "（关闭）" else code))
            if (noAuth) {
                Log.w(TAG, "以 --no-auth 模式启动：本次连接没有任何身份校验")
            }
        } catch (e: Exception) {
            failHost("启动被控端失败：" + (e.message ?: e.javaClass.simpleName))
        }
    }

    /** 建编码器 + 虚拟显示。旋转时要整体重建，所以单独抽出来。 */
    private fun buildPipeline(chosen: ScreenCaptureConfig.Spec) {
        val enc = ScreenEncoder(
            chosen,
            null,
            { frames, bytes, elapsed, firstFrameMs, keyFrames ->
                onEncoded(frames, bytes, elapsed, firstFrameMs, keyFrames)
            },
            { message -> handler.post { stopHost(message) } },
            ::pushFrame,
        )
        enc.start()
        encoder = enc
        val p = projection ?: throw IllegalStateException("MediaProjection 已失效")
        virtualDisplay = p.createVirtualDisplay(
            "hrafnspan-host",
            chosen.width,
            chosen.height,
            resources.displayMetrics.densityDpi,
            DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
            enc.inputSurface,
            null,
            handler,
        )
        Log.i(TAG, "虚拟显示已建立 " + chosen.summary())
    }

    private fun pushFrame(annexB: ByteArray, keyframe: Boolean, ptsUs: Long) {
        val h = handle
        if (h == 0L || annexB.isEmpty() || annexB.size > frameBuffer.capacity()) return
        synchronized(frameBuffer) {
            frameBuffer.clear()
            frameBuffer.put(annexB)
            Native.hostPushFrame(h, frameBuffer, annexB.size, keyframe, ptsUs)
        }
    }

    private fun onEncoded(frames: Long, bytes: Long, elapsedMs: Long, firstFrameMs: Long, keyFrames: Int) {
        // 首次出帧对验收很关键：日志里能直接看到「首帧多少毫秒」。
        if (frames == 1L) {
            HostState.log("首帧输出 " + firstFrameMs + " ms keyframe=" + keyframeOf(keyFrames))
        }
        if (frames % 60 == 0L) {
            HostState.log("已编码 " + frames + " 帧 · " + ScreenCaptureConfig.megaBytes(bytes) + " MB")
        }
    }

    private fun keyframeOf(keyFrames: Int): Boolean = keyFrames > 0

    private fun startThreads() {
        inputThread = Thread { inputLoop() }.also {
            it.name = "hrafnspan-host-input"
            it.isDaemon = true
            it.start()
        }
        tickThread = Thread { tickLoop() }.also {
            it.name = "hrafnspan-host-tick"
            it.isDaemon = true
            it.start()
        }
    }

    /** 每 8 ms 取一次输入；空闲时睡 6 ms，避免空转把电池烧掉。 */
    private fun inputLoop() {
        while (running) {
            val h = handle
            if (h == 0L) {
                sleepQuietly(50)
                continue
            }
            var got = false
            while (true) {
                val n = try {
                    Native.hostPollInput(h, inputSlots)
                } catch (e: Exception) {
                    -1
                }
                if (n != 1) break
                got = true
                handleInput(inputSlots[0], inputSlots[1], inputSlots[2], inputSlots[3])
            }
            if (Native.hostTakeKeyframeRequest(h) == 1) {
                encoder?.requestKeyframe()
                HostState.log("控制端要求关键帧：已下发 IDR 请求")
            }
            if (!got) sleepQuietly(6)
        }
    }

    private fun tickLoop() {
        var ticks = 0
        while (running) {
            sleepQuietly(1000)
            if (!running) break
            publishState()
            ticks++
            val state = HostState.state.value
            if (ticks % 5 == 0 && state.frames > 0) {
                HostState.log(
                    "编码 " + state.frames + " 帧 · " + String.format("%.2f", state.mbps) + " Mbps · fps " +
                        String.format("%.1f", state.fps),
                )
            }
        }
    }

    private fun handleInput(kind: Int, a: Int, b: Int, c: Int) {
        when (kind) {
            0 -> {
                moveX = b
                moveY = c
            }
            1 -> {
                downX = b
                downY = c
                moveX = b
                moveY = c
            }
            2 -> {
                val from = if (downX >= 0) intArrayOf(downX, downY) else intArrayOf(moveX, moveY)
                downX = -1
                downY = -1
                injectTouch(from[0], from[1], b, c)
            }
            3 -> injectScroll(a, b, c)
            4 -> injectKey(a, true)
            5 -> injectKey(a, false)
            6 -> {
                moveX += a
                moveY += c
            }
            else -> HostState.log("未知输入类型 " + kind)
        }
    }

    /** 触摸注入：协议坐标是虚拟显示像素，dispatchGesture 要的是真实屏幕像素，必须按两者比例换算。 */
    private fun injectTouch(fromX: Int, fromY: Int, toX: Int, toY: Int) {
        val screen = screenSize()
        val s = spec
        val sc = HostLogic.scale(s?.width ?: 0, s?.height ?: 0, screen[0], screen[1])
        val from = HostLogic.mapPoint(fromX, fromY, sc, screen[0], screen[1])
        val to = HostLogic.mapPoint(toX, toY, sc, screen[0], screen[1])
        val x1 = from[0].toFloat()
        val y1 = from[1].toFloat()
        val x2 = to[0].toFloat()
        val y2 = to[1].toFloat()
        val ok: Boolean
        val what: String
        if (HostLogic.isTap(x1, y1, x2, y2)) {
            // 起点和终点几乎重合 = 点按。
            ok = RemoteInputService.tap(x2, y2)
            what = "点击"
        } else {
            ok = RemoteInputService.swipe(x1, y1, x2, y2, 120)
            what = "拖动"
        }
        injected++
        HostState.log(
            what + " 收到 (" + toX + "," + toY + ") → 换算 (" + to[0] + "," + to[1] + ")" +
                " 虚拟 " + (s?.width ?: 0) + "x" + (s?.height ?: 0) +
                " 屏幕 " + screen[0] + "x" + screen[1] + if (ok) "" else "（注入失败）",
        )
        if (!ok) {
            HostState.log("注入失败：无障碍服务未开启或无权限")
        }
    }

    private fun injectScroll(delta: Int, x: Int, y: Int) {
        if (delta == 0) return
        val screen = screenSize()
        val s = spec
        val sc = HostLogic.scale(s?.width ?: 0, s?.height ?: 0, screen[0], screen[1])
        val point = HostLogic.mapPoint(x, y, sc, screen[0], screen[1])
        val cx = point[0].toFloat()
        val cy = point[1].toFloat()
        // 滚轮向下（delta<0）等于「手指往上推」：内容跟着往上走。
        val dir = if (delta < 0) -1f else 1f
        val ok = RemoteInputService.swipe(
            cx, cy - dir * HostLogic.SCROLL_PX, cx, cy + dir * HostLogic.SCROLL_PX, 160,
        )
        injected++
        HostState.log("滚轮 delta=" + delta + " (" + x + "," + y + ") → 滑动 " + if (ok) "已下发" else "失败")
    }

    private fun injectKey(vk: Int, down: Boolean) {
        // 边界：无障碍只能做系统级动作，普通按键注入拿不到通道；只把「返回」（Windows ESC=27 / Android BACK=4）映射出去，其余如实记日志。
        if (vk == 27 || vk == 4) {
            if (!down) return
            val ok = RemoteInputService.globalAction(AccessibilityService.GLOBAL_ACTION_BACK)
            HostState.log("按键 返回 → " + if (ok) "已注入" else "失败（无障碍未开启）")
            return
        }
        if (down) {
            HostState.log("按键 vk=" + vk + " 暂不支持注入（M5 只支持返回键）")
            notice(1, 3, "被控端暂不支持按键注入：只有返回键可用")
        }
    }

    /** 真实屏幕像素（当前方向）。旋转后它和虚拟显示一起变。 */
    private fun screenSize(): IntArray {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            val wm = getSystemService(Context.WINDOW_SERVICE) as android.view.WindowManager
            val bounds = wm.currentWindowMetrics.bounds
            return intArrayOf(bounds.width(), bounds.height())
        }
        val m = resources.displayMetrics
        return intArrayOf(m.widthPixels, m.heightPixels)
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        super.onConfigurationChanged(newConfig)
        if (running) {
            handler.post { rebuildPipeline("屏幕旋转") }
        }
    }

    /** 重建虚拟显示与编码器：真机上旋转后旧的 VirtualDisplay 不会跟着换尺寸，继续用就是一帧黑画面；新编码器第一帧是 IDR，控制端能立刻恢复。 */
    private fun rebuildPipeline(reason: String) {
        if (!running) return
        val old = spec
        releasePipeline()
        val scale = resources.displayMetrics
        val chosen = ScreenCaptureConfig.choose(scale.widthPixels, scale.heightPixels)
        spec = chosen
        try {
            buildPipeline(chosen)
        } catch (e: Exception) {
            failHost("重建编码器失败：" + (e.message ?: e.javaClass.simpleName))
            return
        }
        notice(0, 2, "已切换" + reason + "，图像重建中")
        encoder?.requestKeyframe()
        HostState.log(
            "重建编码：" + reason + " " + (old?.width ?: 0) + "x" + (old?.height ?: 0) + " → " +
                chosen.width + "x" + chosen.height,
        )
        publishState()
    }

    private fun publishState() {
        val h = handle
        var st = 0
        var clients = 0
        var frames = 0L
        var bytes = 0L
        var dropped = 0L
        var fpsX10 = 0
        if (h != 0L) {
            try {
                synchronized(statsBuffer) {
                    if (Native.hostStats(h, statsBuffer) == 0) {
                        st = statsBuffer.getInt(0)
                        clients = statsBuffer.getInt(4)
                        frames = statsBuffer.getLong(8)
                        bytes = statsBuffer.getLong(16)
                        dropped = statsBuffer.getLong(24)
                        fpsX10 = statsBuffer.getInt(36)
                    }
                }
            } catch (e: Exception) {
                Log.w(TAG, "读被控端统计失败 " + e.message)
            }
        }
        val now = System.currentTimeMillis()
        if (lastStatsMs > 0 && now > lastStatsMs && bytes >= lastBytes) {
            mbps = (bytes - lastBytes) * 8.0 / ((now - lastStatsMs) / 1000.0) / 1_000_000.0
        }
        lastBytes = bytes
        lastStatsMs = now
        val s = spec
        val phase = HostLogic.phaseOf(st, running, HostState.state.value.phase)
        HostState.update {
            it.copy(
                phase = phase,
                port = port,
                width = s?.width ?: 0,
                height = s?.height ?: 0,
                frames = frames,
                bytes = bytes,
                dropped = dropped,
                clients = clients,
                fps = fpsX10 / 10.0,
                mbps = mbps,
                injected = injected,
                screenOff = screenOff,
                inputReady = RemoteInputService.connected,
            )
        }
        if (now - lastNotifyMs > 1000) {
            lastNotifyMs = now
            updateNotification()
        }
    }

    private fun notice(level: Int, code: Int, text: String) {
        val h = handle
        if (h == 0L) return
        try {
            Native.hostSendNotice(h, level, code, text)
        } catch (e: Exception) {
            Log.w(TAG, "发通告失败 " + e.message)
        }
    }

    private fun releasePipeline() {
        try {
            virtualDisplay?.release()
        } catch (_: Exception) {
        }
        virtualDisplay = null
        try {
            encoder?.stop()
        } catch (e: Exception) {
            Log.w(TAG, "停止编码器异常 " + e.message)
        }
        encoder = null
    }

    private fun failHost(message: String) {
        running = false
        HostState.update {
            it.copy(phase = HostPhase.ERROR, message = message)
        }
        HostState.log(message)
        Log.w(TAG, message)
        stopHost(message)
    }

    private fun stopHost(reason: String) {
        if (stopping) return
        stopping = true
        running = false
        unregisterScreenReceiver()
        // 先告诉控制端「不是断线」，再断开：客户端那边才不会弹重连。
        notice(0, 1, "被控端已停止：" + reason)
        releasePipeline()
        val h = handle
        handle = 0L
        if (h != 0L) {
            try {
                Native.hostStop(h)
                Native.hostFree(h)
            } catch (e: Exception) {
                Log.w(TAG, "释放被控端失败 " + e.message)
            }
        }
        try {
            projection?.stop()
        } catch (_: Exception) {
        }
        projection = null
        inputThread = null
        tickThread = null
        HostState.update {
            it.copy(
                phase = if (reason.contains("失败") || reason.contains("中断") || reason.contains("异常")) {
                    HostPhase.ERROR
                } else {
                    HostPhase.IDLE
                },
                clients = 0,
                message = reason,
            )
        }
        Log.i(TAG, "被控端停止：" + reason)
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Exception) {
        }
        stopSelf()
    }

    private fun registerScreenReceiver() {
        if (receiverRegistered) return
        val filter = IntentFilter().apply {
            addAction(Intent.ACTION_SCREEN_OFF)
            addAction(Intent.ACTION_SCREEN_ON)
        }
        ContextCompat.registerReceiver(this, screenReceiver, filter, ContextCompat.RECEIVER_NOT_EXPORTED)
        receiverRegistered = true
    }

    private fun unregisterScreenReceiver() {
        if (!receiverRegistered) return
        try {
            unregisterReceiver(screenReceiver)
        } catch (_: Exception) {
        }
        receiverRegistered = false
    }

    private fun sleepQuietly(ms: Long) {
        try {
            Thread.sleep(ms)
        } catch (_: InterruptedException) {
            Thread.currentThread().interrupt()
        }
    }

    private fun startForegroundCompat(text: String) {
        ensureChannel()
        val notification = buildNotification(text)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
            startForeground(
                NOTIFICATION_ID,
                notification,
                ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION,
            )
        } else {
            startForeground(NOTIFICATION_ID, notification)
        }
    }

    private fun updateNotification() {
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val state = HostState.state.value
        val text = if (state.running) {
            "监听 " + state.port + " · " + state.frames + " 帧 · " +
                String.format("%.2f", state.mbps) + " Mbps · 已注入 " + state.injected
        } else {
            state.message
        }
        try {
            nm.notify(NOTIFICATION_ID, buildNotification(text))
        } catch (_: Exception) {
        }
    }

    private fun ensureChannel() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        val nm = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (nm.getNotificationChannel(CHANNEL_ID) != null) return
        val channel = NotificationChannel(CHANNEL_ID, "被控端", NotificationManager.IMPORTANCE_DEFAULT)
        channel.setDescription("让电脑连接并控制本机屏幕，画面只走局域网")
        channel.setShowBadge(false)
        channel.setSound(null, null)
        channel.enableVibration(false)
        nm.createNotificationChannel(channel)
    }

    private fun buildNotification(text: String): Notification {
        val open = Intent(this, HostActivity::class.java)
        open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        var flags = PendingIntent.FLAG_UPDATE_CURRENT
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            flags = flags or PendingIntent.FLAG_IMMUTABLE
        }
        val contentIntent = PendingIntent.getActivity(this, 0, open, flags)
        val stopIntent = Intent(this, HostService::class.java).setAction(ACTION_STOP)
        val stopPending = PendingIntent.getService(this, 1, stopIntent, flags)
        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            Notification.Builder(this)
        }
        // 与屏幕共享页同一套 RemoteViews：MIUI 不渲染标准 action 按钮，按钮只能放进自定义布局。
        val views = RemoteViews(packageName, R.layout.notification_screen_capture)
        views.setImageViewResource(R.id.notification_icon, android.R.drawable.ic_menu_share)
        views.setTextViewText(R.id.notification_title, "Hrafnspan 被控端")
        views.setTextViewText(R.id.notification_text, text)
        views.setOnClickPendingIntent(R.id.notification_stop, stopPending)
        return builder
            .setCustomContentView(views)
            .setCustomBigContentView(views)
            .setContentTitle("Hrafnspan 被控端")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.ic_menu_share)
            .setOngoing(true)
            .setContentIntent(contentIntent)
            .addAction(
                Notification.Action.Builder(
                    Icon.createWithResource(this, android.R.drawable.ic_menu_close_clear_cancel),
                    "停止",
                    stopPending,
                ).build(),
            )
            .build()
    }

    override fun onDestroy() {
        running = false
        unregisterScreenReceiver()
        releasePipeline()
        val h = handle
        handle = 0L
        if (h != 0L) {
            try {
                Native.hostStop(h)
                Native.hostFree(h)
            } catch (_: Exception) {
            }
        }
        try {
            projection?.stop()
        } catch (_: Exception) {
        }
        projection = null
        super.onDestroy()
    }

    companion object {
        private const val TAG = "HrafnspanHost"

        /** 默认监听端口：9710 避开控制端默认的 9700（本机自己连别人时不打架）。 */
        const val DEFAULT_PORT = HostLogic.DEFAULT_PORT
        const val ACTION_START = "com.hrafnspan.mobile.host.START"
        const val ACTION_STOP = "com.hrafnspan.mobile.host.STOP"
        const val EXTRA_RESULT_CODE = "resultCode"
        const val EXTRA_RESULT_DATA = "resultData"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        const val EXTRA_PORT = "port"
        const val EXTRA_NO_AUTH = "noAuth"
        private const val CHANNEL_ID = "hrafnspan-host-v1"
        private const val NOTIFICATION_ID = 0x484f
        private const val MAX_FRAME = 4 * 1024 * 1024
        private const val STATS_BYTES = 48
        // 点击阈值/滚轮步长在 HostLogic 里（纯逻辑，JVM 单测覆盖）。

        fun start(context: Context, resultCode: Int, data: Intent, width: Int, height: Int,
                  port: Int, noAuth: Boolean) {
            val intent = Intent(context, HostService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_RESULT_CODE, resultCode)
                putExtra(EXTRA_RESULT_DATA, data)
                putExtra(EXTRA_WIDTH, width)
                putExtra(EXTRA_HEIGHT, height)
                putExtra(EXTRA_PORT, port)
                putExtra(EXTRA_NO_AUTH, noAuth)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stop(context: Context) {
            val intent = Intent(context, HostService::class.java).setAction(ACTION_STOP)
            try {
                context.startService(intent)
            } catch (e: Exception) {
                Log.w(TAG, "停止服务失败 " + e.message)
            }
        }
    }
}
