package com.hrafnspan.mobile

/** 入口页/设置页共用的一屏默认值；开关键名复用会话页已在读的 sound.on / mic.on / clipboard.sync。 */
data class SessionDefaults(
    val fps: Int = 60,
    val kbps: Int = 8000,
    val tls: Boolean = true,
    /** 默认端口：添加设备时只填 IP 就补这个端口，省得每次记端口号。 */
    val port: Int = DEFAULT_PORT,
    val audioOn: Boolean = true,
    val micOn: Boolean = false,
    val clipboardSync: Boolean = true,
    /** 断线自动重连：默认开。关掉后会话页断开就停在会话页，状态行给一句提示。 */
    val autoReconnect: Boolean = true,
    /** 会话状态行是否多显示一行「线路 / RTT / 帧延迟」，默认开。 */
    val statusMetrics: Boolean = true,
    /** 解码方式：auto / hardware / software（会话页的 DecoderLoop 按它选 MediaCodec）。 */
    val decoder: String = DECODER_HARDWARE,
    /** 编码：h264（默认）/ hevc / raw；HEVC 取决于对端能力与本机 MediaCodec，AV1 未接入协议。 */
    val codec: String = CODEC_H264,
    /** 外观：system（跟随系统）/ dark / light。入口页与设置页跟着它换配色。 */
    val theme: String = THEME_SYSTEM,
    /** 原始多指触摸：打开后手指走 Windows 原生触摸，不再走鼠标语义；默认关。 */
    val rawTouch: Boolean = false,
    /** 手写笔透传：打开后笔走 Pen（压感/倾斜/橡皮擦），默认关。关着时笔仍按手指语义处理。 */
    val stylusPassthrough: Boolean = false,
    /** 接入模式 pair / account：只决定首页从哪开始；设备列表、指纹、配对码都是本地数据，切换不重写。 */
    val connectionMode: String = CONNECTION_PAIR,
    /** 连接码多候选的竞速形态 stagger（默认）/ parallel / serial；默认值与 Rust 侧 RacePolicy::default() 一致。 */
    val connectRace: String = RACE_STAGGER,
    /** 中继地址（host:port），空串 = 纯直连；中继不解密，端到端 TLS 照旧。 */
    val relayAddr: String = "",
    /** 中继房间名：两端必须一致，中继据此把「被控端」和「控制端」配成一对。 */
    val relayRoom: String = "",
    /** STUN 服务器：填了才会在配对后尝试打洞，打通则媒体改走 QUIC 直连。 */
    val stunServer: String = DEFAULT_STUN,
    /** 备用 STUN：用来判断「映射端口是否随目的地变化」（对称型 NAT）。 */
    val stunAlt: String = DEFAULT_STUN_ALT,
    /** 额外出口 IP：只写 IP、最多 [PunchAddrs.MAX_ENTRIES] 条，端口由 STUN 观测的同族映射补齐。 */
    val punchExtra: List<String> = emptyList(),
    /** 仅使用物理网络设备：打洞绑物理网卡绕开 TUN；默认关，必须走 VPN 才连得上的场景会打不通。 */
    val punchPhysicalOnly: Boolean = false,
    val punchOnly: Boolean = false,
    /** 上次自动检测拿到的公网 ip:端口（观测值，展示用）；空串 = 还没检测过。 */
    val probeAddr: String = "",
    /** 上次检测的时间（epoch 毫秒），0 = 没检测过。只用于界面上的「几分钟前」。 */
    val probeAt: Long = 0L,
) {
    companion object {
        const val THEME_SYSTEM = "system"
        const val THEME_DARK = "dark"
        const val THEME_LIGHT = "light"

        const val DECODER_AUTO = "auto"
        const val DECODER_HARDWARE = "hardware"
        const val DECODER_SOFTWARE = "software"

        /** 编码取值。与协议 CodecId 的数值对应关系见 codecId()。 */
        const val CODEC_H264 = "h264"
        const val CODEC_RAW = "raw"

        /** H.265（CodecId 2）：只有对端 HelloAck 声明 CAP_CODEC_HEVC（Native.codecCaps bit2）时才允许选中。 */
        const val CODEC_H265 = "h265"

        /** 认不出来的编码一律回 H.264：它是被控端默认且到处能解，raw 一帧 1080p 就 8 MB。 */
        fun normalizeCodec(value: String?): String = when (value?.trim()?.lowercase()) {
            CODEC_RAW, "bgra", "raw_bgra", "0" -> CODEC_RAW
            CODEC_H265, "hevc", "hvc1", "2" -> CODEC_H265
            else -> CODEC_H264
        }

        /** 传到原生层的数值：0 = raw、1 = h264、2 = h265（与 hrafnspan-proto 的 CodecId 一致）。 */
        fun codecId(value: String): Int = when (normalizeCodec(value)) {
            CODEC_RAW -> 0
            CODEC_H265 -> 2
            else -> 1
        }

        /** 界面上给人看的名字。 */
        fun codecLabel(value: String): String = when (normalizeCodec(value)) {
            CODEC_RAW -> "原始 BGRA"
            // 展示文案统一用标准名 HEVC / AVC。
            CODEC_H265 -> "HEVC"
            else -> "AVC"
        }

        /** 接入模式：配对（局域网/连接码/打洞）与账号（登录后按账号设备列表连）。 */
        const val CONNECTION_PAIR = "pair"
        const val CONNECTION_ACCOUNT = "account"

        /** 连接策略三档（Rust 侧 RaceMode::as_str() 的同一个写法）。 */
        const val RACE_STAGGER = "stagger"
        const val RACE_PARALLEL = "parallel"
        const val RACE_SERIAL = "serial"

        /** 错峰档：并发 3、追加间隔 250 ms，与 RacePolicy::default() 同值；下发的是三元组，三个数必须一致。 */
        const val RACE_MAX_PARALLEL = 3
        const val RACE_STAGGER_MS = 250

        /** 默认 STUN：国内公共服务器，只做地址发现不承载媒体（境外 STUN 一次 100 ms 起，会吃掉打洞时间窗）。
         *  第三方尽力而为，挂了只是打洞退化成中继；主用小米，只回 RFC 3489 明文 MAPPED-ADDRESS。 */
        const val DEFAULT_STUN = "stun.miwifi.com:3478"

        /** 默认备用 STUN：换一家运营商才判得出对称型 NAT；没配它时分类只会得到锥形。 */
        const val DEFAULT_STUN_ALT = "stun.chat.bilibili.com:3478"

        /** 旧版本的默认 STUN（Cloudflare，境内常年不可达），读到就换成新默认。 */
        const val LEGACY_STUN = "stun.cloudflare.com:3478"
        /** 旧版本可能写过的备用地址（同一台 Cloudflare 的第二个端口）。 */
        const val LEGACY_STUN_ALT = "stun.cloudflare.com:3479"

        /** 打洞地址上限，与 [PunchAddrs.MAX_ENTRIES] 同一个数（自动候选占 2 条）。 */
        const val PUNCH_MAX = PunchAddrs.MAX_ENTRIES

        /** 中继地址归一化：允许只写主机名（补默认端口）并去掉协议前缀；中继是裸 TCP，带前缀只会在 DNS 阶段失败。 */
        fun normalizeRelayAddr(value: String?): String {
            var v = value?.trim().orEmpty()
            if (v.isEmpty()) return ""
            for (prefix in listOf("https://", "http://", "tcp://")) {
                if (v.startsWith(prefix, ignoreCase = true)) {
                    v = v.substring(prefix.length)
                }
            }
            v = v.trimEnd('/')
            if (v.isEmpty()) return ""
            val hasPort = v.substringAfterLast(']', v).let { tail ->
                val colon = tail.lastIndexOf(':')
                colon >= 0 && tail.substring(colon + 1).all { it.isDigit() } &&
                    tail.substring(colon + 1).isNotEmpty()
            }
            return if (hasPort) v else "$v:$RELAY_DEFAULT_PORT"
        }

        /** 中继默认端口：与 hrafnspan-relay 的 --listen 默认值一致。 */
        const val RELAY_DEFAULT_PORT = 9802

        /** 认不出来的写法一律回错峰（默认，也是实测最快的一档）。 */
        fun normalizeConnectRace(value: String?): String = when (value?.trim()?.lowercase()) {
            RACE_PARALLEL, "all", "race", "1" -> RACE_PARALLEL
            RACE_SERIAL, "off", "none", "0" -> RACE_SERIAL
            else -> RACE_STAGGER
        }

        /** 设置页与弹窗共用的名字。 */
        fun connectRaceLabel(value: String): String = when (normalizeConnectRace(value)) {
            RACE_PARALLEL -> "并行"
            RACE_SERIAL -> "串行"
            else -> "错峰（默认）"
        }

        /** 列表行用的一句话摘要（弹窗里给完整说明，见 [connectRaceSummary]）。 */
        fun connectRaceBrief(value: String): String = when (normalizeConnectRace(value)) {
            RACE_PARALLEL -> "所有候选同时拨，最快的胜出"
            RACE_SERIAL -> "逐个试，每个等满 2.5 秒"
            else -> "首个立即拨，之后每 " + RACE_STAGGER_MS + "ms 追加一个（最多 " + RACE_MAX_PARALLEL + " 条）"
        }

        /** 一档策略的完整说明：讲清怎么拨、何时更快、代价是什么；单候选时三档行为完全相同。 */
        fun connectRaceSummary(value: String): String = when (normalizeConnectRace(value)) {
            RACE_PARALLEL ->
                "所有候选同时拨号（最多 " + RACE_MAX_PARALLEL + " 条），最快的胜出；" +
                    "首选在防火墙后时最快，代价是对端同时看到多条半开连接"
            RACE_SERIAL ->
                "逐个试，每个等满 2.5 秒才换下一个；3 个候选最坏约 7.5 秒。" +
                    "只在排障时用（改动前的行为）"
            else ->
                "首个地址立即拨号，之后每 " + RACE_STAGGER_MS + "ms 追加一个（最多 " +
                    RACE_MAX_PARALLEL + " 条）；首选命中时和并行一样快，常态只开 1 条连接"
        }

        /** 下发到 Rust 的 mode 值：0 serial、1 parallel、2 stagger，必须与 orm_set_connect_race 逐值对应。 */
        fun raceModeId(value: String): Int = when (normalizeConnectRace(value)) {
            RACE_SERIAL -> 0
            RACE_PARALLEL -> 1
            else -> 2
        }

        /** 一次下发的三元组 (mode, maxParallel, staggerMs)：每档三项给全，只发 mode 会让错峰退化成串行。 */
        fun raceParams(value: String): Triple<Int, Int, Int> = when (normalizeConnectRace(value)) {
            RACE_PARALLEL -> Triple(raceModeId(RACE_PARALLEL), RACE_MAX_PARALLEL, 0)
            RACE_SERIAL -> Triple(raceModeId(RACE_SERIAL), 1, 0)
            else -> Triple(raceModeId(RACE_STAGGER), RACE_MAX_PARALLEL, RACE_STAGGER_MS)
        }

        /** 默认端口。与 `android\smoke.ps1`、入口页提示里用的调试端口保持一致。 */
        const val DEFAULT_PORT = 9700
        const val MIN_PORT = 1
        const val MAX_PORT = 65535

        /** 认不出来的写法一律回硬解（默认）。 */
        fun normalizeDecoder(value: String?): String = when (value?.trim()?.lowercase()) {
            DECODER_AUTO, "hw-auto" -> DECODER_AUTO
            DECODER_SOFTWARE, "sw", "soft" -> DECODER_SOFTWARE
            DECODER_HARDWARE, "hw", "hard" -> DECODER_HARDWARE
            else -> DECODER_HARDWARE
        }

        /** 认不出来的模式写法一律回「配对」：不依赖服务器，坏值不会把首页带进登录页。 */
        fun normalizeConnectionMode(value: String?): String = when (value?.trim()?.lowercase()) {
            CONNECTION_ACCOUNT -> CONNECTION_ACCOUNT
            else -> CONNECTION_PAIR
        }

        /** 首页默认落地页是否在账号页：账号模式进账号页（已登录则直接显示设备列表）。 */
        fun landsOnAccount(value: String): Boolean = normalizeConnectionMode(value) == CONNECTION_ACCOUNT

        /** 模式标签，给设置页与弹窗共用。 */
        fun connectionModeLabel(value: String): String = when (normalizeConnectionMode(value)) {
            CONNECTION_ACCOUNT -> "账号模式"
            else -> "配对模式"
        }

        /** 认不出来的主题写法一律回「跟随系统」。 */
        fun normalizeTheme(value: String?): String = when (value?.trim()?.lowercase()) {
            THEME_DARK -> THEME_DARK
            THEME_LIGHT -> THEME_LIGHT
            else -> THEME_SYSTEM
        }

        /** 界面上给人看的名字。 */
        fun decoderLabel(value: String): String = when (normalizeDecoder(value)) {
            DECODER_AUTO -> "自动（优先硬解）"
            DECODER_SOFTWARE -> "软件解码"
            else -> "硬件解码"
        }

        /** 端口收敛：越界/乱填一律回默认端口，避免把 70000 这种值塞进 Socket。 */
        fun normalizePort(value: Int): Int = if (value in MIN_PORT..MAX_PORT) value else DEFAULT_PORT

        /** 外观标签。 */
        fun themeLabel(value: String): String = when (normalizeTheme(value)) {
            THEME_DARK -> "深色"
            THEME_LIGHT -> "浅色"
            else -> "跟随系统"
        }

        /** 帧率/码率合法区间：帧率 1–120 fps、码率 0.5–100 Mbps（滑块见 QualityScale）；上限 120 是因为采集/编码链路没有一档能稳定超过。 */
        const val MIN_FPS = 1
        const val MAX_FPS = 120
        const val MIN_KBPS = 500
        const val MAX_KBPS = 100_000

        val DEFAULTS = SessionDefaults()

        fun clampFps(value: Int): Int = value.coerceIn(MIN_FPS, MAX_FPS)

        fun clampKbps(value: Int): Int = value.coerceIn(MIN_KBPS, MAX_KBPS)
    }
}

