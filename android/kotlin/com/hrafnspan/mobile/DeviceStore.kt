package com.hrafnspan.mobile

import java.util.UUID

/** 一台保存下来的被控端。[lastConnectedAt] 为 0 表示从未连过（比如从「最近连接」并进来的）。 */
data class Device(
    val id: String,
    val name: String,
    val addr: String,
    val fps: Int,
    val kbps: Int,
    val tls: Boolean,
    val pair: String,
    val lastConnectedAt: Long,
    /** 连接码里的短指纹（AB12-CD34），只有用连接码连过的设备才有；空串表示不是连接码建的，比对时跳过。 */
    val fp: String = "",
    /** 对端身份公钥 SHA-256 前 8 字节，16 位小写十六进制；空串 = 指纹未确认（TOFU 未完成），不是「已信任」。 */
    val fingerprint: String = "",
    /** 用户确认信任这台设备的时间（unix 毫秒）；0 = 未信任。 */
    val trustedAt: Long = 0L,
    /** 被控端自报设备名（HelloAck.device_name）：空串表示没连过或对端没配名字，标题回落地址。 */
    val peerName: String = "",
    /** 已确认设备的 ID 和 TLS 证书摘要，供地址服务连接使用。 */
    val presenceTrust: String = "",
    /** Last authenticated direct media peer; empty when using a relay. No port. */
    val peerHost: String = "",
    val displayMode: String = "",
    val displayScale: Int = 0,
)

/** 设备列表 + 最近连接的持久化（SharedPreferences 键 devices.v1 存 JSON 数组）；只做数据，写方法返回写完后的完整列表。 */
class DeviceStore(private val prefs: PrefsStore) {

