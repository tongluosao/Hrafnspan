package com.hrafnspan.mobile

import java.io.IOException
import java.net.HttpURLConnection
import java.util.Base64
import java.net.URL
import java.net.URLEncoder

/** 账号服务的 HTTP 客户端：只做登录、列设备、退出。不引 OkHttp/Retrofit（三个接口 + cookie 够用），传输层抽成 [HttpTransport]，单测用假实现断言请求形状与错误映射。 */

/** 一次 HTTP 调用的最小形状。 */
data class AccountRequest(
    val method: String,
    val url: String,
    val body: String? = null,
    /** Cookie 头原文；null 表示不带。 */
    val cookie: String? = null,
    /** X-CSRF-Token；只有写操作需要。 */
    val csrf: String? = null,
)

data class HttpReply(
    val status: Int,
    val body: String,
    /** Set-Cookie 头（可能多条）。 */
    val setCookies: List<String> = emptyList(),
)

/** 可替换的传输层：真机是 [UrlConnectionTransport]，单测是内存假实现。 */
fun interface HttpTransport {
    fun call(request: AccountRequest): HttpReply
}

/** HttpURLConnection 实现。超时压得比较短：账号页是交互操作，等太久不如早点报错。 */
class UrlConnectionTransport(
    private val connectTimeoutMs: Int = 5000,
    private val readTimeoutMs: Int = 10000,
) : HttpTransport {

    override fun call(request: AccountRequest): HttpReply {
        val conn = URL(request.url).openConnection() as HttpURLConnection
        try {
            conn.requestMethod = request.method
            conn.connectTimeout = connectTimeoutMs
            conn.readTimeout = readTimeoutMs
            conn.useCaches = false
            conn.setRequestProperty("Accept", "application/json")
            request.cookie?.takeIf { it.isNotBlank() }?.let { conn.setRequestProperty("Cookie", it) }
            request.csrf?.takeIf { it.isNotBlank() }?.let { conn.setRequestProperty("X-CSRF-Token", it) }
            val body = request.body
            if (body != null) {
                val bytes = body.toByteArray(Charsets.UTF_8)
                conn.doOutput = true
                conn.setRequestProperty("Content-Type", "application/json; charset=utf-8")
                conn.setFixedLengthStreamingMode(bytes.size)
                conn.outputStream.use { it.write(bytes) }
            }
            val status = conn.responseCode
            val stream = if (status in 200..299) conn.inputStream else conn.errorStream
            val text = stream?.use { it.readBytes().toString(Charsets.UTF_8) } ?: ""
            val cookies = conn.headerFields
                .filterKeys { it != null && it.equals("Set-Cookie", ignoreCase = true) }
                .values
                .flatten()
            return HttpReply(status, text, cookies)
        } finally {
            conn.disconnect()
        }
    }
}

object AccountApi {

    /** 故意不给默认服务器地址：写死一个（尤其是本机地址）会让人对着不存在的服务反复试，地址必须由用户填或测试显式传入。 */
    const val NO_BASE_MESSAGE = "请先填服务器地址，例如 https://remote.example.com"

    /** 会话候选的占位地址：Android 是纯控制端不监听入站，服务端要求 candidates 至少一条，故用回环 discard 端口而不是编一个对方可能真去拨的地址。 */
    const val SESSION_PLACEHOLDER_CANDIDATE = "127.0.0.1:9"

    /** 允许明文 http 的主机白名单，必须与 res/xml/network_security_config.xml 一致：账号 Cookie 是 Bearer 凭证，只在回环/模拟器宿主放行 http，其它一律要求 https。 */
    val CLEARTEXT_HOSTS = setOf("127.0.0.1", "localhost", "::1", "10.0.2.2")

    /** 去掉末尾斜杠；没写 scheme 时补 http://（用户手打 IP:port 是常见输入）。 */
    fun normalizeBase(raw: String): String {
        var text = raw.trim()
        if (text.isEmpty()) return ""
        if (!text.contains("://")) text = "http://" + text
        while (text.endsWith("/")) text = text.dropLast(1)
        return text
    }

