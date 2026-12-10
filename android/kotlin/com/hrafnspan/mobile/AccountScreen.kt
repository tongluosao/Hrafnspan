package com.hrafnspan.mobile

import android.content.Context
import android.os.Build
import android.util.Log
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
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
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.expandVertically
import androidx.compose.animation.fadeIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import top.yukonga.miuix.kmp.icon.MiuixIcons
import top.yukonga.miuix.kmp.icon.extended.ChevronBackward
import com.hrafnspan.mobile.ui.skin.TextRole
import com.hrafnspan.mobile.ui.skin.currentSkin
import com.hrafnspan.mobile.ui.theme.OrSpacing
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.nio.ByteBuffer

private fun localIdentityPubkey(context: Context): String {
    val buffer = ByteBuffer.allocateDirect(160)
    val written = Native.clientPublicKey(context.filesDir.absolutePath, buffer)
    if (written <= 0) throw AccountError("identity_failed", "读取本机身份失败（$written）")
    val bytes = ByteArray(written)
    buffer.position(0)
    buffer.get(bytes)
    return String(bytes, Charsets.UTF_8).trim()
}

private fun localAccountDevice(context: Context, session: AccountSession): AccountDevice {
    return AccountApi.ensureLocalDevice(session, Build.MODEL.orEmpty(), localIdentityPubkey(context))
}

/** 账号模式入口页：登录 → 账号下的设备列表 → 点设备直接连 / 本地别名 / 本地隐藏；与直连设备共用同一个 HomeActivity 与同一套配色，返回即回设备列表。
 *  一键连接：服务端给了可连地址（last_addr / lastAddr / addr 或 endpoints / candidates / addrs）就带 addr 走 startSession；没给地址不猜——在线就提示让对方重连一次，离线就说清最后在线时间。
 *  别名与隐藏只写本机 SharedPreferences（[AccountDevicePrefs]），登录态存 [AccountStore]（Cookie + CSRF，密码不落盘）；界面只用 [com.hrafnspan.mobile.ui.skin.Skin] 的原语，切皮肤时整页跟着换。 */
private const val TAG = "Hrafnspan"