    companion object {
        /** 设备列表（JSON 数组）在 SharedPreferences 里的键名，外部脚本可能读取，别改。 */
        const val KEY_DEVICES = "devices.v1"

        /** 最近连接（逗号分隔的地址），沿用旧入口页的键名。 */
        const val KEY_RECENTS = "recent_addrs"

        /** 「最近连接」自动并进设备列表的上限。 */
        const val MAX_RECENT_IMPORTS = 8

        /** 最近连接自身保留的条数。 */
        const val MAX_RECENTS = 8

        /** 已用过的连接码在 SharedPreferences 里的键名（换行分隔的 "到期秒|明文"）。 */
        const val KEY_USED_CODES = "linkcode.used.v1"

        /** 已用连接码最多记多少条：记录只留到过期，正常情况一两条就够，留 16 条兜底。 */
        const val MAX_USED_CODES = 16

        /** 设备名上限 64 字符（与 agent 侧 HelloAck.device_name 的截断口径一致），这里再兜一次。 */
        const val MAX_PEER_NAME = 64
        private val PRESENCE_TRUST = Regex("[0-9a-f]{96}")
        private val SAVED_MODE = Regex("(?:mode:[0-9]{1,3}:|displaymode:)[1-9][0-9]{1,4}:[1-9][0-9]{1,4}:[0-9]{1,3}")
        private fun validPeerHost(value: String): String = value.trim().takeIf {
            it.length <= 64 && Regex("[0-9a-fA-F:.%]+").matches(it)
        }.orEmpty()

        fun newId(): String = UUID.randomUUID().toString()

        /** 序列化。字段顺序固定，方便人肉 diff 与真机 dump。 */
        fun encode(devices: List<Device>): String {
            val array = MiniJson.Arr()
            for (d in devices) {
                array.add(
                    MiniJson.Obj()
                        .put("id", d.id)
                        .put("name", d.name)
                        .put("addr", d.addr)
                        .put("fps", d.fps)
                        .put("kbps", d.kbps)
                        .put("tls", d.tls)
                        .put("pair", d.pair)
                        .put("lastConnectedAt", d.lastConnectedAt)
                        .put("fp", d.fp)
                        .put("fingerprint", d.fingerprint)
                        .put("trustedAt", d.trustedAt)
                        .put("peerName", d.peerName)
                        .put("presenceTrust", d.presenceTrust)
                        .put("peerHost", d.peerHost)
                        .put("displayMode", d.displayMode)
                        .put("displayScale", d.displayScale)
                )
            }
            return array.build()
        }

        /** 反序列化：坏数据一律降级成空表，缺字段用默认值补齐，没地址的行直接丢。 */
        fun decode(text: String?): List<Device> {
            if (text.isNullOrBlank()) return emptyList()
            val rows = try {
                MiniJson.parseObjects(text)
            } catch (e: IllegalArgumentException) {
                return emptyList()
            }
            val out = ArrayList<Device>(rows.size)
            for (row in rows) {
                val addr = MiniJson.asString(row, "addr").trim()
                if (addr.isEmpty()) continue
                out += Device(
                    id = MiniJson.asString(row, "id").ifBlank { newId() },
                    name = MiniJson.asString(row, "name").ifBlank { addr },
                    addr = addr,
                    fps = SessionDefaults.clampFps(MiniJson.asInt(row, "fps", SessionDefaults.DEFAULTS.fps)),
                    kbps = SessionDefaults.clampKbps(MiniJson.asInt(row, "kbps", SessionDefaults.DEFAULTS.kbps)),
                    tls = MiniJson.asBool(row, "tls", SessionDefaults.DEFAULTS.tls),
                    pair = MiniJson.asString(row, "pair"),
                    lastConnectedAt = MiniJson.asLong(row, "lastConnectedAt", 0L),
                    fp = MiniJson.asString(row, "fp"),
                    // 旧 JSON 没有这两个字段：缺 trustedAt 就当未信任（0），指纹缺省为空串。
                    fingerprint = DeviceTrust.normalize(MiniJson.asString(row, "fingerprint")),
                    trustedAt = MiniJson.asLong(row, "trustedAt", 0L),
                    peerName = MiniJson.asString(row, "peerName").trim().take(MAX_PEER_NAME),
                    presenceTrust = MiniJson.asString(row, "presenceTrust").takeIf(PRESENCE_TRUST::matches).orEmpty(),
                    peerHost = validPeerHost(MiniJson.asString(row, "peerHost")),
                    displayMode = MiniJson.asString(row, "displayMode").takeIf(SAVED_MODE::matches).orEmpty(),
                    displayScale = MiniJson.asInt(row, "displayScale", 0).takeIf { it in 100..500 } ?: 0,
                )
            }
            // 地址是设备的身份：同地址留最近连过的那条，避免「点卡片连到哪一条」变成运气问题。
            val byAddr = out.groupBy { it.addr }.map { (_, group) -> group.maxByOrNull { it.lastConnectedAt }!! }
            // 换过端口/网段或连接码与手填各建一条时会有多条地址不同的记录：指纹才是真实身份，落盘前先并成一条。
            return dedupeByFingerprint(byAddr)
        }

        /** 入口页「最近连接」卡片的数据源：只取真连过的（lastConnectedAt > 0），最近的在前。 */
        fun recentCards(devices: List<Device>, limit: Int = 3): List<Device> =
            dedupeByFingerprint(devices)
                .filter { it.lastConnectedAt > 0L }
                .sortedWith(compareByDescending<Device> { it.lastConnectedAt }.thenBy { it.name.lowercase() })
                .take(limit.coerceAtLeast(0))

        /** 严格按指纹去重：同一台设备可能在最近连接/已信任/局域网发现里落成多条，列表上只该出现一次。
         *  合并规则：最近连过的那条当地基，其余只补空缺；无指纹记录按 id 各自独立（未握手时指纹都为空）。 */
        fun dedupeByFingerprint(devices: List<Device>): List<Device> {
            val groups = LinkedHashMap<String, MutableList<Device>>()
            for (d in devices) {
                val hex = DeviceTrust.normalize(d.fingerprint)
                val key = if (hex.isEmpty()) "id:" + d.id else "fp:" + hex
                groups.getOrPut(key) { ArrayList(1) }.add(d)
            }
            return groups.values.map { group -> if (group.size == 1) group[0] else mergeGroup(group) }
        }

        /** 一组同指纹记录 → 一条。 */
        private fun mergeGroup(group: List<Device>): Device {
            // 稳定排序：时间相同就保持原顺序，列表顺序不会因为一次去重来回跳。
            val ordered = group.sortedByDescending { it.lastConnectedAt }
            var merged = ordered.first()
            for (other in ordered.drop(1)) {
                merged = merged.copy(
                    name = if (realName(merged)) merged.name else if (realName(other)) other.name else merged.name,
                    peerName = merged.peerName.ifBlank { other.peerName },
                    fp = merged.fp.ifBlank { other.fp },
                    fingerprint = merged.fingerprint.ifBlank { other.fingerprint },
                    presenceTrust = merged.presenceTrust.ifBlank {
                        other.presenceTrust.takeIf { other.trustedAt > 0L }.orEmpty()
                    },
                    displayMode = merged.displayMode.ifBlank {
                        other.displayMode.takeIf { other.trustedAt > 0L }.orEmpty()
                    },
                    displayScale = if (merged.displayScale == 0 && other.trustedAt > 0L) {
                        other.displayScale
                    } else merged.displayScale,
                    trustedAt = maxOf(merged.trustedAt, other.trustedAt),
                    pair = merged.pair.ifBlank { other.pair },
                    lastConnectedAt = maxOf(merged.lastConnectedAt, other.lastConnectedAt),
                )
            }
            return merged
        }

        /** 这条记录有没有「人给的名字」——空串和等于地址的都是占位，不算。 */
        private fun realName(device: Device): Boolean =
            device.name.isNotBlank() && device.name != device.addr

        /** 显示顺序：最近连过的在前；都没连过时按名字排，列表不会因为无关操作跳来跳去。 */
        fun sortedForDisplay(devices: List<Device>): List<Device> =
            devices.sortedWith(
                compareByDescending<Device> { it.lastConnectedAt }.thenBy { it.name.lowercase() }
            )
    }