    /** 地址合法性 + 明文策略。返回中文原因，null 表示可以用。 */
    fun baseProblem(raw: String): String? {
        if (raw.trim().isEmpty()) return NO_BASE_MESSAGE
        val base = normalizeBase(raw)
        val url = try {
            URL(base)
        } catch (e: Exception) {
            return "服务器地址格式不对：" + base
        }
        val scheme = url.protocol.lowercase()
        if (scheme != "http" && scheme != "https") return "只支持 http/https 服务器地址，收到：" + scheme
        val host = url.host.lowercase()
        if (host.isEmpty()) return "服务器地址里没有主机名：" + base
        if (scheme == "http" && host !in CLEARTEXT_HOSTS) {
            return "当前构建只允许 http 访问本机回环（127.0.0.1 / localhost / 10.0.2.2）；" +
                "其它地址请用 https://（账号 Cookie 不能在明文链路里传）"
        }
        return null
    }

    /** 登录。成功返回可落盘的会话；失败抛 [AccountError]。 */
    fun login(
        login: AccountLogin,
        transport: HttpTransport = UrlConnectionTransport(),
    ): AccountSession {
        val base = normalizeBase(login.baseUrl)
        baseProblem(base)?.let { throw AccountError("bad_base", it) }
        if (login.email.isBlank()) throw AccountError("email_required", "请填写邮箱")
        if (login.password.length < 8) throw AccountError("invalid_body", "密码至少 8 位")

        val body = MiniJson.Obj()
            .put("email", login.email.trim())
            .put("password", login.password)
        if (login.totp.isNotBlank()) body.put("totp", login.totp.trim())
        val reply = call(transport, AccountRequest("POST", base + "/api/auth/login", body.build()))
        expectOk(reply, "登录失败")
        val session = AccountJson.parseLogin(reply.body, base, login.email.trim())
        val cookie = sessionCookieOf(reply.setCookies).ifBlank { session.cookie }
        if (cookie.isBlank()) throw AccountError("invalid_body", "登录响应没有下发 orm_session Cookie")
        return session.copy(cookie = cookie)
    }

    /** 列设备（GET，只校验 Cookie）。 */
    fun devices(
        session: AccountSession,
        transport: HttpTransport = UrlConnectionTransport(),
    ): List<AccountDevice> {
        if (session.cookie.isBlank()) throw AccountError("unauthorized", "请先登录")
        val reply = call(
            transport,
            AccountRequest("GET", session.baseUrl + "/api/devices", cookie = session.cookie),
        )
        expectOk(reply, "读取设备列表失败")
        return AccountJson.parseDevices(reply.body)
    }

    /** 账号设备表（GET /api/account/devices）：分页抓全，每页 [AccountDevicePages.PAGE_SIZE] = 200（服务端上限），最多 [maxPages] = 50 页，防 hasMore 在翻页期间一直为 true 导致无限请求；撞上限时 [AccountDeviceTable.truncated] 为 true。这张表没有地址。 */
    fun accountDevices(
        session: AccountSession,
        transport: HttpTransport = UrlConnectionTransport(),
        pageSize: Int = AccountDevicePages.PAGE_SIZE,
        maxPages: Int = AccountDevicePages.MAX_PAGES,
    ): AccountDeviceTable {
        if (session.cookie.isBlank()) throw AccountError("unauthorized", "请先登录")
        val size = AccountDevicePages.clampPageSize(pageSize)
        val cap = AccountDevicePages.clampMaxPages(maxPages)
        val pages = ArrayList<AccountDevicePage>()
        var page = 1
        while (true) {
            val reply = call(
                transport,
                AccountRequest(
                    "GET",
                    AccountDevicePages.url(session.baseUrl, page, size),
                    cookie = session.cookie,
                ),
            )
            expectOk(reply, "读取账号设备表失败")
            val parsed = AccountJson.parseAccountDevicePage(reply.body)
            pages += parsed
            if (!AccountDevicePages.shouldContinue(parsed, pages.size, cap)) break
            page += 1
        }
        return AccountDevicePages.merge(pages)
    }

