package com.hrafnspan.mobile

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** 屏幕共享的粗粒度阶段；界面只认这四种，不把 MediaCodec 的内部状态漏出去。 */
enum class CapturePhase { IDLE, RUNNING, STOPPED, ERROR }

/** 页面要显示的全部事实：服务在后台跑、Activity 可能被旋转/重建，这个对象的单例是唯一状态源，界面只做 collect，不自己攒统计（否则转屏后数字归零）。 */
data class ScreenCaptureUiState(
    val phase: CapturePhase = CapturePhase.IDLE,
    val width: Int = 0,
    val height: Int = 0,
    val frames: Long = 0,
    val bytes: Long = 0,
    val fps: Double = 0.0,
    val mbps: Double = 0.0,
    val elapsedMs: Long = 0,
    val firstFrameMs: Long = -1,
    val keyFrames: Int = 0,
    val screenOff: Boolean = false,
    val filePath: String = "",
    val fileBytes: Long = 0,
    val message: String = "尚未开始：点「开始共享」后系统会请求录屏授权",
) {
    val running: Boolean get() = phase == CapturePhase.RUNNING
    val statsLine: String get() = if (width > 0) {
        ScreenCaptureConfig.statsLine(width, height, fps, mbps, bytes)
    } else {
        "采集尺寸待授权后确定"
    }
    val firstFrameLine: String get() = if (firstFrameMs >= 0) {
        "首帧 " + firstFrameMs + " ms"
    } else {
        "首帧等待中"
    }
}

/** 进程内单例：服务写、页面读，进程被杀后自然归零。 */
object ScreenCaptureState {

    private val _state = MutableStateFlow(ScreenCaptureUiState())
    val state: StateFlow<ScreenCaptureUiState> = _state.asStateFlow()

    fun publish(value: ScreenCaptureUiState) {
        _state.value = value
    }

    fun update(transform: (ScreenCaptureUiState) -> ScreenCaptureUiState) {
        _state.value = transform(_state.value)
    }
}
