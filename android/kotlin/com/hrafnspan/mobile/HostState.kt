package com.hrafnspan.mobile

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/** 被控端的粗粒度阶段。界面只认这四种，不把 MediaCodec / TCP 的内部状态漏出去。 */
enum class HostPhase { IDLE, LISTENING, STREAMING, ERROR }

/** 被控端页面要显示的全部事实：服务在后台跑、页面可能被旋转/重建，这个单例是唯一状态源，页面只做 collect；logLines 给验收对账用，每条输入都带「收到 → 换算后」两个坐标。 */
data class HostUiState(
    val phase: HostPhase = HostPhase.IDLE,
    val port: Int = HostService.DEFAULT_PORT,
    val pairCode: String = "",
    val noAuth: Boolean = false,
    val width: Int = 0,
    val height: Int = 0,
    val frames: Long = 0,
    val bytes: Long = 0,
    val dropped: Long = 0,
    val clients: Int = 0,
    val fps: Double = 0.0,
    val mbps: Double = 0.0,
    val injected: Long = 0,
    val screenOff: Boolean = false,
    val inputReady: Boolean = false,
    val logLines: List<String> = emptyList(),
    val message: String = "尚未开始：点「开始被控」后系统会请求录屏授权",
) {
    val running: Boolean get() = phase == HostPhase.LISTENING || phase == HostPhase.STREAMING
}

/** 进程内单例：服务写、页面读，进程被杀后自然归零。 */
object HostState {

    private val _state = MutableStateFlow(HostUiState())
    val state: StateFlow<HostUiState> = _state.asStateFlow()

    fun publish(value: HostUiState) {
        _state.value = value
    }

    fun update(transform: (HostUiState) -> HostUiState) {
        _state.value = transform(_state.value)
    }

    /** 追加一行调试日志，只保留最近 [MAX_LINES] 行：验收时要看得到刚点的那一下。 */
    fun log(line: String) {
        val stamp = android.text.format.DateFormat.format("HH:mm:ss", System.currentTimeMillis()).toString()
        _state.value = _state.value.copy(
            logLines = (_state.value.logLines + (stamp + " " + line)).takeLast(MAX_LINES),
        )
    }

    fun clearLog() {
        _state.value = _state.value.copy(logLines = emptyList())
    }

    const val MAX_LINES = 14
}