    /** 单台设备的可拨号信息（GET /api/devices/{id}）：已吊销/不属于自己一律回 404（服务端不区分，避免泄露存在性），调用方按「暂无可拨地址」处理。 */
    fun deviceById(
        session: AccountSession,
        deviceId: String,
        transport: HttpTransport = UrlConnectionTransport(),
    ): AccountDevice {
        if (session.cookie.isBlank()) throw AccountError("unauthorized", "请先登录")
        val id = deviceId.trim()
        if (id.isEmpty()) throw AccountError("device_not_found", "设备不存在或不属于当前账号")
        val reply = call(
            transport,
            AccountRequest("GET", session.baseUrl + "/api/devices/" + encodeSegment(id), cookie = session.cookie),
        )
        expectOk(reply, "读取设备地址失败")
        return AccountJson.parseDevice(reply.body)
    }

    /** 账号模式下把本机注册成服务端设备：先按公钥找已有行（重装 App 后身份文件还在，不该重复新增），找不到才 POST；并发下另一次刚注册完会回 409，重列一次即可。 */
    fun ensureLocalDevice(
        session: AccountSession,
        name: String,
        pubkey: String,
        transport: HttpTransport = UrlConnectionTransport(),
    ): AccountDevice {
        val key = pubkey.trim()
        if (key.isEmpty()) throw AccountError("invalid_pubkey", "本机身份公钥为空")
        devices(session, transport).firstOrNull { it.pubkey == key }?.let { return it }
        val body = MiniJson.Obj()
            .put("name", name.trim().ifBlank { "Android" })
            .put("pubkey", key)
            .build()
        val reply = call(
            transport,
            AccountRequest(
                "POST",
                session.baseUrl + "/api/devices",
                body = body,
                cookie = session.cookie,
                csrf = session.csrf,
            ),
        )
        if (reply.status == 409) {
            return devices(session, transport).firstOrNull { it.pubkey == key }
                ?: throw AccountError("device_exists", "设备已在账号里，但读不到它的记录")
        }
        expectOk(reply, "注册本机设备失败")
        return AccountJson.parseDevice(reply.body)
    }

    /** 创建账号会合（POST /api/sessions）：候选地址只是服务端契约要求的占位，真正媒体路径是服务端随会话下发的短期中继。 */
    fun createRendezvous(
        session: AccountSession,
        initiatorDeviceId: String,
        targetDeviceId: String,
        candidates: List<String> = listOf(SESSION_PLACEHOLDER_CANDIDATE),
        ttlSeconds: Int = 60,
        transport: HttpTransport = UrlConnectionTransport(),
        udpCandidates: String = "",
    ): AccountRendezvous {
        val payload = "hrafnspan-account/1 role=initiator device=" + initiatorDeviceId +
            if (udpCandidates.isBlank()) "" else " udp=$udpCandidates"
        val offer = Base64.getEncoder().encodeToString(payload.toByteArray(Charsets.UTF_8))
        val list = candidates.joinToString(",") { MiniJson.quote(it) }
        val body = "{\"initiatorDeviceId\":" + MiniJson.quote(initiatorDeviceId) +
            ",\"targetDeviceId\":" + MiniJson.quote(targetDeviceId) +
            ",\"candidates\":[" + list + "]" +
            ",\"offer\":" + MiniJson.quote(offer) +
            ",\"ttlSeconds\":" + ttlSeconds + "}"
        val reply = call(
            transport,
            AccountRequest(
                "POST",
                session.baseUrl + "/api/sessions",
                body = body,
                cookie = session.cookie,
                csrf = session.csrf,
            ),
        )
        expectOk(reply, "建立账号会话失败")
        return AccountJson.parseRendezvous(reply.body)
    }

