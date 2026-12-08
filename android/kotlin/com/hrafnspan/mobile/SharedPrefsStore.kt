package com.hrafnspan.mobile

import android.content.SharedPreferences

/** 真机上的 [PrefsStore]：直接落到 SharedPreferences，每次写入都 apply（异步刷盘）。 */
class SharedPrefsStore(private val prefs: SharedPreferences) : PrefsStore {

    override fun getString(key: String, def: String): String? = prefs.getString(key, def)

    override fun getInt(key: String, def: Int): Int = prefs.getInt(key, def)

    override fun getBoolean(key: String, def: Boolean): Boolean = prefs.getBoolean(key, def)

    override fun putString(key: String, value: String) {
        prefs.edit().putString(key, value).apply()
    }

    override fun putInt(key: String, value: Int) {
        prefs.edit().putInt(key, value).apply()
    }

    override fun putBoolean(key: String, value: Boolean) {
        prefs.edit().putBoolean(key, value).apply()
    }

    override fun remove(key: String) {
        prefs.edit().remove(key).apply()
    }
}
