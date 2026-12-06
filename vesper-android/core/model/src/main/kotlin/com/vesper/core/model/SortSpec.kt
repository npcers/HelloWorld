package com.vesper.core.model

/** 排序字段。 */
enum class SortField {
    NAME,
    SIZE,
    MODIFIED,
    KIND,

    /**
     * 按**来源 = 按目录层级分组**，组内仍按名称。
     *
     * 与其它字段的本质区别：它必然是"分组"，不是完全排序。
     * 用户选它是想知道"这批图来自哪个文件夹"，所以组内要有序、
     * 组与组之间要有清楚界限（靠同源相邻体现）。
     */
    SOURCE,
}

/** 排序字段的合法范围。 */
object SortFields {
    /**
     * 最大的合法字段序号。**所有 clamp 都用它，不要写死 `0..3`。**
     * 桌面加"来源"时项目里有四处各写了一遍 `0, 3`，全漏了，
     * 表现是"选了来源还是跳到类型"。这类重复魔数必须收敛成一处。
     */
    val MAX_INDEX: Int = SortField.entries.maxOf { it.ordinal }

    /** 把任意整数夹到合法字段序号。 */
    fun clamp(index: Int): SortField =
        SortField.entries[index.coerceIn(0, MAX_INDEX)]
}

/**
 * 排序规则。相同主键时**一律按完整路径打破平局**，保证两次排序结果一致，
 * 否则 Shift 区间选和顶部锚点都会漂移。
 */
data class SortSpec(
    val field: SortField = SortField.NAME,
    val descending: Boolean = false,
) {
    /**
     * 返回排好序的新列表（**不修改入参**，与 UI 的"排序只改可见顺序"一致）。
     *
     * 结构固定为「主键 → 名称 → 完整路径」三级，任何字段都不越界使用别的维度：
     * 桌面踩过"按类型"实际变成"先按目录、再按类型"的坑（加来源时顺手把目录塞进了类型键），
     * 结果是同类型图片/视频被目录拆散，看起来像"类型排序没生效"。
     */
    fun apply(source: List<AssetEntry>): List<AssetEntry> {
        if (source.isEmpty()) return emptyList()

        // 主键比较器：降序只反转**主键这一级**，同键仍按名称升序（组内用户期待 1、2、3）。
        val primary: Comparator<AssetEntry> = when (field) {
            // **按来源是复合排序**：先按目录路径层级，组内再按文件名。
            // 组内用 displayName 而不是 path：同一来源里用户看的是文件名。
            SortField.SOURCE -> Comparator { a, b ->
                NaturalComparer.INSTANCE.compare(directoryKey(a), directoryKey(b))
            }

            // **类型也是复合排序**：kindKey 已把"大类序号 + 分隔符 + 格式后缀"编成一个键，
            // 大类不同时序号那一位决定先后，格式名插不进来。
            SortField.KIND -> Comparator { a, b -> kindKey(a).compareTo(kindKey(b)) }

            SortField.NAME -> Comparator { a, b ->
                NaturalComparer.INSTANCE.compare(a.displayName, b.displayName)
            }

            SortField.SIZE -> Comparator { a, b -> a.stamp.length.compareTo(b.stamp.length) }

            SortField.MODIFIED -> Comparator { a, b ->
                a.stamp.lastWriteUtcTicks.compareTo(b.stamp.lastWriteUtcTicks)
            }
        }

        val directed = if (descending) primary.reversed() else primary

        // 三级比较一次写完：主键 → 名称 → 完整路径。
        // 同键时按名称 —— 对大小/时间排序尤其重要：少了这一层，同尺寸那段的顺序
        // 全凭扫描顺序，看着像没排。最后按完整路径打破平局，保证两次排序结果一致，
        // 否则 Shift 区间选和锚点会漂。
        val comparator = Comparator<AssetEntry> { a, b ->
            val primaryResult = directed.compare(a, b)
            if (primaryResult != 0) {
                primaryResult
            } else {
                val nameResult = NaturalComparer.INSTANCE.compare(a.displayName, b.displayName)
                if (nameResult != 0) nameResult else a.path.compareTo(b.path, ignoreCase = true)
            }
        }

        return source.sortedWith(comparator)
    }

    companion object {
        val DEFAULT: SortSpec = SortSpec()
    }
}

