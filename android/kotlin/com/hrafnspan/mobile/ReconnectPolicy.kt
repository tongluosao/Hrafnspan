package com.hrafnspan.mobile

/** 断线重连的判定（纯逻辑，能脱离 Android 跑单测）：会话页 MainActivity 是 Java、真正调度的还是它自己的 Handler，这里只回答「这一次掉线该不该排重连」，把语义收在一处，设置页开关与状态行文案才不会各写一份。 */
object ReconnectPolicy {

    /** SharedPreferences 键；与 [SettingsStore.KEY_AUTO_RECONNECT] 是同一个字面量。 */
    const val KEY = "reconnect.auto"

    /** 设置里没写过时的默认值：默认自动重连。 */
    const val DEFAULT_ENABLED = true

    /** 该不该排下一次重连：用户主动断开（userClosed）永不重连；已经排了一次（reconnecting）不重复排，避免退避被并发打断、堆出一串任务；设置里关掉自动重连后，掉线就停在会话页，由状态行给提示。 */
    fun shouldRetry(autoReconnect: Boolean, userClosed: Boolean, reconnecting: Boolean): Boolean =
        autoReconnect && !userClosed && !reconnecting

    /** 关掉自动重连后状态行给的那句话：告诉用户现在停住了、去哪儿打开。 */
    fun disabledNotice(): String = "连接已断开；自动重连已关闭（设置 → 连接行为 可打开）"
}
