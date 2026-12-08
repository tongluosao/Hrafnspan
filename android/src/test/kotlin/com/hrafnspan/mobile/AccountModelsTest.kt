package com.hrafnspan.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 账号响应解析与 Cookie 提取。
 *
 * 这些断言直接对着服务端的真实响应形状写：字段名/嵌套一旦漂移，
 * 这里先红，而不是等到真机上显示「登录失败」才发现。
 */
class AccountModelsTest {

    private val loginBody = "{\"ok\":true,\"session\":{\"csrf\":\"c-1\",\"expiresAt\":1765000000000},\"user\":{\"id\":\"u-9\",\"email\":\"a@b.c\"}}"

    @Test
    fun keepsBenchmarkPrefixAddressesAsCandidates() {
        val device = AccountDevice(
            id = "one",
            name = "Windows",
            addr = "198.18.0.8:9700",
            endpoints = listOf("10.87.99.2:9700", "198.18.0.8:9700"),
        )
        assertEquals(listOf("198.18.0.8:9700", "10.87.99.2:9700"), device.connectAddresses)
    }

    @Test
    fun 登录响应解析出会话() {
        val s = AccountJson.parseLogin(loginBody, "http://127.0.0.1:8799", "a@b.c", 1000L)
        assertEquals("u-9", s.userId)
        assertEquals("c-1", s.csrf)
        assertEquals("a@b.c", s.email)
        assertEquals(1765000000000L, s.expiresAt)
        assertEquals("http://127.0.0.1:8799", s.baseUrl)
        assertTrue(!s.expiredAt(1000L))
        assertTrue(s.expiredAt(1765000000000L))
    }

    @Test
    fun 登录失败把错误码翻成中文() {
        val e = try {
            AccountJson.parseLogin("{\"ok\":false,\"error\":\"invalid_credentials\",\"message\":\"bad\"}", "http://127.0.0.1:8799", "a@b.c")
            null
        } catch (t: AccountError) {
            t
        }
        assertNotNull(e)
        assertEquals("invalid_credentials", e!!.code)
        assertEquals("邮箱或密码不正确", e.message)
    }

    @Test
    fun 登录响应缺csrf或缺userid必须整份拒绝() {
        val noCsrf = "{\"ok\":true,\"session\":{},\"user\":{\"id\":\"u-9\"}}"
        try {
            AccountJson.parseLogin(noCsrf, "http://127.0.0.1:8799", "a@b.c")
            throw AssertionError("缺 csrf 不该通过")
        } catch (expected: AccountError) {
            assertEquals("invalid_body", expected.code)
        }
        val noUser = "{\"ok\":true,\"session\":{\"csrf\":\"c\"},\"user\":{}}"
        try {
            AccountJson.parseLogin(noUser, "http://127.0.0.1:8799", "a@b.c")
            throw AssertionError("缺 user.id 不该通过")
        } catch (expected: AccountError) {
            assertEquals("invalid_body", expected.code)
        }
    }

    @Test
    fun 非JSON响应算格式错误而不是崩溃() {
        try {
            AccountJson.parseLogin("<html>502</html>", "http://127.0.0.1:8799", "a@b.c")
            throw AssertionError("HTML 不该解析成功")
        } catch (expected: AccountError) {
            assertEquals("invalid_body", expected.code)
        }
    }

    @Test
    fun 设备列表解析含在线与从未上线() {
        val body = "{\"ok\":true,\"devices\":[" +
            "{\"id\":\"abcdef1234567890\",\"name\":\"客厅电脑\",\"pubkey\":\"pk\",\"createdAt\":5,\"lastSeen\":null,\"online\":true}," +
            "{\"id\":\"short\",\"online\":false}" +
            "]}"
        val list = AccountJson.parseDevices(body)
        assertEquals(2, list.size)
        assertEquals("abcdef12", list[0].shortId)
        assertEquals("客厅电脑", list[0].name)
        assertTrue(list[0].online)
        assertNull(list[0].lastSeen)
        // 名字缺省时用 id 前缀，卡片不会出现空白标题。
        assertEquals("short", list[1].name)
        assertNull(list[1].lastSeen)
        // 服务端现在没有地址字段：解析结果为空，界面据此如实提示而不是编地址。
        assertNull(list[1].connectAddr)
    }

