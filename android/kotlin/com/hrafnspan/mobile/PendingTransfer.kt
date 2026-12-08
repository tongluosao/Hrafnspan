package com.hrafnspan.mobile

/** 一次「没走完」的传输（上传中断、拉取中断都记这一份）：必须落盘，因为中断最常见的形式就是 App 被杀——内存里的队列早没了，用户回来只看到「什么都没发生」。
 *  字段与 [encode] 的顺序一一对应，改字段必须同步改 [encode]/[decode] 和单测，否则旧记录会在升级后被静默丢弃。 */
data class PendingTransfer(
    /** [KIND_FILE]、[KIND_DIR]、[KIND_PULL] 之一。 */
    val kind: String,
    /** 本机路径：上传是源文件（目录上传是 cache 里的树根），拉取是落盘路径。 */
    val localPath: String,
    /** 远端位置：上传是相对树根的父目录（空串=接收目录根），拉取是被控端上的绝对路径。 */
    val remoteDir: String,
    /** 文件名；目录上传时是整棵树的名字。 */
    val name: String,
    /** 已传字节（下载方向是已收字节）。 */
    val sent: Long,
    /** 总字节；拉取时在收到 FileStart 之前是 0（还不知道多大）。 */
    val total: Long,
    /** 最后一次更新的时间戳（毫秒），用来给提示排序、也用来判断记录是不是放太久了。 */
    val updatedAtMs: Long,
) {

    /** 是不是「从被控端拉下来」这一个方向。 */
    val isPull: Boolean get() = kind == KIND_PULL

    /** 提示卡片正文里的进度：「已发 12.3 MiB / 64.0 MiB」；拉取方向用「已收」而不是「已发」。 */
    fun progressText(): String {
        val verb = if (isPull) "已收" else "已发"
        return if (total <= 0L) {
            verb + " " + formatMiB(sent) + "（大小待确认）"
        } else {
            verb + " " + formatMiB(sent) + " / " + formatMiB(total)
        }
    }

    /** 类型的中文说法，给提示卡片用。 */
    fun kindLabel(): String = when (kind) {
        KIND_DIR -> "目录上传"
        KIND_PULL -> "下载"
        else -> "文件上传"
    }

    /** 还能不能接着传：只看本地那份还在不在、大小对不对——Rust 续传靠本地文件从头读，大小变了说明内容换了，拿旧偏移去续会把对端写成两份拼起来。 */
    fun localStillValid(): Boolean {
        if (isPull) return true
        val f = java.io.File(localPath)
        if (!f.exists()) return false
        if (kind == KIND_DIR) return f.isDirectory
        return f.isFile && (total <= 0L || f.length() == total)
    }

    /** 一行序列化结果；换行/竖线都会被转义，所以多条记录可以按行拼在一起。 */
    fun encode(): String = listOf(
        FORMAT_VERSION.toString(),
        kind,
        localPath,
        remoteDir,
        name,
        sent.toString(),
        total.toString(),
        updatedAtMs.toString(),
    ).joinToString("|") { escape(it) }

    companion object {
        /** 记录格式版本；将来改字段就升这个数，旧记录按「不认识」丢弃而不是乱解析。 */
        private const val FORMAT_VERSION = 1

        /** 单文件上传（FileStart）。 */
        const val KIND_FILE = "file"

        /** 目录上传里的一棵树（重新枚举 cache 里的树根再发，已收的文件由对端跳过）。 */
        const val KIND_DIR = "dir"

        /** 从被控端拉取（FileStart 反向推送）。 */
        const val KIND_PULL = "pull"

        /** 只留最近这么多条：再多的「上次没传完」也没人会一条条点完。 */
        const val MAX_RECORDS = 20

        /** 把竖线/反斜杠/换行转义掉，保证一条记录永远是一行、且能被拆回来。 */
        private fun escape(raw: String): String {
            val sb = StringBuilder(raw.length + 8)
            for (c in raw) {
                when (c) {
                    '\\' -> sb.append("\\\\")
                    '|' -> sb.append("\\p")
                    '\n' -> sb.append("\\n")
                    '\r' -> sb.append("\\r")
                    else -> sb.append(c)
                }
            }
            return sb.toString()
        }

        private fun unescape(raw: String): String {
            val sb = StringBuilder(raw.length)
            var i = 0
            while (i < raw.length) {
                val c = raw[i]
                if (c != '\\' || i + 1 >= raw.length) {
                    sb.append(c)
                    i++
                    continue
                }
                when (raw[i + 1]) {
                    '\\' -> sb.append('\\')
                    'p' -> sb.append('|')
                    'n' -> sb.append('\n')
                    'r' -> sb.append('\r')
                    // 不认识的转义按原样保留：宁可多一个反斜杠，也不要把路径吃掉一段。
                    else -> {
                        sb.append(c)
                        sb.append(raw[i + 1])
                    }
                }
                i += 2
            }
            return sb.toString()
        }

        /** 解析一行；格式不认识/数字坏了返回 null（调用方跳过这一条，其余记录照常可用）。 */
        @JvmStatic
        fun decode(line: String?): PendingTransfer? {
            if (line.isNullOrBlank()) return null
            val p = line.split('|')
            if (p.size != 8) return null
            if (p[0].toIntOrNull() != FORMAT_VERSION) return null
            return PendingTransfer(
                kind = unescape(p[1]),
                localPath = unescape(p[2]),
                remoteDir = unescape(p[3]),
                name = unescape(p[4]),
                sent = p[5].toLongOrNull() ?: return null,
                total = p[6].toLongOrNull() ?: return null,
                updatedAtMs = p[7].toLongOrNull() ?: return null,
            )
        }

        /** 多条记录拼成一个字符串：一条一行，坏行丢掉不影响其它条。 */
        @JvmStatic
        fun decodeAll(text: String?): List<PendingTransfer> {
            if (text.isNullOrBlank()) return emptyList()
            val out = ArrayList<PendingTransfer>()
            for (line in text.split('\n')) {
                decode(line)?.let { out.add(it) }
            }
            return out.sortedByDescending { it.updatedAtMs }
        }

        @JvmStatic
        fun encodeAll(items: List<PendingTransfer>): String =
            items.sortedByDescending { it.updatedAtMs }.take(MAX_RECORDS).joinToString("\n") { it.encode() }

        /** 人读的 MiB：提示卡片上写「12.3 MiB / 64.0 MiB」，和验收预期一致。 */
        @JvmStatic
        fun formatMiB(bytes: Long): String {
            val v = bytes.coerceAtLeast(0L).toDouble() / 1048576.0
            return String.format(java.util.Locale.US, "%.1f MiB", v)
        }
    }
}