@Composable
fun AccountScreen(
    store: AccountStore,
    defaults: SessionDefaults,
    showHomeDevices: Boolean = false,
    isForeground: Boolean = true,
    devicePrefs: AccountDevicePrefs,
    /** 本机直连设备列表（只读快照）：导入页据此判「同地址已在列表中」。 */
    localDevices: () -> List<Device>,
    /** 导入确认：把勾中的账号设备写进本机直连列表（由 HomeActivity 落到 DeviceStore）。 */
    onImportPicks: (List<AccountImportPick>) -> Unit,
    onBack: () -> Unit,
    /** 账号会话建立成功：媒体走服务端随会话下发的短期中继。 */
    onConnectAccount: (device: AccountDevice, relay: AccountRelay) -> Unit,
    /** 服务端会合失败时的兼容回退：设备上报过可直连地址才走这条。 */
    onConnectAddr: (device: AccountDevice, addr: String) -> Unit,
    onConnectUdp: (device: AccountDevice, rendezvous: AccountRendezvous, request: AccountUdpRequest) -> Unit,
) {
    // 已保存的会话：有就先进设备列表，没有就显示登录表单（重新打开 App 不用再输密码）。
    var session by remember { mutableStateOf(store.load()) }
    var devices by remember { mutableStateOf<List<AccountDevice>>(emptyList()) }
    var error by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    var notice by remember { mutableStateOf<String?>(null) }
    // 未登录时的三种表单：login / register / forgot。注册成功只回登录，不自动登录。
    var formMode by remember { mutableStateOf("login") }
    var authNotice by remember { mutableStateOf<String?>(null) }
    var registeredEmail by remember { mutableStateOf(store.lastEmail()) }
    // 三种表单共用一个服务器地址：注册成功回登录时不用再抄一遍。
    var authBase by remember { mutableStateOf(store.lastServer()) }
    var registerChallenge by remember { mutableStateOf("") }
    /** 正在建立账号会话的设备 id：卡片上给一行进度，避免用户重复点。 */
    var connectingId by remember { mutableStateOf("") }
    var nonce by remember { mutableStateOf(0) }
    var handledNonce by remember(session?.cookie) { mutableStateOf(-1) }
    var lastRefreshMs by remember(session?.cookie) { mutableStateOf(0L) }
    var cachedLocalId by remember(session?.cookie) { mutableStateOf<String?>(null) }
    val scope = rememberCoroutineScope()
    val context = LocalContext.current
    // 本地别名和隐藏状态变更时重新计算设备列表。
    var revision by remember { mutableStateOf(0) }
    var menuTarget by remember { mutableStateOf<AccountDevice?>(null) }
    var renameTarget by remember { mutableStateOf<AccountDevice?>(null) }
    var deleteTarget by remember { mutableStateOf<AccountDevice?>(null) }
    val decorated = remember(devices, revision) { devicePrefs.decorate(devices) }
    val hiddenCount = remember(revision) { devicePrefs.hidden().size }
    // 「导入设备」子页：账号设备表（/api/account/devices）→ 勾选 → 写本机直连列表；用独立整页而不是弹窗（设备多时要滚动，还要显示指纹/吊销态/原因）。
    var showImport by remember { mutableStateOf(false) }
    val skin = currentSkin()
    val palette = skin.palette()

    LaunchedEffect(showHomeDevices, isForeground, session?.cookie, nonce) {
        if (!showHomeDevices || !isForeground) return@LaunchedEffect
        val current = session ?: return@LaunchedEffect
        val forced = nonce != handledNonce
        handledNonce = nonce
        if (!forced && devices.isNotEmpty() && lastRefreshMs > 0L) {
            val ageMs = System.currentTimeMillis() - lastRefreshMs
            if (ageMs in 0 until 30_000L) {
                delay(120_000L - ageMs)
            }
        }
        busy = true
        error = null
        while (true) {
            val knownId = cachedLocalId
            val result = withContext(Dispatchers.IO) {
                runCatching {
                    val list = AccountApi.devices(current)
                    val id = knownId ?: runCatching {
                        val pubkey = localIdentityPubkey(context)
                        list.firstOrNull { it.pubkey == pubkey }?.id
                            ?: AccountApi.ensureLocalDevice(current, Build.MODEL.orEmpty(), pubkey).id
                    }.onFailure { Log.w(TAG, "登记本机账号设备失败", it) }.getOrNull()
                    id to list
                }
            }
            busy = false
            val failure = result.exceptionOrNull()
            if (failure is AccountError && failure.rejectedSession) {
                val saved = store.load()
                if (saved != current) {
                    session = saved
                    break
                }
                store.clear()
                session = null
                devices = emptyList()
                authNotice = failure.message
                break
            }
            result.onSuccess { (id, list) ->
                cachedLocalId = id
                lastRefreshMs = System.currentTimeMillis()
                error = null
                devices = list.filterNot { it.id == id }
            }.onFailure { error = it.message ?: "读取设备列表失败" }
            delay(120_000)
        }
    }

    fun connectAccountDevice(device: AccountDevice) {
        val current = session ?: return
        if (connectingId.isNotEmpty()) return
        if (!device.online && device.connectAddr == null) {
            notice = (DeviceTap.of(device) as? DeviceTap.Notice)?.message ?: "设备当前离线"
            return
        }
        if (device.identityFingerprint == null) {
            notice = "账号记录缺少设备身份，请让被控端重新登录后再试"
            return
        }
        connectingId = device.id
        error = null
        scope.launch {
            try {
                coroutineScope {
                    val lan = async {
                        if (defaults.punchOnly) null else probeAccountDirect(device.connectAddresses)
                    }
                    val signaling = async(Dispatchers.IO) {
                        try {
                            Result.success(runInterruptible {
                                val meId = cachedLocalId ?: localAccountDevice(context, current).id.also {
                                    cachedLocalId = it
                                }
                                if (meId == device.id) {
                                    throw AccountError("same_device", "这就是本机，不能连接自己")
                                }
                                val prepared = Native.prepareAccountUdp(
                                    defaults.stunServer, defaults.stunAlt,
                                    defaults.punchExtra.joinToString(","), defaults.punchOnly,
                                    defaults.punchPhysicalOnly,
                                ).orEmpty()
                                if (defaults.punchOnly && prepared.isEmpty()) {
                                    throw AccountError("no_public_udp", "没有可用的公网 UDP 地址，请检查 STUN 或额外公网 IP")
                                }
                                val created = AccountApi.createRendezvous(
                                    current, meId, device.id,
                                    udpCandidates = prepared.substringAfter('\n', ""),
                                )
                                val answered = AccountApi.waitAnswered(current, created.id)
                                answered to prepared.substringBefore('\n', "")
                            })
                        } catch (cancelled: kotlinx.coroutines.CancellationException) {
                            throw cancelled
                        } catch (failure: Exception) {
                            Result.failure(failure)
                        }
                    }
                    val response = signaling.await()
                    val result = response.getOrNull()
                    val answered = result?.first
                    val prepared = result?.second.orEmpty()
                    val localAddress = lan.await()
                    val fresh = device.copy(addr = "", endpoints = answered?.answerCandidates.orEmpty())
                    val relay = answered?.relay
                    val canTryUdp = answered != null && prepared.isNotBlank() && runCatching {
                        val text = java.util.Base64.getDecoder().decode(answered.answer).toString(Charsets.UTF_8)
                        text.split(' ').any { it.startsWith("udp=") }
                    }.getOrDefault(false)
                    val direct = localAddress ?: if (!canTryUdp && relay == null && !defaults.punchOnly) {
                        probeAccountDirect(
                            fresh.connectAddresses - device.connectAddresses.toSet(),
                        )
                    } else null
                    when {
                        canTryUdp -> onConnectUdp(
                            device, answered, AccountUdpRequest(
                                prepared, answered.id, answered.answer, device.id, device.pubkey, localAddress.orEmpty(),
                            ),
                        )
                        direct != null -> onConnectAddr(device, direct)
                        relay != null && !defaults.punchOnly -> onConnectAccount(device, relay)
                        else -> notice = response.exceptionOrNull()?.message
                            ?: "没有可用的直连地址或中继，请检查两端网络"
                    }
                }
            } finally {
                connectingId = ""
            }
        }
    }

    fun logout() {
        val current = session
        scope.launch {
            // 先告诉服务端（失败不影响本地）：能删就删，删不掉也要把本机凭证清掉。
            val serverOk = withContext(Dispatchers.IO) {
                if (current == null) false else runCatching { AccountApi.logout(current) }.getOrDefault(false)
            }
            store.clear()
            session = null
            devices = emptyList()
            error = null
            Log.i(TAG, "账号退出登录：本地 Cookie 已清除 serverLogout=" + serverOk)
        }
    }

    if (showHomeDevices) {
        Column(
            modifier = Modifier.fillMaxWidth(),
            verticalArrangement = Arrangement.spacedBy(OrSpacing.md),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                skin.SectionTitle("账号设备", "", Modifier.weight(1f))
                if (session == null) {
                    skin.TextButton("登录", onBack, Modifier)
                } else {
                    skin.TextButton("刷新", { nonce += 1 }, Modifier)
                }
            }
            val message = when {
                session == null -> "登录后查看账号设备"
                error != null -> error
                busy && decorated.isEmpty() -> "正在读取设备…"
                decorated.isEmpty() -> "暂无账号设备"
                else -> null
            }
            message?.let { skin.Label(it, TextRole.BODY, palette.muted, Modifier.padding(horizontal = 12.dp)) }
            AnimatedVisibility(
                visible = decorated.isNotEmpty(),
                enter = fadeIn() + expandVertically(),
            ) {
                val directHosts = localDevices()
                    .filter { it.trustedAt > 0 && it.peerHost.isNotBlank() }
                    .associate { it.fingerprint to it.peerHost }
                Column(verticalArrangement = Arrangement.spacedBy(OrSpacing.md)) {
                    decorated.forEach { device ->
                        androidx.compose.runtime.key(device.id) {
                            val actualHost = device.identityFingerprint?.let(directHosts::get).orEmpty()
                            AccountDeviceCard(
                                device = device,
                                peerHost = actualHost.ifBlank {
                                    device.connectAddr?.let(DeviceFormat::displayHost)
                                        ?.takeUnless(DeviceFormat::isTunnelHost).orEmpty()
                                },
                                connecting = device.id == connectingId,
                                onClick = { connectAccountDevice(device) },
                                onOpenMenu = { menuTarget = device },
                            )
                        }
                    }
                }
            }
            if (hiddenCount > 0) {
                skin.TextButton("恢复隐藏设备", {
                    devicePrefs.clearHidden()
                    revision += 1
                }, Modifier)
            }
            // 提示框留在 AppScaffold 内：Miuix 的 OverlayDialog 找的是最近一层脚手架的宿主。
            skin.Dialog(
                show = notice != null,
                title = "连接提示",
                summary = "",
                onDismiss = { notice = null },
            ) {
                skin.Label(
                    text = notice ?: "",
                    role = TextRole.BODY,
                    color = null,
                    modifier = Modifier.fillMaxWidth(),
                )
                Box(modifier = Modifier.fillMaxWidth().padding(top = 14.dp)) {
                    skin.TextButton(
                        text = "知道了",
                        onClick = { notice = null },
                        modifier = Modifier.align(Alignment.CenterEnd),
                    )
                }
            }

            AccountDeviceMenuDialog(
                device = menuTarget,
                displayName = menuTarget?.let { device ->
                    devicePrefs.aliasOf(device.id).ifBlank { device.name }
                } ?: "",
                alias = menuTarget?.let { devicePrefs.aliasOf(it.id) } ?: "",
                onDismiss = { menuTarget = null },
                onRename = { target ->
                    menuTarget = null
                    renameTarget = target
                },
                onDelete = { target ->
                    menuTarget = null
                    deleteTarget = target
                },
            )
            RenameAliasDialog(
                device = renameTarget,
                currentAlias = renameTarget?.let { devicePrefs.aliasOf(it.id) } ?: "",
                onDismiss = { renameTarget = null },
                onConfirm = { target, name ->
                    devicePrefs.setAlias(target.id, name)
                    revision += 1
                    Log.i(TAG, "账号设备别名已更新 id=" + target.id + " alias=" + name.trim())
                    renameTarget = null
                },
            )
            RevokeAccountDeviceDialog(
                device = deleteTarget,
                onDismiss = { deleteTarget = null },
                onConfirm = { target ->
                    deleteTarget = null
                    val current = session
                    if (!busy && current != null) {
                        busy = true
                        scope.launch {
                            try {
                                withContext(Dispatchers.IO) { AccountApi.revokeDevice(current, target.id) }
                                if (session == current) {
                                    devices = devices.filterNot { it.id == target.id }
                                    error = null
                                }
                            } catch (e: AccountError) {
                                if (session == current) error = e.message
                            } finally {
                                busy = false
                            }
                        }
                    }
                },
            )
        }
        return
    }

    // 导入页自带 AppScaffold：必须在账号页脚手架之外整页替换，否则会叠出两条顶栏。
    val importSession = session
    if (showImport && importSession != null) {
        BackHandler { showImport = false }
        AccountImportScreen(
            session = importSession,
            localDevices = localDevices,
            onBack = { showImport = false },
            onImport = onImportPicks,
        )
        return
    }

    skin.AppScaffold(
        title = "账号",
        subtitle = session?.email.orEmpty(),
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
            if (session != null) {
                skin.TextButton(
                    text = "导入设备",
                    onClick = { showImport = true },
                    modifier = Modifier,
                )
                skin.TextButton(text = "退出登录", onClick = { logout() }, modifier = Modifier)
            }
        },
    ) { inner ->
        Box(modifier = Modifier.padding(inner).fillMaxSize()) {
            if (session == null && formMode == "register") {
                RegisterForm(
                    busy = busy,
                    error = error,
                    notice = authNotice,
                    initialBase = authBase,
                    onRegister = { base, email, password, invite, code ->
                        scope.launch {
                            busy = true
                            error = null
                            authNotice = null
                            val result = withContext(Dispatchers.IO) {
                                runCatching {
                                    AccountApi.register(base, email, password, invite, registerChallenge, code)
                                }
                            }
                            busy = false
                            result.onSuccess { registered ->
                                registeredEmail = registered
                                authBase = base
                                registerChallenge = ""
                                formMode = "login"
                                authNotice = "注册成功：请用刚才的邮箱和密码登录。"
                                Log.i(TAG, "账号注册成功 email=" + registered)
                            }.onFailure { e ->
                                error = (e as? AccountError)?.message ?: (e.message ?: "注册失败")
                                Log.w(TAG, "账号注册失败 " + error)
                            }
                        }
                    },
                    onSendCode = { base, email, invite ->
                        scope.launch {
                            busy = true
                            error = null
                            val result = withContext(Dispatchers.IO) {
                                runCatching { AccountApi.requestRegistrationCode(base, email, invite) }
                            }
                            busy = false
                            result.onSuccess { challenge ->
                                registerChallenge = challenge.challengeId
                                authNotice = "验证码已发到邮箱，10 分钟内有效。"
                                Log.i(TAG, "注册验证码已发送 challenge=" + challenge.challengeId)
                            }.onFailure { e ->
                                error = (e as? AccountError)?.message ?: (e.message ?: "发送验证码失败")
                            }
                        }
                    },
                    onBack = { formMode = "login"; error = null; authNotice = null },
                )
            } else if (session == null && formMode == "forgot") {
                ForgotForm(
                    busy = busy,
                    error = error,
                    notice = authNotice,
                    initialBase = authBase,
                    onSubmit = { base, email ->
                        scope.launch {
                            busy = true
                            error = null
                            authNotice = null
                            val result = withContext(Dispatchers.IO) {
                                runCatching { AccountApi.requestPasswordReset(base, email) }
                            }
                            busy = false
                            result.onSuccess {
                                authNotice = "如果这个邮箱在服务器上存在，重置密码的邮件已经发出。"
                                Log.i(TAG, "找回密码请求已发送")
                            }.onFailure { e ->
                                error = (e as? AccountError)?.message ?: (e.message ?: "发送重置邮件失败")
                            }
                        }
                    },
                    onBack = { formMode = "login"; error = null; authNotice = null },
                )
            } else if (session == null) {
                LoginForm(
                    store = store,
                    busy = busy,
                    error = error,
                    notice = authNotice,
                    initialEmail = registeredEmail,
                    initialBase = authBase,
                    onBaseChanged = { authBase = it },
                    onOpenRegister = { formMode = "register"; error = null; authNotice = null },
                    onOpenForgot = { formMode = "forgot"; error = null; authNotice = null },
                    onLogin = { login ->
                        store.rememberLogin(login.baseUrl, login.email)
                        scope.launch {
                            busy = true
                            error = null
                            val result = withContext(Dispatchers.IO) { runCatching { AccountApi.login(login) } }
                            busy = false
                            result.onSuccess { s ->
                                store.save(s)
                                session = s
                                // 验收硬指标：登录成功日志里必须有 user id。
                                Log.i(TAG, "账号登录成功 user=" + s.userId + " email=" + s.email + " base=" + s.baseUrl)
                            }.onFailure { e ->
                                val code = (e as? AccountError)?.code ?: "?"
                                val msg = (e as? AccountError)?.message ?: (e.message ?: "登录失败")
                                error = msg
                                Log.w(TAG, "账号登录失败 error=" + code + " " + msg)
                            }
                        }
                    },
                )
            } else {
                skin.Card(
                    modifier = Modifier.fillMaxWidth().padding(16.dp),
                    onClick = null,
                    onLongClick = null,
                ) {
                    skin.ListItem(
                        title = session?.email.orEmpty(),
                        summary = session?.baseUrl.orEmpty(),
                        modifier = Modifier.fillMaxWidth(),
                        leading = null,
                        trailing = null,
                        onClick = null,
                    )
                }
            }

        }
    }
}

