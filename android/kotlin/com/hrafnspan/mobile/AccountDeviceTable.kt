package com.hrafnspan.mobile

/** 账号设备表（GET /api/account/devices）的模型与分页（纯 Kotlin，零 Android 依赖，可跑 JVM 单测）：这是「账号/管理视角」，有谁的、叫什么、公钥指纹、在线与吊销，但没有地址字段——要拨号地址必须另取 /api/devices 或 /api/devices/{id}，取不到就是没有，绝不在这层拼假地址。 */

/** 账号设备表的一行。 */
data class AccountDeviceRow(
    val id: String,
    val name: String,
    /** `sha256:` + 64 位小写 hex；服务端只给指纹，不给整条公钥。 */
    val pubkeyFingerprint: String = "",
    val createdAt: Long = 0L,
    /** 最近一次 WS 连上的毫秒时间戳；从未连过为 null（与 0 是两件事）。 */
    val lastSeen: Long? = null,
    /** 已吊销的设备服务端恒为 false，解析时也强制按 false 处理。 */
    val online: Boolean = false,
    val revoked: Boolean = false,
    /** 吊销时间；未吊销为 null。 */
    val revokedAt: Long? = null,
    /** 设备所属账号的登录邮箱；看自己时就是登录邮箱。服务端可能给 null。 */
    val email: String? = null,
) {
    /** 卡片上放不下整条 uuid，取前 8 位。 */
    val shortId: String
        get() = if (id.length <= 8) id else id.substring(0, 8)

    /** 指纹前 12 位（去掉 `sha256:` 前缀）；没有指纹就是空串，界面如实显示「无指纹」。 */
    val fingerprintShort: String
        get() {
            val raw = pubkeyFingerprint.trim()
            if (raw.isEmpty()) return ""
            val hex = if (raw.startsWith(PREFIX, ignoreCase = true)) raw.substring(PREFIX.length) else raw
            return if (hex.length <= FINGERPRINT_SHOWN) hex else hex.substring(0, FINGERPRINT_SHOWN)
        }

    companion object {
        const val PREFIX = "sha256:"

        /** 界面上展示的指纹位数。 */
        const val FINGERPRINT_SHOWN = 12
    }
}

/** 账号设备表的一页（服务端 ${page,pageSize,total,hasMore} 原样保留）。 */
data class AccountDevicePage(
    val scope: String = "self",
    val devices: List<AccountDeviceRow> = emptyList(),
    val page: Int = 1,
    val pageSize: Int = AccountDevicePages.PAGE_SIZE,
    val total: Int = devices.size,
    val hasMore: Boolean = false,
)

/** 分页抓全之后的账号设备表。 */
data class AccountDeviceTable(
    val scope: String = "self",
    val rows: List<AccountDeviceRow> = emptyList(),
    /** 服务端 total（不受分页影响）；翻页期间设备有变动时取「服务端值」与「实际条数」的较大者。 */
    val total: Int = 0,
    /** 实际抓了几页。 */
    val pages: Int = 0,
    /** 撞到页数上限时仍 hasMore=true：表被截断，界面必须如实说明只显示了前 N 台。 */
    val truncated: Boolean = false,
)

/** 分页规则：每页 200（服务端 pageSize 上限），最多 50 页（10000 台）。上限是保护而不是业务限制——hasMore 万一永远为 true（或翻页期间设备不断新增），没有上限就会无限请求、账号页一直转圈；撞上限时 [AccountDeviceTable.truncated] 为 true。 */
object AccountDevicePages {

    const val PAGE_SIZE = 200

    const val MAX_PAGES = 50

    /** 请求的 pageSize 夹紧到 1..200（服务端也会夹紧，这里先在客户端做，URL 才是确定的）。 */
    fun clampPageSize(requested: Int): Int = requested.coerceIn(1, PAGE_SIZE)

    fun clampMaxPages(requested: Int): Int = if (requested <= 0) 1 else requested

    /** 一页的请求地址。baseUrl 已规范化（无末尾斜杠），与其它账号接口一致。 */
    fun url(baseUrl: String, page: Int, pageSize: Int): String =
        baseUrl + "/api/account/devices?page=" + page.coerceAtLeast(1) + "&pageSize=" + clampPageSize(pageSize)

    /** 拿到一页之后还要不要继续翻：已到页数上限（并标记 truncated）→ 停；服务端说没有下一页 → 停；这一页一条都没有但 hasMore 仍为 true → 停，继续翻只会死循环。 */
    fun shouldContinue(page: AccountDevicePage, fetchedPages: Int, maxPages: Int): Boolean {
        if (fetchedPages >= clampMaxPages(maxPages)) return false
        if (!page.hasMore) return false
        return page.devices.isNotEmpty()
    }

    /** 合并多页：按服务端顺序（createdAt 倒序）拼接，同 id 只保留第一次出现的那条——翻页期间有增删时偏移会漂移，同一台设备会出现在两页里。 */
    fun merge(pages: List<AccountDevicePage>): AccountDeviceTable {
        val byId = LinkedHashMap<String, AccountDeviceRow>()
        for (page in pages) {
            for (row in page.devices) byId.putIfAbsent(row.id, row)
        }
        val merged = byId.values.toList()
        val last = pages.lastOrNull()
        return AccountDeviceTable(
            scope = last?.scope ?: "self",
            rows = merged,
            total = maxOf(last?.total ?: 0, merged.size),
            pages = pages.size,
            truncated = last?.hasMore == true,
        )
    }
}
