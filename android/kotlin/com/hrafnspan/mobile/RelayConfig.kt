package com.hrafnspan.mobile

import android.util.Log

/** 中继与打洞的下发口：把设置里存的中继/STUN 参数翻成 Rust 需要的参数并调 native 下发（对应 orm_set_relay）。
 *  中继让两端都主动连出、由中继配对转发但不解密（端到端 TLS 跑在它上面）；打洞是叠加优化，打通走 QUIC、失败回退中继。调原生抽成参数，JVM 单测传假实现。 */
object RelayConfig {
    private const val TAG = "Hrafnspan"

    /** 一次下发的完整内容：中继关闭时仍保留 STUN，供跨网扫码使用。 */
    data class Plan(
        val enabled: Boolean,
        val addr: String,
        val room: String,
        val stun: String?,
        val stunAlt: String?,
    )

    /** 纯函数：设置 → 下发内容。地址或房间名为空视为关闭。 */
    fun plan(settings: SessionDefaults): Plan {
        val addr = SessionDefaults.normalizeRelayAddr(settings.relayAddr)
        val room = settings.relayRoom.trim()
        val stun = settings.stunServer.trim().ifEmpty { null }
        val stunAlt = settings.stunAlt.trim().ifEmpty { null }
        if (addr.isEmpty() || room.isEmpty()) {
            return Plan(false, "", "", stun, stunAlt)
        }
        return Plan(
            enabled = true,
            addr = addr,
            room = room,
            stun = stun,
            stunAlt = stunAlt,
        )
    }

    /** 一次原生下发：默认实现是真实 JNI，单测传入记录用的假实现；每次下发当前值，避免沿用旧地址。 */
    fun apply(
        settings: SessionDefaults,
        send: (String?, String?, String?, String?) -> Int = { addr, room, stun, alt ->
            Native.setRelay(addr, room, stun, alt)
        },
        sendPunch: (String) -> Int = { csv -> Native.setPunchExtra(csv) },
    ): Int {
        val plan = plan(settings)
        val rc = try {
            if (plan.enabled) {
                send(plan.addr, plan.room, plan.stun, plan.stunAlt)
            } else {
                send(null, null, plan.stun, plan.stunAlt)
            }
        } catch (t: Throwable) {
            // 旧 .so 没有 setRelay 时不能让连接入口崩：记一条日志，按直连继续。
            note("中继设置下发失败（原生方法不可用）：" + t, warn = true)
            return -1
        }
        if (rc == 0) {
            note(
                if (plan.enabled) {
                    "中继已启用：" + plan.addr + " room=" + plan.room +
                        (plan.stun?.let { " stun=" + it } ?: " （不打洞）")
                } else {
                    "中继已关闭：按纯直连连接"
                },
                warn = false,
            )
        } else {
            note("中继设置下发被拒绝 rc=" + rc, warn = true)
        }
        // 打洞地址单独走一条入口：它和「有没有中继」无关，失败也不该改变中继的返回值。
        applyPunch(settings, sendPunch)
        return rc
    }

    /** 账号会话的短期中继：地址/房间/token 必须同批下发，connect 时 Rust 一次性取走；token 只对这次 room 有效、不能写进设置页，重连前要重新下发。返回 0 表示都被接受。 */
    @JvmOverloads
    fun applyForSession(
        addr: String,
        room: String,
        token: String,
        stun: String? = null,
        stunAlt: String? = null,
        send: (String?, String?, String?, String?) -> Int = { a, r, s, al ->
            Native.setRelay(a, r, s, al)
        },
        sendAuth: (String) -> Int = { value -> Native.setRelayAuth(value) },
    ): Int {
        val a = SessionDefaults.normalizeRelayAddr(addr)
        val r = room.trim()
        if (a.isEmpty() || r.isEmpty() || token.isBlank()) {
            note("账号会话中继参数不完整，按直连连接", warn = true)
            return -1
        }
        val rc = try {
            send(a, r, stun?.trim()?.ifEmpty { null }, stunAlt?.trim()?.ifEmpty { null })
        } catch (t: Throwable) {
            note("账号会话中继下发失败（原生方法不可用）：" + t, warn = true)
            return -1
        }
        if (rc != 0) {
            note("账号会话中继被拒绝 rc=" + rc, warn = true)
            return rc
        }
        return try {
            val auth = sendAuth(token)
            if (auth == 0) {
                note("账号会话中继已启用：" + a + " room=" + r, warn = false)
            } else {
                note("账号会话中继鉴权被拒绝 rc=" + auth, warn = true)
            }
            auth
        } catch (t: Throwable) {
            note("账号会话中继鉴权下发失败（原生方法不可用）：" + t, warn = true)
            -1
        }
    }

