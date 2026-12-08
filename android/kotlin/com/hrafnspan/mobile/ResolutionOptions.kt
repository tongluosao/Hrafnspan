package com.hrafnspan.mobile

/** 分辨率候选列表：把「被控端真实枚举到的模式」与「本机常见档位」合成一条可直接渲染的清单。被控端枚举表只列它当前能直接切的模式（4K 屏常常只有一档），用户想切 1080p 省带宽时那一档不在表里，但可以新建虚拟屏来做——界面要说清这件事而不是干脆不给选。
 *  纯数据 + 纯函数：模式表解析放在这里（而不是 Compose 里），才能被 JVM 单测直接覆盖。 */
data class ResolutionChoice(
    /** 屏号（与 [SessionUi.selectedOutput] 同义），虚拟屏档位沿用当前屏号。 */
    val output: Int,
    val width: Int,
    val height: Int,
    val refresh: Int,
    /** true = 被控端枚举表里确实有这一档；false = 需要新建虚拟屏。 */
    val onHost: Boolean,
    /** 是不是被控端当前正在用的模式。 */
    val current: Boolean,
    val controllerNative: Boolean = false,
) {
    /** 给人看的写法：1920×1080@60（刷新率未知时不写 @）。 */
    val label: String
        get() = width.toString() + "×" + height + (if (refresh > 0) "@" + refresh else "")

    /** 行尾的补充说明：需要虚拟屏、或当前正在用。 */
    val note: String
        get() = when {
            current -> "正在使用"
            !onHost -> "将启用虚拟屏"
            else -> ""
        }

    companion object {
        /** 被控端未上报的档位由虚拟屏选出最高可用刷新率，只在被控端没提供同等分辨率时才补进列表。 */
        val PRESETS: List<Triple<Int, Int, Int>> = listOf(
            Triple(1280, 720, 0),
            Triple(1920, 1080, 0),
            Triple(2560, 1440, 0),
            Triple(3840, 2160, 0),
        )

        /** 解析原生层模式表（每行「屏号\t宽\t高\t刷新率\t是否当前」）。容错：一行里任何字段不是数字就跳过这一行——表是异步回来的，脏行只说明这一行不可用，不代表别的行不可用。 */
        fun parseModes(lines: List<String>): List<ResolutionChoice> {
            val out = ArrayList<ResolutionChoice>()
            for (line in lines) {
                if (line.isEmpty()) continue
                val p = line.split('	')
                if (p.size < 5) continue
                val output = p[0].trim().toIntOrNull() ?: continue
                val w = p[1].trim().toIntOrNull() ?: continue
                val h = p[2].trim().toIntOrNull() ?: continue
                val hz = p[3].trim().toIntOrNull() ?: 0
                if (w <= 0 || h <= 0) continue
                out.add(
                    ResolutionChoice(
                        output = output,
                        width = w,
                        height = h,
                        refresh = hz,
                        onHost = true,
                        current = p[4].trim() == "1",
                    )
                )
            }
            return out
        }

        /** 某一屏的可选项：先列被控端已有的（保持原生顺序），再补它没有的常用档位。去重按「宽×高」而不是「宽×高@刷新率」——用户关心的是分辨率档位，同一分辨率下的 59.94/60/144 并列只会让列表变长、选择变难。 */
        fun listFor(
            lines: List<String>, output: Int, nativeWidth: Int = 0, nativeHeight: Int = 0, nativeRefresh: Int = 0,
        ): List<ResolutionChoice> {
            val host = parseModes(lines).filter { it.output == output }
            val seen = HashSet<String>()
            val ordered = ArrayList<ResolutionChoice>()
            for (item in host) {
                val key = item.width.toString() + "x" + item.height
                if (seen.add(key)) {
                    ordered.add(item)
                } else {
                    val idx = ordered.indexOfFirst { it.width == item.width && it.height == item.height }
                    val previous = ordered[idx]
                    ordered[idx] = previous.copy(
                        refresh = maxOf(previous.refresh, item.refresh),
                        current = previous.current || item.current,
                    )
                }
            }
            val presets = if (nativeWidth in 320..16384 && nativeHeight in 320..16384)
                listOf(Triple(nativeWidth, nativeHeight, 0)) + PRESETS else PRESETS
            for (preset in presets) {
                val key = preset.first.toString() + "x" + preset.second
                if (key !in seen) {
                    seen.add(key)
                    ordered.add(
                        ResolutionChoice(
                            output = output,
                            width = preset.first,
                            height = preset.second,
                            refresh = preset.third,
                            onHost = false,
                            current = false,
                        )
                    )
                }
            }
            return ordered.map { choice ->
                if (choice.width != nativeWidth || choice.height != nativeHeight) choice
                else {
                    val refresh = if (nativeRefresh > 0) nativeRefresh else choice.refresh
                    val supported = host.any {
                        it.width == nativeWidth && it.height == nativeHeight && (refresh == 0 || it.refresh == refresh)
                    }
                    choice.copy(controllerNative = true, refresh = refresh, onHost = supported)
                }
            }
        }

        fun refreshRates(lines: List<String>, choice: ResolutionChoice): List<Int> =
            parseModes(lines).filter { it.output == choice.output && it.width == choice.width && it.height == choice.height }
                .map { it.refresh }.filter { it > 0 }.distinct().sortedDescending().ifEmpty { listOf(choice.refresh) }

        fun originalMode(lines: List<String>, output: Int): ResolutionChoice? {
            val originals = parseModes(lines).filter { it.current }
            return originals.firstOrNull { it.output == output } ?: originals.firstOrNull()
        }

        /** 当前模式的一句话描述（面板收起时显示在「分辨率」行右侧）；没有信息时返回空串。 */
        fun currentLabel(lines: List<String>, output: Int): String {
            val modes = parseModes(lines).filter { it.output == output }
            val current = modes.firstOrNull { it.current }
            if (current != null) return current.label
            return modes.firstOrNull()?.label ?: ""
        }
    }
}
