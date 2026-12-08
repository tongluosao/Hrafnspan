package com.hrafnspan.mobile

/** 账号设备的「本机」覆盖：别名（重命名）与隐藏（删除）。服务端没有改名/删除接口，这两项只写本机 SharedPreferences（[KEY_ALIAS] / [KEY_HIDDEN]），不调任何接口、不影响服务端与其它设备；重新登录或清数据即回到服务端的名字与全部设备。
 *  纯 Kotlin（只依赖 [PrefsStore]）：别名编解码、隐藏过滤、搜索匹配都能在 JVM 单测里锁住。 */
class AccountDevicePrefs(private val prefs: PrefsStore) {

    companion object {
        /** 别名表（JSON 对象：设备 id → 显示名）在 SharedPreferences 里的键名，外部排查可 dump。 */
        const val KEY_ALIAS = "account.device.alias.v1"

        /** 本机隐藏的设备 id（换行分隔）在 SharedPreferences 里的键名。 */
        const val KEY_HIDDEN = "account.device.hidden.v1"

        /** 别名长度上限：卡片只显示一行，太长没有意义，也防止把整份 prefs 撑大。 */
        const val MAX_ALIAS = 48

        /** 序列化别名表。字段顺序按设备 id 排序，便于人肉 diff。 */
        fun encodeAliases(aliases: Map<String, String>): String {
            val obj = MiniJson.Obj()
            for ((id, name) in aliases.toSortedMap()) {
                if (id.isNotBlank() && name.isNotBlank()) obj.put(id, name.trim())
            }
            return obj.build()
        }

        /** 反序列化；坏数据一律当「没有别名」，不让一条脏记录把整个列表打不开。 */
        fun decodeAliases(text: String?): Map<String, String> {
            if (text.isNullOrBlank()) return emptyMap()
            val row = try {
                MiniJson.parseObject(text)
            } catch (e: IllegalArgumentException) {
                return emptyMap()
            }
            val out = LinkedHashMap<String, String>()
            for ((key, value) in row) {
                val name = value as? String ?: continue
                if (key.isNotBlank() && name.isNotBlank()) out[key] = name.trim()
            }
            return out
        }

        /** 隐藏集合按 id 排序落盘：同一批操作重复执行不会产生不同字节。 */
        fun encodeHidden(ids: Collection<String>): String =
            ids.filter { it.isNotBlank() }.distinct().sorted().joinToString("\n")

        fun decodeHidden(text: String?): Set<String> =
            (text ?: "").split('\n').map { it.trim() }.filter { it.isNotEmpty() }.toSet()

        /** 一台设备是否匹配搜索词：名称（别名算名称）、设备 ID，大小写不敏感。 */
        fun matches(device: AccountDevice, query: String): Boolean {
            val q = query.trim().lowercase()
            if (q.isEmpty()) return true
            return device.name.lowercase().contains(q) || device.id.lowercase().contains(q)
        }
    }

    fun aliases(): Map<String, String> = decodeAliases(prefs.getString(KEY_ALIAS, ""))

    fun aliasOf(id: String): String = aliases()[id] ?: ""

    /** 设置别名；空串表示清除别名、回到服务端名称。 */
    fun setAlias(id: String, alias: String) {
        if (id.isBlank()) return
        val map = aliases().toMutableMap()
        val clean = alias.trim().take(MAX_ALIAS)
        if (clean.isEmpty()) map.remove(id) else map[id] = clean
        if (map.isEmpty()) prefs.remove(KEY_ALIAS) else prefs.putString(KEY_ALIAS, encodeAliases(map))
    }

    fun hidden(): Set<String> = decodeHidden(prefs.getString(KEY_HIDDEN, ""))

    fun isHidden(id: String): Boolean = hidden().contains(id)

    /** 本机隐藏（界面上的「删除」）。可重复调用。 */
    fun hide(id: String) {
        if (id.isBlank()) return
        val next = hidden() + id
        prefs.putString(KEY_HIDDEN, encodeHidden(next))
    }

    /** 恢复一台被隐藏的设备（列表底部的「恢复隐藏」用）。 */
    fun unhide(id: String) {
        val next = hidden() - id
        if (next.isEmpty()) prefs.remove(KEY_HIDDEN) else prefs.putString(KEY_HIDDEN, encodeHidden(next))
    }

    /** 恢复全部隐藏——隐藏是纯本地状态，必须留一条回头路，否则用户只能清 App 数据。 */
    fun clearHidden() {
        prefs.remove(KEY_HIDDEN)
    }

    /** 列表装饰：去掉本机隐藏的设备，用别名替换显示名；只改 name 的显示副本，服务端下发的 id / 在线 / 地址一概不动。 */
    fun decorate(devices: List<AccountDevice>): List<AccountDevice> {
        val hiddenIds = hidden()
        val aliasMap = aliases()
        return devices
            .filterNot { hiddenIds.contains(it.id) }
            .map { device -> aliasMap[device.id]?.let { device.copy(name = it) } ?: device }
    }

    /** 搜索过滤（按名称/ID，别名也算名称）；空查询原样返回，不发散成「过滤掉全部」。别名单独查一次：调用方可能传装饰前的原始列表，别名不在 device.name 里。 */
    fun filter(devices: List<AccountDevice>, query: String): List<AccountDevice> {
        if (query.trim().isEmpty()) return devices
        val aliasMap = aliases()
        return devices.filter { device ->
            matches(device, query) || (aliasMap[device.id]?.let { matches(device.copy(name = it), query) } ?: false)
        }
    }
}