    /** 读列表；顺手把旧版「最近连接」并进来（幂等，第二次读不会再变）。 */
    fun load(defaults: SessionDefaults = SessionDefaults.DEFAULTS): List<Device> {
        val stored = decode(prefs.getString(KEY_DEVICES, ""))
        return mergeRecents(stored, defaults)
    }

    fun save(devices: List<Device>) {
        prefs.putString(KEY_DEVICES, encode(devices))
    }

    /** 新增一台设备；地址已存在时不重复添加，改为更新那一条（添加表单也会走这里）。 */
    fun add(
        name: String,
        addr: String,
        fps: Int,
        kbps: Int,
        tls: Boolean,
        pair: String = "",
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ): List<Device> {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return load(defaults)
        val list = load(defaults)
        val exist = list.firstOrNull { it.addr == cleanAddr }
        val next = if (exist != null) {
            list.map {
                if (it.id != exist.id) it
                else it.copy(
                    name = name.trim().ifBlank { cleanAddr },
                    fps = SessionDefaults.clampFps(fps),
                    kbps = SessionDefaults.clampKbps(kbps),
                    tls = tls,
                    pair = pair.trim(),
                )
            }
        } else {
            list + Device(
                id = newId(),
                name = name.trim().ifBlank { cleanAddr },
                addr = cleanAddr,
                fps = SessionDefaults.clampFps(fps),
                kbps = SessionDefaults.clampKbps(kbps),
                tls = tls,
                pair = pair.trim(),
                lastConnectedAt = 0L,
            )
        }
        save(next)
        return next
    }

    /** 编辑：改名、改地址、改画质。地址被别人占了就把对方那条丢掉，保证「一地址一设备」。 */
    fun update(
        id: String,
        name: String,
        addr: String,
        fps: Int,
        kbps: Int,
        tls: Boolean,
        pair: String,
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ): List<Device> {
        val cleanAddr = addr.trim()
        val list = load(defaults)
        if (list.none { it.id == id }) return list
        if (cleanAddr.isEmpty()) return list
        val next = list
            .filter { it.id == id || it.addr != cleanAddr }
            .map {
                if (it.id != id) it
                else it.copy(
                    name = name.trim().ifBlank { cleanAddr },
                    addr = cleanAddr,
                    fps = SessionDefaults.clampFps(fps),
                    kbps = SessionDefaults.clampKbps(kbps),
                    tls = tls,
                    pair = pair.trim(),
                )
            }
        save(next)
        return next
    }