/** 设置页的读写：所有 setter 立即落盘，没有「保存」按钮。 */
class SettingsStore(private val prefs: PrefsStore) {

    companion object {
        const val KEY_FPS = "default_fps"
        const val KEY_KBPS = "default_kbps"
        const val KEY_TLS = "default_tls"
        /** 与 MainActivity 共用的三个开关（键名是会话页的历史约定，不要改）。 */
        const val KEY_AUDIO = "sound.on"
        const val KEY_MIC = "mic.on"
        const val KEY_CLIPBOARD = "clipboard.sync"
        /** 默认端口（添加设备时补全 host）。 */
        const val KEY_PORT = "default_port"
        /** 解码方式（auto / hardware / software）。 */
        const val KEY_DECODER = "decoder.mode"
        /** 编码（h264 / raw）。断线重连沿用，写在这里而不是会话页的临时变量里。 */
        const val KEY_CODEC = "codec.mode"
        /** 外观（system / dark / light）。 */
        const val KEY_THEME = "theme.mode"
        /** 断线自动重连（真机会话页 MainActivity 也读这个键，默认 true）。 */
        const val KEY_AUTO_RECONNECT = "reconnect.auto"

    /** 会话状态行的线路/时延行（默认开，见 SessionDefaults.statusMetrics）。 */
    const val KEY_STATUS_METRICS = "status.metrics"
        /** 原始多指触摸（关 = 保持原来的鼠标语义路径）。 */
        const val KEY_RAW_TOUCH = "raw.touch"
        /** 手写笔透传（压感 / 倾斜 / 橡皮擦）。 */
        const val KEY_STYLUS = "stylus.passthrough"
        /** 接入模式（pair / account）：切换只写这一个键。 */
        const val KEY_CONNECTION_MODE = "connection.mode"
        /** 连接策略（stagger / parallel / serial）：启动时读一次下发给 Rust，改完立刻下发 + 落盘。 */
        const val KEY_CONNECT_RACE = "connect.race"
        const val KEY_PRESENCE = "presence.url"
        /** 中继与打洞：三个键都为空就是纯直连（与旧版本行为一致）。 */
        const val KEY_RELAY_ADDR = "relay.addr"
        const val KEY_RELAY_ROOM = "relay.room"
        const val KEY_STUN = "relay.stun"
        const val KEY_STUN_ALT = "relay.stun_alt"
        /** 额外出口 IP：JSON 字符串数组，读盘侧要能逐条报错、逐条跳过。 */
        const val KEY_PUNCH_EXTRA = "punch.extra"
        /** 打洞只走物理网卡（绕开 TUN）。布尔值，默认 false。 */
        const val KEY_PUNCH_PHYSICAL_ONLY = "punch.physical_only"
        const val KEY_PUNCH_ONLY = "punch.only"
        /** 上次检测到的公网 "ip:port"（可为空串）。 */
        const val KEY_PUNCH_PROBE_ADDR = "punch.probe.addr"
        /** 上次检测时间，epoch 毫秒（[PrefsStore] 没有长整型口，按字符串存）。 */
        const val KEY_PUNCH_PROBE_AT = "punch.probe.at"
        /** 旧入口页只写过 last_*：升级后先读它们，上次的选择不会丢。 */
        const val LEGACY_FPS = "last_fps"
        const val LEGACY_KBPS = "last_kbps"
        const val LEGACY_TLS = "last_tls"
    }