/**
 * 类型排序的键：大类序号 + `\u0001` + 格式后缀；无后缀时用 `\uFFFF` 打头排最后。
 *
 * `\u0001` 是比任何可打印字符都小的控制符，它保证大类相同时比格式名、
 * 大类不同时序号那一位决定先后，格式名插不进来。
 */
internal fun kindKey(entry: AssetEntry): String {
    val suffix = entry.suffix
    if (suffix.isEmpty()) return "\uFFFF"
    return "${entry.kind.ordinal.toString().padStart(2, '0')}\u0001$suffix"
}

/**
 * 条目所在目录（绝对路径）。取不到时返回空串（归入"未分组"排最前）。
 * 用真实所在目录而不是 [AssetEntry.sourceRoot]：后者记录"哪次拖拽带进来的"，
 * 不是"文件现在在哪"；排序要的是后者。
 */
internal fun directoryKey(entry: AssetEntry): String {
    val idx = entry.path.lastIndexOf('/')
    val dir = if (idx > 0) entry.path.substring(0, idx) else ""
    return normalizeFolder(dir)
}

/**
 * 把目录路径规范化成"可排序、且父目录排在子目录之前"的键。
 *
 * **微妙之处**：直接拿路径做字符串比较不对。`D:/S` 与 `D:/S/A` 比较时前者是后者的前缀，
 * 字典序会把前者判为更小，看起来正合需要；但分隔符 `/`(47) 比字母 `A`(65) **小**吗？
 * 是小的——所以正斜杠下没问题。可 Windows 反斜杠（92）比字母**大**，
 * 一旦逐字符比到第 4 位，根目录会排到子目录后面。跨端路径两种分隔符都可能出现，
 * 所以不能靠原始字符，改为**按层级拆段**并给每段加 `\u0001` 前缀：
 *   `D:/S/A/sub` → `\u0001D/\u0001S/\u0001A/\u0001sub/`
 * 每段前补低位前缀，让"短的父路径"稳定排在"长的子路径"之前，同层目录仍按名字排。
 */
internal fun normalizeFolder(dir: String): String {
    if (dir.isEmpty()) return ""
    val parts = dir.split('/', '\\').filter { it.isNotEmpty() }
    val sb = StringBuilder(dir.length + parts.size * 2)
    for (part in parts) {
        sb.append('\u0001').append(part).append('/')
    }
    return sb.toString()
}

/**
 * 文件名的自然排序：连续数字按数值比较，使 2.jpg 排在 10.jpg 之前；
 * 非数字段按不区分大小写比较。
 *
 * 与桌面实现逐段对齐（数字段先比长度再比数字，避免 Long 溢出），
 * 因此对同一批名字两端得到完全相同的顺序。
 */
class NaturalComparer : Comparator<String> {

    override fun compare(x: String?, y: String?): Int {
        if (x === y) return 0
        if (x == null) return -1
        if (y == null) return 1

        var i = 0
        var j = 0

        while (i < x.length && j < y.length) {
            val cx = x[i]
            val cy = y[j]

            if (cx in '0'..'9' && cy in '0'..'9') {
                val startX = i
                val startY = j
                while (i < x.length && x[i] in '0'..'9') i++
                while (j < y.length && y[j] in '0'..'9') j++

                val numX = x.substring(startX, i).trimStart('0')
                val numY = y.substring(startY, j).trimStart('0')

                if (numX.length != numY.length) {
                    return numX.length - numY.length
                }
                val digits = numX.compareTo(numY)
                if (digits != 0) return digits
                continue
            }

            val lower = cx.lowercaseChar().compareTo(cy.lowercaseChar())
            if (lower != 0) return lower
            i++
            j++
        }

        return (x.length - i) - (y.length - j)
    }

    companion object {
        val INSTANCE: NaturalComparer = NaturalComparer()
    }
}