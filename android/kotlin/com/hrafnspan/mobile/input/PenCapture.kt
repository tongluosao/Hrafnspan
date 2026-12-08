package com.hrafnspan.mobile.input

import android.os.SystemClock
import android.util.Log
import android.view.MotionEvent
import com.hrafnspan.mobile.Native
import kotlin.math.PI
import kotlin.math.cos
import kotlin.math.roundToInt
import kotlin.math.sin

/** 手写笔采集（Windows Ink 的输入端）：笔与触摸是两条独立的流，MotionEvent 会把笔尖报成 STYLUS/ERASER，但压力/倾斜/按钮在鼠标语义里没有落点，混进触摸路径等于没采。
 *  只有 [PenCapture] 是 Android 适配层，其余纯 Kotlin（压力换算、倾斜分解、阶段映射都能在 JVM 单测里钉死）。 */

/** 笔阶段。`wire` 与 Rust 侧 pen_phase_from_byte 一一对应。 */
enum class PenPhase(val wire: Int) {
    DOWN(0),
    MOVE(1),
    UP(2),
    CANCEL(3),
}

/** 协议里的笔 flags，与 Rust 侧 PEN_FLAG_* 逐位一致。 */
object PenFlags {
    const val ERASER = 1
    const val BARREL = 1 shl 1
    const val INVERTED = 1 shl 2
}

/** 一次笔采样（视图像素 + 弧度），抽出后不再依赖 Android；按钮用两个 bool 而不是原始 buttonState 位，位掩码留在适配层。 */
data class PenSample(
    val phase: PenPhase,
    val x: Float,
    val y: Float,
    val pressure: Float,
    val tiltRadians: Float,
    val orientationRadians: Float,
    val eraser: Boolean = false,
    val primaryButton: Boolean = false,
    val secondaryButton: Boolean = false,
)

/** 笔的数值换算。全部是纯函数，单测直接钉。 */
object PenMath {
    /** 协议量程：与 Rust 侧 MAX_PEN_PRESSURE 一致。 */
    const val PRESSURE_MAX = 1024

    /** 倾斜上限（度）：0 是笔杆垂直，±90 是放平。 */
    const val TILT_MAX_DEGREES = 90

    /** getPressure() 的 0..1 → 协议的 0..1024。超出区间一律夹住（设备偶尔报 1.02）。 */
    fun pressure(raw: Float): Int {
        if (!raw.isFinite()) return 0
        return (raw.coerceIn(0f, 1f) * PRESSURE_MAX).roundToInt()
    }

    /** 把 Android 的「倾斜角 + 方向」按 tiltX = θ·cosφ、tiltY = θ·sinφ 分解成协议的两个分量：球面分解而非经验系数，θ=0（笔杆垂直）时两分量自然为 0。 */
    fun tiltX(tiltRadians: Float, orientationRadians: Float): Int = tilt(tiltRadians, orientationRadians, true)

    /** 见 [tiltX]。 */
    fun tiltY(tiltRadians: Float, orientationRadians: Float): Int = tilt(tiltRadians, orientationRadians, false)

    private fun tilt(tiltRadians: Float, orientationRadians: Float, axisX: Boolean): Int {
        if (!tiltRadians.isFinite()) return 0
        val degrees = tiltRadians.toDouble() * 180.0 / PI
        val direction = if (orientationRadians.isFinite()) orientationRadians.toDouble() else 0.0
        val component = if (axisX) degrees * cos(direction) else degrees * sin(direction)
        return component.roundToInt().coerceIn(-TILT_MAX_DEGREES, TILT_MAX_DEGREES)
    }

    /** 方向角（弧度）→ 0..359 度。取模而不是夹取：转一圈还是同一个朝向。 */
    fun rotationDegrees(orientationRadians: Float): Int {
        if (!orientationRadians.isFinite()) return 0
        val degrees = (orientationRadians.toDouble() * 180.0 / PI).roundToInt() % 360
        return if (degrees < 0) degrees + 360 else degrees
    }

    /** 按钮 → 协议 flags；橡皮擦同时置 ERASER 与 INVERTED（物理上就是倒过来用），两种表达都认才不会出现「擦不掉」。 */
    fun flags(eraser: Boolean, primaryButton: Boolean, secondaryButton: Boolean): Int {
        var flags = 0
        if (primaryButton || secondaryButton) flags = flags or PenFlags.BARREL
        if (eraser) flags = flags or PenFlags.ERASER or PenFlags.INVERTED
        return flags
    }
}

/** 掌压抑制：笔在用时（及抬笔后 500 ms 内）把手掌/手指的触摸整批丢掉；取 500 ms 是因为手掌常比笔晚抬，一抬就恢复会让掌根补一批触摸、笔迹末尾跳一下。守卫由 [TouchCapture] 与 [PenCapture] 共用，两边必须是同一个时钟。 */
class PalmGuard(val windowMs: Long = 500L) {
    /** 用一个够远的历史值初始化，避免 first event 就被判定成「刚用完笔」。 */
    private var lastPenAt = Long.MIN_VALUE / 2

    fun notePen(now: Long) {
        lastPenAt = now
    }

    fun fingerBlocked(now: Long): Boolean {
        val since = now - lastPenAt
        return since in 0 until windowMs
    }
}

