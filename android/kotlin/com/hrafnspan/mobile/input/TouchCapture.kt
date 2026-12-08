package com.hrafnspan.mobile.input

import android.os.SystemClock
import android.util.Log
import android.view.MotionEvent
import com.hrafnspan.mobile.Native
import com.hrafnspan.mobile.SettingsStore
import java.nio.ByteBuffer
import java.nio.ByteOrder
import kotlin.math.roundToInt

/** 原始多指触摸采集（Windows 原生触摸 / WM_POINTER 的输入端）：除 [TouchCapture] 是从 MotionEvent 抽字段的薄适配层外，阶段选择/坐标换算/定长打包/掌压抑制都是纯 Kotlin，单测在 JVM 上跑。
 *  与语义层 [TouchMapper] 互斥：`raw.touch` 打开时手指事件全走这里，被控端按 Windows 触摸语义处理；关着时保持鼠标语义路径不变。 */

/** 触摸阶段。`wire` 是跨 FFI 的阶段字节，与 Rust 侧 touch_phase_from_byte 一一对应。 */
enum class TouchPhase(val wire: Int) {
    START(0),
    MOVE(1),
    END(2),
    CANCEL(3),
}

/** 一个触点，坐标已是桌面像素。 */
data class TouchPoint(val id: Int, val x: Int, val y: Int, val radiusX: Int, val radiusY: Int)

/** 从 MotionEvent 抽出来的最小触点信息（视图像素）；默认 toolType 按手指算，只有明确标成 STYLUS/ERASER 的才交给笔那条流。 */
data class RawPointer(
    val id: Int,
    val x: Float,
    val y: Float,
    val toolMajor: Float = 0f,
    val toolType: Int = TOOL_TYPE_FINGER,
) {
    companion object {
        /** 与 android.view.MotionEvent.TOOL_TYPE_* 的取值一致（不想让纯逻辑依赖 Android 桩类）。 */
        const val TOOL_TYPE_FINGER = 1
        const val TOOL_TYPE_STYLUS = 2
        const val TOOL_TYPE_ERASER = 4
    }
}

/** 视图像素 → 桌面像素。抽成接口是为了单测能塞一个恒等映射。 */
interface Geometry {
    fun x(viewX: Float): Int

    fun y(viewY: Float): Int

    /** 恒等映射：只用于单测和「还没出画」的瞬间（那时坐标本来也没意义）。 */
    object Identity : Geometry {
        override fun x(viewX: Float): Int = viewX.roundToInt()

        override fun y(viewY: Float): Int = viewY.roundToInt()
    }
}

/** 按 View 与远端画面的尺寸比例换算（与 MainActivity.toRemoteX/Y 同一套比例），差别是四舍五入而非截断，越界一律夹进画面。 */
class ViewportGeometry(
    private val viewWidth: Int,
    private val viewHeight: Int,
    private val remoteWidth: Int,
    private val remoteHeight: Int,
) : Geometry {
    override fun x(viewX: Float): Int = scale(viewX, viewWidth, remoteWidth)

    override fun y(viewY: Float): Int = scale(viewY, viewHeight, remoteHeight)

    private fun scale(value: Float, viewSize: Int, remoteSize: Int): Int {
        if (viewSize <= 0 || remoteSize <= 0) return value.roundToInt().coerceAtLeast(0)
        return (value * remoteSize / viewSize).roundToInt().coerceIn(0, remoteSize - 1)
    }
}

/** 定长触点打包，与 Rust 侧 orm_send_touch 的线上布局严格一致，20 字节/触点小端：id u8 + 3 字节对齐（填 0）+ x i32 + y i32 + radiusX u32 + radiusY u32；阶段作为独立参数过 FFI，不塞进每个触点。 */
object TouchPacket {
    const val BYTES_PER_POINT = 20

    /** 与协议 MAX_TOUCH_POINTS 一致：再多就不是正常手指了。 */
    const val MAX_POINTS = 10

