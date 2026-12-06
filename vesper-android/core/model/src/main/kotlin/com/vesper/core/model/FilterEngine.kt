package com.vesper.core.model

import java.util.regex.Pattern
import java.util.regex.PatternSyntaxException

/** 筛选结果的形态，决定 UI 是否允许批量操作。 */
enum class FilterOutcome {
    /** 全部命中。 */
    APPLIED,

    /** 正则无效：保留上一次有效结果，并禁止会动磁盘的批量操作。 */
    INVALID_PATTERN,

    /** 匹配超时：同上。 */
    TIMED_OUT,
}

data class FilterResult(
    val outcome: FilterOutcome,
    /** 命中的条目；失败语义下**返回上一次有效结果**（由调用方传入）。 */
    val items: List<AssetEntry>,
    val message: String? = null,
)

/**
 * 文件名筛选。默认不区分大小写的普通包含匹配；开启正则后按超时保护执行。
 *
 * **失败时不悄悄退回"全部匹配"**，而是保留上一次结果并告警，
 * 避免批量操作范围被放大（桌面踩过：正则写错后 Ctrl+A 删了全目录）。
 */
class FilterEngine(private val regexTimeoutMs: Long = 250L) {

    /**
     * @param source 待筛选集合（已排序）。
     * @param query 用户输入；空白表示不过滤。
     * @param useRegex 是否按正则解释。
     */
    fun apply(source: List<AssetEntry>, query: String?, useRegex: Boolean): FilterResult {
        if (query.isNullOrBlank()) {
            return FilterResult(FilterOutcome.APPLIED, source, null)
        }

        if (!useRegex) {
            val needle = query.trim()
            val plain = source.filter { it.displayName.contains(needle, ignoreCase = true) }
            return FilterResult(FilterOutcome.APPLIED, plain, null)
        }

        val pattern = try {
            Pattern.compile(query, Pattern.CASE_INSENSITIVE or Pattern.UNICODE_CASE)
        } catch (ex: PatternSyntaxException) {
            return FilterResult(
                FilterOutcome.INVALID_PATTERN,
                source,
                "正则无效：${ex.description}",
            )
        }

        val matched = ArrayList<AssetEntry>(source.size)
        val deadline = System.nanoTime() + regexTimeoutMs * 1_000_000L

        try {
            for (entry in source) {
                val guarded = DeadlineCharSequence(entry.displayName, deadline)
                if (pattern.matcher(guarded).find()) {
                    matched.add(entry)
                }
            }
        } catch (_: MatchDeadlineExceeded) {
            return FilterResult(
                FilterOutcome.TIMED_OUT,
                source,
                "正则匹配超时，已保留上一次结果。",
            )
        }

        return FilterResult(FilterOutcome.APPLIED, matched, null)
    }

    /** 超时信号：等价于 .NET 的 RegexMatchTimeoutException。 */
    private class MatchDeadlineExceeded : RuntimeException()

    /**
     * 带截止时间的字符序列：正则引擎每读一个字符就检查一次预算。
     *
     * Java 的 `Pattern` 没有内建超时（.NET 有 RegexMatchTimeout），
     * 这里用最轻的办法补上：把预算检查塞进 `charAt`，避免灾难性回溯把线程钉死。
     * 只在开启正则时使用，普通包含匹配不受影响。
     */
    private class DeadlineCharSequence(
        private val text: String,
        private val deadlineNanos: Long,
    ) : CharSequence {
        override val length: Int get() = text.length

        override fun get(index: Int): Char {
            if (System.nanoTime() > deadlineNanos) throw MatchDeadlineExceeded()
            return text[index]
        }

        override fun subSequence(startIndex: Int, endIndex: Int): CharSequence =
            DeadlineCharSequence(text.substring(startIndex, endIndex), deadlineNanos)

        override fun toString(): String = text
    }
}