    /** 把一轮局域网扫描结果并进设备列表（按指纹，无指纹按名字+同网段，[addNew] 为 true 时落成新卡片）；列表没变不写盘。 */
    @JvmOverloads
    fun mergeDiscovered(
        found: List<Discovered>,
        addNew: Boolean = false,
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ): List<Device> {
        if (found.isEmpty()) return load(defaults)
        val list = load(defaults)
        val merged = mergeDiscovery(list, found, addNew, defaults.fps, defaults.kbps, defaults.tls)
        if (merged.devices != list) {
            save(merged.devices)
            // 地址搬过家的设备：旧地址要从「最近连接」抹掉，否则下次 load 会把它当新设备并成空卡片。
            for (match in merged.matches) {
                if (!match.addrChanged) continue
                val moved = merged.devices.firstOrNull { it.id == match.deviceId } ?: continue
                moveRecent(match.listedAddr ?: continue, moved.addr)
            }
        }
        return merged.devices
    }

    /** 删除，同时从「最近连接」摘掉：否则下次 load 会把它并回来，用户觉得删不掉。 */
    fun delete(id: String, defaults: SessionDefaults = SessionDefaults.DEFAULTS): List<Device> {
        val list = load(defaults)
        val target = list.firstOrNull { it.id == id } ?: return list
        val next = list.filterNot { it.id == id }
        save(next)
        forget(target.addr)
        return next
    }

    /** 用连接码连过一次：同地址就更新并记下短指纹，没有就新建；指纹只在这里写，避免空值误伤「指纹不符」判定。 */
    fun upsertLinkCode(
        name: String,
        addr: String,
        fingerprint: String,
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
        at: Long = System.currentTimeMillis(),
        fingerprintHex: String = "",
    ): List<Device> {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return load(defaults)
        val list = load(defaults)
        // 连接码里的完整指纹可直接当「已信任」：Rust 连接时已比对过对端公钥，记下来下次重连不用再确认。
        val trustedHex = DeviceTrust.normalize(fingerprintHex).ifEmpty { null }
        val exist = list.firstOrNull { it.addr == cleanAddr } ?: trustedHex?.let { hex ->
            list.firstOrNull { it.fingerprint == hex && it.trustedAt > 0L }
        }
        val next = if (exist != null) {
            list.map {
                if (it.id != exist.id) it
                else it.copy(
                    name = name.trim().ifBlank { if (it.name == it.addr) cleanAddr else it.name },
                    addr = cleanAddr,
                    peerHost = if (it.addr == cleanAddr) it.peerHost else "",
                    fp = fingerprint,
                    lastConnectedAt = at,
                    fingerprint = trustedHex ?: it.fingerprint,
                    trustedAt = if (trustedHex != null) at else it.trustedAt,
                    presenceTrust = if (trustedHex == null || trustedHex == it.fingerprint) it.presenceTrust else "",
                    displayMode = if (trustedHex == null || trustedHex == it.fingerprint) it.displayMode else "",
                    displayScale = if (trustedHex == null || trustedHex == it.fingerprint) it.displayScale else 0,
                )
            }
        } else {
            list + Device(
                id = newId(),
                name = name.trim().ifBlank { cleanAddr },
                addr = cleanAddr,
                fps = SessionDefaults.clampFps(defaults.fps),
                kbps = SessionDefaults.clampKbps(defaults.kbps),
                tls = defaults.tls,
                pair = "",
                lastConnectedAt = at,
                fp = fingerprint,
                fingerprint = trustedHex ?: "",
                trustedAt = if (trustedHex != null) at else 0L,
            )
        }
        save(next)
        if (exist != null && exist.addr != cleanAddr) moveRecent(exist.addr, cleanAddr)
        pushRecent(cleanAddr)
        return next
    }

    /** 按地址找设备；入口页「一键连接」要靠它拿到已信任指纹。 */
    @JvmOverloads
    fun findByAddr(addr: String, defaults: SessionDefaults = SessionDefaults.DEFAULTS): Device? {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return null
        return load(defaults).firstOrNull { it.addr == cleanAddr }
    }