    fun load(): SessionDefaults {
        val fallback = SessionDefaults.DEFAULTS
        // 旧版本的默认 STUN 是 Cloudflare（境内不可达）：读到就落盘换成新默认；用户自己填的地址一律不动。
        val storedStun = prefs.getString(KEY_STUN, fallback.stunServer).orEmpty().trim()
        val storedAlt = prefs.getString(KEY_STUN_ALT, fallback.stunAlt).orEmpty().trim()
        val stunServer = if (storedStun == SessionDefaults.LEGACY_STUN) {
            SessionDefaults.DEFAULT_STUN
        } else {
            storedStun
        }
        val stunAlt = if (storedAlt == SessionDefaults.LEGACY_STUN_ALT) {
            SessionDefaults.DEFAULT_STUN_ALT
        } else {
            storedAlt
        }
        if (stunServer != storedStun || stunAlt != storedAlt) {
            prefs.putString(KEY_STUN, stunServer)
            prefs.putString(KEY_STUN_ALT, stunAlt)
        }
        return SessionDefaults(
            fps = SessionDefaults.clampFps(prefs.getInt(KEY_FPS, prefs.getInt(LEGACY_FPS, fallback.fps))),
            kbps = SessionDefaults.clampKbps(prefs.getInt(KEY_KBPS, prefs.getInt(LEGACY_KBPS, fallback.kbps))),
            tls = prefs.getBoolean(KEY_TLS, prefs.getBoolean(LEGACY_TLS, fallback.tls)),
            port = SessionDefaults.normalizePort(prefs.getInt(KEY_PORT, fallback.port)),
            audioOn = prefs.getBoolean(KEY_AUDIO, fallback.audioOn),
            micOn = prefs.getBoolean(KEY_MIC, fallback.micOn),
            clipboardSync = prefs.getBoolean(KEY_CLIPBOARD, fallback.clipboardSync),
            decoder = SessionDefaults.normalizeDecoder(
                prefs.getString(KEY_DECODER, fallback.decoder),
            ),
            codec = SessionDefaults.normalizeCodec(prefs.getString(KEY_CODEC, fallback.codec)),
            theme = SessionDefaults.normalizeTheme(prefs.getString(KEY_THEME, fallback.theme)),
            autoReconnect = prefs.getBoolean(KEY_AUTO_RECONNECT, fallback.autoReconnect),
            statusMetrics = prefs.getBoolean(KEY_STATUS_METRICS, fallback.statusMetrics),
            rawTouch = prefs.getBoolean(KEY_RAW_TOUCH, fallback.rawTouch),
            stylusPassthrough = prefs.getBoolean(KEY_STYLUS, fallback.stylusPassthrough),
            connectionMode = SessionDefaults.normalizeConnectionMode(
                prefs.getString(KEY_CONNECTION_MODE, fallback.connectionMode),
            ),
            connectRace = SessionDefaults.normalizeConnectRace(
                prefs.getString(KEY_CONNECT_RACE, fallback.connectRace),
            ),
            relayAddr = SessionDefaults.normalizeRelayAddr(
                prefs.getString(KEY_RELAY_ADDR, fallback.relayAddr),
            ),
            relayRoom = prefs.getString(KEY_RELAY_ROOM, fallback.relayRoom).orEmpty().trim(),
            stunServer = stunServer,
            stunAlt = stunAlt,
            // 解析失败按空列表处理（见 PunchAddrs.decode）：设置页崩掉比丢一条地址严重得多。
            punchExtra = PunchAddrs.decode(prefs.getString(KEY_PUNCH_EXTRA, "")),
            punchPhysicalOnly = prefs.getBoolean(
                KEY_PUNCH_PHYSICAL_ONLY,
                fallback.punchPhysicalOnly,
            ),
            punchOnly = prefs.getBoolean(KEY_PUNCH_ONLY, fallback.punchOnly),
            probeAddr = prefs.getString(KEY_PUNCH_PROBE_ADDR, "").orEmpty().trim(),
            probeAt = prefs.getString(KEY_PUNCH_PROBE_AT, "").orEmpty().trim().toLongOrNull() ?: 0L,
        )
    }