    @Test
    fun 设备最近在线时间为空与有值是两件事() {
        val body = "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"lastSeen\":1765000000000,\"online\":false}]}"
        val list = AccountJson.parseDevices(body)
        assertEquals(1765000000000L, list[0].lastSeen)
    }

    @Test
    fun 单值地址三种键名都能解析() {
        for (key in listOf("last_addr", "lastAddr", "addr")) {
            val body = "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"" + key + "\":\"10.0.0.9:7000\"}]}"
            val device = AccountJson.parseDevices(body).single()
            assertEquals("键名 " + key, "10.0.0.9:7000", device.addr)
            assertEquals("键名 " + key, "10.0.0.9:7000", device.connectAddr)
        }
    }

    @Test
    fun 候选地址三种键名都能解析() {
        for (key in listOf("endpoints", "candidates", "addrs")) {
            val body = "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"" + key +
                "\":[\"192.168.1.5:7000\",\"10.0.0.9:7000\"]}]}"
            val device = AccountJson.parseDevices(body).single()
            assertEquals("键名 " + key, 2, device.endpoints.size)
            assertEquals("键名 " + key, "192.168.1.5:7000", device.connectAddr)
        }
    }

    @Test
    fun 候选字段写成单个字符串也认() {
        val body = "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"endpoints\":\"192.168.1.5:7000\"}]}"
        assertEquals(listOf("192.168.1.5:7000"), AccountJson.parseDevices(body).single().endpoints)
    }

    @Test
    fun 单值地址优先于候选列表() {
        val row = mapOf<String, Any?>(
            "id" to "d1",
            "endpoints" to listOf("192.168.1.5:7000"),
            "last_addr" to "10.0.0.9:7000",
        )
        assertEquals("10.0.0.9:7000", AccountJson.addrOf(row))
        assertEquals(listOf("192.168.1.5:7000"), AccountJson.endpointsOf(row))
        val device = AccountDevice(id = "d1", name = "n", addr = "10.0.0.9:7000", endpoints = listOf("192.168.1.5:7000"))
        assertEquals("10.0.0.9:7000", device.connectAddr)
    }

    @Test
    fun 地址缺失就是空且不可直连() {
        val body = "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"last_addr\":\"\",\"endpoints\":[],\"candidates\":null}]}"
        val device = AccountJson.parseDevices(body).single()
        assertEquals("", device.addr)
        assertTrue(device.endpoints.isEmpty())
        assertNull(device.connectAddr)
        // 整个字段都不出现时同样是空，不能编一个默认地址。
        assertNull(AccountJson.parseDevices("{\"ok\":true,\"devices\":[{\"id\":\"d1\"}]}").single().connectAddr)
    }

    @Test
    fun 点按有地址就直接连() {
        val tap = DeviceTap.of(AccountDevice(id = "d1", name = "n", online = true, addr = "10.0.0.9:7000"))
        assertTrue(tap is DeviceTap.Connect)
        assertEquals("10.0.0.9:7000", (tap as DeviceTap.Connect).addr)
    }

    @Test
    fun 点按在线但没地址让对方重连一次网络() {
        val tap = DeviceTap.of(AccountDevice(id = "d1", name = "n", online = true))
        assertEquals("该设备暂未上报地址，请让对方重新连接一次网络", (tap as DeviceTap.Notice).message)
    }

    @Test
    fun 点按离线说清最后在线时间() {
        val now = 1_700_000_000_000L
        val tap = DeviceTap.of(
            AccountDevice(id = "d1", name = "n", online = false, lastSeen = now - 3 * 60_000L),
            now,
        )
        assertEquals("设备离线，最后在线 3 分钟前", (tap as DeviceTap.Notice).message)
        val never = DeviceTap.of(AccountDevice(id = "d2", name = "n", online = false), now)
        assertEquals("设备离线，从未上线过；请让对方先启动一次并保持在线", (never as DeviceTap.Notice).message)
    }

