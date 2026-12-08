package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 账号 HTTP 层：用内存假传输层断言「请求长什么样」和「错误怎么翻」。
 *
 * 不碰真网络——真接口留给真机冒烟；这里锁的是契约（路径/方法/头部/CSRF）。
 */
class AccountApiTest {

    @Test
    fun 只有结构化的401会使已保存的登录失效() {
        val session = AccountSession("https://or.example.com", "a@b.c", "u-9", "c-1", "orm_session=v1", 0L)
        fun rejected(status: Int, body: String): Boolean {
            val failure = runCatching { AccountApi.devices(session, Recorder(HttpReply(status, body))) }
                .exceptionOrNull() as AccountError
            return failure.rejectedSession
        }
        assertTrue(rejected(401, """{"error":"session_expired"}"""))
        assertTrue(rejected(401, """{"error":"unauthorized"}"""))
        assertFalse(rejected(503, """{"error":"unauthorized"}"""))
        assertFalse(rejected(401, "<html>proxy</html>"))
    }

    private class Recorder(private val reply: HttpReply) : HttpTransport {
        val requests = ArrayList<AccountRequest>()
        override fun call(request: AccountRequest): HttpReply {
            requests += request
            return reply
        }
    }

    /** 按请求内容回不同响应：分页/逐台补地址这类多请求流程靠它断言「第几次请求长什么样」。 */
    private class Scripted(private val handler: (AccountRequest) -> HttpReply) : HttpTransport {
        val requests = ArrayList<AccountRequest>()
        override fun call(request: AccountRequest): HttpReply {
            requests += request
            return handler(request)
        }
    }

    private fun session() = AccountSession(
        baseUrl = "http://127.0.0.1:8799",
        email = "a@b.c",
        userId = "u-9",
        csrf = "c-1",
        cookie = "orm_session=v1",
        expiresAt = 0L,
    )

    private fun pageBody(ids: List<String>, page: Int, total: Int, hasMore: Boolean, scope: String = "self"): String {
        val rows = ids.joinToString(",") { id ->
            "{\"id\":\"" + id + "\",\"name\":\"n" + id + "\",\"revoked\":false,\"online\":false}"
        }
        return "{\"ok\":true,\"scope\":\"" + scope + "\",\"devices\":[" + rows + "],\"page\":" + page +
            ",\"pageSize\":200,\"total\":" + total + ",\"hasMore\":" + hasMore + "}"
    }

    private val okLogin = "{\"ok\":true,\"session\":{\"csrf\":\"c-1\",\"expiresAt\":1765000000000},\"user\":{\"id\":\"u-9\",\"email\":\"a@b.c\"}}"

    @Test
    fun 登录发POST到登录接口并带回SetCookie的会话() {
        val t = Recorder(HttpReply(200, okLogin, listOf("orm_session=v1; Path=/; HttpOnly; Secure; SameSite=Lax")))
        val s = AccountApi.login(AccountLogin("127.0.0.1:8799/", " a@b.c ", "password1"), t)
        val r = t.requests.single()
        assertEquals("POST", r.method)
        // 没写 scheme 补 http、末尾斜杠去掉：用户手打 IP:port 是最常见的输入。
        assertEquals("http://127.0.0.1:8799/api/auth/login", r.url)
        val body = r.body ?: ""
        assertTrue(body.contains("\"email\":\"a@b.c\""))
        assertTrue(body.contains("\"password\":\"password1\""))
        assertTrue("没填动态码就不该带 totp 字段", !body.contains("totp"))
        assertEquals("orm_session=v1", s.cookie)
        assertEquals("u-9", s.userId)
    }

    @Test
    fun 填了动态码就带上totp() {
        val t = Recorder(HttpReply(200, okLogin, listOf("orm_session=v1")))
        AccountApi.login(AccountLogin("http://127.0.0.1:8799", "a@b.c", "password1", "123456"), t)
        assertTrue(t.requests.single().body!!.contains("\"totp\":\"123456\""))
    }

    @Test
    fun 密码太短本地就拦住不发请求() {
        val t = Recorder(HttpReply(200, okLogin))
        try {
            AccountApi.login(AccountLogin("http://127.0.0.1:8799", "a@b.c", "short"), t)
            throw AssertionError("短密码不该发出请求")
        } catch (expected: AccountError) {
            assertEquals("invalid_body", expected.code)
        }
        assertTrue(t.requests.isEmpty())
    }

    @Test
    fun 空地址必须报错而不是回落到任何默认服务器() {
        // 客户端不允许有默认服务器地址：空输入要明确报「请先填」，
        // 而不是悄悄拼一个本机地址去连（正式版里那台机器根本不存在）。
        assertEquals("", AccountApi.normalizeBase("  "))
        assertEquals(AccountApi.NO_BASE_MESSAGE, AccountApi.baseProblem(""))
        assertEquals(AccountApi.NO_BASE_MESSAGE, AccountApi.baseProblem("   "))
    }

