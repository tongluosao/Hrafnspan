package com.hrafnspan.mobile

/** 一次会话的启动参数：会话页（MainActivity）的 extras 契约是 addr / fps / kbps / tls / pair，tls 用整数 2 表示「必须加密」、0 表示明文，pair 只在填了配对码时传。契约在这里定义一处，入口页只负责把 Map 塞进 Intent，也能在纯 JVM 上测。 */
data class SessionRequest(
    val addr: String,
    val fps: Int,
    val kbps: Int,
    val tls: Boolean,
    val pair: String = "",
    /** 解码方式：auto / hardware / software；会话页按它选 MediaCodec。 */
    val decoder: String = SessionDefaults.DECODER_HARDWARE,
    /** 编码：h264 / raw；会话页据此在握手前 Native.setCodec。 */
    val codec: String = SessionDefaults.CODEC_H264,
    /** 连接码原文：非空时会话页第一次拨号按码里的候选地址逐个试，并在握手后核对对端设备指纹；成功使用后清空。 */
    val linkcode: String = "",
    /** 账号会话下发的短期中继；空串表示沿用设置页里的中继/直连。 */
    val relayAddr: String = "",
    val relayRoom: String = "",
    val relayToken: String = "",
    val accountFingerprint: String = "",
    val accountUdp: AccountUdpRequest? = null,
) {
    /** 二维码中的配对码只放进本次会话，并要求 TLS。 */
    fun withLinkCode(code: String, qrPair: String?): SessionRequest =
        copy(linkcode = code, pair = qrPair ?: pair, tls = qrPair != null || tls)

    /** MainActivity 读的是整数标志：0 明文、2 要求 TLS。 */
    fun tlsFlag(): Int = if (tls) 2 else 0

    /** Intent extras（只含契约里定义过的键）。空配对码不传：会话页用 hasExtra/getString 判空，传空串等于「没配对」。 */
    fun extras(): Map<String, Any> {
        val out = LinkedHashMap<String, Any>()
        out["addr"] = addr
        out["fps"] = fps
        out["kbps"] = kbps
        out["tls"] = tlsFlag()
        out["decoder"] = SessionDefaults.normalizeDecoder(decoder)
        out["codec"] = SessionDefaults.normalizeCodec(codec)
        if (pair.isNotEmpty()) out["pair"] = pair
        if (accountFingerprint.isNotEmpty()) out["accountFingerprint"] = accountFingerprint
        if (linkcode.isNotEmpty()) out["linkcode"] = linkcode
        if (relayAddr.isNotEmpty() && relayRoom.isNotEmpty()) {
            out["relayAddr"] = relayAddr
            out["relayRoom"] = relayRoom
            out["relayToken"] = relayToken
        }
        return out
    }

    companion object {
        /** 从设备条目取参数；设备上的画质优先于全局默认值。 */
        fun of(device: Device, defaults: SessionDefaults = SessionDefaults.DEFAULTS): SessionRequest =
            SessionRequest(
                addr = device.addr,
                fps = SessionDefaults.clampFps(device.fps),
                kbps = SessionDefaults.clampKbps(device.kbps),
                tls = device.tls,
                pair = device.pair.trim(),
                // 解码方式是机器级偏好，不按设备存：同一台手机对哪块屏幕都是同一颗芯片。
                decoder = defaults.decoder,
                codec = defaults.codec,
            )

        /** 账号设备一键连接：媒体走服务端随会话下发的短期中继。addr 仍保留设备上报的地址（没有就用中继地址占位）——Rust 侧 cfg.relay 一旦设置就只连中继，这个字段只影响日志/重连展示。 */
        fun forAccount(
            device: AccountDevice,
            relay: AccountRelay,
            defaults: SessionDefaults = SessionDefaults.DEFAULTS,
        ): SessionRequest = SessionRequest(
            addr = device.connectAddr ?: relay.addr,
            fps = SessionDefaults.clampFps(defaults.fps),
            kbps = SessionDefaults.clampKbps(defaults.kbps),
            tls = true,
            pair = "",
            decoder = defaults.decoder,
            codec = defaults.codec,
            relayAddr = relay.addr,
            relayRoom = relay.room,
            relayToken = relay.token,
            accountFingerprint = device.identityFingerprint.orEmpty(),
        )

        /** 地址直连（没有设备条目时）：画质用设置页里的默认值。 */
        fun direct(addr: String, defaults: SessionDefaults, pair: String = ""): SessionRequest =
            SessionRequest(
                addr = addr.trim(),
                fps = SessionDefaults.clampFps(defaults.fps),
                kbps = SessionDefaults.clampKbps(defaults.kbps),
                tls = defaults.tls,
                pair = pair.trim(),
                decoder = defaults.decoder,
                codec = defaults.codec,
            )
    }
}

data class AccountUdpRequest(
    val preparedId: String,
    val sessionId: String,
    val answer: String,
    val deviceId: String,
    val peerKey: String,
    val directAddr: String,
)

/** The stream Activity has an exported diagnostic entry point. Keep the
 * account proof in this process and put only a one-time token in its Intent. */
internal object AccountUdpHandoff {
    private val pending = java.util.concurrent.atomic.AtomicReference<Pair<String, AccountUdpRequest>>()

    fun publish(request: AccountUdpRequest): String {
        val token = java.util.UUID.randomUUID().toString()
        pending.set(token to request)
        return token
    }

    @JvmStatic
    fun consume(token: String): AccountUdpRequest? {
        val request = pending.get() ?: return null
        return if (request.first == token && pending.compareAndSet(request, null)) request.second else null
    }
}
