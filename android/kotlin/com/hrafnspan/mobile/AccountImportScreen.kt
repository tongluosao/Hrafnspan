package com.hrafnspan.mobile

import android.util.Log
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.unit.dp
import top.yukonga.miuix.kmp.icon.MiuixIcons
import top.yukonga.miuix.kmp.icon.extended.ChevronBackward
import com.hrafnspan.mobile.ui.skin.TextRole
import com.hrafnspan.mobile.ui.skin.currentSkin
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** 与本页日志同名前缀保持一致（账号页/入口页都用它过滤）。 */
private const val IMPORT_TAG = "Hrafnspan"

/** 「导入账号设备」页：展示 GET /api/account/devices 的账号设备表，勾选后写进本机直连设备列表。账号表没有地址，所以导入时再取一次（先 GET /api/devices，仍缺的逐台 GET /api/devices/{id}）；取不到就标「暂无可拨地址」，不导入也不伪造。
 *  判定与文案全在 [AccountDeviceImport]（纯 Kotlin），本文件只负责画，且只用 Skin 的原语，不直接引用任何一家的组件库。 */
@Composable
fun AccountImportScreen(
    session: AccountSession,
    localDevices: () -> List<Device>,
    onBack: () -> Unit,
    onImport: (List<AccountImportPick>) -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    val scope = rememberCoroutineScope()

    var table by remember { mutableStateOf(AccountDeviceTable()) }
    var addresses by remember { mutableStateOf<Map<String, String>>(emptyMap()) }
    var local by remember { mutableStateOf<List<Device>>(emptyList()) }
    var selected by remember { mutableStateOf<Set<String>>(emptySet()) }
    var loading by remember { mutableStateOf(true) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    var notice by remember { mutableStateOf<String?>(null) }
    var nonce by remember { mutableStateOf(0) }

    // 打开/刷新：账号表与可拨号列表一起取，后者的 id→地址就是导入时的地址来源（第一次尝试）。
    LaunchedEffect(session.cookie, nonce) {
        loading = true
        error = null
        val result = withContext(Dispatchers.IO) {
            runCatching {
                val fetched = AccountApi.accountDevices(session)
                val index = AccountDeviceImport.addressIndex(AccountApi.devices(session))
                fetched to index
            }
        }
        loading = false
        result.onSuccess { pair ->
            table = pair.first
            addresses = pair.second
            local = localDevices()
            // 刷新后已经不存在的 id 从勾选里剔掉：否则按钮写着「导入 3 台」，实际只进来 2 台。
            selected = selected.filter { id -> table.rows.any { it.id == id } }.toSet()
            Log.i(
                IMPORT_TAG,
                "账号设备表 count=" + table.rows.size + " total=" + table.total +
                    " pages=" + table.pages + " truncated=" + table.truncated,
            )
        }.onFailure { e ->
            val message = (e as? AccountError)?.message ?: (e.message ?: "读取账号设备表失败")
            error = message
            Log.w(IMPORT_TAG, "账号设备表失败 error=" + ((e as? AccountError)?.code ?: "?") + " " + message)
        }
    }

    val plans = remember(table.rows, addresses, local) { AccountDeviceImport.plan(table.rows, addresses, local) }
    val importableIds = remember(plans) { plans.filter { it.importable }.map { it.row.id }.toSet() }
    val picked = remember(plans, selected) { AccountDeviceImport.picks(plans, selected) }

    fun toggle(id: String) {
        selected = if (id in selected) selected - id else selected + id
    }

    fun doImport() {
        if (busy || picked.isEmpty()) return
        // 勾选对不对得上表，在主线程算好再进 IO：Compose 状态只在组合线程读。
        val ids = selected
        val rows = table.rows.filter { it.id in ids }
        busy = true
        error = null
        scope.launch {
            val result = withContext(Dispatchers.IO) {
                runCatching {
                    // 地址每次导入都重新取：账号设备表本身不带地址，打开页面时拿到的也可能已经过期。
                    val index = LinkedHashMap<String, String>()
                    index.putAll(AccountDeviceImport.addressIndex(AccountApi.devices(session)))
                    var lookups = 0
                    for (id in AccountDeviceImport.missingAddressIds(rows, index)) {
                        if (lookups >= AccountDeviceImport.MAX_ADDRESS_LOOKUPS) {
                            Log.w(
                                IMPORT_TAG,
                                "逐台补地址达到上限 " + AccountDeviceImport.MAX_ADDRESS_LOOKUPS + "，其余按暂无可拨地址处理",
                            )
                            break
                        }
                        lookups += 1
                        // 单台取不到（404/超时）不是致命错误：这一台标「暂无可拨地址」，其余照常导入。
                        val one = runCatching { AccountApi.deviceById(session, id) }.getOrNull() ?: continue
                        val addr = one.connectAddr ?: continue
                        index[id] = addr
                    }
                    // 只把「补全后的地址表」带回主线程：Compose 状态（本机设备表）不在 IO 线程读。
                    index
                }
            }
            busy = false
            result.onSuccess { index ->
                val fresh = AccountDeviceImport.plan(table.rows, index, localDevices())
                val picks = AccountDeviceImport.picks(fresh, ids)
                if (picks.isEmpty()) {
                    notice = "选中的设备都没有可拨地址：账号设备表不带地址，/api/devices 也没给出。" +
                        "让对方先启动并连上一次服务端，再回来导入。"
                    Log.w(IMPORT_TAG, "账号设备导入：0 台拿到地址 selected=" + ids.size)
                    return@onSuccess
                }
                onImport(picks)
                // 导入后立即用新数据重算：刚进来的设备应显示「本机已有同地址设备」。
                addresses = index
                local = localDevices()
                selected = selected - picks.map { it.deviceId }.toSet()
                val skipped = ids.size - picks.size
                notice = if (skipped > 0) {
                    "已导入 " + picks.size + " 台到本机直连列表；另有 " + skipped +
                        " 台没有可拨地址或已吊销，未导入。"
                } else {
                    "已导入 " + picks.size + " 台到本机直连列表。"
                }
                Log.i(
                    IMPORT_TAG,
                    "账号设备批量导入 count=" + picks.size + " skipped=" + skipped +
                        " addrs=" + picks.joinToString(",") { it.addr },
                )
            }.onFailure { e ->
                val message = (e as? AccountError)?.message ?: (e.message ?: "导入失败")
                error = message
                Log.w(IMPORT_TAG, "账号设备导入失败 error=" + ((e as? AccountError)?.code ?: "?") + " " + message)
            }
        }
    }

    skin.AppScaffold(
        title = "导入账号设备",
        subtitle = session.email + " · 账号设备表 " + table.rows.size + " / " + table.total + " 台",
        navigation = {
            skin.IconButton(
                icon = MiuixIcons.ChevronBackward,
                contentDescription = "返回",
                onClick = onBack,
                modifier = Modifier,
                enabled = true,
            )
        },
        actions = {
            if (importableIds.isNotEmpty()) {
                skin.TextButton(
                    text = if (selected.isEmpty()) "全选可导入" else "清空",
                    onClick = {
                        selected = if (selected.isEmpty()) importableIds else emptySet()
                        Log.i(IMPORT_TAG, "账号设备导入：勾选 " + selected.size + " 台")
                    },
                    modifier = Modifier,
                )
            }
            skin.TextButton(text = "刷新", onClick = { nonce += 1 }, modifier = Modifier)
        },
    ) { inner ->
        Column(modifier = Modifier.padding(inner).fillMaxSize()) {
            LazyColumn(
                modifier = Modifier.weight(1f).fillMaxWidth(),
                // 底部留出动作条的高度：滚到最后一条时，那一行的原因文案不会被按钮边缘切掉一半。
                contentPadding = PaddingValues(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 12.dp),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                item {
                    skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
                        Column(modifier = Modifier.fillMaxWidth().padding(16.dp)) {
                            skin.Label(text = "账号设备表", role = TextRole.SUBTITLE, color = null, modifier = Modifier)
                            Spacer(modifier = Modifier.height(4.dp))
                            skin.Label(
                                text = scopeText(table),
                                role = TextRole.CAPTION,
                                color = palette.muted,
                                modifier = Modifier,
                            )
                            skin.Label(
                                text = "共 " + table.total + " 台 · 已读取 " + table.rows.size + " 台 / " +
                                    table.pages + " 页" + (if (table.truncated) "（已达页数上限，表被截断）" else ""),
                                role = TextRole.CAPTION,
                                color = palette.muted,
                                modifier = Modifier,
                            )
                            skin.Label(
                                text = "这张表只有指纹和状态，没有地址：导入时会再取一次地址，" +
                                    "取不到就标「暂无可拨地址」，不会编一个地址去连。",
                                role = TextRole.CAPTION,
                                color = palette.muted,
                                modifier = Modifier.padding(top = 6.dp),
                            )
                        }
                    }
                }
                error?.let { message ->
                    item {
                        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
                            Column(modifier = Modifier.fillMaxWidth().padding(16.dp)) {
                                skin.Label(
                                    text = "读取账号设备表失败",
                                    role = TextRole.SUBTITLE,
                                    color = palette.danger,
                                    modifier = Modifier,
                                )
                                skin.Label(
                                    text = message,
                                    role = TextRole.CAPTION,
                                    color = palette.danger,
                                    modifier = Modifier.padding(top = 4.dp),
                                )
                                skin.Label(
                                    text = "下一步：点右上角「刷新」重试；仍然失败就检查服务器地址与登录态。",
                                    role = TextRole.CAPTION,
                                    color = palette.muted,
                                    modifier = Modifier.padding(top = 4.dp),
                                )
                            }
                        }
                    }
                }
                when {
                    plans.isEmpty() -> item {
                        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
                            Column(modifier = Modifier.fillMaxWidth().padding(20.dp)) {
                                skin.Label(
                                    text = if (loading) "正在读取账号设备…" else "账号下还没有设备",
                                    role = TextRole.SUBTITLE,
                                    color = null,
                                    modifier = Modifier,
                                )
                                skin.Label(
                                    text = if (loading) {
                                        "设备多时服务端会分页返回，这里会一次抓全。"
                                    } else {
                                        "在被控电脑上以账号模式启动设备端后，设备会出现在这张表里；" +
                                            "启动后等 5~10 秒再刷新。"
                                    },
                                    role = TextRole.CAPTION,
                                    color = palette.muted,
                                    modifier = Modifier.padding(top = 6.dp),
                                )
                            }
                        }
                    }
                    else -> {
                        item {
                            skin.SectionTitle(
                                text = "账号设备 · 可导入 " + importableIds.size + " 台，已勾选 " + picked.size + " 台",
                                hint = "勾选后点底部按钮导入；已吊销或没有地址的设备不可导入",
                                modifier = Modifier,
                            )
                        }
                        items(items = plans, key = { it.row.id }) { plan ->
                            ImportRow(
                                plan = plan,
                                checked = plan.row.id in selected,
                                onToggle = { toggle(plan.row.id) },
                            )
                        }
                        item {
                            skin.Label(
                                text = "导入只写本机直连列表（同名同地址不会重复添加），不复制服务端记录，" +
                                    "也不影响对方设备；账号表里的已吊销设备不会被导入。",
                                role = TextRole.CAPTION,
                                color = palette.muted,
                                modifier = Modifier.padding(horizontal = 4.dp, vertical = 6.dp),
                            )
                        }
                    }
                }
            }
            Column(modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp).padding(bottom = 16.dp)) {
                skin.PrimaryButton(
                    text = when {
                        busy -> "正在取地址并导入…"
                        picked.isEmpty() -> "先勾选要导入的设备"
                        else -> "导入选中的 " + picked.size + " 台到本机列表"
                    },
                    onClick = { doImport() },
                    modifier = Modifier.fillMaxWidth().height(44.dp),
                    enabled = !busy && picked.isNotEmpty(),
                )
                if (loading) {
                    skin.Label(
                        text = "正在读取账号设备表…",
                        role = TextRole.CAPTION,
                        color = palette.muted,
                        modifier = Modifier.padding(top = 6.dp),
                    )
                }
            }
        }

        skin.Dialog(
            show = notice != null,
            title = "导入结果",
            summary = "",
            onDismiss = { notice = null },
        ) {
            skin.Label(
                text = notice ?: "",
                role = TextRole.BODY,
                color = null,
                modifier = Modifier.fillMaxWidth(),
            )
            Box(modifier = Modifier.fillMaxWidth().padding(top = 12.dp)) {
                skin.TextButton(
                    text = "知道了",
                    onClick = { notice = null },
                    modifier = Modifier.align(Alignment.CenterEnd),
                )
            }
        }
    }
}