    @Test
    fun 明文只放行回环地址() {
        assertNull(AccountApi.baseProblem("http://127.0.0.1:8799"))
        assertNull(AccountApi.baseProblem("http://localhost:8799"))
        assertNull(AccountApi.baseProblem("https://or.example.com"))
        assertTrue(AccountApi.baseProblem("http://example.com")!!.contains("回环"))
        assertTrue(AccountApi.baseProblem("ftp://127.0.0.1")!!.contains("http"))
    }

    @Test
    fun 登录失败按错误码翻中文() {
        val t = Recorder(HttpReply(401, "{\"ok\":false,\"error\":\"invalid_credentials\",\"message\":\"bad\"}"))
        try {
            AccountApi.login(AccountLogin("http://127.0.0.1:8799", "a@b.c", "password1"), t)
            throw AssertionError("401 不该成功")
        } catch (expected: AccountError) {
            assertEquals("invalid_credentials", expected.code)
            assertEquals("邮箱或密码不正确", expected.message)
        }
    }

    @Test
    fun 设备列表发GET并带Cookie() {
        val t = Recorder(HttpReply(200, "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"online\":true}]}"))
        val session = AccountSession("http://127.0.0.1:8799", "a@b.c", "u-9", "c-1", "orm_session=v1", 0L)
        val list = AccountApi.devices(session, t)
        val r = t.requests.single()
        assertEquals("GET", r.method)
        assertEquals("http://127.0.0.1:8799/api/devices", r.url)
        assertEquals("orm_session=v1", r.cookie)
        assertNull("GET 不需要 CSRF", r.csrf)
        assertEquals(1, list.size)
        assertTrue(list[0].online)
    }

    @Test
    fun 退出登录必须带CSRF并且不因失败而抛错() {
        val ok = Recorder(HttpReply(200, "{\"ok\":true}"))
        val session = AccountSession("http://127.0.0.1:8799", "a@b.c", "u-9", "c-1", "orm_session=v1", 0L)
        assertTrue(AccountApi.logout(session, ok))
        val r = ok.requests.single()
        assertEquals("POST", r.method)
        assertEquals("http://127.0.0.1:8799/api/auth/logout", r.url)
        assertEquals("c-1", r.csrf)
        assertEquals("orm_session=v1", r.cookie)
        assertTrue(AccountApi.logout(session, Recorder(HttpReply(401, "{\"ok\":false,\"error\":\"unauthorized\"}"))).not())
    }

    @Test
    fun 账号设备表按页抓全且每页默认两百条() {
        val t = Scripted { request ->
            when {
                request.url.contains("page=1") -> HttpReply(200, pageBody(listOf("d1", "d2"), 1, 3, true))
                request.url.contains("page=2") -> HttpReply(200, pageBody(listOf("d3"), 2, 3, false))
                else -> throw AssertionError("意外的请求：" + request.url)
            }
        }
        val table = AccountApi.accountDevices(session(), t)
        assertEquals(2, t.requests.size)
        assertEquals("http://127.0.0.1:8799/api/account/devices?page=1&pageSize=200", t.requests[0].url)
        assertEquals("http://127.0.0.1:8799/api/account/devices?page=2&pageSize=200", t.requests[1].url)
        assertEquals("GET", t.requests[0].method)
        assertEquals("orm_session=v1", t.requests[0].cookie)
        assertNull("GET 不需要 CSRF", t.requests[0].csrf)
        assertEquals(listOf("d1", "d2", "d3"), table.rows.map { it.id })
        assertEquals(3, table.total)
        assertEquals(2, table.pages)
        assertTrue("服务端说没有下一页就不该标记截断", !table.truncated)
    }

    @Test
    fun 账号设备表撞页数上限就停并标记截断() {
        var n = 0
        val t = Scripted { _ ->
            n += 1
            HttpReply(200, pageBody(listOf("d" + n), 1, 999, true))
        }
        val table = AccountApi.accountDevices(session(), t, maxPages = 3)
        assertEquals("页数上限是保护，不能无限请求", 3, t.requests.size)
        assertTrue(table.truncated)
        assertEquals(3, table.pages)
    }

    @Test
    fun 账号设备表空页即使hasMore为真也只请求一次() {
        val t = Scripted { HttpReply(200, pageBody(emptyList(), 1, 5, true)) }
        val table = AccountApi.accountDevices(session(), t)
        assertEquals(1, t.requests.size)
        assertTrue(table.rows.isEmpty())
    }

    @Test
    fun 账号设备表未登录不发请求() {
        val t = Recorder(HttpReply(200, pageBody(emptyList(), 1, 0, false)))
        val anon = AccountSession("http://127.0.0.1:8799", "a@b.c", "u-9", "c-1", "", 0L)
        try {
            AccountApi.accountDevices(anon, t)
            throw AssertionError("没登录不该发请求")
        } catch (expected: AccountError) {
            assertEquals("unauthorized", expected.code)
        }
        assertTrue(t.requests.isEmpty())
    }

