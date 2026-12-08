package com.hrafnspan.mobile

/** 账号会话的持久化（SharedPreferences 里的一个 JSON 键）：只存服务器地址、邮箱、user.id、CSRF、Cookie、到期时间，**密码不落盘**——重开 App 靠 Cookie 续用，Cookie 失效就再登录一次。
 *  安全边界：orm_session 是 Bearer 凭证，服务端用 HttpOnly 防的是网页 JS，原生客户端只能自己保管；它存在 App 私有的 SharedPreferences 里且未加密（不引 androidx.security 是为了不给这个页面加依赖），代价是 root 后的设备/备份能读到。退出登录第一件事就是删掉这个键（[clear]）。 */
class AccountStore(private val prefs: PrefsStore) {

    companion object {
        /** 会话在 SharedPreferences 里的键名；外部脚本/排查时可以 dump 这个键。 */
        const val KEY_ACCOUNT = "account.v1"
        private const val KEY_SERVER = "account.lastServer"
        private const val KEY_EMAIL = "account.lastEmail"

        /** 序列化。字段顺序固定，便于人肉 diff 与真机 dump。 */
        fun encode(session: AccountSession): String = MiniJson.Obj()
            .put("base", session.baseUrl)
            .put("email", session.email)
            .put("userId", session.userId)
            .put("csrf", session.csrf)
            .put("cookie", session.cookie)
            .put("expiresAt", session.expiresAt)
            .build()

        /** 反序列化。坏数据/缺关键字段一律当「没登录」，不拿半个会话去发请求。 */
        fun decode(text: String?): AccountSession? {
            if (text.isNullOrBlank()) return null
            val row = try {
                MiniJson.parseObject(text)
            } catch (e: IllegalArgumentException) {
                return null
            }
            val base = MiniJson.asString(row, "base").trim()
            val cookie = MiniJson.asString(row, "cookie")
            val csrf = MiniJson.asString(row, "csrf")
            if (base.isEmpty() || cookie.isEmpty() || csrf.isEmpty()) return null
            return AccountSession(
                baseUrl = base,
                email = MiniJson.asString(row, "email"),
                userId = MiniJson.asString(row, "userId"),
                csrf = csrf,
                cookie = cookie,
                expiresAt = MiniJson.asLong(row, "expiresAt", 0L),
            )
        }
    }

    /** 续期由服务器管理，登录时记录的到期时间可能已经落后于服务器。 */
    fun load(): AccountSession? {
        val session = decode(prefs.getString(KEY_ACCOUNT, "")) ?: return null
        if (lastServer().isEmpty()) rememberLogin(session.baseUrl, session.email)
        return session
    }

    fun save(session: AccountSession) {
        rememberLogin(session.baseUrl, session.email)
        prefs.putString(KEY_ACCOUNT, encode(session))
    }

    fun lastServer(): String = prefs.getString(KEY_SERVER, "").orEmpty()
    fun lastEmail(): String = prefs.getString(KEY_EMAIL, "").orEmpty()

    fun rememberLogin(server: String, email: String) {
        prefs.putString(KEY_SERVER, server.trim())
        prefs.putString(KEY_EMAIL, email.trim())
    }

    /** 退出登录：删键即可。不清设备列表——那是本机直连记录，和账号无关。 */
    fun clear() {
        prefs.remove(KEY_ACCOUNT)
    }

    /** 当前 Cookie（只读，方便日志判断「有没有登录态」而不打印内容）。 */
    fun cookie(): String = prefs.getString(KEY_ACCOUNT, "")?.let { decode(it)?.cookie } ?: ""
}
