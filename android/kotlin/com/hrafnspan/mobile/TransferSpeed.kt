package com.hrafnspan.mobile

/** 状态行上的传输速率文案：单独拎出来才能在 JVM 单测里跑——Activity 里的静态方法会连带加载 android.jar 的桩，而这几个阈值（1 MiB/s 换 MB、1 KiB/s 换 KB、再小就不显示）才是最该被测的东西。 */
object TransferSpeed {
    private const val MIB = 1048576.0
    private const val KIB = 1024.0

    /** [bytesPerSecond] 为每秒字节数（负数或不确定时传 0）；返回带两个前导空格的文案，太小或不可用时返回空串。 */
    @JvmStatic
    fun format(bytesPerSecond: Double): String {
        if (bytesPerSecond.isNaN() || bytesPerSecond < KIB) return ""
        return if (bytesPerSecond >= MIB) {
            "  " + String.format(java.util.Locale.US, "%.1f MB/s", bytesPerSecond / MIB)
        } else {
            "  " + String.format(java.util.Locale.US, "%.0f KB/s", bytesPerSecond / KIB)
        }
    }
}