@Composable
private fun LoginForm(
    store: AccountStore,
    busy: Boolean,
    error: String?,
    notice: String?,
    initialEmail: String,
    initialBase: String,
    onBaseChanged: (String) -> Unit,
    onOpenRegister: () -> Unit,
    onOpenForgot: () -> Unit,
    onLogin: (AccountLogin) -> Unit,
) {
    // 不给默认服务器地址：正式版里绝不能出现指向开发机（127.0.0.1:8799）的预填值，空着并提示用户自己填。
    var base by remember { mutableStateOf(initialBase) }
    var email by remember { mutableStateOf(initialEmail) }
    var password by remember { mutableStateOf("") }
    var totp by remember { mutableStateOf("") }
    var localError by remember { mutableStateOf<String?>(null) }
    // 密码默认遮点；显隐状态只在这个组合里，退出页面即复位（不记住明文可见状态）。
    var passwordVisible by remember { mutableStateOf(false) }
    val skin = currentSkin()
    val palette = skin.palette()

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = OrSpacing.lg),
    ) {
        Spacer(Modifier.height(OrSpacing.lg))
        Row(verticalAlignment = Alignment.CenterVertically) {
            // 品牌标：圆角方块 + 主色缩写，不引图片资源（深浅色都跟着皮肤走）。
            Box(
                modifier = Modifier
                    .size(46.dp)
                    .clip(RoundedCornerShape(14.dp))
                    .background(palette.accent.copy(alpha = 0.16f)),
                contentAlignment = Alignment.Center,
            ) {
                skin.Label(text = "OR", role = TextRole.TITLE, color = palette.accent, modifier = Modifier)
            }
            Spacer(Modifier.width(OrSpacing.md))
            Column(modifier = Modifier.weight(1f)) {
                skin.Label(text = "登录账号", role = TextRole.TITLE, color = null, modifier = Modifier)
                skin.Label(
                    text = "同一账号自动会合两台设备，不用手抄地址也不用连接码",
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier.padding(top = 4.dp),
                )
            }
        }

        // 注册/找回密码放在首屏可见处：它们不能藏到登录卡下面，否则在平板上会被底部裁掉。
        Row(
            modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.xs),
            horizontalArrangement = Arrangement.spacedBy(OrSpacing.xs),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            skin.TextButton(text = "注册账号", onClick = onOpenRegister, modifier = Modifier)
            skin.TextButton(text = "忘记密码", onClick = onOpenForgot, modifier = Modifier)
        }

        Spacer(Modifier.height(OrSpacing.md))

        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            Column(modifier = Modifier.fillMaxWidth().padding(OrSpacing.md)) {
                skin.SectionTitle(
                    text = "服务器",
                    hint = "填你自己部署的地址",
                    modifier = Modifier.fillMaxWidth(),
                )
                skin.InputField(
                    value = base,
                    onValueChange = { base = it.trim(); localError = null; onBaseChanged(it.trim()) },
                    label = "服务器地址",
                    singleLine = true,
                    keyboardType = KeyboardType.Uri,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
            }
        }

        Spacer(Modifier.height(OrSpacing.md))

        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            Column(modifier = Modifier.fillMaxWidth().padding(OrSpacing.md)) {
                skin.SectionTitle(text = "账号", hint = "账号在服务端创建", modifier = Modifier.fillMaxWidth())
                skin.InputField(
                    value = email,
                    onValueChange = { email = it.trim(); localError = null },
                    label = "邮箱",
                    singleLine = true,
                    keyboardType = KeyboardType.Email,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                skin.PasswordField(
                    value = password,
                    onValueChange = { password = it; localError = null },
                    label = "密码",
                    visible = passwordVisible,
                    onToggleVisible = { passwordVisible = !passwordVisible },
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                skin.InputField(
                    value = totp,
                    onValueChange = { totp = it.filter { c -> c.isDigit() }.take(6) },
                    label = "两步验证码（选填）",
                    singleLine = true,
                    keyboardType = KeyboardType.NumberPassword,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                (localError ?: error)?.let {
                    skin.Label(
                        text = it,
                        role = TextRole.CAPTION,
                        color = palette.danger,
                        modifier = Modifier.padding(top = OrSpacing.sm),
                    )
                }
                notice?.let {
                    skin.Label(
                        text = it,
                        role = TextRole.CAPTION,
                        color = palette.accent,
                        modifier = Modifier.padding(top = OrSpacing.sm),
                    )
                }
                skin.PrimaryButton(
                    text = if (busy) "登录中…" else "登录",
                    onClick = {
                        val problem = AccountApi.baseProblem(base)
                        if (problem != null) {
                            localError = problem
                            return@PrimaryButton
                        }
                        if (email.isBlank()) {
                            localError = "请填写邮箱"
                            return@PrimaryButton
                        }
                        if (password.length < 8) {
                            localError = "密码至少 8 位"
                            return@PrimaryButton
                        }
                        localError = null
                        onLogin(AccountLogin(base, email, password, totp))
                    },
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                    enabled = !busy,
                )
            }
        }

        // 安全边界只留一句：这是用户唯一看得到的说明，不指望他翻文档。
        skin.Label(
            text = "登录态只保存 Cookie（密码不落盘），退出登录立即删除。除本机回环地址外，服务器请用 https。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier.padding(horizontal = OrSpacing.xs, vertical = OrSpacing.md),
        )
        Spacer(Modifier.height(OrSpacing.xl))
    }
}

