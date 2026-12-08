package com.hrafnspan.mobile

import android.accessibilityservice.AccessibilityService
import android.accessibilityservice.AccessibilityServiceInfo
import android.accessibilityservice.GestureDescription
import android.content.Context
import android.content.Intent
import android.graphics.Path
import android.hardware.input.InputManager
import android.provider.Settings
import android.util.Log
import android.view.accessibility.AccessibilityEvent
import android.view.KeyEvent
import android.view.InputDevice

/** 输入注入用的无障碍服务：把被控端收到的触摸事件翻译成 [dispatchGesture]。普通应用没有注入权限，Instrumentation 要签名或 root，adb shell input 要常开 USB 调试——只有无障碍是「用户点一下同意、普通应用就能用」的路径，代价是用户得去系统设置手动打开，所以设置页必须有入口和说明。
 *  只做触摸，按键只有返回；物理键盘事件只转发给已 opt-in 且在前台的控制端，从不记录按键内容或读取屏幕文本。 */
class RemoteInputService : AccessibilityService() {
    private val keyboardFilter = KeyboardFilter()
    private var keyboardManager: InputManager? = null
    private val keyboards = object : InputManager.InputDeviceListener {
        override fun onInputDeviceAdded(id: Int) = Unit
        override fun onInputDeviceChanged(id: Int) = Unit
        override fun onInputDeviceRemoved(id: Int) {
            keyboardFilter.removeDevice(id)
            updateKeyFiltering()
        }
    }

    override fun onServiceConnected() {
        instance = this
        if (keyboardManager == null) {
            keyboardManager = getSystemService(InputManager::class.java)
            keyboardManager?.registerInputDeviceListener(keyboards, null)
        }
        updateKeyFiltering()
        HostState.update { it.copy(inputReady = true) }
        HostState.log("无障碍注入服务已连接")
        Log.i(TAG, "无障碍注入服务已连接")
    }

    override fun onAccessibilityEvent(event: AccessibilityEvent?) {
        // 不关心任何事件：本服务只负责下发手势，不采集屏幕内容。
    }

    override fun onInterrupt() {
        keyboardFilter.drain()
        keyHandler?.release()
    }

    override fun onKeyEvent(event: KeyEvent): Boolean {
        if (event.device?.isVirtual != false || !event.isFromSource(InputDevice.SOURCE_KEYBOARD)) return false
        val down = event.action == KeyEvent.ACTION_DOWN
        if (!down && event.action != KeyEvent.ACTION_UP) return false
        val consumed = keyboardFilter.route(
            event.deviceId, event.keyCode, event.scanCode, down, event.repeatCount,
        ) { keyHandler?.onKey(event) ?: false }
        if (!down && keyHandler == null) updateKeyFiltering()
        return consumed
    }

    private fun updateKeyFiltering() {
        val info = serviceInfo ?: return
        val flag = AccessibilityServiceInfo.FLAG_REQUEST_FILTER_KEY_EVENTS
        val flags = if (keyHandler != null || keyboardFilter.draining) {
            info.flags or flag
        } else {
            info.flags and flag.inv()
        }
        if (flags != info.flags) serviceInfo = info.apply { this.flags = flags }
    }

    interface KeyHandler {
        fun onKey(event: KeyEvent): Boolean
        fun release()
    }

    override fun onUnbind(intent: Intent?): Boolean {
        clear("无障碍注入服务已断开")
        return super.onUnbind(intent)
    }

    override fun onDestroy() {
        clear("无障碍注入服务已销毁")
        super.onDestroy()
    }

    private fun clear(reason: String) {
        keyboardManager?.unregisterInputDeviceListener(keyboards)
        keyboardManager = null
        if (instance === this) {
            keyHandler?.release()
            instance = null
            HostState.update { it.copy(inputReady = false) }
            HostState.log(reason)
            Log.i(TAG, reason)
        }
    }

    companion object {
        private const val TAG = "HrafnspanInput"

        @Volatile
        private var instance: RemoteInputService? = null

        private var keyHandler: KeyHandler? = null

        @JvmStatic
        fun setKeyHandler(handler: KeyHandler?) {
            if (keyHandler === handler) return
            instance?.keyboardFilter?.drain()
            keyHandler?.release()
            keyHandler = handler
            instance?.updateKeyFiltering()
        }

        @JvmStatic
        fun clearKeyHandler(handler: KeyHandler) {
            if (keyHandler === handler) setKeyHandler(null)
        }

        @JvmStatic
        fun drainKeys(handler: KeyHandler) {
            if (keyHandler === handler) instance?.keyboardFilter?.drain()
        }

        /** 服务是否已经连上（用户打开开关且系统绑定成功）。 */
        val connected: Boolean get() = instance != null

        /** 点一下。返回 false 表示没有注入通道或手势被系统拒绝。 */
        fun tap(x: Float, y: Float): Boolean {
            val path = Path().apply { moveTo(x, y) }
            return send(path, TAP_MS)
        }

        /** 滑动/拖拽。起止点都是屏幕坐标。 */
        fun swipe(x1: Float, y1: Float, x2: Float, y2: Float, durationMs: Long): Boolean {
            val path = Path().apply {
                moveTo(x1, y1)
                lineTo(x2, y2)
            }
            return send(path, durationMs.coerceIn(40L, 400L))
        }

        /** 系统级动作：返回 / 回桌面。 */
        fun globalAction(action: Int): Boolean {
            val service = instance ?: return false
            return try {
                service.performGlobalAction(action)
            } catch (e: Exception) {
                Log.w(TAG, "performGlobalAction 失败 " + e.message)
                false
            }
        }

        /** 跳系统无障碍设置页。设置页/被控端页都要能一键到这里。 */
        fun openSettings(context: Context) {
            try {
                val intent = Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)
                intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                context.startActivity(intent)
            } catch (e: Exception) {
                Log.w(TAG, "打开无障碍设置失败 " + e.message)
            }
        }

        private fun send(path: Path, durationMs: Long): Boolean {
            val service = instance ?: return false
            return try {
                val gesture = GestureDescription.Builder()
                    .addStroke(GestureDescription.StrokeDescription(path, 0, durationMs))
                    .build()
                service.dispatchGesture(gesture, null, null)
            } catch (e: Exception) {
                Log.w(TAG, "dispatchGesture 失败 " + e.message)
                false
            }
        }

        private const val TAP_MS = 40L
    }
}
