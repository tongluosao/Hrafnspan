package com.hrafnspan.mobile

/** 局域网里扫到的一台被控端：[fp] 是信标里可能自带的设备指纹，当前协议版本不带（恒为空串）；它只是对端自报，不经过握手核对，不能当已信任指纹写进 [Device.fingerprint]。 */
data class Discovered(val name: String, val addr: String, val fp: String = "")

/** 解析 Rust 侧返回的发现结果（每行「名字\t地址」，可选第三列指纹）：JNI 回对象要建一堆 LocalRef 并防溢出，一行一台的文本两边都只是字符串操作。
 *  坏行直接跳过而不抛：广播来自网络，任何脏包都不该让面板崩掉；地址还要过 [DeviceFormat.normalizeAddress]，端口越界的行同样丢弃。 */
fun parseDiscover(text: String): List<Discovered> {
    if (text.isBlank()) return emptyList()
    val seen = HashMap<String, Int>()
    val result = ArrayList<Discovered>()
    for (rawLine in text.lineSequence()) {
        // 只能 trimEnd：名字为空时行首就是制表符，一 trim 就把分隔符吃掉了。
        val line = rawLine.trimEnd()
        if (line.isEmpty()) continue
        val tab = line.indexOf('\t')
        // tab == 0 是「名字为空」，仍然可用：名字用地址兜底。只有完全没有制表符才算坏行。
        if (tab < 0) continue
        val name = line.substring(0, tab).trim()
        val rest = line.substring(tab + 1)
        // 第三列（指纹）是可选扩展：老信标只有两列，不能因为少了它就当成坏行。
        val tab2 = rest.indexOf('\t')
        val addr = DeviceFormat.normalizeAddress(if (tab2 >= 0) rest.substring(0, tab2) else rest) ?: continue
        val fp = if (tab2 >= 0) DeviceTrust.normalize(rest.substring(tab2 + 1)) else ""
        // 同一台设备可能有多个网卡同时广播：按地址去重；后到的行只补指纹，不覆盖名字。
        val at = seen[addr]
        if (at != null) {
            if (result[at].fp.isEmpty() && fp.isNotEmpty()) result[at] = result[at].copy(fp = fp)
            continue
        }
        seen[addr] = result.size
        result.add(Discovered(name = name.ifEmpty { addr }, addr = addr, fp = fp))
    }
    return result
}

/** 一条扫描结果是怎么和设备列表里那条记录对上的。 */
enum class DiscoveryMatchBy {
    /** 指纹相同：设备的真实身份，换 IP / 换端口都对得上。 */
    FINGERPRINT,

    /** 地址完全相同：同一个端点，不需要改。 */
    ADDRESS,

    /** 没指纹时的保守匹配：名字相同 + 同一 /24 网段 + 候选唯一。 */
    NAME_SUBNET,

    /** 没对上：列表里没有这台。 */
    NONE,
}

/** 一条扫描结果与设备列表的比对结论：[listedAddr] 是命中那条记录更新前的地址，与 [Discovered.addr] 不同就说明同一台设备换了地址。 */
data class DiscoveryMatch(
    val found: Discovered,
    val deviceId: String?,
    val by: DiscoveryMatchBy,
    val listedAddr: String?,
) {
    /** 设备列表里已经有这台（不管地址是否更新过）。 */
    val listed: Boolean get() = deviceId != null

    /** 命中了已有设备、但地址变了：这次扫描把卡片地址修好了。 */
    val resolvedAddr: String get() = preserveTransport(listedAddr, found.addr)
    val addrChanged: Boolean get() = listed && listedAddr != resolvedAddr
}

/** Discovery advertises host:port, not the already chosen TCP/QUIC transport. */
private fun preserveTransport(previous: String?, discovered: String): String {
    if (discovered.contains("://")) return discovered
    val scheme = previous?.substringBefore("://", "")?.lowercase()
    return if (scheme in listOf("quic", "udp", "tcp", "tls", "session")) "$scheme://$discovered" else discovered
}

/** 合并结果：更新后的完整设备列表 + 与输入同序的逐条结论（面板直接照着画）。 */
data class DiscoveryMerge(val devices: List<Device>, val matches: List<DiscoveryMatch>)

/** 把一轮扫描结果对到设备列表上，只比对不改列表；匹配顺序先严后宽：指纹 → 地址完全相同 → 名字 + 同 /24 + 候选唯一。
 *  信标不带指纹时只能保守匹配，宁可这次不更新地址也不把卡片指到别的机器；每轮里一条已有记录只被认领一次。 */
fun matchDiscovery(devices: List<Device>, found: List<Discovered>): List<DiscoveryMatch> {
    val claimed = HashSet<String>()
    val rows = ArrayList<DiscoveryMatch>(found.size)
    for (item in found) {
        var hit: Device? = null
        var by = DiscoveryMatchBy.NONE
        val fp = DeviceTrust.normalize(item.fp)
        if (fp.isNotEmpty()) {
            hit = devices.firstOrNull { it.id !in claimed && DeviceTrust.normalize(it.fingerprint) == fp }
            if (hit != null) by = DiscoveryMatchBy.FINGERPRINT
        }
        if (hit == null) {
            hit = devices.firstOrNull { it.id !in claimed && it.addr == item.addr }
            if (hit != null) by = DiscoveryMatchBy.ADDRESS
        }
        if (hit == null) {
            hit = nameSubnetCandidate(devices, item, claimed)
            if (hit != null) by = DiscoveryMatchBy.NAME_SUBNET
        }
        if (hit != null) claimed.add(hit.id)
        rows.add(
            DiscoveryMatch(
                found = item,
                deviceId = hit?.id,
                by = by,
                listedAddr = hit?.addr,
            )
        )
    }
    return rows
}