    fun setFps(value: Int) {
        prefs.putInt(KEY_FPS, SessionDefaults.clampFps(value))
    }

    fun setKbps(value: Int) {
        prefs.putInt(KEY_KBPS, SessionDefaults.clampKbps(value))
    }

    fun presenceUrl(): String = prefs.getString(KEY_PRESENCE, "").orEmpty()

    fun setPresenceUrl(value: String): Boolean {
        val text = value.trim()
        if (text.isNotEmpty()) {
            val uri = try {
                java.net.URI(text)
            } catch (_: java.net.URISyntaxException) {
                return false
            }
            if (uri.scheme !in listOf("https", "http") || uri.host.isNullOrEmpty()
                || uri.rawUserInfo != null || uri.rawQuery != null || uri.rawFragment != null
                || (uri.port != -1 && uri.port !in 1..65535)
            ) return false
        }
        prefs.putString(KEY_PRESENCE, text.trimEnd('/'))
        return true
    }

    fun setRelay(addr: String, room: String, stun: String, stunAlt: String) {
        prefs.putString(KEY_RELAY_ADDR, SessionDefaults.normalizeRelayAddr(addr))
        prefs.putString(KEY_RELAY_ROOM, room.trim())
        prefs.putString(KEY_STUN, stun.trim())
        prefs.putString(KEY_STUN_ALT, stunAlt.trim())
    }