/** 注册表单：先读服务端注册开关，再按 invite/email-code 要求显示字段。 */
@Composable
private fun RegisterForm(
    busy: Boolean,
    error: String?,
    notice: String?,
    initialBase: String,
    onRegister: (base: String, email: String, password: String, invite: String, code: String) -> Unit,
    onSendCode: (base: String, email: String, invite: String) -> Unit,
    onBack: () -> Unit,
) {
    var base by remember { mutableStateOf(initialBase) }
    var email by remember { mutableStateOf("") }
    var password by remember { mutableStateOf("") }
    var invite by remember { mutableStateOf("") }
    var code by remember { mutableStateOf("") }
    var config by remember { mutableStateOf<AuthConfig?>(null) }
    var configProblem by remember { mutableStateOf<String?>(null) }
    var localError by remember { mutableStateOf<String?>(null) }
    var passwordVisible by remember { mutableStateOf(false) }
    val skin = currentSkin()
    val palette = skin.palette()

    // 地址合法后 600ms 再问一次开关，避免每敲一个字符就发请求。
    LaunchedEffect(base) {
        config = null
        configProblem = null
        if (base.isBlank() || AccountApi.baseProblem(base) != null) return@LaunchedEffect
        kotlinx.coroutines.delay(600)
        val result = withContext(Dispatchers.IO) { runCatching { AccountApi.authConfig(base) } }
        result.onSuccess { config = it }
            .onFailure { configProblem = (it as? AccountError)?.message ?: "读取注册开关失败" }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = OrSpacing.lg),
    ) {
        Spacer(Modifier.height(OrSpacing.lg))
        Row(verticalAlignment = Alignment.CenterVertically) {
            skin.TextButton(text = "返回登录", onClick = onBack, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.md))
            skin.Label(text = "注册账号", role = TextRole.TITLE, color = null, modifier = Modifier.weight(1f))
        }
        skin.Label(
            text = "注册成功后不会自动登录；回到登录页用刚才的邮箱和密码登录即可。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier.padding(top = 4.dp),
        )

        Spacer(Modifier.height(OrSpacing.lg))
        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            Column(modifier = Modifier.fillMaxWidth().padding(OrSpacing.md)) {
                skin.SectionTitle(text = "服务器", hint = "填你自己部署的地址", modifier = Modifier.fillMaxWidth())
                skin.InputField(
                    value = base,
                    onValueChange = { base = it.trim(); localError = null },
                    label = "服务器地址",
                    singleLine = true,
                    keyboardType = KeyboardType.Uri,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                val configText = when {
                    base.isBlank() -> "先填服务器地址"
                    configProblem != null -> configProblem ?: "读取注册开关失败"
                    config == null -> "正在读取服务器的注册开关…"
                    !config!!.open -> "这个服务器已关闭自助注册，请联系管理员开通账号"
                    config!!.inviteRequired -> "这个服务器需要邀请码"
                    else -> "这个服务器可以自助注册"
                }
                skin.Label(
                    text = configText,
                    role = TextRole.CAPTION,
                    color = if (config?.open == false) palette.danger else palette.muted,
                    modifier = Modifier.padding(top = OrSpacing.sm),
                )
            }
        }

        Spacer(Modifier.height(OrSpacing.md))
        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            Column(modifier = Modifier.fillMaxWidth().padding(OrSpacing.md)) {
                skin.SectionTitle(text = "新账号", hint = "密码至少 8 位", modifier = Modifier.fillMaxWidth())
                skin.InputField(
                    value = email,
                    onValueChange = { email = it.trim(); localError = null },
                    label = "邮箱",
                    singleLine = true,
                    keyboardType = KeyboardType.Email,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                skin.PasswordField(
                    value = password,
                    onValueChange = { password = it; localError = null },
                    label = "密码（至少 8 位）",
                    visible = passwordVisible,
                    onToggleVisible = { passwordVisible = !passwordVisible },
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                if (config?.inviteCodes == true || config?.inviteRequired == true) {
                    skin.InputField(
                        value = invite,
                        onValueChange = { invite = it; localError = null },
                        label = if (config?.inviteRequired == true) "邀请码（必填）" else "邀请码（选填）",
                        singleLine = true,
                        keyboardType = KeyboardType.Text,
                        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                    )
                }
                if (config?.emailVerificationRequired == true) {
                    skin.InputField(
                        value = code,
                        onValueChange = { code = it.filter { c -> c.isDigit() }.take(6); localError = null },
                        label = "邮箱验证码（6 位）",
                        singleLine = true,
                        keyboardType = KeyboardType.NumberPassword,
                        modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                    )
                    skin.TextButton(
                        text = "发送验证码",
                        onClick = {
                            val problem = AccountApi.baseProblem(base)
                            if (problem != null) {
                                localError = problem
                            } else if (email.isBlank()) {
                                localError = "请填写邮箱"
                            } else {
                                localError = null
                                onSendCode(base, email, invite)
                            }
                        },
                        modifier = Modifier.padding(top = OrSpacing.xs),
                    )
                }
                notice?.let {
                    skin.Label(
                        text = it,
                        role = TextRole.CAPTION,
                        color = palette.accent,
                        modifier = Modifier.padding(top = OrSpacing.sm),
                    )
                }
                (localError ?: error)?.let {
                    skin.Label(
                        text = it,
                        role = TextRole.CAPTION,
                        color = palette.danger,
                        modifier = Modifier.padding(top = OrSpacing.sm),
                    )
                }
                skin.PrimaryButton(
                    text = if (busy) "注册中…" else "注册",
                    onClick = {
                        val problem = AccountApi.baseProblem(base)
                        if (problem != null) {
                            localError = problem
                            return@PrimaryButton
                        }
                        if (email.isBlank()) {
                            localError = "请填写邮箱"
                            return@PrimaryButton
                        }
                        if (password.length < 8) {
                            localError = "密码至少 8 位"
                            return@PrimaryButton
                        }
                        if (config?.inviteRequired == true && invite.isBlank()) {
                            localError = "这个服务器需要邀请码"
                            return@PrimaryButton
                        }
                        if (config?.emailVerificationRequired == true && code.isBlank()) {
                            localError = "请填写邮箱验证码"
                            return@PrimaryButton
                        }
                        localError = null
                        onRegister(base, email, password, invite, code)
                    },
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                    enabled = !busy && config?.open == true,
                )
            }
        }
        Spacer(Modifier.height(OrSpacing.xl))
    }
}