/** 没有指纹时的保守匹配：名字相同 + 同一 /24 + 候选唯一；不满足返回 null，让它以「新设备」出现，而不是猜一个地址把卡片改坏。 */
private fun nameSubnetCandidate(devices: List<Device>, item: Discovered, claimed: Set<String>): Device? {
    val name = item.name.trim()
    if (name.isEmpty()) return null
    val newHost = hostOf(item.addr)
    if (newHost.isEmpty()) return null
    val candidates = devices.filter { d ->
        d.id !in claimed &&
            // 用标题比对：用户改过的名字优先，其次对端自报的名字，最后才是地址。
            DeviceFormat.title(d).trim().equals(name, ignoreCase = true) &&
            // 标题等于地址 = 这条记录还没有真名字，按名字匹配等于按 IP 猜。
            DeviceFormat.title(d).trim() != d.addr &&
            sameSubnet24(hostOf(d.addr), newHost)
    }
    return candidates.singleOrNull()
}

/** 从 host:port / [v6]:port 里取主机部分；没有端口也原样返回，空串表示不可用。 */
internal fun hostOf(addr: String): String {
    val text = addr.trim()
    if (text.isEmpty()) return ""
    val colon = text.lastIndexOf(':')
    val host = if (colon > 0) text.substring(0, colon) else text
    return host.trim().trim('[', ']')
}

/** 两个主机是不是同一 /24 的 IPv4；保守到只认 IPv4——IPv6 前缀与主机名都要额外推断，对不上就按不同网段处理。 */
internal fun sameSubnet24(a: String, b: String): Boolean {
    val x = ipv4Parts(a) ?: return false
    val y = ipv4Parts(b) ?: return false
    return x[0] == y[0] && x[1] == y[1] && x[2] == y[2]
}

/** 点分十进制 IPv4 → 4 段数字；不是合法 IPv4 返回 null。 */
private fun ipv4Parts(host: String): IntArray? {
    val parts = host.split('.')
    if (parts.size != 4) return null
    val out = IntArray(4)
    for (i in 0..3) {
        val p = parts[i]
        if (p.isEmpty() || p.length > 3 || p.any { c -> c !in '0'..'9' }) return null
        val v = p.toIntOrNull() ?: return null
        if (v !in 0..255) return null
        out[i] = v
    }
    return out
}

/** 把扫描结果合并进设备列表（纯函数，不落盘）：[addNew] = false 只修已有设备的地址，用户点「连接」时才用 true 落库新设备。
 *  换地址不改名字与画质；新地址被另一张卡占着时让它让位——同一 host:port 不可能同时是两台设备。 */
fun mergeDiscovery(
    devices: List<Device>,
    found: List<Discovered>,
    addNew: Boolean = false,
    fps: Int = SessionDefaults.DEFAULTS.fps,
    kbps: Int = SessionDefaults.DEFAULTS.kbps,
    tls: Boolean = SessionDefaults.DEFAULTS.tls,
): DiscoveryMerge {
    val matches = matchDiscovery(devices, found)
    val out = ArrayList(devices)
    for (m in matches) {
        val id = m.deviceId
        if (id == null) {
            if (!addNew) continue
            out += Device(
                id = DeviceStore.newId(),
                name = m.found.name.ifBlank { m.found.addr },
                addr = m.found.addr,
                fps = SessionDefaults.clampFps(fps),
                kbps = SessionDefaults.clampKbps(kbps),
                tls = tls,
                pair = "",
                lastConnectedAt = 0L,
            )
            continue
        }
        val index = out.indexOfFirst { it.id == id }
        if (index < 0) continue
        val current = out[index]
        // 对端自报的名字跟着信标走：只动 peerName，用户自己起的 Device.name 一律不碰（见 DeviceFormat.title 的优先级）。
        val advertised = m.found.name.trim().take(DeviceStore.MAX_PEER_NAME)
        // 从来没命名过的卡片，名字就是当初的地址：地址一换 name != addr，DeviceFormat.title 会把旧地址当「用户起的名」压住新名字。
        // 所以指纹认领时清掉这类占位名（也认「名字等于本次命中前地址」与「名字形如地址」的半迁移状态），让标题回落到对端自报的名字。
        val placeholder = current.name.isBlank() ||
            current.name == current.addr ||
            (m.listedAddr != null && current.name == m.listedAddr) ||
            DeviceFormat.normalizeAddress(current.name) != null
        var next = current
        if (m.by == DiscoveryMatchBy.FINGERPRINT && advertised.isNotEmpty()) {
            if (placeholder) next = next.copy(name = "")
            if (next.peerName != advertised) next = next.copy(peerName = advertised)
        }
        if (current.addr != m.resolvedAddr) next = next.copy(addr = m.resolvedAddr)
        if (next != current) out[index] = next
        if (current.addr == m.resolvedAddr) continue
        val dup = out.indexOfFirst { it.id != id && it.addr == m.resolvedAddr }
        if (dup >= 0) out.removeAt(dup)
    }
    return DiscoveryMerge(devices = out, matches = matches)
}