    /** 我的打洞地址：写入前统一收敛（校验 + 去重 + 截到 6 条），界面看到的就是真正会下发的东西。 */
    fun setPunchExtra(list: List<String>) {
        prefs.putString(KEY_PUNCH_EXTRA, PunchAddrs.encode(list))
    }

    /** 打洞只走物理网卡（绕开 TUN）。 */
    fun setPunchPhysicalOnly(value: Boolean) {
        prefs.putBoolean(KEY_PUNCH_PHYSICAL_ONLY, value)
    }

    fun setPunchOnly(value: Boolean) {
        prefs.putBoolean(KEY_PUNCH_ONLY, value)
    }

    /** 上次检测到的公网地址与时间。addr 传空串 + atMs 0 表示清空。 */
    fun setProbe(addr: String, atMs: Long) {
        prefs.putString(KEY_PUNCH_PROBE_ADDR, addr.trim())
        prefs.putString(KEY_PUNCH_PROBE_AT, atMs.coerceAtLeast(0L).toString())
    }

    fun setTls(value: Boolean) {
        prefs.putBoolean(KEY_TLS, value)
    }

    fun setPort(value: Int) {
        prefs.putInt(KEY_PORT, SessionDefaults.normalizePort(value))
    }

    fun setAudioOn(value: Boolean) {
        prefs.putBoolean(KEY_AUDIO, value)
    }