    /** 写进调用方给的缓冲区（线上复用一块直接缓冲区），返回写入字节数；超出 [MAX_POINTS] 直接截断——越界写在 JNI 里就是 native 崩溃。 */
    fun packInto(points: List<TouchPoint>, out: ByteBuffer): Int {
        out.order(ByteOrder.LITTLE_ENDIAN)
        out.clear()
        var count = 0
        for (p in points) {
            if (count >= MAX_POINTS) break
            out.put(p.id.toByte())
            // 3 字节对齐：Rust 侧只跳过、不校验，这里显式填 0 让 hex dump 可读。
            out.put(0)
            out.put(0)
            out.put(0)
            out.putInt(p.x)
            out.putInt(p.y)
            out.putInt(p.radiusX)
            out.putInt(p.radiusY)
            count++
        }
        return count * BYTES_PER_POINT
    }

    /** 打包成新数组（单测/诊断用；线上路径走 [packInto] 避免每帧分配）。 */
    fun pack(points: List<TouchPoint>): ByteArray {
        val out = ByteArray(minOf(points.size, MAX_POINTS) * BYTES_PER_POINT)
        val buffer = ByteBuffer.wrap(out).order(ByteOrder.LITTLE_ENDIAN)
        val written = packInto(points, buffer)
        return if (written == out.size) out else out.copyOf(written)
    }

    /** 解回触点列表；长度不是 [BYTES_PER_POINT] 的整数倍就抛异常（说明布局已经错位）。 */
    fun unpack(bytes: ByteArray, offset: Int = 0, length: Int = bytes.size - offset): List<TouchPoint> {
        require(length % BYTES_PER_POINT == 0) {
            "触点字节数必须是 " + BYTES_PER_POINT + " 的整数倍：$length"
        }
        val buffer = ByteBuffer.wrap(bytes, offset, length).order(ByteOrder.LITTLE_ENDIAN)
        val out = ArrayList<TouchPoint>(length / BYTES_PER_POINT)
        while (buffer.remaining() >= BYTES_PER_POINT) {
            val id = buffer.get().toInt() and 0xFF
            buffer.position(buffer.position() + 3)
            val x = buffer.int
            val y = buffer.int
            val radiusX = buffer.int
            val radiusY = buffer.int
            out.add(TouchPoint(id, x, y, radiusX, radiusY))
        }
        return out
    }
}

/** MotionEvent 的动作，映射成协议友好的枚举（纯逻辑不认 Android 的整数码）。 */
enum class TouchAction { DOWN, UP, MOVE, CANCEL, POINTER_DOWN, POINTER_UP }

/** 一次 MotionEvent 摊平后要发的一批：阶段 + 参与本批的触点（视图像素）。 */
data class TouchBatch(val phase: TouchPhase, val pointers: List<RawPointer>)

/** 阶段选择：把 Android 的动作码翻译成协议的阶段，并按触点挑出本次该发哪几个。 */
object TouchPhases {
    /** 按下/抬起只针对「那一个触点」：多指时抬起一根不能结束整组——Windows 的 pointer 消息按触点记账，整组结束只由 CANCEL（或最后一根 UP）表达。 */
    fun select(action: TouchAction, affectedId: Int, pointers: List<RawPointer>): TouchBatch? {
        fun only(id: Int): List<RawPointer> = pointers.filter { it.id == id }

        return when (action) {
            TouchAction.DOWN, TouchAction.POINTER_DOWN -> {
                val one = only(affectedId)
                if (one.isEmpty()) null else TouchBatch(TouchPhase.START, one)
            }

            TouchAction.MOVE -> {
                if (pointers.isEmpty()) {
                    null
                } else {
                    TouchBatch(TouchPhase.MOVE, pointers.take(TouchPacket.MAX_POINTS))
                }
            }

            TouchAction.UP, TouchAction.POINTER_UP -> {
                val one = only(affectedId)
                if (one.isEmpty()) null else TouchBatch(TouchPhase.END, one)
            }

            TouchAction.CANCEL -> TouchBatch(TouchPhase.CANCEL, pointers.take(TouchPacket.MAX_POINTS))
        }
    }
}

/** 原始触摸的发送侧：开关、换算、掌压抑制、限速都在这里。
 *  限速只有一条规则——每个 MotionEvent 最多一批：两次回调之间 Android 会攒 2–8 个历史采样，逐点发会让链路突发、被控端注入队列更卡，取最新位置视觉上没区别但事件量有界。 */
