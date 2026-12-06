package com.vesper.core.model.media

/**
 * 视频 seek 的**累积与合并**逻辑（纯计算，不碰 UI、不碰播放器）。
 *
 * ## 为什么需要它
 *
 * 桌面实测：4K 视频每次 seek 有约 1 秒固定重建成本（解码器重置、GOP 索引重建、
 * DXVA 会话重建），且与目标位置无关。于是"连按 5 次 →"的真实代价是 5 秒，
 * 而中间 4 次的结果用户根本来不及看。本类负责三件事：
 *   1. **累积**：连按时把位移记在账上，而不是立刻发出去；
 *   2. **夹紧**：累积结果始终落在 [0, 时长] 内，避免越界漂移；
 *   3. **合并**：窗口结束时只发**一个**目标位置 = 起点 + 全部累积。
 *
 * 为什么累积而不是"最后一次的位移"：用户按 5 次 → 意图是"前进 25 秒"，
 * 只取最后一次的 5 秒等于吞掉 20 秒，用户会觉得"按了没反应"。
 *
 * 为什么不含 Timer：谁决定"何时算一次窗口结束"是宿主的事（生产用协程 delay，
 * 测试可手动调用），这样这里的逻辑能在没有 UI 线程的单测里直接验证。
 *
 * **Android 调参**：ExoPlayer 的 seek 成本远低于 Media Foundation，
 * 窗口可降到 150–200 ms，但**保留累积语义**（否则连按仍会排队卡顿）。
 */
class SeekAccumulator(val windowMs: Long = DEFAULT_WINDOW_MS) {

    private var anchorMs: Long = 0
    private var pendingMs: Long = 0
    private var hasAnchor: Boolean = false

    /** 是否有累积中的请求尚未发出。 */
    val hasPending: Boolean get() = hasAnchor

    /** 累积中的目标位置（ms）。无累积时为 0。 */
    val pendingTargetMs: Long get() = anchorMs + pendingMs

    /**
     * 记一次位移。第一次调用时以 [currentMs] 为基准，后续调用在同一次窗口内累加。
     */
    fun add(currentMs: Long, deltaMs: Long, durationMs: Long) {
        val anchor = if (hasAnchor) anchorMs else currentMs
        val pending = (if (hasAnchor) pendingMs else 0L) + deltaMs

        hasAnchor = true
        anchorMs = anchor
        pendingMs = clamp(anchor + pending, durationMs) - anchor
    }

    /** 记一次绝对目标（进度条拖动、点击轨道）。它会**重置**累积基准。 */
    fun setTo(targetMs: Long, durationMs: Long) {
        anchorMs = clamp(targetMs, durationMs)
        pendingMs = 0
        hasAnchor = true
    }

    /**
     * 取出并清空累积结果。返回值可能等于 [currentMs]（累积被夹紧到边界），
     * 调用方据此决定是否真的发 seek。
     */
    fun tryTake(currentMs: Long): Long? {
        if (!hasAnchor) return null
        val target = anchorMs + pendingMs
        reset()
        // 与当前播放位置相同就没有必要 seek（省掉一次固定成本）。
        return if (target == currentMs) null else target
    }

    /** 丢弃累积（切图、关闭、播放结束都要调）。 */
    fun reset() {
        anchorMs = 0
        pendingMs = 0
        hasAnchor = false
    }

    private fun clamp(value: Long, durationMs: Long): Long {
        if (value < 0) return 0
        // 时长未知（流式来源）时不设上界，否则一切都被夹到 0。
        if (durationMs > 0 && value > durationMs) return durationMs
        return value
    }

    companion object {
        /** 合并窗口。短于它 → 用户的连按被视作一次操作。 */
        const val DEFAULT_WINDOW_MS: Long = 350L

        /** Android 建议值：ExoPlayer seek 更快，窗口可缩到 150–200 ms。 */
        const val ANDROID_WINDOW_MS: Long = 180L
    }
}