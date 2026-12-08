package com.hrafnspan.mobile.input

import kotlin.math.abs
import kotlin.math.exp
import kotlin.math.hypot

/** 把 Android 的触摸/鼠标原始事件翻译成被控端能理解的指针动作：纯 Kotlin、零 Android 依赖，JVM 单测可直接跑，所有时间由调用方传入以便确定性回放。
 *  两种手感：DIRECT 等同 Windows 触摸屏（按下即左键按住、移动即拖拽、抬起松开）；TOUCHPAD 滑动只移光标、轻点=左键、长按=右键、双指=滚动/缩放。
 *  双指滚动带惯性，捏合映射成 Ctrl+滚轮（与 Windows 的「捏合缩放」一致）。 */
class TouchMapper @JvmOverloads constructor(
    private val sink: Sink,
    private val log: Logger = Logger.None,
) {
    interface Sink {
        fun moveTo(x: Int, y: Int)
        fun moveBy(dx: Int, dy: Int)
        fun button(button: Int, down: Boolean)
        fun wheel(notches: Int, horizontal: Boolean, ctrl: Boolean)
    }

    fun interface Logger {
        fun debug(message: String)

        companion object {
            val None = Logger { }
        }
    }

    enum class Mode { DIRECT, TOUCHPAD }

    companion object {
        const val BUTTON_LEFT = 0
        const val BUTTON_RIGHT = 1
        const val BUTTON_MIDDLE = 2

        /** 抬起后惯性滚动的衰减时间常数（毫秒）。越大滑得越远。 */
        private const val FLING_TAU_MS = 180.0
        private const val FLING_MAX_MS = 900L
        private const val FLING_MIN_NOTCHES_PER_SEC = 1.5
    }

    var mode: Mode = Mode.DIRECT
        set(value) {
            if (field == value) return
            releaseAll()
            field = value
            log.debug("touch mode -> " + value.name)
        }

    // 手感参数：集中放这里，真机调参不用翻逻辑。
    var gain = 1.6f
    var wheelNotchPx = 40f
    var longPressMs = 500L
    var tapMaxMs = 180L
    var doubleTapMs = 300L
    var slopPx = 8f
    var pinchStep = 0.05f

    private var down = false
    private var downX = 0
    private var downY = 0
    private var downAt = 0L
    private var moved = false
    private var longFired = false
    private var lastX = 0
    private var lastY = 0

    private var twoFinger = false
    private var secondDownAt = 0L
    private var secondMoved = false
    private var lastAvgX = 0f
    private var lastAvgY = 0f
    private var scrollAcc = 0f
    private var scrollAccX = 0f
    private var pinchBase = 0f
    private var averageDistance = 0f

    private var flingVx = 0f
    private var flingVy = 0f
    private var flingStartedAt = 0L
    private var flingFx = 0f
    private var flingFy = 0f

    private var lastTapAt = 0L
    private var lastTapX = 0
    private var lastTapY = 0

    private var leftDown = false
    private var rightDown = false

    fun isGestureActive(): Boolean = down || twoFinger

    // ---- 单指 ----

    fun onDown(x: Int, y: Int, now: Long) {
        down = true
        downX = x; downY = y; lastX = x; lastY = y
        downAt = now; moved = false; longFired = false
        flingVx = 0f; flingVy = 0f
        if (mode == Mode.DIRECT) {
            sink.moveTo(x, y)
            press(BUTTON_LEFT, true)
        }
    }

    fun onMove(x: Int, y: Int, now: Long) {
        if (!down) return
        if (twoFinger) {
            // 双指移动由 onTwoMove 处理（它一次拿到两根手指的坐标），这里忽略单指事件。
            return
        }
        val dx = (x - downX).toFloat()
        val dy = (y - downY).toFloat()
        if (hypot(dx, dy) > slopPx) moved = true
        when (mode) {
            Mode.DIRECT -> sink.moveTo(x, y)
            Mode.TOUCHPAD -> {
                // 触控板模式只发相对位移：光标位置由控制端维护，本地不假设它在哪。
                val stepX = (x - lastX) * gain
                val stepY = (y - lastY) * gain
                emitRelative(stepX, stepY)
            }
        }
        lastX = x; lastY = y
    }

    fun onUp(x: Int, y: Int, now: Long) {
        if (!down) return
        down = false
        if (twoFinger) {
            finishTwoFinger(now)
            return
        }
        val quickTap = !moved && (now - downAt) <= tapMaxMs
        when (mode) {
            Mode.DIRECT -> {
                if (longFired) {
                    // 长按已经发过右键，抬起不再补发，避免在菜单上多一次点击。
                } else {
                    sink.moveTo(x, y)
                    press(BUTTON_LEFT, false)
                }
            }
            Mode.TOUCHPAD -> {
                if (!longFired && quickTap) {
                    val isDouble = lastTapAt != 0L && (now - lastTapAt) <= doubleTapMs &&
                        abs(x - lastTapX) <= slopPx * 2 && abs(y - lastTapY) <= slopPx * 2
                    click(BUTTON_LEFT)
                    if (isDouble) {
                        // 第一次轻点已经发过一次左键单击，第二次补的这一次构成双击。
                        lastTapAt = 0L
                    } else {
                        lastTapAt = now; lastTapX = x; lastTapY = y
                    }
                }
            }
        }
        moved = false
        longFired = false
    }

    fun onCancel() {
        down = false
        twoFinger = false
        releaseAll()
    }

    /** 手指按住不动到点后由调用方触发（Activity 用 Handler 定时）。 */
    fun onLongPress(now: Long) {
        if (!down || twoFinger || moved || longFired) return
        if (now - downAt < longPressMs) return
        longFired = true
        when (mode) {
            Mode.DIRECT -> {
                // 触摸屏长按 = 右键：先松开左键（如果按着），再补一次右键按下/抬起。
                if (leftDown) press(BUTTON_LEFT, false)
                click(BUTTON_RIGHT)
            }
            Mode.TOUCHPAD -> click(BUTTON_RIGHT)
        }
        log.debug("long press -> right click mode=" + mode.name)
    }

    // ---- 双指 ----

    fun onSecondDown(x1: Int, y1: Int, x2: Int, y2: Int, now: Long) {
        if (!down) return
        if (mode == Mode.DIRECT && leftDown) {
            // 第二根手指落下说明用户要滚动/缩放，不是拖拽：先放开左键。
            press(BUTTON_LEFT, false)
        }
        twoFinger = true
        secondDownAt = now
        secondMoved = false
        lastAvgX = (x1 + x2) / 2f
        lastAvgY = (y1 + y2) / 2f
        scrollAcc = 0f; scrollAccX = 0f
        pinchBase = hypot((x2 - x1).toFloat(), (y2 - y1).toFloat())
        averageDistance = pinchBase
    }

    fun onTwoMove(x1: Int, y1: Int, x2: Int, y2: Int) {
        if (!twoFinger) return
        val avgX = (x1 + x2) / 2f
        val avgY = (y1 + y2) / 2f
        val dx = avgX - lastAvgX
        val dy = avgY - lastAvgY
        if (hypot((avgX - downX), (avgY - downY)) > slopPx) secondMoved = true
        lastAvgX = avgX; lastAvgY = avgY

        val distance = hypot((x2 - x1).toFloat(), (y2 - y1).toFloat())
        averageDistance = distance
        if (pinchBase > 1f && distance > 1f) {
            val ratio = distance / pinchBase
            if (ratio >= 1f + pinchStep) {
                sink.wheel(1, horizontal = false, ctrl = true)
                pinchBase = distance
            } else if (ratio <= 1f - pinchStep) {
                sink.wheel(-1, horizontal = false, ctrl = true)
                pinchBase = distance
            }
        }

        scrollAcc += -dy
        scrollAccX += dx
        drainWheel()
    }

    fun onSecondUp(now: Long) {
        if (!twoFinger) return
        finishTwoFinger(now)
    }

    private fun finishTwoFinger(now: Long) {
        twoFinger = false
        val dt = (now - secondDownAt).coerceAtLeast(1L)
        val notchesPerMsY = (scrollAcc / dt)
        // 双指轻点（没移动、时间短）在触控板模式下是右键。
        if (mode == Mode.TOUCHPAD && !secondMoved && (now - secondDownAt) <= tapMaxMs) {
            click(BUTTON_RIGHT)
        }
        if (mode == Mode.DIRECT || secondMoved) {
            flingVy = notchesPerMsY * 1000f
            flingVx = (scrollAccX / dt) * 1000f
            flingStartedAt = now
            flingFx = 0f; flingFy = 0f
        }
        scrollAcc = 0f; scrollAccX = 0f
    }

    /** 由调用方以 ~16ms 周期驱动，用于双指抬起后的惯性滚动。 */
    fun onTick(now: Long) {
        if (flingVy == 0f && flingVx == 0f) return
        val since = now - flingStartedAt
        if (since > FLING_MAX_MS) { flingVy = 0f; flingVx = 0f; return }
        val decay = exp(-since / FLING_TAU_MS).toFloat()
        val vy = flingVy * decay
        val vx = flingVx * decay
        if (abs(vy) < FLING_MIN_NOTCHES_PER_SEC && abs(vx) < FLING_MIN_NOTCHES_PER_SEC) {
            flingVy = 0f; flingVx = 0f
            return
        }
        flingFy += vy * 0.016f
        flingFx += vx * 0.016f
        while (flingFy >= 1f) { flingFy -= 1f; sink.wheel(1, horizontal = false, ctrl = false) }
        while (flingFy <= -1f) { flingFy += 1f; sink.wheel(-1, horizontal = false, ctrl = false) }
        while (flingFx >= 1f) { flingFx -= 1f; sink.wheel(1, horizontal = true, ctrl = false) }
        while (flingFx <= -1f) { flingFx += 1f; sink.wheel(-1, horizontal = true, ctrl = false) }
    }

    // ---- 外接鼠标 ----

    fun onHoverMove(x: Int, y: Int) {
        if (!down) sink.moveTo(x, y)
    }

    fun onWheelAxis(notches: Int, horizontal: Boolean) {
        if (notches == 0) return
        sink.wheel(notches, horizontal, ctrl = false)
    }

    // ---- 内部 ----

    private fun emitRelative(dx: Float, dy: Float) {
        relFx += dx; relFy += dy
        val ix = relFx.toInt()
        val iy = relFy.toInt()
        if (ix != 0 || iy != 0) {
            relFx -= ix; relFy -= iy
            sink.moveBy(ix, iy)
        }
    }

    private var relFx = 0f
    private var relFy = 0f

    private fun drainWheel() {
        val notch = wheelNotchPx
        while (scrollAcc >= notch) { scrollAcc -= notch; sink.wheel(1, horizontal = false, ctrl = false) }
        while (scrollAcc <= -notch) { scrollAcc += notch; sink.wheel(-1, horizontal = false, ctrl = false) }
        while (scrollAccX >= notch) { scrollAccX -= notch; sink.wheel(1, horizontal = true, ctrl = false) }
        while (scrollAccX <= -notch) { scrollAccX += notch; sink.wheel(-1, horizontal = true, ctrl = false) }
    }

    private fun press(button: Int, downState: Boolean) {
        if (button == BUTTON_LEFT) {
            if (leftDown == downState) return
            leftDown = downState
        } else if (button == BUTTON_RIGHT) {
            if (rightDown == downState) return
            rightDown = downState
        }
        sink.button(button, downState)
    }

    private fun click(button: Int) {
        press(button, true)
        press(button, false)
    }

    private fun releaseAll() {
        if (leftDown) press(BUTTON_LEFT, false)
        if (rightDown) press(BUTTON_RIGHT, false)
        flingVy = 0f; flingVx = 0f
    }
}
