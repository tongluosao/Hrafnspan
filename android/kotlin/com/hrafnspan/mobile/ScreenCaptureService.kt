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
import android.graphics.drawable.Icon
import android.widget.RemoteViews
import android.content.pm.ServiceInfo
import android.hardware.display.DisplayManager
import android.hardware.display.VirtualDisplay
import android.media.projection.MediaProjection
import android.media.projection.MediaProjectionManager
import android.os.Build
import android.os.Handler
import android.os.IBinder
import android.os.Looper
import android.util.Log
import androidx.core.content.ContextCompat
import java.io.File

/** 屏幕共享前台服务：MediaProjection → VirtualDisplay → MediaCodec(H.264) → 私有文件。必须是前台服务——MediaProjection 在 Android 10+ 要求有可见的前台服务，14+ 还要求申请前服务已带 mediaProjection 类型启动；通知同时承担「一键停止」的出口。
 *  只做本地闭环：不连协议、不发网络，30 秒自动停，文件在 filesDir/screen-test.h264。 */
class ScreenCaptureService : Service() {

    private var projection: MediaProjection? = null
    private var virtualDisplay: VirtualDisplay? = null
    private var encoder: ScreenEncoder? = null
    private var spec: ScreenCaptureConfig.Spec? = null
    private var outputFile: File? = null

    private var running = false
    private var stopping = false
    private var screenOff = false
    private var receiverRegistered = false
    private var lastNotifyMs = 0L

    private val handler = Handler(Looper.getMainLooper())

    private val autoStop = Runnable { stopCapture("已到 30 秒上限，自动停止") }