    fun setMicOn(value: Boolean) {
        prefs.putBoolean(KEY_MIC, value)
    }

    fun setClipboardSync(value: Boolean) {
        prefs.putBoolean(KEY_CLIPBOARD, value)
    }

    fun setDecoder(value: String) {
        prefs.putString(KEY_DECODER, SessionDefaults.normalizeDecoder(value))
    }

    /** 编码。写盘后下一次握手（含掉线重连）就按新值走。 */
    fun setCodec(value: String) {
        prefs.putString(KEY_CODEC, SessionDefaults.normalizeCodec(value))
    }

    fun setTheme(value: String) {
        prefs.putString(KEY_THEME, SessionDefaults.normalizeTheme(value))
    }

    /** 断线自动重连。键与 MainActivity 共用，改完下一次掉线就按新值走。 */
    fun setStatusMetrics(value: Boolean) {
        prefs.putBoolean(KEY_STATUS_METRICS, value)
    }

    fun setAutoReconnect(value: Boolean) {
        prefs.putBoolean(KEY_AUTO_RECONNECT, value)
    }

    /** 原始多指触摸。改完下一次触摸事件就按新值走（采集器每次事件都读 enabled）。 */
    fun setRawTouch(value: Boolean) {
        prefs.putBoolean(KEY_RAW_TOUCH, value)
    }

