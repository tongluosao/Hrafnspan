package com.hrafnspan.mobile

import android.util.Log

/** 连接策略的下发口：把设置里那一档翻成 Rust 需要的三元组并调 native 下发（对应 orm_set_connect_race：mode 0=serial 1=parallel 2=stagger，maxParallel 1..8，staggerMs 0..5000）。
 *  单独一层是因为三个调用点（App 启动、建会话前、设置页改档）拼参数必须只有一份；调原生抽成函数参数，JVM 单测传假实现断言「档位 → (mode, max, stagger)」。 */
object ConnectRace {
    private const val TAG = "Hrafnspan"

    /** 一次下发的完整内容：三项必须一起给——Rust 侧 max_parallel <= 0 表示「这个字段不改」，只改 mode 会让「串行(max=1)」切回「错峰」时仍带着 1 的上限，错峰退化成串行。 */
    data class Plan(val mode: Int, val maxParallel: Int, val staggerMs: Int)

    /** 纯函数：档位 → 下发内容。三档与 Rust 的 RaceMode / 默认值逐项对应。 */
    fun plan(policy: String): Plan {
        val (mode, maxParallel, staggerMs) = SessionDefaults.raceParams(policy)
        return Plan(mode, maxParallel, staggerMs)
    }

    /** 一次原生下发。默认实现是真实 JNI；单测传入记录/拒绝用的假实现。 */
    fun apply(
        policy: String,
        send: (mode: Int, maxParallel: Int, staggerMs: Int) -> Int = { mode, maxParallel, staggerMs ->
            Native.setConnectRace(mode, maxParallel, staggerMs)
        },
    ): Int {
        val plan = plan(policy)
        val rc = try {
            send(plan.mode, plan.maxParallel, plan.staggerMs)
        } catch (t: Throwable) {
            // 原生库没注册这个方法（旧 .so）也不该让连接入口崩：记一条日志，按默认档继续。
            note("连接策略下发失败（原生方法不可用）：" + t, warn = true)
            -1
        }
        if (rc == 0) {
            note(
                "连接策略已下发：" + SessionDefaults.normalizeConnectRace(policy) +
                    " (mode=" + plan.mode + ", max=" + plan.maxParallel +
                    ", stagger=" + plan.staggerMs + "ms)",
                warn = false,
            )
        } else {
            note("连接策略下发被拒绝 rc=" + rc + " policy=" + policy, warn = true)
        }
        return rc
    }

    /** 启动路径用：读设置里的档位再下发，返回原生返回值（0 = 生效）；读盘或下发失败都不抛——连接策略是优化项，坏值退回错峰就够。 */
    fun send(
        settings: SettingsStore,
        send: (mode: Int, maxParallel: Int, staggerMs: Int) -> Int = { mode, maxParallel, staggerMs ->
            Native.setConnectRace(mode, maxParallel, staggerMs)
        },
    ): Int = apply(settings.load().connectRace, send)

    /** Java 侧（MainActivity）的便捷入口：Java 调不到 Kotlin 带默认参数的函数（默认值被编译成 `send$default`），所以给一个只收 [SettingsStore] 的版本。 */
    fun sendFromSettings(settings: SettingsStore): Int = send(settings) { mode, maxParallel, staggerMs ->
        Native.setConnectRace(mode, maxParallel, staggerMs)
    }

    /** 写一条 logcat：纯 JVM 单测里 android.jar 的 Log 只会抛「not mocked」，这条日志本身不值得让整个档位切换失败，所以吞掉。 */
    private fun note(message: String, warn: Boolean) {
        try {
            if (warn) Log.w(TAG, message) else Log.i(TAG, message)
        } catch (t: Throwable) {
            // JVM 单测：没有 android.util.Log 实现，忽略。
        }
    }
}