    /** Save session quality without replacing the device identity, trust or other preferences. */
    fun recordResolvedAddress(oldAddr: String, target: String, fingerprint: String): Boolean {
        val normalized = DeviceFormat.normalizeAddress(target) ?: return false
        val hex = DeviceTrust.normalize(fingerprint)
        if (hex.isEmpty()) return false
        val list = load()
        val original = list.firstOrNull { it.addr == oldAddr && it.fingerprint == hex && it.trustedAt > 0L }
            ?: return false
        if (list.any { it.id != original.id && it.addr == normalized }) return false
        if (original.addr != normalized) {
            save(list.map { if (it.id == original.id) it.copy(addr = normalized,
                name = if (it.name == original.addr) normalized else it.name, peerHost = "") else it })
            moveRecent(original.addr, normalized)
            pushRecent(normalized)
        }
        return true
    }

    /** Save session quality without replacing the device identity, trust or other preferences. */
    fun recordQuality(addr: String, fps: Int, kbps: Int): Boolean {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return false
        val devices = load()
        if (devices.none { it.addr == cleanAddr }) return false
        save(devices.map { device ->
            if (device.addr != cleanAddr) device else device.copy(
                fps = SessionDefaults.clampFps(fps),
                kbps = SessionDefaults.clampKbps(kbps),
            )
        })
        return true
    }

    /** 用户确认信任：只为这条记录写指纹与时间；地址不存在时返回原列表，不隐式造设备。 */
    fun trust(
        id: String,
        fingerprint: String,
        at: Long = System.currentTimeMillis(),
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ): List<Device> {
        val hex = DeviceTrust.normalize(fingerprint)
        val list = load(defaults)
        if (hex.isEmpty() || list.none { it.id == id }) return list
        val next = list.map {
            if (it.id == id) {
                it.copy(
                    fingerprint = hex,
                    trustedAt = at,
                    presenceTrust = if (it.fingerprint == hex) it.presenceTrust else "",
                )
            } else it
        }
        save(next)
        return next
    }

    /** 按地址信任（一键连接 / 局域网发现只有地址）：地址不在列表里就新建一条，保证「信任过」落盘。 */
    @JvmOverloads
    fun trustAddr(
        addr: String,
        fingerprint: String,
        at: Long = System.currentTimeMillis(),
        name: String = "",
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ): List<Device> {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return load(defaults)
        val hex = DeviceTrust.normalize(fingerprint)
        if (hex.isEmpty()) return load(defaults)
        val list = load(defaults)
        val exist = list.firstOrNull { it.addr == cleanAddr }
        val display = list.firstOrNull { it.trustedAt > 0 && it.fingerprint == hex }
        val next = if (exist != null) {
            list.map {
                if (it.id != exist.id) it
                else it.copy(
                    name = name.trim().ifBlank { it.name },
                    fingerprint = hex,
                    trustedAt = at,
                    lastConnectedAt = at,
                    presenceTrust = if (it.fingerprint == hex) it.presenceTrust else "",
                    displayMode = display?.displayMode.orEmpty(),
                    displayScale = display?.displayScale ?: 0,
                )
            }
        } else {
            list + Device(
                id = newId(),
                name = name.trim().ifBlank { cleanAddr },
                addr = cleanAddr,
                fps = SessionDefaults.clampFps(defaults.fps),
                kbps = SessionDefaults.clampKbps(defaults.kbps),
                tls = defaults.tls,
                pair = "",
                lastConnectedAt = at,
                fingerprint = hex,
                trustedAt = at,
                displayMode = display?.displayMode.orEmpty(),
                displayScale = display?.displayScale ?: 0,
            )
        }
        save(next)
        pushRecent(cleanAddr)
        return next
    }