    /** 读取一次会合状态（GET /api/sessions/{id}）。 */
    fun readRendezvous(
        session: AccountSession,
        sessionId: String,
        transport: HttpTransport = UrlConnectionTransport(),
    ): AccountRendezvous {
        val reply = call(
            transport,
            AccountRequest(
                "GET",
                session.baseUrl + "/api/sessions/" + encodeSegment(sessionId),
                cookie = session.cookie,
            ),
        )
        expectOk(reply, "读取会话状态失败")
        return AccountJson.parseRendezvous(reply.body)
    }

    /** 等被控端应答并拿到会话中继：正常不到 1 秒，给 15 秒覆盖手机刚切网/信令重连；超时抛 session_timeout，由界面提示「对方未应答」。 */
    fun waitAnswered(
        session: AccountSession,
        sessionId: String,
        timeoutMs: Long = 15_000,
        intervalMs: Long = 300,
        transport: HttpTransport = UrlConnectionTransport(),
    ): AccountRendezvous {
        val deadline = System.currentTimeMillis() + timeoutMs
        val steps = longArrayOf(intervalMs.coerceAtLeast(100L), 600L, 1000L, 1500L, 2500L)
        var step = 0
        var last: AccountRendezvous? = null
        while (System.currentTimeMillis() < deadline) {
            val current = readRendezvous(session, sessionId, transport)
            last = current
            if (current.answered) return current
            if (current.state == "closed" || current.state == "expired") {
                throw AccountError("session_" + current.state, "会话已" + if (current.state == "closed") "关闭" else "过期")
            }
            val remaining = deadline - System.currentTimeMillis()
            if (remaining <= 0) break
            val sleepMs = steps[minOf(step, steps.lastIndex)].coerceAtMost(remaining)
            step += 1
            try {
                Thread.sleep(sleepMs)
            } catch (e: InterruptedException) {
                Thread.currentThread().interrupt()
                throw AccountError("interrupted", "等待会话被中断")
            }
        }
        throw AccountError(
            "session_timeout",
            "对方没有在 15 秒内应答" + if (last?.relay == null) "（本次也没有下发中继）" else "",
        )
    }

    /** 服务端注册开关（匿名 GET /api/auth/config）。注册表单打开前读一次。 */
    fun authConfig(
        baseUrl: String,
        transport: HttpTransport = UrlConnectionTransport(),
    ): AuthConfig {
        val base = normalizeBase(baseUrl)
        baseProblem(base)?.let { throw AccountError("bad_base", it) }
        val reply = call(transport, AccountRequest("GET", base + "/api/auth/config"))
        expectOk(reply, "读取注册配置失败")
        return AccountJson.parseAuthConfig(reply.body)
    }

    /** 注册新账号：服务端注册接口不下发会话，这里只返回注册成功的邮箱，调用方随后回登录表单。 */
    fun register(
        baseUrl: String,
        email: String,
        password: String,
        inviteCode: String = "",
        emailChallengeId: String = "",
        emailCode: String = "",
        transport: HttpTransport = UrlConnectionTransport(),
    ): String {
        val base = normalizeBase(baseUrl)
        baseProblem(base)?.let { throw AccountError("bad_base", it) }
        val mail = email.trim()
        if (mail.isEmpty()) throw AccountError("email_required", "请填写邮箱")
        if (password.length < 8) throw AccountError("invalid_body", "密码至少 8 位")
        val body = MiniJson.Obj()
            .put("email", mail)
            .put("password", password)
        if (inviteCode.isNotBlank()) body.put("inviteCode", inviteCode.trim())
        if (emailChallengeId.isNotBlank()) body.put("emailChallengeId", emailChallengeId.trim())
        if (emailCode.isNotBlank()) body.put("emailCode", emailCode.trim())
        val reply = call(transport, AccountRequest("POST", base + "/api/auth/register", body.build()))
        expectOk(reply, "注册失败")
        return AccountJson.parseRegisteredEmail(reply.body, mail)
    }