/** 表头的一行说明：scope 决定「看自己」还是「管理员看全站」。 */
private fun scopeText(table: AccountDeviceTable): String = when (table.scope.trim().lowercase()) {
    "all" -> "范围：全站（管理员视图）"
    "self" -> "范围：本账号"
    else -> if (table.scope.isBlank()) "范围：本账号（服务端未标注）" else "范围：" + table.scope
}

/** 单行：名称 + 指纹前 12 位 + 最后在线 + 在线/已吊销徽标 + 勾选胶囊 + 不可导入原因。 */
@Composable
private fun ImportRow(plan: AccountImportPlan, checked: Boolean, onToggle: () -> Unit) {
    val skin = currentSkin()
    val palette = skin.palette()
    val row = plan.row
    val selectable = plan.importable
    skin.Card(
        modifier = Modifier.fillMaxWidth(),
        onClick = if (selectable) onToggle else null,
        onLongClick = null,
    ) {
        Column(modifier = Modifier.fillMaxWidth().padding(14.dp)) {
            Row(modifier = Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                skin.Label(
                    text = row.name,
                    role = TextRole.SUBTITLE,
                    color = null,
                    modifier = Modifier.weight(1f),
                    maxLines = 1,
                )
                Spacer(modifier = Modifier.width(8.dp))
                skin.Pill(
                    label = if (checked) "已选" else "选择",
                    active = checked,
                    danger = false,
                    enabled = selectable,
                    onClick = onToggle,
                    onLongClick = null,
                    modifier = Modifier,
                )
            }
            Spacer(modifier = Modifier.height(4.dp))
            Row(verticalAlignment = Alignment.CenterVertically) {
                if (row.revoked) {
                    skin.Badge(label = "已吊销", color = palette.danger, dot = false, modifier = Modifier)
                } else if (row.online) {
                    skin.Badge(label = "在线", color = palette.accent, dot = true, modifier = Modifier)
                } else {
                    skin.Badge(label = "离线", color = palette.muted, dot = false, modifier = Modifier)
                }
                Spacer(modifier = Modifier.width(8.dp))
                skin.Label(
                    text = "指纹 " + AccountDeviceImport.fingerprintText(row),
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier,
                    maxLines = 1,
                )
            }
            skin.Label(
                text = "最后在线 " + AccountDeviceImport.lastSeenText(row) +
                    (if (row.revoked) " · 已吊销，不可导入" else ""),
                role = TextRole.CAPTION,
                color = palette.muted,
                modifier = Modifier.padding(top = 2.dp),
            )
            skin.Label(
                text = AccountDeviceImport.describe(plan),
                role = TextRole.CAPTION,
                color = if (selectable) palette.accent else palette.muted,
                modifier = Modifier.padding(top = 4.dp),
            )
        }
    }
}