    /** 记下对端自报设备名（握手成功、指纹核对通过后调用）：匹配顺序指纹 → 地址；
     *  名字写 [Device.peerName] 而不是 [Device.name]，用户改过的名字必须一直压住对端自报的名字。 */
    @JvmOverloads
    fun recordPeerName(
        addr: String,
        fingerprint: String,
        peerName: String,
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ): List<Device> {
        val name = peerName.trim().take(MAX_PEER_NAME)
        if (name.isEmpty()) return load(defaults)
        val hex = DeviceTrust.normalize(fingerprint)
        val list = load(defaults)
        var index = if (hex.isEmpty()) -1 else list.indexOfFirst { DeviceTrust.normalize(it.fingerprint) == hex }
        if (index < 0) index = list.indexOfFirst { it.addr == addr.trim() }
        if (index < 0) return list
        if (list[index].peerName == name) return list
        val next = list.toMutableList()
        next[index] = next[index].copy(peerName = name)
        save(next)
        return next
    }

    /** 只为已经确认过同一指纹的设备保存实际连接 IP。 */
    @JvmOverloads
    fun recordPeerHost(addr: String, fingerprint: String, host: String,
                       defaults: SessionDefaults = SessionDefaults.DEFAULTS) {
        val hex = DeviceTrust.normalize(fingerprint)
        if (hex.isEmpty()) return
        val list = load(defaults)
        val index = list.indexOfFirst { it.addr == addr.trim() && it.fingerprint == hex && it.trustedAt > 0L }
        if (index < 0) return
        val validated = validPeerHost(host)
        if (host.isNotEmpty() && validated.isEmpty()) return
        if (list[index].peerHost == validated) return
        val updated = list.toMutableList()
        updated[index] = updated[index].copy(peerHost = validated)
        save(updated)
    }

    fun displayPreferences(fingerprint: String): Device? {
        val hex = DeviceTrust.normalize(fingerprint)
        if (hex.isEmpty()) return null
        return load().firstOrNull { it.trustedAt > 0 && it.fingerprint == hex }
    }

    fun recordDisplayPreferences(fingerprint: String, mode: String?, scale: Int?) {
        val hex = DeviceTrust.normalize(fingerprint)
        if (hex.isEmpty() || (mode != null && mode.isNotEmpty() && !SAVED_MODE.matches(mode))
            || (scale != null && scale !in 100..500)) return
        val list = load()
        val next = list.map {
            if (it.trustedAt > 0 && it.fingerprint == hex) {
                it.copy(displayMode = mode ?: it.displayMode, displayScale = scale ?: it.displayScale)
            } else it
        }
        if (next != list) save(next)
    }

    /** 只为已经确认过同一指纹的设备保存地址服务身份。 */
    @JvmOverloads
    fun recordPresenceTrust(
        addr: String,
        fingerprint: String,
        trust: String,
        defaults: SessionDefaults = SessionDefaults.DEFAULTS,
    ) {
        val hex = DeviceTrust.normalize(fingerprint)
        if (!PRESENCE_TRUST.matches(trust) || hex.isEmpty()) return
        val list = load(defaults)
        val index = list.indexOfFirst { it.addr == addr.trim() && it.fingerprint == hex && it.trustedAt > 0L }
        if (index < 0 || (list[index].presenceTrust == trust && list[index].tls)) return
        val updated = list.toMutableList()
        updated[index] = updated[index].copy(presenceTrust = trust, tls = true)
        save(updated)
    }

    /** 已用过的连接码（明文 → 到期 unix 秒），过期不返回：Rust 的重放缓存只活在本进程，这里把「60 秒内只能用一次」补到进程之外。 */
    fun usedCodes(nowSec: Long = System.currentTimeMillis() / 1000L): Map<String, Long> {
        val raw = prefs.getString(KEY_USED_CODES, "") ?: ""
        val out = LinkedHashMap<String, Long>()
        for (line in raw.split("\n")) {
            if (line.isEmpty()) continue
            val sep = line.indexOf("|")
            if (sep <= 0) continue
            val expires = line.substring(0, sep).toLongOrNull() ?: continue
            if (expires <= nowSec) continue
            out[line.substring(sep + 1)] = expires
        }
        return out
    }

    /** 这段码是不是刚用过（还没过期）。 */
    fun isCodeUsed(text: String, nowSec: Long = System.currentTimeMillis() / 1000L): Boolean =
        usedCodes(nowSec).containsKey(text.trim())

