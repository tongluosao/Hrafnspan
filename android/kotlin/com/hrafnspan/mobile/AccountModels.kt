package com.hrafnspan.mobile

/** 账号模式的数据模型与解析（纯 Kotlin，零 Android 依赖，可跑 JVM 单测）；字段名严格对齐服务端，不在客户端改名。 */

/** 一次登录成功后需要的全部东西。密码只存在于登录那一次调用的入参里，绝不进这里。 */
data class AccountSession(
    /** 服务器根地址，末尾不带斜杠（例如 http://127.0.0.1:8799）。 */
    val baseUrl: String,
    val email: String,
    /** 服务端 user.id（uuid）：验收要求登录日志里带它。 */
    val userId: String,
    /** 写操作要带的 X-CSRF-Token。 */
    val csrf: String,
    /** Cookie 头原文（orm_session=...）；请求时原样放进 Cookie 头。 */
    val cookie: String,
    /** 会话到期时间（毫秒）；0 表示服务端没给。 */
    val expiresAt: Long,
) {
    /** 本地判定已过期（服务端还可能因为别的原因提前失效，所以这只是「不必再试」的快路径）。 */
    fun expiredAt(nowMs: Long = System.currentTimeMillis()): Boolean =
        expiresAt > 0 && nowMs >= expiresAt
}

/** 账号下的一台设备：地址字段服务端可能一个都不给，缺失就是空（[addr] 空串、[endpoints] 空表），界面如实提示「暂未上报地址」而不是拼一个假地址去连。
 *  兼容两套键名：单值 `last_addr` / `lastAddr` / `addr` 优先，其次候选数组 `endpoints` / `candidates` / `addrs`。 */
data class AccountDevice(
    val id: String,
    val name: String,
    val pubkey: String = "",
    val createdAt: Long = 0L,
    /** 最近一次 WS 连上的时间；从未连过为 null。 */
    val lastSeen: Long? = null,
    val online: Boolean = false,
    /** 服务端下发的单个直连地址；没给就是空串。 */
    val addr: String = "",
    /** 服务端下发的候选地址列表；没给就是空表。 */
    val endpoints: List<String> = emptyList(),
) {
    /** 列表里显示 id 前缀：服务端 uuid 太长，卡片上放不下也没必要放全。 */
    val shortId: String
        get() = if (id.length <= 8) id else id.substring(0, 8)

    val connectAddresses: List<String>
        get() = (listOf(addr) + endpoints).map(String::trim)
            .filter(String::isNotEmpty)
            .distinct()

    val identityFingerprint: String?
        get() = runCatching {
            val key = runCatching { java.util.Base64.getDecoder().decode(pubkey.trim()) }
                .getOrElse { java.util.Base64.getUrlDecoder().decode(pubkey.trim()) }
            if (key.size != 32) return@runCatching null
            java.security.MessageDigest.getInstance("SHA-256").digest(key)
                .take(8).joinToString("") { "%02x".format(it) }
        }.getOrNull()

    val connectAddr: String?
        get() = connectAddresses.firstOrNull()

}

/** 点设备卡片的决策：能连给地址，不能连给一句「下一步该做什么」的中文原因；放在纯 Kotlin 层，离线 / 在线但没地址 / 从未上线三种分支都能在 JVM 单测里锁住。 */
sealed class DeviceTap {
    data class Connect(val addr: String) : DeviceTap()
    data class Notice(val message: String) : DeviceTap()

    companion object {
        fun of(device: AccountDevice, now: Long = System.currentTimeMillis()): DeviceTap {
            val addr = device.connectAddr
            if (addr != null) return Connect(addr)
            if (device.online) {
                return Notice("该设备暂未上报地址，请让对方重新连接一次网络")
            }
            val last = device.lastSeen
            return if (last != null && last > 0L) {
                Notice("设备离线，最后在线 " + DeviceFormat.formatLastConnected(last, now))
            } else {
                Notice("设备离线，从未上线过；请让对方先启动一次并保持在线")
            }
        }
    }
}

/** 服务端为一次会话下发的短期中继：token 按 room 派生、约 5–10 分钟有效，必须随会话一起用、不能存进设置页；mode 不是 vps 或地址/房间/token 缺一个就当没有中继。 */
data class AccountRelay(
    val id: String = "",
    val name: String = "",
    val mode: String = "",
    val addr: String = "",
    val room: String = "",
    val token: String = "",
    val expiresAt: Long = 0L,
) {
    val usable: Boolean
        get() = mode == "vps" && addr.isNotBlank() && room.isNotBlank() && token.isNotBlank()
}

/** 一次账号会合（POST/GET /api/sessions）：只保留连接需要的字段。 */
data class AccountRendezvous(
    val id: String,
    val state: String,
    val relay: AccountRelay? = null,
    val answerCandidates: List<String> = emptyList(),
    val answer: String = "",
) {
    val answered: Boolean get() = state == "answered"
}

