package com.vesper.data.thumbnail

/**
 * 磁盘缓存的容量策略。
 *
 * 为什么需要上限：缓存按访问不断累积，没有天花板就会一路吃到几十 GB，
 * 而用户完全不知道——他只会觉得"这软件越用越占地方"。
 *
 * 分「上限」与「目标」两级：越过上限才清理，清理到目标水位停下。
 * 只设一个阈值会导致"刚过线就清、清完立刻又过线"的抖动，每清一次都要重新解码。
 *
 * Android 差异：手机可用空间远小于桌面，默认上限下调到 **512 MB**
 * （桌面 2 GB）；下限 100 MB 与上限 100 GB 沿用，因为极端值都要夹回区间。
 */
object CacheLimits {

    /** 默认上限：512 MB（桌面为 2 GB，手机存储更紧）。 */
    const val MAX_BYTES: Long = 512L * 1024 * 1024

    /** 用户可设的下限：100 MB。再小只放得下约两千张，刚生成到后面就开始清前面的。 */
    const val MIN_BYTES: Long = 100L * 1024 * 1024

    /** 用户可设的上限：100 GB。再高的收益远小于占盘代价。 */
    const val ABSOLUTE_MAX_BYTES: Long = 100L * 1024 * 1024 * 1024

    /** 清理目标水位：上限的 85%。 */
    const val TARGET_RATIO: Double = 0.85

    /** 每写入多少张触发一次容量检查。写入路径上只做计数，不枚举目录。 */
    const val CHECK_EVERY_WRITES: Int = 256

    /** 灯箱详图的内存预算：600 MB（桌面同值，按 2 GB 堆的机器定；Android 侧由宿主按堆大小调）。 */
    const val DETAIL_MEMORY_BUDGET_BYTES: Long = 600L * 1024 * 1024

    /** 网格缩略图的内存预算：256 MB。网格条目多、单张字节小，给太多会挤掉详图。 */
    const val GRID_MEMORY_BUDGET_BYTES: Long = 256L * 1024 * 1024

    /** 默认在途解码像素预算：2.4 亿（桌面同值）。 */
    const val PIXEL_BUDGET: Long = 240_000_000L

    /** 默认并发解码位：4。 */
    const val CONCURRENCY: Int = 4

    /** 默认队列容量：512。 */
    const val QUEUE_CAPACITY: Int = 512

    /**
     * 把外部传入的上限夹进允许区间。
     * 不拒绝启动：设置被手改成离谱值时，夹回区间比"打不开"好。
     */
    fun normalizeLimit(value: Long?): Long =
        (value ?: MAX_BYTES).coerceIn(MIN_BYTES, ABSOLUTE_MAX_BYTES)

    /** 给定上限对应的清理目标水位。 */
    fun targetBytes(limitBytes: Long): Long = (limitBytes * TARGET_RATIO).toLong()
}