    /** 记下用过的一段码；expiresAtSec 之后自动失效。 */
    fun markCodeUsed(
        text: String,
        expiresAtSec: Long,
        nowSec: Long = System.currentTimeMillis() / 1000L,
    ) {
        val code = text.trim()
        if (code.isEmpty()) return
        val kept = usedCodes(nowSec).toMutableMap()
        kept[code] = expiresAtSec
        val text2 = kept.entries
            .sortedByDescending { it.value }
            .take(MAX_USED_CODES)
            .joinToString("\n") { it.value.toString() + "|" + it.key }
        prefs.putString(KEY_USED_CODES, text2)
    }

    /** 连接成功后刷新「最近连接时间」。 */
    fun markConnected(id: String, at: Long = System.currentTimeMillis()): List<Device> {
        val list = load()
        val target = list.firstOrNull { it.id == id } ?: return list
        val next = list.map { if (it.id == id) it.copy(lastConnectedAt = at) else it }
        save(next)
        pushRecent(target.addr)
        return next
    }

    /** 地址直连（adb / 分享入口）：已在列表里就刷新时间，否则新建一条，不走添加表单。 */
    fun touch(addr: String, defaults: SessionDefaults = SessionDefaults.DEFAULTS, at: Long = System.currentTimeMillis()): List<Device> {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return load(defaults)
        val list = load(defaults)
        val exist = list.firstOrNull { it.addr == cleanAddr }
        val next = if (exist != null) {
            list.map { if (it.id == exist.id) it.copy(lastConnectedAt = at) else it }
        } else {
            list + Device(newId(), cleanAddr, cleanAddr, defaults.fps, defaults.kbps, defaults.tls, "", at)
        }
        save(next)
        pushRecent(cleanAddr)
        return next
    }

    fun recents(): List<String> =
        (prefs.getString(KEY_RECENTS, "") ?: "")
            .split(',')
            .map { it.trim() }
            .filter { it.isNotEmpty() }
            .distinct()

    fun pushRecent(addr: String) {
        val cleanAddr = addr.trim()
        if (cleanAddr.isEmpty()) return
        val next = (listOf(cleanAddr) + recents().filter { it != cleanAddr }).take(MAX_RECENTS)
        prefs.putString(KEY_RECENTS, next.joinToString(","))
    }

    fun forget(addr: String) {
        val next = recents().filter { it != addr.trim() }
        prefs.putString(KEY_RECENTS, next.joinToString(","))
    }

    /** 同一台设备换了地址：把「最近连接」里的旧地址原地替换，否则 load 会把它补成一张空卡片。 */
    internal fun moveRecent(oldAddr: String, newAddr: String) {
        val old = oldAddr.trim()
        val fresh = newAddr.trim()
        if (old.isEmpty() || fresh.isEmpty() || old == fresh) return
        val list = recents()
        if (old !in list) return
        val next = list.map { if (it == old) fresh else it }.distinct()
        prefs.putString(KEY_RECENTS, next.joinToString(","))
    }

    /** 清空「最近连接」地址簿：只删最近自动补全的历史，不删设备列表。 */
    fun clearRecents() {
        prefs.remove(KEY_RECENTS)
    }

    /** 把旧版「最近连接」并进设备列表：地址去重、最多并 [MAX_RECENT_IMPORTS] 条，超出的从最近连接里清掉。 */
    private fun mergeRecents(devices: List<Device>, defaults: SessionDefaults): List<Device> {
        val recents = recents()
        if (recents.isEmpty()) return devices
        val out = devices.toMutableList()
        val kept = ArrayList<String>(recents.size)
        var imported = 0
        for (addr in recents) {
            val exist = out.firstOrNull { it.addr == addr }
            if (exist != null) {
                kept += addr
                continue
            }
            if (imported >= MAX_RECENT_IMPORTS) break
            out += Device(newId(), addr, addr, defaults.fps, defaults.kbps, defaults.tls, "", 0L)
            kept += addr
            imported++
        }
        if (imported > 0) save(out)
        if (kept.size != recents.size) prefs.putString(KEY_RECENTS, kept.joinToString(","))
        return out
    }
}