/** 忘记密码：服务端永远 200，不区分邮箱是否存在。 */
@Composable
private fun ForgotForm(
    busy: Boolean,
    error: String?,
    notice: String?,
    initialBase: String,
    onSubmit: (base: String, email: String) -> Unit,
    onBack: () -> Unit,
) {
    var base by remember { mutableStateOf(initialBase) }
    var email by remember { mutableStateOf("") }
    var localError by remember { mutableStateOf<String?>(null) }
    val skin = currentSkin()
    val palette = skin.palette()

    Column(
        modifier = Modifier
            .fillMaxSize()
            .verticalScroll(rememberScrollState())
            .padding(horizontal = OrSpacing.lg),
    ) {
        Spacer(Modifier.height(OrSpacing.lg))
        Row(verticalAlignment = Alignment.CenterVertically) {
            skin.TextButton(text = "返回登录", onClick = onBack, modifier = Modifier)
            Spacer(Modifier.width(OrSpacing.md))
            skin.Label(text = "找回密码", role = TextRole.TITLE, color = null, modifier = Modifier.weight(1f))
        }
        skin.Label(
            text = "输入账号邮箱，服务器会发一封重置密码的邮件。为避免泄露账号是否存在，无论邮箱是否注册都会提示已发送。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier.padding(top = 4.dp),
        )
        Spacer(Modifier.height(OrSpacing.lg))
        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            Column(modifier = Modifier.fillMaxWidth().padding(OrSpacing.md)) {
                skin.SectionTitle(text = "账号", hint = "服务器与邮箱", modifier = Modifier.fillMaxWidth())
                skin.InputField(
                    value = base,
                    onValueChange = { base = it.trim(); localError = null },
                    label = "服务器地址",
                    singleLine = true,
                    keyboardType = KeyboardType.Uri,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                skin.InputField(
                    value = email,
                    onValueChange = { email = it.trim(); localError = null },
                    label = "邮箱",
                    singleLine = true,
                    keyboardType = KeyboardType.Email,
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.sm),
                )
                notice?.let {
                    skin.Label(
                        text = it,
                        role = TextRole.CAPTION,
                        color = palette.accent,
                        modifier = Modifier.padding(top = OrSpacing.sm),
                    )
                }
                (localError ?: error)?.let {
                    skin.Label(
                        text = it,
                        role = TextRole.CAPTION,
                        color = palette.danger,
                        modifier = Modifier.padding(top = OrSpacing.sm),
                    )
                }
                skin.PrimaryButton(
                    text = if (busy) "发送中…" else "发送重置邮件",
                    onClick = {
                        val problem = AccountApi.baseProblem(base)
                        if (problem != null) {
                            localError = problem
                            return@PrimaryButton
                        }
                        if (email.isBlank()) {
                            localError = "请填写邮箱"
                            return@PrimaryButton
                        }
                        localError = null
                        onSubmit(base, email)
                    },
                    modifier = Modifier.fillMaxWidth().padding(top = OrSpacing.md),
                    enabled = !busy,
                )
            }
        }
        Spacer(Modifier.height(OrSpacing.xl))
    }
}