class TouchStream(
    private val sink: Sink,
    private val geometry: Geometry = Geometry.Identity,
    private val palm: PalmGuard? = null,
) {
    fun interface Sink {
        /** 返回 false 表示对端没协商这个能力（FFI 回了 1），本帧没发出去。 */
        fun touch(phase: TouchPhase, points: List<TouchPoint>): Boolean
    }

    /** 原始触摸总开关，由设置项 `raw.touch` 决定（默认关）。 */
    var enabled: Boolean = false

    /** 因掌压抑制丢掉的手指批次数（诊断用）。 */
    var droppedByPalm: Long = 0L
        private set

    /** 因「每帧最多一批」丢掉的历史采样数（诊断用）。 */
    var droppedHistory: Long = 0L
        private set

    fun onBatch(batch: TouchBatch, now: Long, historySamples: Int = 0): Boolean {
        if (!enabled) return false
        if (batch.phase != TouchPhase.END && batch.phase != TouchPhase.CANCEL &&
            palm?.fingerBlocked(now) == true) {
            droppedByPalm++
            return false
        }
        if (historySamples > 0) droppedHistory += historySamples
        val points = ArrayList<TouchPoint>(batch.pointers.size)
        for (raw in batch.pointers) {
            val radius = radiusOf(raw.toolMajor)
            points.add(
                TouchPoint(
                    id = raw.id and 0xFF,
                    x = geometry.x(raw.x),
                    y = geometry.y(raw.y),
                    radiusX = radius,
                    radiusY = radius,
                ),
            )
        }
        if (points.isEmpty() && batch.phase != TouchPhase.CANCEL) return false
        return sink.touch(batch.phase, points)
    }

    /** getToolMajor 是接触椭圆的长轴，半径取一半；拿不到（0/NaN）就填 0，让被控端用默认值。 */
    private fun radiusOf(toolMajor: Float): Int {
        if (!toolMajor.isFinite() || toolMajor <= 0f) return 0
        return (toolMajor / 2f).roundToInt().coerceIn(0, 0xFFFF)
    }
}

