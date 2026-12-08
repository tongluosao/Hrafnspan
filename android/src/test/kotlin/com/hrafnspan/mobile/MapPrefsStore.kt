package com.hrafnspan.mobile

/**
 * 内存版 [PrefsStore]：设备列表/设置的单元测试用。
 * 行为对齐 SharedPreferences：按 key 覆盖、缺省返回值、remove 后回到缺省。
 */
class MapPrefsStore(initial: Map<String, Any?> = emptyMap()) : PrefsStore {

    private val values = LinkedHashMap<String, Any?>(initial)

    override fun getString(key: String, def: String): String? = values[key] as? String ?: def

    override fun getInt(key: String, def: Int): Int = values[key] as? Int ?: def

    override fun getBoolean(key: String, def: Boolean): Boolean = values[key] as? Boolean ?: def

    override fun putString(key: String, value: String) {
        values[key] = value
    }

    override fun putInt(key: String, value: Int) {
        values[key] = value
    }

    override fun putBoolean(key: String, value: Boolean) {
        values[key] = value
    }

    override fun remove(key: String) {
        values.remove(key)
    }

    /** 断言持久化结果的快照（只读）。 */
    fun snapshot(): Map<String, Any?> = values.toMap()
}