@Composable
private fun AccountDeviceCard(
    device: AccountDevice,
    peerHost: String,
    connecting: Boolean,
    onClick: () -> Unit,
    onOpenMenu: () -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Card(modifier = Modifier.fillMaxWidth(), onClick = onClick, onLongClick = null) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp, top = 14.dp, bottom = 14.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(modifier = Modifier.weight(1f)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    skin.Label(
                        text = if (device.online) "●" else "○",
                        role = TextRole.TITLE,
                        color = if (device.online) palette.accent else palette.muted,
                        modifier = Modifier,
                    )
                    Spacer(modifier = Modifier.width(6.dp))
                    skin.Label(
                        text = device.name,
                        role = TextRole.TITLE,
                        color = null,
                        modifier = Modifier,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                skin.Label(
                    text = when {
                        connecting -> "正在连接…"
                        device.online && peerHost.isNotBlank() -> "在线 · $peerHost"
                        device.online -> "在线"
                        else -> "离线"
                    },
                    role = TextRole.CAPTION,
                    color = palette.muted,
                    modifier = Modifier,
                )
            }
            skin.Pill(
                label = "⋯",
                active = false,
                danger = false,
                enabled = true,
                onClick = onOpenMenu,
                onLongClick = null,
                modifier = Modifier,
                // 卡片底色与皮肤默认的 surfaceVariant 在 Miuix 浅色下同为白：显式补一层淡底，「⋯」才看得出是胶囊按钮。
                containerColor = palette.muted.copy(alpha = 0.12f),
            )
        }
    }
}