    private val screenReceiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            when (intent?.action) {
                Intent.ACTION_SCREEN_OFF -> {
                    screenOff = true
                    publish()
                    updateNotification()
                    Log.i(TAG, "屏幕已锁定：采集可能暂停")
                }
                Intent.ACTION_SCREEN_ON -> {
                    screenOff = false
                    publish()
                    updateNotification()
                    Log.i(TAG, "屏幕已解锁：采集继续")
                }
            }
        }
    }

    private val projectionCallback = object : MediaProjection.Callback() {
        override fun onStop() {
            // 系统回收授权（用户点通知栏停止/切换投屏）时，running 仍为 true 才需要我们收尾。
            if (running) {
                handler.post { stopCapture("系统结束了屏幕共享授权") }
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
                startForegroundCompat("正在准备屏幕采集")
                if (resultCode != Activity.RESULT_OK || data == null || width <= 0 || height <= 0) {
                    publishError("没有拿到录屏授权，请重新点「开始共享」")
                    stopSelf()
                    return START_NOT_STICKY
                }
                startCapture(resultCode, data, width, height)
            }
            ACTION_STOP -> stopCapture("已手动停止")
            else -> if (!running) stopSelf()
        }
        return START_NOT_STICKY
    }

    private fun startCapture(resultCode: Int, data: Intent, width: Int, height: Int) {
        val chosen = ScreenCaptureConfig.choose(width, height)
        spec = chosen
        val file = File(filesDir, "screen-test.h264")
        outputFile = file
        val manager = getSystemService(Context.MEDIA_PROJECTION_SERVICE) as MediaProjectionManager
        try {
            // Android 14+：回调必须在 createVirtualDisplay 之前注册，否则抛 IllegalStateException。
            val p = manager.getMediaProjection(resultCode, data)
                ?: throw IllegalStateException("系统没有返回 MediaProjection")
            projection = p
            p.registerCallback(projectionCallback, handler)

            val enc = ScreenEncoder(
                chosen,
                file,
                { frames, bytes, elapsed, firstFrameMs, keyFrames ->
                    publishProgress(frames, bytes, elapsed, firstFrameMs, keyFrames)
                },
                { message -> handler.post { stopCapture(message) } },
            )
            encoder = enc
            enc.start()
            val surface = enc.inputSurface
            virtualDisplay = p.createVirtualDisplay(
                "hrafnspan-screen",
                chosen.width,
                chosen.height,
                resources.displayMetrics.densityDpi,
                DisplayManager.VIRTUAL_DISPLAY_FLAG_AUTO_MIRROR,
                surface,
                null,
                handler,
            )
            running = true
            handler.postDelayed(autoStop, ScreenCaptureConfig.MAX_SECONDS * 1000L)
            registerScreenReceiver()
            publishProgress(0, 0, 0, -1, 0)
            updateNotification()
            Log.i(TAG, "屏幕采集已启动 " + chosen.summary() + " file=" + file.absolutePath)
        } catch (e: Exception) {
            publishError("启动屏幕采集失败：" + (e.message ?: e.javaClass.simpleName))
            stopCapture("启动屏幕采集失败")
        }
    }

    private fun publishProgress(frames: Long, bytes: Long, elapsedMs: Long, firstFrameMs: Long, keyFrames: Int) {
        val current = spec ?: return
        val seconds = if (elapsedMs > 0) elapsedMs / 1000.0 else 0.0
        val fps = if (seconds > 0) frames / seconds else 0.0
        val mbps = if (seconds > 0) bytes * 8.0 / seconds / 1_000_000.0 else 0.0
        ScreenCaptureState.publish(
            ScreenCaptureUiState(
                phase = CapturePhase.RUNNING,
                width = current.width,
                height = current.height,
                frames = frames,
                bytes = bytes,
                fps = fps,
                mbps = mbps,
                elapsedMs = elapsedMs,
                firstFrameMs = firstFrameMs,
                keyFrames = keyFrames,
                screenOff = screenOff,
                filePath = outputFile?.absolutePath ?: "",
                fileBytes = outputFile?.length() ?: 0L,
                message = if (screenOff) "屏幕已锁定，采集可能暂停（解锁后继续）" else "共享中：画面在本地编码，不会上传",
            ),
        )
        val now = System.currentTimeMillis()
        if (now - lastNotifyMs > 1000) {
            lastNotifyMs = now
            updateNotification()
        }
    }

    private fun publish() {
        val current = ScreenCaptureState.state.value
        ScreenCaptureState.publish(current.copy(screenOff = screenOff, message = if (screenOff) {
            "屏幕已锁定，采集可能暂停（解锁后继续）"
        } else {
            "共享中：画面在本地编码，不会上传"
        }))
    }

    private fun stopCapture(reason: String) {
        if (stopping) return
        stopping = true
        running = false
        handler.removeCallbacks(autoStop)
        unregisterScreenReceiver()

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
        try {
            projection?.stop()
        } catch (_: Exception) {
        }
        projection = null

        val file = outputFile
        val current = ScreenCaptureState.state.value
        ScreenCaptureState.publish(
            current.copy(
                phase = if (reason.contains("失败") || reason.contains("中断") || reason.contains("异常")) {
                    CapturePhase.ERROR
                } else {
                    CapturePhase.STOPPED
                },
                screenOff = screenOff,
                fileBytes = file?.length() ?: 0L,
                message = reason,
            ),
        )
        Log.i(TAG, "屏幕采集停止：" + reason + " bytes=" + (file?.length() ?: 0L))
        if (file != null && file.exists()) {
            Thread {
                try {
                    val counts = H264Nal.count(file.readBytes())
                    ScreenCaptureState.update { state ->
                        state.copy(
                            message = reason + "\nSPS/PPS " + counts.sps + "/" + counts.pps +
                                " · 关键帧 " + counts.idr + " · 含帧 " + counts.frames,
                        )
                    }
                } catch (e: Exception) {
                    Log.w(TAG, "统计 h264 文件失败 " + e.message)
                }
            }.name = "screen-h264-count"
        }
        try {
            stopForeground(STOP_FOREGROUND_REMOVE)
        } catch (_: Exception) {
        }
        stopSelf()
    }

    private fun publishError(message: String) {
        ScreenCaptureState.publish(
            ScreenCaptureUiState(
                phase = CapturePhase.ERROR,
                filePath = outputFile?.absolutePath ?: "",
                fileBytes = outputFile?.length() ?: 0L,
                message = message,
            ),
        )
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
        val state = ScreenCaptureState.state.value
        val text = if (state.running) {
            "正在采集 " + state.width + "x" + state.height + " · " + state.frames + " 帧 · " +
                ScreenCaptureConfig.megaBytes(state.bytes) + " MB"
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
        // 重要性必须是 DEFAULT：MIUI 在 LOW（静默）通知上不渲染动作按钮，「停止」就点不到了；这里用 DEFAULT 但显式去掉声音和振动，视觉上仍然安静。
        val channel = NotificationChannel(CHANNEL_ID, "屏幕共享", NotificationManager.IMPORTANCE_DEFAULT)
        channel.setDescription("本地采集屏幕并编码为 H.264 用于验证，不会上传")
        channel.setShowBadge(false)
        channel.setSound(null, null)
        channel.enableVibration(false)
        nm.createNotificationChannel(channel)
    }

    private fun buildNotification(text: String): Notification {
        val open = Intent(this, ScreenCaptureActivity::class.java)
        open.setFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        var flags = PendingIntent.FLAG_UPDATE_CURRENT
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.M) {
            flags = flags or PendingIntent.FLAG_IMMUTABLE
        }
        val contentIntent = PendingIntent.getActivity(this, 0, open, flags)
        val stopIntent = Intent(this, ScreenCaptureService::class.java).setAction(ACTION_STOP)
        val stopPending = PendingIntent.getService(this, 1, stopIntent, flags)
        val builder = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            Notification.Builder(this, CHANNEL_ID)
        } else {
            Notification.Builder(this)
        }
        // MIUI 不渲染标准 action 按钮，所以按钮放在自定义 RemoteViews 里；标准 action 仍然保留，AOSP / 其他 ROM 上照常可用。
        val views = RemoteViews(packageName, R.layout.notification_screen_capture)
        views.setImageViewResource(R.id.notification_icon, android.R.drawable.ic_menu_camera)
        views.setTextViewText(R.id.notification_title, "Hrafnspan 屏幕共享")
        views.setTextViewText(R.id.notification_text, text)
        views.setOnClickPendingIntent(R.id.notification_stop, stopPending)
        return builder
            .setCustomContentView(views)
            .setCustomBigContentView(views)
            .setContentTitle("Hrafnspan 屏幕共享")
            .setContentText(text)
            .setSmallIcon(android.R.drawable.ic_menu_camera)
            .setOngoing(true)
            .setContentIntent(contentIntent)
            // 动作图标不能留空：部分 ROM（含 MIUI）会因此整条动作不渲染。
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
        handler.removeCallbacks(autoStop)
        unregisterScreenReceiver()
        try {
            encoder?.stop()
        } catch (_: Exception) {
        }
        encoder = null
        try {
            virtualDisplay?.release()
        } catch (_: Exception) {
        }
        virtualDisplay = null
        try {
            projection?.stop()
        } catch (_: Exception) {
        }
        projection = null
        if (ScreenCaptureState.state.value.running) {
            ScreenCaptureState.update {
                it.copy(phase = CapturePhase.STOPPED, message = "服务已结束，采集停止")
            }
        }
        super.onDestroy()
    }

    companion object {
        private const val TAG = "HrafnspanScreen"
        const val ACTION_START = "com.hrafnspan.mobile.screen.START"
        const val ACTION_STOP = "com.hrafnspan.mobile.screen.STOP"
        const val EXTRA_RESULT_CODE = "resultCode"
        const val EXTRA_RESULT_DATA = "resultData"
        const val EXTRA_WIDTH = "width"
        const val EXTRA_HEIGHT = "height"
        private const val CHANNEL_ID = "hrafnspan-screen-capture-v2"
        private const val NOTIFICATION_ID = 0x5343

        fun start(context: Context, resultCode: Int, data: Intent, width: Int, height: Int) {
            val intent = Intent(context, ScreenCaptureService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_RESULT_CODE, resultCode)
                putExtra(EXTRA_RESULT_DATA, data)
                putExtra(EXTRA_WIDTH, width)
                putExtra(EXTRA_HEIGHT, height)
            }
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                context.startForegroundService(intent)
            } else {
                context.startService(intent)
            }
        }

        fun stop(context: Context) {
            val intent = Intent(context, ScreenCaptureService::class.java).setAction(ACTION_STOP)
            try {
                context.startService(intent)
            } catch (e: Exception) {
                Log.w(TAG, "停止服务失败 " + e.message)
            }
        }
    }
}
