package com.hrafnspan.mobile

/** 「账号设备 → 本机直连设备列表」的导入判定（纯 Kotlin，零 Android 依赖）：账号表没有地址，地址只能来自 GET /api/devices，再退到逐台 /api/devices/{id}；两条路都拿不到就标「暂无可拨地址」，不允许伪造地址，也不允许导入一条连不上的设备。
 *  已吊销一律不可导入（即使某天回填了地址）；本机已有同地址、或同一批里两行指向同一地址都判「已在列表中」并说明原因，用户才不会以为「勾了却没进来」。 */

/** 一行的导入判定。 */
sealed class AccountImportDecision {
    /** 可导入：已拿到可拨地址。 */
    data class Importable(val addr: String) : AccountImportDecision()

    /** 本机（或本批更早的一行）已有同地址设备，不重复添加。 */
    data class AlreadyLocal(val addr: String, val localName: String) : AccountImportDecision()

    /** 已吊销：一律不可导入。 */
    object Revoked : AccountImportDecision()

    /** 拿不到可拨地址：如实标注，绝不伪造。 */
    object NoAddress : AccountImportDecision()
}

/** 一行 + 它的判定。 */
data class AccountImportPlan(val row: AccountDeviceRow, val decision: AccountImportDecision) {

    val importable: Boolean
        get() = decision is AccountImportDecision.Importable

    /** 判定涉及的地址；Revoked / NoAddress 时为空串。 */
    val addr: String
        get() = when (val d = decision) {
            is AccountImportDecision.Importable -> d.addr
            is AccountImportDecision.AlreadyLocal -> d.addr
            else -> ""
        }
}

/** 真正写进本机直连列表的一条：设备名沿用账号设备表里的名字，地址是刚解析出来的那个。 */
data class AccountImportPick(val deviceId: String, val name: String, val addr: String)

object AccountDeviceImport {

    /** 单次导入最多逐台补取多少条地址：/api/devices 一次覆盖绝大多数设备，只有「账号表里有、可拨号列表里没有」的才需要逐台请求；批量勾几百台不值得每台都等一次 5 秒超时，超出的行按「暂无可拨地址」如实显示。 */
    const val MAX_ADDRESS_LOOKUPS = 40

    /** /api/devices 的结果 → id → 可拨地址（没有地址的设备不进索引）。 */
    fun addressIndex(devices: List<AccountDevice>): Map<String, String> {
        val out = LinkedHashMap<String, String>()
        for (device in devices) {
            val addr = device.connectAddr ?: continue
            out[device.id] = addr
        }
        return out
    }

    /** 还需要逐台 /api/devices/{id} 补地址的行（未吊销 + 索引里没有）。 */
    fun missingAddressIds(rows: List<AccountDeviceRow>, index: Map<String, String>): List<String> {
        val out = LinkedHashSet<String>()
        for (row in rows) {
            if (row.revoked) continue
            if (index[row.id].isNullOrBlank()) out += row.id
        }
        return out.toList()
    }

    /** 批量判定，保持服务端顺序：同批重复地址按「先出现的那一条可导入」处理，后出现的判 AlreadyLocal——一次导入点两下也只落一条，与 DeviceStore 的按地址去重口径一致。 */
    fun plan(
        rows: List<AccountDeviceRow>,
        index: Map<String, String>,
        local: List<Device>,
    ): List<AccountImportPlan> {
        // 本批已占用的地址 → 占用它的设备名（用于说明「和本批哪一台重复」）。
        val claimed = LinkedHashMap<String, String>()
        val out = ArrayList<AccountImportPlan>(rows.size)
        for (row in rows) {
            val addr = index[row.id]?.trim().orEmpty()
            val decision = when {
                row.revoked -> AccountImportDecision.Revoked
                addr.isEmpty() -> AccountImportDecision.NoAddress
                else -> {
                    val localHit = local.firstOrNull { it.addr == addr }
                    val batchHit = claimed[addr]
                    when {
                        localHit != null -> AccountImportDecision.AlreadyLocal(addr, localHit.name)
                        batchHit != null -> AccountImportDecision.AlreadyLocal(addr, batchHit)
                        else -> {
                            claimed[addr] = row.name.ifBlank { addr }
                            AccountImportDecision.Importable(addr)
                        }
                    }
                }
            }
            out += AccountImportPlan(row, decision)
        }
        return out
    }

    /** 勾选集合 → 真正要写入的条目（顺序与表一致，非可导入项一律丢弃）。 */
    fun picks(plans: List<AccountImportPlan>, selected: Set<String>): List<AccountImportPick> {
        val out = ArrayList<AccountImportPick>()
        for (plan in plans) {
            if (plan.row.id !in selected) continue
            val decision = plan.decision as? AccountImportDecision.Importable ?: continue
            out += AccountImportPick(plan.row.id, plan.row.name, decision.addr)
        }
        return out
    }

    /** 一行给用户看的原因/结果文案（纯函数，单测锁住措辞，不用装真机）。 */
    fun describe(plan: AccountImportPlan): String = when (val decision = plan.decision) {
        is AccountImportDecision.Importable -> "可导入：地址 " + decision.addr
        is AccountImportDecision.AlreadyLocal ->
            "本机已有同地址设备（" + decision.localName + "），不会重复添加"
        AccountImportDecision.Revoked -> "已吊销，不可导入"
        AccountImportDecision.NoAddress -> "暂无可拨地址：账号设备表不带地址，/api/devices 也没给出"
    }

    /** 指纹文案：没有指纹时说「无指纹」，不要显示一个空标签。 */
    fun fingerprintText(row: AccountDeviceRow): String =
        row.fingerprintShort.ifBlank { "无指纹" }

    /** 最后在线文案：null/0 都是「从未连接」（与字段语义一致）。 */
    fun lastSeenText(row: AccountDeviceRow, now: Long = System.currentTimeMillis()): String =
        if (row.lastSeen == null || row.lastSeen <= 0L) {
            "从未连接"
        } else {
            DeviceFormat.formatLastConnected(row.lastSeen, now)
        }
}