    /** 只下发「额外出口 IP」：Rust 侧尚未落地时炸的是 UnsatisfiedLinkError（Error 不是 Exception），所以 catch Throwable，不能让连接入口崩。 */
    fun applyPunch(
        settings: SessionDefaults,
        sendPunch: (String) -> Int = { csv -> Native.setPunchExtra(csv) },
        sendPhysical: (Boolean) -> Int = { on -> Native.setPhysicalOnly(on) },
    ): Int {
        // 物理网卡开关先下发：它与地址清单是两件事，旧 .so 没有这个入口时只记日志。
        applyPhysicalOnly(settings, sendPhysical)
        val entries = PunchAddrs.sanitize(settings.punchExtra)
        val csv = entries.joinToString(",")
        val rc = try {
            sendPunch(csv)
        } catch (t: Throwable) {
            note("打洞地址下发失败（原生方法不可用）：" + t, warn = true)
            return -1
        }
        if (rc == 0) {
            note(
                if (entries.isEmpty()) {
                    "额外出口 IP：未填，只用自动候选"
                } else {
                    "额外出口 IP 已下发 " + entries.size + " 条"
                },
                warn = false,
            )
        } else {
            note("打洞地址下发被拒绝 rc=" + rc, warn = true)
        }
        return rc
    }

    /** 只下发「仅使用物理网络设备」开关（设置页切换时立即调用）；旧 .so 没这个入口同样炸 UnsatisfiedLinkError，吞掉并记日志，别让设置页崩。 */
    fun applyPhysicalOnly(
        settings: SessionDefaults,
        send: (Boolean) -> Int = { on -> Native.setPhysicalOnly(on) },
    ): Int {
        val rc = try {
            send(settings.punchPhysicalOnly)
        } catch (t: Throwable) {
            note("物理网卡开关下发失败（原生方法不可用）：" + t, warn = true)
            return -1
        }
        if (rc == 0) {
            note(if (settings.punchPhysicalOnly) "打洞只走物理网卡" else "打洞跟随系统路由", warn = false)
        } else {
            note("物理网卡开关下发被拒绝 rc=" + rc, warn = true)
        }
        return rc
    }

    /** 用 STUN 探测本机在 NAT 上的公网映射，返回 "ip:port"，失败返回 null；ask 抽成参数是为了单测，所有异常（含旧 .so 的 UnsatisfiedLinkError）都吞掉。 */
    fun probe(
        settings: SessionDefaults,
        stun: String? = null,
        ask: (String) -> String? = { server -> Native.probeStun(server) },
    ): String? {
        val server = (stun ?: settings.stunServer).trim()
        if (server.isEmpty()) {
            note("没填 STUN，无法自动检测公网地址", warn = true)
            return null
        }
        val addr = try {
            ask(server)
        } catch (t: Throwable) {
            note("打洞地址检测失败（原生方法不可用）：" + t, warn = true)
            return null
        }
        val clean = addr?.trim().orEmpty()
        if (clean.isEmpty()) {
            note("检测没拿到公网地址（STUN " + server + " 无响应）", warn = true)
            return null
        }
        // STUN 回的是「观测到的映射」、本来带端口：不能走 PunchAddrs.check（那条规则只收 IP），这里只做形态校验，坏了当没检测到。
        return PunchAddrs.normalizeProbe(clean)
    }

    /** 启动路径用：读设置再下发。读盘失败不抛，按直连继续。 */
    fun send(
        settings: SettingsStore,
        send: (String?, String?, String?, String?) -> Int = { addr, room, stun, alt ->
            Native.setRelay(addr, room, stun, alt)
        },
    ): Int = apply(settings.load(), send)

    /** Java 侧（MainActivity）的便捷入口：不带默认参数的版本，否则 Java 调不到；打洞地址由 [send] 的默认参数下发（[apply] 内部调 [applyPunch]）。 */
    fun sendFromSettings(settings: SettingsStore): Int = send(settings) { a, r, s, al ->
        Native.setRelay(a, r, s, al)
    }

    /** 日志：纯 JVM 单测里 android.util.Log 只会抛 not mocked，这里吞掉。 */
    private fun note(message: String, warn: Boolean) {
        try {
            if (warn) Log.w(TAG, message) else Log.i(TAG, message)
        } catch (t: Throwable) {
            // 忽略：没有 Android 运行时。
        }
    }
}
