package com.vesper.data.thumbnail

/** 缓存里的一个文件条目（修剪决策的最小输入）。 */
data class CacheFile(
    val name: String,
    val bytes: Long,
    /** 最近访问时间（毫秒）。缺失时按 0 处理（最久未用，最先删）。 */
    val lastUsedMillis: Long,
)

/** 一次修剪的决定。 */
data class TrimPlan(
    val remove: List<String>,
    val remainingBytes: Long,
    val removedBytes: Long,
) {
    val isEmpty: Boolean get() = remove.isEmpty()
}

/**
 * 磁盘缓存修剪规则（纯函数，便于单测与对拍）。
 *
 * 两级水位：**越过上限才清理，清理到目标水位停下**。
 * 只设一个阈值会抖动——刚过线就清、清完立刻又过线，每次清都要重解，反而更慢。
 *
 * 三条附加规则（来自桌面 `ThumbnailCache.EnforceLimit` 的实际行为）：
 *   · 按最近访问时间升序删除（最久未用先走）；
 *   · 目标水位至少为 0，且不超过上限（外部传入离谱值时夹住）；
 *   · 不删"正在写的临时文件"（`.part` 前缀），它们在下次检查时自然计入。
 */
object CacheTrimPolicy {

    /**
     * @param files 当前缓存文件清单。
     * @param limitBytes 上限；总量**不超过**它时一个都不删。
     * @param targetBytes 目标水位；开始清理后削到这个值以下。
     */
    fun plan(files: List<CacheFile>, limitBytes: Long, targetBytes: Long = CacheLimits.targetBytes(limitBytes)): TrimPlan {
        val total = files.sumOf { it.bytes }
        if (total <= limitBytes || files.isEmpty()) {
            return TrimPlan(emptyList(), total, 0)
        }

        val target = targetBytes.coerceIn(0, limitBytes)
        val remove = ArrayList<String>()
        var remaining = total

        for (file in files
            .filterNot { it.name.startsWith(".") || it.name.endsWith(".part") }
            .sortedWith(compareBy({ it.lastUsedMillis }, { it.name }))) {
            if (remaining <= target) break
            remove.add(file.name)
            remaining -= file.bytes
        }

        return TrimPlan(remove, remaining, total - remaining)
    }

    /**
     * 写入路径上的检查节流：每 [CacheLimits.CHECK_EVERY_WRITES] 次写入才允许检查一次。
     *
     * 用一个纯函数表达，避免把计数器散落在调度器里：
     * 调用方持有返回值，下一次传入即可。返回 `true` 表示"这次该检查了"。
     */
    fun shouldCheck(writesSinceCheck: Int): Boolean =
        writesSinceCheck >= CacheLimits.CHECK_EVERY_WRITES
}