/** 账号设备的「⋯」菜单：改名/隐藏都只影响本机，说明必须写清楚，否则用户会以为删了对方。 */
@Composable
private fun AccountDeviceMenuDialog(
    device: AccountDevice?,
    displayName: String,
    alias: String,
    onDismiss: () -> Unit,
    onRename: (AccountDevice) -> Unit,
    onDelete: (AccountDevice) -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Dialog(
        show = device != null,
        title = displayName,
        summary = device?.id ?: "",
        onDismiss = onDismiss,
    ) {
        skin.Card(modifier = Modifier.fillMaxWidth(), onClick = null, onLongClick = null) {
            skin.ListItem(
                title = "重命名（本地别名）",
                summary = if (alias.isBlank()) "只改这台手机上的显示名" else "当前别名：" + alias,
                modifier = Modifier.fillMaxWidth(),
                leading = null,
                trailing = null,
                onClick = { device?.let(onRename) },
            )
            skin.Divider(modifier = Modifier.fillMaxWidth())
            skin.ListItem(
                title = "删除并退出登录",
                summary = "",
                modifier = Modifier.fillMaxWidth(),
                leading = null,
                trailing = null,
                onClick = { device?.let(onDelete) },
            )
        }
        skin.Label(
            text = "重命名只修改本机显示名。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier.padding(top = 10.dp),
        )
        skin.PrimaryButton(
            text = "取消",
            onClick = onDismiss,
            modifier = Modifier.fillMaxWidth().padding(top = 12.dp),
            enabled = true,
        )
    }
}