/** 笔的发送侧：开关、换算、掌压窗口。 */
class PenStream(
    private val sink: Sink,
    private val geometry: Geometry = Geometry.Identity,
    val palm: PalmGuard = PalmGuard(),
) {
    fun interface Sink {
        /** 返回 false 表示对端没协商笔能力（FFI 回了 1）。 */
        fun pen(
            phase: PenPhase,
            x: Int,
            y: Int,
            pressure: Int,
            tiltX: Int,
            tiltY: Int,
            rotation: Int,
            flags: Int,
        ): Boolean
    }

    /** 手写笔总开关，由设置项 `stylus.passthrough` 决定（默认关）。 */
    var enabled: Boolean = false

    /** 因限速丢掉的历史采样数（诊断用）。 */
    var droppedHistory: Long = 0L
        private set

    fun onSample(sample: PenSample, now: Long, historySamples: Int = 0): Boolean {
        if (!enabled) return false
        // 笔有任何动作就刷新掌压窗口：抬笔之后 500 ms 内手指仍然算掌压。
        palm.notePen(now)
        if (historySamples > 0) droppedHistory += historySamples
        return sink.pen(
            phase = sample.phase,
            x = geometry.x(sample.x),
            y = geometry.y(sample.y),
            pressure = PenMath.pressure(sample.pressure),
            tiltX = PenMath.tiltX(sample.tiltRadians, sample.orientationRadians),
            tiltY = PenMath.tiltY(sample.tiltRadians, sample.orientationRadians),
            rotation = PenMath.rotationDegrees(sample.orientationRadians),
            flags = PenMath.flags(sample.eraser, sample.primaryButton, sample.secondaryButton),
        )
    }
}

/** 从 MotionEvent 抽笔事件，只认 TOOL_TYPE_STYLUS / TOOL_TYPE_ERASER；手指事件返回 false，交给 [TouchCapture] 或原来的语义层。 */
class PenCapture(
    private val stream: PenStream,
    private val clock: () -> Long = { SystemClock.uptimeMillis() },
) {
    /** 直接走 Native 的常用构造：palm 必须与 TouchCapture 共用同一个实例。 */
    constructor(handle: Long, geometry: Geometry, palm: PalmGuard) : this(
        PenStream(NativePenSink(handle), geometry, palm),
    )

    var enabled: Boolean
        get() = stream.enabled
        set(value) {
            stream.enabled = value
        }

    /** 掌压守卫：接线时把这个实例交给 TouchCapture。 */
    val palm: PalmGuard get() = stream.palm

    val droppedHistory: Long get() = stream.droppedHistory

    /** 返回 true 表示这次事件是笔、且已被消费；手指/鼠标事件一律返回 false。 */
    fun onTouchEvent(event: MotionEvent): Boolean {
        if (!stream.enabled) return false
        if (event.pointerCount < 1) return false
        val toolType = event.getToolType(0)
        if (toolType != RawPointer.TOOL_TYPE_STYLUS && toolType != RawPointer.TOOL_TYPE_ERASER) {
            return false
        }
        val phase = when (event.actionMasked) {
            MotionEvent.ACTION_DOWN -> PenPhase.DOWN
            MotionEvent.ACTION_MOVE -> PenPhase.MOVE
            MotionEvent.ACTION_UP -> PenPhase.UP
            MotionEvent.ACTION_CANCEL -> PenPhase.CANCEL
            // 笔的悬停（HOVER_MOVE）没有对应的协议阶段：硬映射成 Move 会在没有按下时画出一串点。
            else -> return false
        }
        val sample = PenSample(
            phase = phase,
            x = event.getX(),
            y = event.getY(),
            pressure = event.getPressure(),
            tiltRadians = event.getAxisValue(MotionEvent.AXIS_TILT),
            orientationRadians = event.getAxisValue(MotionEvent.AXIS_ORIENTATION),
            eraser = toolType == RawPointer.TOOL_TYPE_ERASER,
            primaryButton = (event.buttonState and MotionEvent.BUTTON_STYLUS_PRIMARY) != 0,
            secondaryButton = (event.buttonState and MotionEvent.BUTTON_STYLUS_SECONDARY) != 0,
        )
        // 每个事件最多一批：与触摸同一条限速规则，避免历史采样把链路刷爆。
        stream.onSample(sample, clock(), event.historySize)
        return true
    }
}

/** 直接调用 [Native.sendPen] 的发送端：字段逐个过 FFI，单笔事件不值得再打一份缓冲。 */
private class NativePenSink(private val handle: Long) : PenStream.Sink {
    private var warnedUnsupported = false

    /** 首帧成功只报一次，理由同 [TouchCapture] 的 sendTouch。 */
    private var loggedFirst = false

    override fun pen(
        phase: PenPhase,
        x: Int,
        y: Int,
        pressure: Int,
        tiltX: Int,
        tiltY: Int,
        rotation: Int,
        flags: Int,
    ): Boolean {
        val rc = Native.sendPen(handle, phase.wire, x, y, pressure, tiltX, tiltY, rotation, flags)
        if (rc == 1) {
            if (!warnedUnsupported) {
                warnedUnsupported = true
                Log.w(TAG, "对端没有协商手写笔能力，事件已丢弃（检查被控端是否为支持 CAP_PEN 的版本）")
            }
            return false
        }
        if (rc != 0) Log.w(TAG, "sendPen 失败：rc=" + rc)
        if (rc == 0 && !loggedFirst) {
            loggedFirst = true
            Log.i(TAG, "手写笔首帧已发送(phase=" + phase + ", x=" + x + ", y=" + y + ")")
        }
        return rc == 0
    }

    private companion object {
        const val TAG = "PenCapture"
    }
}