    // ---- 账号设备表（GET /api/account/devices）----

    @Test
    fun 账号设备表字段严格对齐服务端() {
        val body = "{\"ok\":true,\"scope\":\"self\",\"devices\":[{" +
            "\"id\":\"3f0c-1\",\"name\":\"工作机\",\"pubkeyFingerprint\":\"sha256:9f2c1a2b3c4d5e6f\"," +
            "\"createdAt\":1795690000000,\"lastSeen\":1795690100000,\"online\":true,\"revoked\":false," +
            "\"revokedAt\":null,\"email\":\"dev@hrafnspan.local\"}]," +
            "\"page\":1,\"pageSize\":50,\"total\":1,\"hasMore\":false}"
        val page = AccountJson.parseAccountDevicePage(body)
        assertEquals("self", page.scope)
        assertEquals(1, page.devices.size)
        val row = page.devices.single()
        assertEquals("3f0c-1", row.id)
        assertEquals("工作机", row.name)
        assertEquals("sha256:9f2c1a2b3c4d5e6f", row.pubkeyFingerprint)
        assertEquals("9f2c1a2b3c4d", row.fingerprintShort)
        assertEquals(1795690000000L, row.createdAt)
        assertEquals(1795690100000L, row.lastSeen)
        assertTrue(row.online)
        assertTrue(!row.revoked)
        assertNull(row.revokedAt)
        assertEquals("dev@hrafnspan.local", row.email)
        assertEquals(1, page.page)
        assertEquals(50, page.pageSize)
        assertEquals(1, page.total)
        assertTrue(!page.hasMore)
    }

    @Test
    fun 账号设备表已吊销强制离线并保留吊销时间() {
        val body = "{\"ok\":true,\"devices\":[{\"id\":\"d1\",\"revoked\":true," +
            "\"online\":true,\"revokedAt\":1795690200000,\"email\":null}]," +
            "\"page\":1,\"pageSize\":50,\"total\":1,\"hasMore\":false}"
        val row = AccountJson.parseAccountDevicePage(body).devices.single()
        assertTrue("已吊销的设备服务端恒为离线，脏数据也不能让它显示在线", !row.online)
        assertEquals(1795690200000L, row.revokedAt)
        assertNull("email 为 null 时保留 null，不折成空串再当有值", row.email)
    }

    @Test
    fun 账号设备表单条坏数据不影响其余() {
        val body = "{\"ok\":true,\"devices\":[null,\"abc\",{},{\"id\":\"\"}," +
            "{\"id\":\"good\",\"name\":\"好设备\"}]," +
            "\"page\":1,\"pageSize\":50,\"total\":5,\"hasMore\":false}"
        val page = AccountJson.parseAccountDevicePage(body)
        assertEquals(1, page.devices.size)
        assertEquals("good", page.devices.single().id)
        assertEquals("好设备", page.devices.single().name)
        // total 是服务端口径，不因为客户端跳过坏行而缩水。
        assertEquals(5, page.total)
    }

    @Test
    fun 账号设备表空列表解析成空表() {
        val page = AccountJson.parseAccountDevicePage(
            "{\"ok\":true,\"devices\":[],\"page\":1,\"pageSize\":50,\"total\":0,\"hasMore\":false}",
        )
        assertTrue(page.devices.isEmpty())
        assertEquals(0, page.total)
        assertTrue(!page.hasMore)
    }

    @Test
    fun hasMore缺字段时按服务端公式推导() {
        // offset + 本页条数 < total → 还有下一页。
        val more = AccountJson.parseAccountDevicePage(
            "{\"ok\":true,\"devices\":[{\"id\":\"d1\"},{\"id\":\"d2\"}],\"page\":1,\"total\":3}",
        )
        assertTrue(more.hasMore)
        // 服务端 pageSize 缺省 200，本页 2 条、total 2 → 没有下一页。
        val last = AccountJson.parseAccountDevicePage(
            "{\"ok\":true,\"devices\":[{\"id\":\"d1\"},{\"id\":\"d2\"}],\"page\":1,\"total\":2}",
        )
        assertTrue(!last.hasMore)
        assertEquals(200, last.pageSize)
    }