/** 服务端注册开关（GET /api/auth/config）：registration 为 bootstrap / open / invite / closed（closed = 管理员关了自助注册）；inviteCodes 与 emailVerificationRequired 决定表单是否出现邀请码、邮箱验证码。 */
data class AuthConfig(
    val registration: String = "unknown",
    val inviteCodes: Boolean = false,
    val emailVerificationRequired: Boolean = false,
) {
    val open: Boolean
        get() = registration == "open" || registration == "invite" || registration == "bootstrap"
    val inviteRequired: Boolean get() = registration == "invite"
}

/** 注册邮箱验证码挑战：challengeId 要随注册请求一起提交，expiresInSeconds 给界面提示有效期。 */
data class RegistrationChallenge(
    val challengeId: String,
    val expiresInSeconds: Long = 0L,
)

/** 登录入参。TOTP 只有账号开了两步验证才需要，空串表示没填。 */
data class AccountLogin(
    val baseUrl: String,
    val email: String,
    val password: String,
    val totp: String = "",
)

/** 服务端明确报错（带 error code）。[message] 已经是给人看的中文。 */
class AccountError(
    val code: String,
    override val message: String,
    val status: Int? = null,
) : Exception(message) {
    val rejectedSession: Boolean
        get() = status == 401 && (code == "unauthorized" || code == "session_expired")
}

internal object AccountJson {

    /** 登录响应 → 会话。缺 session/user 就抛错：不能把半个会话存下来。 */
    fun parseLogin(
        text: String,
        baseUrl: String,
        fallbackEmail: String,
        now: Long = System.currentTimeMillis(),
    ): AccountSession {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "登录失败")
        val session = mapOf(root["session"]) ?: throw AccountError("invalid_body", "登录响应缺少 session")
        val user = mapOf(root["user"])
        val csrf = MiniJson.asString(session, "csrf")
        val cookieValue = MiniJson.asString(session, "cookie")
        val expiresAt = MiniJson.asLong(session, "expiresAt", 0L)
        val userId = user?.let { MiniJson.asString(it, "id") } ?: ""
        if (csrf.isBlank()) throw AccountError("invalid_body", "登录响应缺少 csrf")
        if (userId.isBlank()) throw AccountError("invalid_body", "登录响应缺少 user.id")
        return AccountSession(
            baseUrl = baseUrl,
            email = user?.let { MiniJson.asString(it, "email").ifBlank { fallbackEmail } } ?: fallbackEmail,
            userId = userId,
            csrf = csrf,
            // 正文里正常情况下没有 cookie（只在 Set-Cookie 里）；有就优先用，方便服务端将来两种都给。
            cookie = cookieValue,
            expiresAt = expiresAt,
        )
    }

    /** 设备列表响应 → 设备数组。缺字段按默认值补齐，单台坏数据不影响其余。 */
    fun parseDevices(text: String): List<AccountDevice> {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "读取设备列表失败")
        val raw = root["devices"] as? List<*> ?: return emptyList()
        val out = ArrayList<AccountDevice>(raw.size)
        for (item in raw) {
            val map = mapOf(item) ?: continue
            out += deviceOf(map) ?: continue
        }
        return out
    }

    /** 单台设备响应（GET /api/devices/{id}：{ok, device}）→ 设备。地址就在这一条里。 */
    fun parseDevice(text: String): AccountDevice {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "读取设备地址失败")
        val map = mapOf(root["device"]) ?: throw AccountError("invalid_body", "响应缺少 device")
        return deviceOf(map) ?: throw AccountError("invalid_body", "响应里的 device 缺少 id")
    }

    /** 会话响应（{ok, session}）→ 会合信息；缺 id 直接报错，不能拿空 id 去轮询。 */
    fun parseRendezvous(text: String): AccountRendezvous {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "建立会话失败")
        val map = mapOf(root["session"]) ?: throw AccountError("invalid_body", "响应缺少 session")
        val id = MiniJson.asString(map, "id").trim()
        if (id.isEmpty()) throw AccountError("invalid_body", "会话缺少 id")
        return AccountRendezvous(
            id = id,
            state = MiniJson.asString(map, "state").trim(),
            relay = relayOf(map["relay"]),
            answerCandidates = MiniJson.asStringList(map, "answerCandidates"),
            answer = MiniJson.asString(map, "answer"),
        )
    }

    /** relay 对象：mode 不是 vps、地址/房间/token 缺一，就当没下发。 */
    fun relayOf(raw: Any?): AccountRelay? {
        val map = mapOf(raw) ?: return null
        val relay = AccountRelay(
            id = MiniJson.asString(map, "id"),
            name = MiniJson.asString(map, "name"),
            mode = MiniJson.asString(map, "mode"),
            // 新旧字段名都认：addr 是客户端拨号用，url 是服务端给网页看的。
            addr = MiniJson.asString(map, "addr").ifBlank { MiniJson.asString(map, "url") },
            room = MiniJson.asString(map, "room"),
            token = MiniJson.asString(map, "token"),
            expiresAt = MiniJson.asLong(map, "expiresAt", 0L),
        )
        return if (relay.usable) relay else null
    }

    /** 注册开关响应：{ok, registration, inviteCodes, emailVerificationRequired}。 */
    fun parseAuthConfig(text: String): AuthConfig {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "读取注册配置失败")
        return AuthConfig(
            registration = MiniJson.asString(root, "registration").trim().ifBlank { "unknown" },
            inviteCodes = MiniJson.asBool(root, "inviteCodes", false),
            emailVerificationRequired = MiniJson.asBool(root, "emailVerificationRequired", false),
        )
    }

    /** 注册成功响应：{ok, user:{email}}。没有 user.email 就用请求里的邮箱。 */
    fun parseRegisteredEmail(text: String, fallbackEmail: String): String {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "注册失败")
        val user = mapOf(root["user"])
        val email = user?.let { MiniJson.asString(it, "email") } ?: ""
        return email.ifBlank { fallbackEmail }
    }

    /** 注册验证码响应：{ok, challengeId, expiresInSeconds}。 */
    fun parseRegistrationChallenge(text: String): RegistrationChallenge {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "发送验证码失败")
        val id = MiniJson.asString(root, "challengeId").trim()
        if (id.isEmpty()) throw AccountError("invalid_body", "响应缺少 challengeId")
        return RegistrationChallenge(id, MiniJson.asLong(root, "expiresInSeconds", 0L))
    }

    /** 一台设备的解析（列表与单条共用）。缺 id 的坏数据返回 null，由调用方跳过。 */
    fun deviceOf(map: Map<String, Any?>): AccountDevice? {
        val id = MiniJson.asString(map, "id").trim()
        if (id.isEmpty()) return null
        return AccountDevice(
            id = id,
            name = MiniJson.asString(map, "name").ifBlank { id.take(8) },
            pubkey = MiniJson.asString(map, "pubkey"),
            createdAt = MiniJson.asLong(map, "createdAt", 0L),
            // lastSeen 为 null 表示「从未连过」，和 0 是两件事，别把 null 折成 0。
            lastSeen = nullableLong(map, "lastSeen"),
            online = MiniJson.asBool(map, "online", false),
            addr = addrOf(map),
            endpoints = endpointsOf(map),
        )
    }