    /** 发送注册邮箱验证码：POST /api/auth/register/email-code。 */
    fun requestRegistrationCode(
        baseUrl: String,
        email: String,
        inviteCode: String = "",
        transport: HttpTransport = UrlConnectionTransport(),
    ): RegistrationChallenge {
        val base = normalizeBase(baseUrl)
        baseProblem(base)?.let { throw AccountError("bad_base", it) }
        val mail = email.trim()
        if (mail.isEmpty()) throw AccountError("email_required", "请填写邮箱")
        val body = MiniJson.Obj().put("email", mail)
        if (inviteCode.isNotBlank()) body.put("inviteCode", inviteCode.trim())
        val reply = call(
            transport,
            AccountRequest("POST", base + "/api/auth/register/email-code", body.build()),
        )
        expectOk(reply, "发送验证码失败")
        return AccountJson.parseRegistrationChallenge(reply.body)
    }

    /** 忘记密码：POST /api/auth/password/request。服务端永远 200，避免泄露邮箱是否存在。 */
    fun requestPasswordReset(
        baseUrl: String,
        email: String,
        transport: HttpTransport = UrlConnectionTransport(),
    ) {
        val base = normalizeBase(baseUrl)
        baseProblem(base)?.let { throw AccountError("bad_base", it) }
        val reply = call(
            transport,
            AccountRequest(
                "POST",
                base + "/api/auth/password/request",
                MiniJson.Obj().put("email", email.trim()).build(),
            ),
        )
        expectOk(reply, "发送重置邮件失败")
    }

    /** 路径段编码：uuid 原样通过；万一 id 里有空格等字符也不会拼出坏 URL。 */
    fun revokeDevice(
        session: AccountSession,
        deviceId: String,
        transport: HttpTransport = UrlConnectionTransport(),
    ) {
        if (deviceId.isBlank()) throw AccountError("device_not_found", "找不到该设备")
        val reply = call(transport, AccountRequest(
            "DELETE", session.baseUrl + "/api/devices/" + encodeSegment(deviceId),
            cookie = session.cookie, csrf = session.csrf,
        ))
        if (reply.status == 409) {
            val error = runCatching { AccountJson.errorOf(AccountJson.objectOf(reply.body), "") }.getOrNull()
            if (error?.code == "device_already_revoked") return
        }
        expectOk(reply, "设备退出登录失败")
    }

    private fun encodeSegment(raw: String): String =
        URLEncoder.encode(raw, "UTF-8").replace("+", "%20")

    /** 退出登录（POST + CSRF）：服务端删会话失败不算本地失败，Cookie 无论如何都要清，返回 false 只用于日志。 */
    fun logout(
        session: AccountSession,
        transport: HttpTransport = UrlConnectionTransport(),
    ): Boolean {
        if (session.cookie.isBlank()) return false
        return try {
            val reply = call(
                transport,
                AccountRequest(
                    method = "POST",
                    url = session.baseUrl + "/api/auth/logout",
                    body = "{}",
                    cookie = session.cookie,
                    csrf = session.csrf,
                ),
            )
            reply.status in 200..299
        } catch (e: AccountError) {
            false
        }
    }

    /** 统一把 IO 异常换成可读的中文；HTTP 错误按服务端 error code 映射。 */
    private fun call(transport: HttpTransport, request: AccountRequest): HttpReply = try {
        transport.call(request)
    } catch (e: IOException) {
        throw AccountError("network", "连不上服务器 " + request.url + "：" + (e.message ?: e.javaClass.simpleName))
    }

    private fun expectOk(reply: HttpReply, fallback: String) {
        if (reply.status in 200..299) return
        val root = try {
            AccountJson.objectOf(reply.body)
        } catch (e: AccountError) {
            throw AccountError("http_" + reply.status, fallback + "（HTTP " + reply.status + "）")
        }
        throw AccountJson.errorOf(root, fallback + "（HTTP " + reply.status + "）", reply.status)
    }
}