    @Test
    fun 单台设备补地址走devices下按id的GET() {
        val t = Scripted {
            HttpReply(
                200,
                "{\"ok\":true,\"device\":{\"id\":\"d-1\",\"name\":\"客厅\",\"addr\":\"10.0.0.9:9700\"," +
                    "\"endpoints\":[\"10.0.0.9:9700\"]}}",
            )
        }
        val device = AccountApi.deviceById(session(), "d-1", t)
        val r = t.requests.single()
        assertEquals("GET", r.method)
        assertEquals("http://127.0.0.1:8799/api/devices/d-1", r.url)
        assertEquals("orm_session=v1", r.cookie)
        assertEquals("10.0.0.9:9700", device.connectAddr)
    }

    @Test
    fun 单台设备不存在按错误码翻中文而不是崩() {
        val t = Scripted { HttpReply(404, "{\"ok\":false,\"error\":\"device_not_found\",\"message\":\"gone\"}") }
        try {
            AccountApi.deviceById(session(), "d-1", t)
            throw AssertionError("404 不该成功")
        } catch (expected: AccountError) {
            assertEquals("device_not_found", expected.code)
            assertEquals("设备不存在或不属于当前账号", expected.message)
        }
    }

    @Test
    fun 没有Cookie时不做设备请求() {
        val t = Recorder(HttpReply(200, "{\"ok\":true,\"devices\":[]}"))
        val session = AccountSession("http://127.0.0.1:8799", "a@b.c", "u-9", "c-1", "", 0L)
        try {
            AccountApi.devices(session, t)
            throw AssertionError("没登录不该发请求")
        } catch (expected: AccountError) {
            assertEquals("unauthorized", expected.code)
        }
        assertTrue(t.requests.isEmpty())
    }

    // ---- 注册 / 找回密码（2026-12-07） ----

    @Test
    fun 注册开关走GET并解析服务端四态() {
        val t = Recorder(HttpReply(200, "{\"ok\":true,\"registration\":\"invite\",\"inviteCodes\":true,\"emailVerificationRequired\":false}"))
        val cfg = AccountApi.authConfig("127.0.0.1:8799", t)
        val r = t.requests.single()
        assertEquals("GET", r.method)
        assertEquals("http://127.0.0.1:8799/api/auth/config", r.url)
        assertEquals("invite", cfg.registration)
        assertTrue(cfg.inviteRequired)
    }

    @Test
    fun 注册把邀请码验证码挑战一起放进POST体() {
        val t = Recorder(HttpReply(201, "{\"ok\":true,\"user\":{\"email\":\"new@or.test\"}}"))
        val mail = AccountApi.register(
            "http://127.0.0.1:8799", " new@or.test ", "password1",
            "INV-1", "ch-9", "123456", t,
        )
        val r = t.requests.single()
        assertEquals("POST", r.method)
        assertEquals("http://127.0.0.1:8799/api/auth/register", r.url)
        assertEquals("new@or.test", mail)
        val body = r.body ?: ""
        assertTrue(body.contains("\"email\":\"new@or.test\""))
        assertTrue(body.contains("\"password\":\"password1\""))
        assertTrue(body.contains("\"inviteCode\":\"INV-1\""))
        assertTrue(body.contains("\"emailChallengeId\":\"ch-9\""))
        assertTrue(body.contains("\"emailCode\":\"123456\""))
    }

    @Test
    fun 注册没填邀请码和验证码就不带这些字段() {
        val t = Recorder(HttpReply(201, "{\"ok\":true}"))
        AccountApi.register("http://127.0.0.1:8799", "a@b.c", "password1", transport = t)
        val body = t.requests.single().body ?: ""
        assertTrue("没填就不该出现空 inviteCode", !body.contains("inviteCode"))
        assertTrue(!body.contains("emailChallengeId"))
        assertTrue(!body.contains("emailCode"))
    }

    @Test
    fun 发送注册验证码带邀请码并解析挑战() {
        val t = Recorder(HttpReply(200, "{\"ok\":true,\"challengeId\":\"ch-1\",\"expiresInSeconds\":600}"))
        val ch = AccountApi.requestRegistrationCode("http://127.0.0.1:8799", "a@b.c", "INV-2", t)
        val r = t.requests.single()
        assertEquals("POST", r.method)
        assertEquals("http://127.0.0.1:8799/api/auth/register/email-code", r.url)
        assertTrue(r.body!!.contains("\"inviteCode\":\"INV-2\""))
        assertEquals("ch-1", ch.challengeId)
        assertEquals(600L, ch.expiresInSeconds)
    }

    @Test
    fun 找回密码只发邮箱且不暴露是否存在() {
        val t = Recorder(HttpReply(200, "{\"ok\":true}"))
        AccountApi.requestPasswordReset("http://127.0.0.1:8799", " a@b.c ", t)
        val r = t.requests.single()
        assertEquals("POST", r.method)
        assertEquals("http://127.0.0.1:8799/api/auth/password/request", r.url)
        assertTrue(r.body!!.contains("\"email\":\"a@b.c\""))
    }
}
