package com.hrafnspan.mobile

/** 会话页状态行里的传输状态（Rust orm_transfer_state 的一行文本）：格式 active|ok|name|sent|total|err|resume_from，第七段 resume_from 是 FileAccept 里对端报的「已有字节数」，>0 表示这次是断点续传；少第七段的老数据一律按 0 处理（不是解析失败），升级过程中不会把状态行变成空白。 */
data class TransferStatus(
    val active: Boolean,
    val ok: Boolean,
    val name: String,
    val sent: Long,
    val total: Long,
    val err: String,
    /** 本次续传跳过的字节数；0 = 从头传。 */
    val resumeFrom: Long,
) {
    /** 已传百分比（按已在路上的字节算，不是已确认字节——协议没有逐块确认）。 */
    val percent: Int
        get() = if (total <= 0L) 0 else ((sent.coerceAtLeast(0L) * 100L) / total).toInt().coerceIn(0, 100)

    /** 这一次是不是续传。 */
    val resumed: Boolean get() = resumeFrom > 0L

    /** 状态行追加的续传提示；不是续传就是空串。 */
    fun resumeLabel(): String =
        if (!resumed) "" else "  继续传输 " + percent + "%（已跳过 " + formatBytes(resumeFrom) + "）"

    companion object {
        /** 解析一行状态：名字里可能有竖线/换行，但 Rust 侧已替换成下划线，所以固定按 7 段拆；多出来的段（将来再加字段）忽略即可。 */
        @JvmStatic
        fun parse(line: String?): TransferStatus? {
            if (line.isNullOrBlank()) return null
            val p = line.split('|')
            if (p.size < 6) return null
            return TransferStatus(
                active = p[0] == "1",
                ok = p[1] == "1",
                name = p[2],
                sent = p[3].toLongOrNull() ?: return null,
                total = p[4].toLongOrNull() ?: return null,
                err = p[5],
                resumeFrom = if (p.size >= 7) (p[6].toLongOrNull() ?: 0L) else 0L,
            )
        }

        /** 人读的字节数：状态行空间有限，只留一位小数。 */
        @JvmStatic
        fun formatBytes(bytes: Long): String {
            if (bytes < 1024) return bytes.toString() + " B"
            val units = arrayOf("KB", "MB", "GB", "TB")
            var value = bytes.toDouble() / 1024.0
            var i = 0
            while (value >= 1024.0 && i < units.size - 1) {
                value /= 1024.0
                i++
            }
            return String.format("%.1f %s", value, units[i])
        }
    }
}