/** 从 MotionEvent 抽原始触摸并发出，只处理手指：笔由 [PenCapture] 单独成流，混在一起压力/倾斜信息会在触摸路径上被丢光。 */
class TouchCapture(
    private val stream: TouchStream,
    private val clock: () -> Long = { SystemClock.uptimeMillis() },
) {
    private val handler by lazy { android.os.Handler(android.os.Looper.getMainLooper()) }
    private var held = emptyList<RawPointer>()
    private val holdUpdate = object : Runnable {
        override fun run() {
            if (!stream.enabled || held.isEmpty()) return
            stream.onBatch(TouchBatch(TouchPhase.MOVE, held), clock())
            handler.postDelayed(this, 65L)
        }
    }

    /** 直接走 Native 的常用构造：MainActivity 只需要给句柄、几何和掌压守卫。 */
    constructor(handle: Long, geometry: Geometry, palm: PalmGuard? = null) : this(
        TouchStream(NativeSink(handle), geometry, palm),
    )

    var enabled: Boolean
        get() = stream.enabled
        set(value) {
            if (!value) cancel()
            stream.enabled = value
        }

    fun cancel() {
        if (held.isNotEmpty()) {
            handler.removeCallbacks(holdUpdate)
            stream.onBatch(TouchBatch(TouchPhase.CANCEL, emptyList()), clock())
            held = emptyList()
        }
    }

    val droppedHistory: Long get() = stream.droppedHistory

    val droppedByPalm: Long get() = stream.droppedByPalm

    /** 处理一次触摸事件；返回 true 表示被原始触摸消费，调用方不该再交给语义层（否则同一根手指被注入两次）。 */
    fun onTouchEvent(event: MotionEvent): Boolean {
        if (!stream.enabled) return false
        val action = actionOf(event.actionMasked) ?: return false
        if (action == TouchAction.CANCEL) {
            val wasHeld = held.isNotEmpty()
            cancel()
            return wasHeld
        }
        if (action == TouchAction.DOWN) cancel()
        val affectedId = if (
            action == TouchAction.DOWN || action == TouchAction.UP ||
            action == TouchAction.POINTER_DOWN || action == TouchAction.POINTER_UP
        ) {
            event.getPointerId(event.actionIndex)
        } else {
            -1
        }
        val pointers = ArrayList<RawPointer>(event.pointerCount)
        for (index in 0 until event.pointerCount) {
            val toolType = event.getToolType(index)
            // 笔不走触摸：它有自己的流，而且笔尖落在屏幕上时手指本来就是掌压。
            if (toolType != RawPointer.TOOL_TYPE_FINGER) continue
            pointers.add(
                RawPointer(
                    id = event.getPointerId(index),
                    x = event.getX(index),
                    y = event.getY(index),
                    toolMajor = event.getToolMajor(index),
                    toolType = toolType,
                ),
            )
        }
        if (pointers.isEmpty()) return false
        val batch = TouchPhases.select(action, affectedId, pointers) ?: return false
        // 每帧最多一批：historySize 只计数不逐点发（见 TouchStream 的类注释）。
        val sent = stream.onBatch(batch, clock(), event.historySize)
        if (!sent && held.isEmpty()) return false
        held = if (action == TouchAction.UP || action == TouchAction.POINTER_UP) {
            pointers.filter { it.id != affectedId }
        } else {
            pointers
        }
        handler.removeCallbacks(holdUpdate)
        if (held.isNotEmpty()) handler.postDelayed(holdUpdate, 65L)
        return true
    }

    private fun actionOf(actionMasked: Int): TouchAction? = when (actionMasked) {
        MotionEvent.ACTION_DOWN -> TouchAction.DOWN
        MotionEvent.ACTION_UP -> TouchAction.UP
        MotionEvent.ACTION_MOVE -> TouchAction.MOVE
        MotionEvent.ACTION_CANCEL -> TouchAction.CANCEL
        MotionEvent.ACTION_POINTER_DOWN -> TouchAction.POINTER_DOWN
        MotionEvent.ACTION_POINTER_UP -> TouchAction.POINTER_UP
        else -> null
    }
}

/** 直接调用 [Native.sendTouch] 的发送端：复用一块直接缓冲区，避免每帧再分配。 */
private class NativeSink(private val handle: Long) : TouchStream.Sink {
    private val buffer: ByteBuffer = ByteBuffer
        .allocateDirect(TouchPacket.BYTES_PER_POINT * TouchPacket.MAX_POINTS)
        .order(ByteOrder.LITTLE_ENDIAN)
    private var warnedUnsupported = false

    /** 首帧成功只报一次：这是「链路真的通了」的证据，但不能每帧刷日志。 */
    private var loggedFirst = false

    override fun touch(phase: TouchPhase, points: List<TouchPoint>): Boolean {
        val length = TouchPacket.packInto(points, buffer)
        buffer.position(0)
        val rc = Native.sendTouch(handle, buffer, length, phase.wire)
        if (rc == 1) {
            if (!warnedUnsupported) {
                warnedUnsupported = true
                Log.w(TAG, "对端没有协商原始触摸能力，事件已丢弃（检查被控端是否为支持 CAP_TOUCH 的版本）")
            }
            return false
        }
        if (rc != 0) Log.w(TAG, "sendTouch 失败：rc=" + rc + " len=" + length)
        if (rc == 0 && !loggedFirst) {
            loggedFirst = true
            Log.i(TAG, "原始触摸首帧已发送(" + points.size + " 触点, " + length + " 字节)")
        }
        return rc == 0
    }

    private companion object {
        const val TAG = "TouchCapture"
    }
}

/** 把设置里的两个开关灌进采集器：键名只在 SettingsStore 定义一次，这里不写字面量，否则改键就会出现「设置页改了、采集器还在读旧键」。 */
object CaptureSwitches {
    fun apply(store: SettingsStore, touch: TouchCapture, pen: PenCapture) {
        val settings = store.load()
        touch.enabled = settings.rawTouch
        pen.enabled = settings.stylusPassthrough
    }
}