    /** 手写笔透传。 */
    fun setStylusPassthrough(value: Boolean) {
        prefs.putBoolean(KEY_STYLUS, value)
    }

    /** 接入模式：只写 KEY_CONNECTION_MODE，不碰设备条目、账号会话与其余设置。 */
    fun setConnectionMode(value: String) {
        prefs.putString(KEY_CONNECTION_MODE, SessionDefaults.normalizeConnectionMode(value))
    }

    /** 连接策略。写盘后由调用方（设置页/启动路径）立刻下发到 Rust，见 [ConnectRace]。 */
    fun setConnectRace(value: String) {
        prefs.putString(KEY_CONNECT_RACE, SessionDefaults.normalizeConnectRace(value))
    }

    /** 恢复出厂默认：连旧键一起清，避免 last_* 把用户拉回旧值。 */
    fun resetToDefaults(): SessionDefaults {
        val defaults = SessionDefaults.DEFAULTS
        prefs.remove(LEGACY_FPS)
        prefs.remove(LEGACY_KBPS)
        prefs.remove(LEGACY_TLS)
        prefs.putInt(KEY_FPS, defaults.fps)
        prefs.putInt(KEY_KBPS, defaults.kbps)
        prefs.putBoolean(KEY_TLS, defaults.tls)
        prefs.putInt(KEY_PORT, defaults.port)
        prefs.putBoolean(KEY_AUDIO, defaults.audioOn)
        prefs.putBoolean(KEY_MIC, defaults.micOn)
        prefs.putBoolean(KEY_CLIPBOARD, defaults.clipboardSync)
        prefs.putString(KEY_DECODER, defaults.decoder)
        prefs.putString(KEY_CODEC, defaults.codec)
        prefs.putString(KEY_THEME, defaults.theme)
        prefs.putBoolean(KEY_AUTO_RECONNECT, defaults.autoReconnect)
        prefs.putBoolean(KEY_RAW_TOUCH, defaults.rawTouch)
        prefs.putBoolean(KEY_STYLUS, defaults.stylusPassthrough)
        prefs.putString(KEY_CONNECTION_MODE, defaults.connectionMode)
        prefs.putString(KEY_CONNECT_RACE, defaults.connectRace)
        prefs.remove(KEY_PRESENCE)
        prefs.putBoolean(KEY_PUNCH_ONLY, defaults.punchOnly)
        // 「我的打洞地址」与探测结果刻意不在恢复范围内：那是用户按自己网络抄下来的活数据。
        return defaults
    }
}