/** 账号设备表（GET /api/account/devices）的一页：比 /api/devices 多了 revoked/email/分页，没有 addr/pubkey。
 *  单行坏数据（不是对象、缺 id）跳过，不影响其余行——几百台设备时一条脏数据不该让整页变成「读取失败」。 */
    fun parseAccountDevicePage(text: String): AccountDevicePage {
        val root = objectOf(text)
        if (!MiniJson.asBool(root, "ok", false)) throw errorOf(root, "读取账号设备表失败")
        val raw = root["devices"] as? List<*> ?: emptyList<Any?>()
        val rows = ArrayList<AccountDeviceRow>(raw.size)
        for (item in raw) {
            val map = mapOf(item) ?: continue
            rows += accountDeviceRowOf(map) ?: continue
        }
        val page = MiniJson.asInt(root, "page", 1).coerceAtLeast(1)
        val pageSize = MiniJson.asInt(root, "pageSize", AccountDevicePages.PAGE_SIZE)
            .coerceIn(1, AccountDevicePages.PAGE_SIZE)
        // total 是可见范围与筛选条件下的总数，不受分页影响；比本页条数小时按本页条数算，避免显示「共 3 台」却列出 5 条。
        val total = MiniJson.asInt(root, "total", rows.size).coerceAtLeast(rows.size)
        val hasMore = if (root.containsKey("hasMore")) {
            MiniJson.asBool(root, "hasMore", false)
        } else {
            // 服务端口径：offset + 本页条数 < total。缺字段时按同一公式推导，翻页不会提前停。
            (page - 1).toLong() * pageSize + rows.size < total
        }
        return AccountDevicePage(
            scope = MiniJson.asString(root, "scope").trim(),
            devices = rows,
            page = page,
            pageSize = pageSize,
            total = total,
            hasMore = hasMore,
        )
    }

    /** 账号设备表的一行；缺 id 返回 null。已吊销的设备强制 online=false（服务端同口径）。 */
    fun accountDeviceRowOf(map: Map<String, Any?>): AccountDeviceRow? {
        val id = MiniJson.asString(map, "id").trim()
        if (id.isEmpty()) return null
        val revoked = MiniJson.asBool(map, "revoked", false)
        return AccountDeviceRow(
            id = id,
            name = MiniJson.asString(map, "name").trim().ifBlank { id.take(8) },
            pubkeyFingerprint = MiniJson.asString(map, "pubkeyFingerprint").trim(),
            createdAt = MiniJson.asLong(map, "createdAt", 0L),
            lastSeen = nullableLong(map, "lastSeen"),
            online = !revoked && MiniJson.asBool(map, "online", false),
            revoked = revoked,
            revokedAt = nullableLong(map, "revokedAt"),
            email = MiniJson.asString(map, "email").trim().ifBlank { null },
        )
    }

    /** 单值地址字段：`last_addr` / `lastAddr` / `addr` 依次尝试，都没有就是空串（snake 是服务端风格，camel 是其它客户端写法）。 */
    fun addrOf(map: Map<String, Any?>): String {
        for (key in listOf("last_addr", "lastAddr", "addr")) {
            val one = MiniJson.asString(map, key).trim()
            if (one.isNotEmpty()) return one
        }
        return ""
    }

    /** 候选地址数组：`endpoints` / `candidates` / `addrs`；个别客户端会写单个字符串，这里也认，省得整台设备被判成「没地址」。 */
    fun endpointsOf(map: Map<String, Any?>): List<String> {
        val out = LinkedHashSet<String>()
        for (key in listOf("endpoints", "candidates", "addrs")) {
            out += MiniJson.asStringList(map, key)
            val one = MiniJson.asString(map, key).trim()
            if (one.isNotEmpty()) out += one
        }
        return out.filter { it.isNotBlank() }
    }

    /** 从失败响应里取 error + message；不是对象时给出兜底文案。 */
    fun errorOf(root: Map<String, Any?>, fallback: String, status: Int? = null): AccountError {
        val code = MiniJson.asString(root, "error").ifBlank { "unknown" }
        val message = MiniJson.asString(root, "message").ifBlank { fallback }
        return AccountError(code, chineseFor(code, message), status)
    }

    /** 服务端 message 是中文，但 code 更稳定：先按 code 给可执行的话，没有就用服务端原文。 */
    fun chineseFor(code: String, serverMessage: String): String = when (code) {
        "invalid_credentials" -> "邮箱或密码不正确"
        "totp_required" -> "该账号已开启两步验证，请填写当前 6 位动态码"
        "totp_invalid" -> "动态码不正确（30 秒一换，请用当前这一码）"
        "invalid_recovery_code" -> "恢复码无效或已用过"
        "rate_limited" -> "操作太频繁，请稍后再试"
        "unauthorized", "session_expired" -> "登录已过期，请重新登录"
        "registration_closed" -> "服务端已关闭注册"
        "csrf_invalid" -> "会话校验失败（CSRF），请重新登录"
        "invalid_body", "email_required" -> "请求格式不对（服务端拒绝了这次请求）"
        "email_taken" -> "这个邮箱已经注册过了"
        "device_not_found" -> "设备不存在或不属于当前账号"
        "admin_required" -> "这个筛选只有管理员账号能用"
        "invalid_email_filter" -> "邮箱筛选不合法（最多 100 个字符）"
        "not_found" -> "服务器上找不到这个地址，检查一下服务器地址和版本"
        "internal_error" -> "服务端内部错误，稍后再试"
        "network" -> serverMessage
        else -> serverMessage.ifBlank { "服务端返回错误：" + code }
    }

    /** 响应体可能是数组/字符串等异常形状：一律当「格式不对」处理，不让解析异常漏到界面。 */
    fun objectOf(text: String): Map<String, Any?> = try {
        MiniJson.parseObject(text)
    } catch (e: IllegalArgumentException) {
        throw AccountError("invalid_body", "服务端响应不是合法 JSON：" + (e.message ?: ""))
    }

    /** 可空时间戳：字段缺失或显式 null 都返回 null，不折成 0（0 会被误读成「从未连接」的同一件事）。 */
    private fun nullableLong(map: Map<String, Any?>, key: String): Long? =
        if (map.containsKey(key) && map[key] != null) MiniJson.asLong(map, key, 0L) else null

    private fun mapOf(value: Any?): Map<String, Any?>? {
        val m = value as? Map<*, *> ?: return null
        val row = LinkedHashMap<String, Any?>(m.size)
        for ((k, v) in m) if (k is String) row[k] = v
        return row
    }
}

/** 从 Set-Cookie 头里取 orm_session=...（只取那一对，不带 Path/HttpOnly 等属性）。 */
internal fun sessionCookieOf(setCookies: List<String>): String {
    for (raw in setCookies) {
        for (part in raw.split(';')) {
            val kv = part.trim()
            if (kv.startsWith("orm_session=")) return kv
        }
    }
    return ""
}