@Composable
private fun RenameAliasDialog(
    device: AccountDevice?,
    currentAlias: String,
    onDismiss: () -> Unit,
    onConfirm: (AccountDevice, String) -> Unit,
) {
    var text by remember(device?.id, currentAlias) { mutableStateOf(currentAlias) }
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Dialog(
        show = device != null,
        title = "重命名设备",
        summary = device?.name ?: "",
        onDismiss = onDismiss,
    ) {
        skin.InputField(
            value = text,
            onValueChange = { text = it.take(AccountDevicePrefs.MAX_ALIAS) },
            label = "本机显示名（留空恢复服务端名称）",
            singleLine = true,
            keyboardType = KeyboardType.Text,
            modifier = Modifier.fillMaxWidth(),
        )
        skin.Label(
            text = "别名只写本机 account.device.alias.v1，不改服务端记录，也不影响对方的设备名。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier.padding(top = 8.dp),
        )
        Row(modifier = Modifier.fillMaxWidth().padding(top = 14.dp), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(modifier = Modifier.width(8.dp))
            skin.PrimaryButton(
                text = "保存",
                onClick = { device?.let { onConfirm(it, text) } },
                modifier = Modifier,
                enabled = true,
            )
        }
    }
}

@Composable
private fun RevokeAccountDeviceDialog(
    device: AccountDevice?,
    onDismiss: () -> Unit,
    onConfirm: (AccountDevice) -> Unit,
) {
    val skin = currentSkin()
    val palette = skin.palette()
    skin.Dialog(
        show = device != null,
        title = "删除设备",
        summary = device?.let { it.name + "（" + it.shortId + "）" } ?: "",
        onDismiss = onDismiss,
    ) {
        skin.Label(
            text = "从账号移除这台设备，并由服务器撤销它的登录。",
            role = TextRole.CAPTION,
            color = palette.muted,
            modifier = Modifier,
        )
        Row(modifier = Modifier.fillMaxWidth().padding(top = 14.dp), horizontalArrangement = Arrangement.End) {
            skin.TextButton(text = "取消", onClick = onDismiss, modifier = Modifier)
            Spacer(modifier = Modifier.width(8.dp))
            skin.PrimaryButton(
                text = "删除",
                onClick = { device?.let(onConfirm) },
                modifier = Modifier,
                enabled = true,
            )
        }
    }
}