    @Test
    fun 账号设备表非ok响应按错误码翻中文() {
        val e = try {
            AccountJson.parseAccountDevicePage("{\"ok\":false,\"error\":\"admin_required\",\"message\":\"x\"}")
            null
        } catch (t: AccountError) {
            t
        }
        assertNotNull(e)
        assertEquals("admin_required", e!!.code)
        assertEquals("这个筛选只有管理员账号能用", e.message)
    }

    @Test
    fun 单台设备响应解析出地址() {
        val device = AccountJson.parseDevice(
            "{\"ok\":true,\"device\":{\"id\":\"d1\",\"name\":\"客厅\",\"addr\":\"10.0.0.9:9700\"}}",
        )
        assertEquals("d1", device.id)
        assertEquals("10.0.0.9:9700", device.connectAddr)
    }

    @Test
    fun 从SetCookie里只取orm_session那一对() {
        assertEquals("orm_session=v1", sessionCookieOf(listOf("orm_session=v1; Path=/; HttpOnly; Secure", "x=1")))
        assertEquals("", sessionCookieOf(listOf("x=1")))
        assertEquals("", sessionCookieOf(emptyList()))
    }

    // ---- 注册 / 找回密码 ----

    @Test
    fun 注册开关四态与两个开关位() {
        val open = AccountJson.parseAuthConfig(
            "{\"ok\":true,\"registration\":\"open\",\"inviteCodes\":false,\"emailVerificationRequired\":true}",
        )
        assertEquals("open", open.registration)
        assertTrue(open.open)
        assertTrue(!open.inviteRequired)
        assertTrue(open.emailVerificationRequired)

        val invite = AccountJson.parseAuthConfig(
            "{\"ok\":true,\"registration\":\"invite\",\"inviteCodes\":true}",
        )
        assertTrue(invite.open)
        assertTrue(invite.inviteRequired)
        assertTrue(!invite.emailVerificationRequired)

        val closed = AccountJson.parseAuthConfig("{\"ok\":true,\"registration\":\"closed\"}")
        assertEquals("closed", closed.registration)
        assertTrue(!closed.open)
    }

    @Test
    fun 注册开关缺字段算unknown而不是猜成开放() {
        val cfg = AccountJson.parseAuthConfig("{\"ok\":true}")
        assertEquals("unknown", cfg.registration)
        assertTrue(!cfg.open)
    }

    @Test
    fun 注册成功优先用服务端返回的邮箱() {
        assertEquals(
            "server@or.test",
            AccountJson.parseRegisteredEmail("{\"ok\":true,\"user\":{\"email\":\"server@or.test\"}}", "typed@or.test"),
        )
        // 老服务端/裁剪响应没有 user.email 时不能让登录卡丢失用户刚输入的邮箱。
        assertEquals(
            "typed@or.test",
            AccountJson.parseRegisteredEmail("{\"ok\":true}", "typed@or.test"),
        )
    }

    @Test
    fun 注册验证码挑战必须带challengeId() {
        val ch = AccountJson.parseRegistrationChallenge(
            "{\"ok\":true,\"challengeId\":\" ch-1 \",\"expiresInSeconds\":600}",
        )
        assertEquals("ch-1", ch.challengeId)
        assertEquals(600L, ch.expiresInSeconds)
        try {
            AccountJson.parseRegistrationChallenge("{\"ok\":true,\"expiresInSeconds\":600}")
            throw AssertionError("缺 challengeId 不该通过")
        } catch (expected: AccountError) {
            assertEquals("invalid_body", expected.code)
        }
    }

    @Test
    fun 注册开关非ok响应带服务端错误码() {
        val e = try {
            AccountJson.parseAuthConfig("{\"ok\":false,\"error\":\"registration_closed\",\"message\":\"x\"}")
            null
        } catch (t: AccountError) {
            t
        }
        assertNotNull(e)
        assertEquals("registration_closed", e!!.code)
        assertEquals("服务端已关闭注册", e.message)
    }
}
