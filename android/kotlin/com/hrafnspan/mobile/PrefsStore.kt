package com.hrafnspan.mobile

/** SharedPreferences 的最小抽象：让设备列表与设置这两块逻辑能脱离 Android 跑单测；真机实现见 [SharedPrefsStore]，单元测试用内存版。 */
interface PrefsStore {
    fun getString(key: String, def: String): String?
    fun getInt(key: String, def: Int): Int
    fun getBoolean(key: String, def: Boolean): Boolean
    fun putString(key: String, value: String)
    fun putInt(key: String, value: Int)
    fun putBoolean(key: String, value: Boolean)
    fun remove(key: String)
}