/** 未完成任务在 SharedPreferences 的存取：只占一个键 [KEY]，整表是一个字符串。
 *  SharedPreferences 的键值对没有顺序，一个字符串才能保证「按时间倒序、最多 [PendingTransfer.MAX_RECORDS] 条」在任何一次写入后都成立；逻辑全走 [PrefsStore] 以便 JVM 单测。 */
class PendingTransferStore @JvmOverloads constructor(
    private val prefs: PrefsStore,
    private val now: () -> Long = { System.currentTimeMillis() },
) {

    /** 全部未完成记录，新的在前。 */
    fun list(): List<PendingTransfer> = PendingTransfer.decodeAll(prefs.getString(KEY, ""))

    /** 条数；状态行上的「上次未完成 N 个」就是它。 */
    fun count(): Int = list().size

    /** 记一条「正在进行」：同一份传输重复调用是覆盖不是新增，身份由（类型、本地路径、远端目录、文件名）决定，这样每秒更新进度不会堆记录。 */
    fun begin(kind: String, localPath: String, remoteDir: String, name: String, total: Long): PendingTransfer {
        val t = PendingTransfer(kind, localPath, remoteDir, name, 0L, total, now())
        save(t)
        return t
    }

    /** 更新进度/总大小，返回写回后的新对象（调用方拿它替换手里的引用）。 */
    fun update(t: PendingTransfer, sent: Long, total: Long): PendingTransfer {
        val next = t.copy(
            sent = sent.coerceAtLeast(0L),
            total = if (total > 0L) total else t.total,
            updatedAtMs = now(),
        )
        save(next)
        return next
    }

    /** 拉取进度：文件名与本地路径要等对端 FileStart 到了才知道，所以单独一个入口；名字变了算同一次传输（旧身份删掉、新身份写入）。 */
    fun updatePull(t: PendingTransfer, name: String, localPath: String, sent: Long, total: Long): PendingTransfer {
        val next = t.copy(
            name = name.ifEmpty { t.name },
            localPath = if (localPath.isEmpty()) t.localPath else localPath,
            sent = sent.coerceAtLeast(0L),
            total = if (total > 0L) total else t.total,
            updatedAtMs = now(),
        )
        replace(t, next)
        return next
    }

    /** 用新内容替换旧记录：身份（类型/本地路径/远端目录/文件名）可能已经变了。 */
    fun replace(old: PendingTransfer, next: PendingTransfer) {
        val kept = list().filterNot { sameTransfer(it, old) || sameTransfer(it, next) }
        write(kept + next)
    }

    /** 传完/放弃：把这一条删掉。为了兼容老记录，按身份删所有匹配项。 */
    fun remove(t: PendingTransfer) {
        val kept = list().filterNot { sameTransfer(it, t) }
        write(kept)
    }

    /** 清空全部（用户点「放弃」会把当前这条删掉，这里是全部清掉的入口）。 */
    fun clear() {
        prefs.remove(KEY)
    }

    /** 存一条：先按身份替换，再按时间保留最新的若干条。 */
    fun save(t: PendingTransfer) {
        val kept = list().filterNot { sameTransfer(it, t) }
        write(kept + t)
    }

    private fun write(items: List<PendingTransfer>) {
        if (items.isEmpty()) {
            prefs.remove(KEY)
            return
        }
        prefs.putString(KEY, PendingTransfer.encodeAll(items))
    }

    /** 同一次传输的身份：类型 + 本地路径 + 远端目录 + 文件名。 */
    private fun sameTransfer(a: PendingTransfer, b: PendingTransfer): Boolean =
        a.kind == b.kind && a.localPath == b.localPath && a.remoteDir == b.remoteDir && a.name == b.name

    companion object {
        /** SharedPreferences 里的唯一键。 */
        const val KEY = "pending.transfers"
    }
}
