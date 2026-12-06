package com.vesper.data.thumbnail

import com.vesper.core.layout.ThumbPurpose

/**
 * 缩略图调度核心：请求合并、队列、像素预算、内存账本当量都在这里。
 *
 * 桌面 `ThumbnailService`（1,144 行）把调度与解码混在一起；Android 拆成两层：
 * 本类只负责**不可回退的调度语义**（合并、放弃、复活、预算、逐出），
 * 真正的解码（ImageDecoder / MediaMetadataRetriever）由平台层通过 [Decoder] 注入。
 * 这样调度语义能脱离 Android SDK 单测，而平台差异只影响解码实现。
 *
 * 与桌面逐条对齐的 6 条语义：
 *  ① 同一缓存键只解一次，多个订阅者共享结果（同键请求合并）；
 *  ② 出队时若无人订阅，**只复位 Scheduled**、不写终态、不摘除条目——稍后订阅能复活；
 *  ③ `Completed` / `Processing` / `Scheduled` 三个标志在同一把锁里复位，避免"又解一遍"；
 *  ④ 队满时进溢出缓冲，不丢请求、也不让 UI 线程阻塞；
 *  ⑤ 在途像素超预算就退让，单张超预算钳到预算独占跑；
 *  ⑥ 失败且无订阅者的条目立即摘除（否则滚动浏览会无限增长）。
 */
class ThumbnailScheduler(
    concurrency: Int = CacheLimits.CONCURRENCY,
    queueCapacity: Int = CacheLimits.QUEUE_CAPACITY,
    cacheLimitBytes: Long? = null,
    val ledger: MemoryLedger = MemoryLedger(),
    val pixelBudget: PixelBudget = PixelBudget(CacheLimits.PIXEL_BUDGET),
) {
    /** 解码入口。实现必须在后台线程工作；抛异常由调度器映射成明确状态。 */
    fun interface Decoder {
        fun decode(request: ThumbRequest): ThumbResult
    }

    /** 一次 [drainOnce] 的结局。 */
    enum class DrainKind {
        /** 队列空。 */
        IDLE,

        /** 已完成一次解码（成功或失败终态都在 [DrainOutcome.result]）。 */
        COMPLETED,

        /** 无订阅者，放弃本轮；条目仍可复活。 */
        ABANDONED,

        /** 已完成 / 已在被别的 worker 处理 / 并发位已满，本轮无事可做。 */
        SKIPPED,

        /** 像素预算不足，已放回队尾。 */
        DEFERRED,

        /** 已达并发上限，调用方应稍后再试。 */
        BUSY,
    }

    data class DrainOutcome(val kind: DrainKind, val result: ThumbResult? = null)

    val concurrency: Int = concurrency.coerceAtLeast(1)
    val queueCapacity: Int = queueCapacity.coerceAtLeast(1)

    private val lock = Any()
    private val entries = HashMap<String, Entry>()
    private val queue = ArrayDeque<Entry>()
    private val overflow = ArrayDeque<Entry>()

    /** 正在解码的 worker 数，用于并发上限。 */
    private var active = 0

    var cacheLimitBytes: Long = CacheLimits.normalizeLimit(cacheLimitBytes)
        private set

    val cacheTargetBytes: Long get() = CacheLimits.targetBytes(cacheLimitBytes)

    val usedBytes: Long get() = ledger.usedBytes

    val pendingCount: Int get() = synchronized(lock) { queue.size + overflow.size }

    val entryCount: Int get() = synchronized(lock) { entries.size }

    /** 运行期修改上限，立即返回新的清理目标水位。 */
    fun setCacheLimit(bytes: Long?): Long {
        cacheLimitBytes = CacheLimits.normalizeLimit(bytes)
        return cacheTargetBytes
    }

    fun tryGetInMemory(request: ThumbRequest): ThumbImage? {
        synchronized(lock) {
            val entry = entries[request.cacheKey] ?: return null
            val done = entry.completed ?: return null
            if (done.status == ThumbStatus.SUCCESS && done.image != null && !done.image.isDisposed) {
                ledger.touch(request.cacheKey)
                return done.image
            }
            return null
        }
    }

    /** 磁盘上是否已有该产物（只查存在，不解码）。由宿主注入的回调实现。 */
    fun existsOnDisk(request: ThumbRequest, probe: (String) -> Boolean): Boolean =
        probe(request.cacheKey)

    fun submit(request: ThumbRequest, onResult: (ThumbResult) -> Unit): Lease {
        val key = request.cacheKey
        var immediate: ThumbResult? = null
        var lease: Lease? = null

        synchronized(lock) {
            val entry = entries.getOrPut(key) { Entry(request) }
            val subscriber = Subscriber(onResult)

            val completed = entry.completed
            if (completed != null) {
                // 已完成：同步交付（在锁外调用回调，避免回调里再订阅造成死锁）。
                immediate = completed
            } else {
                entry.subscribers.add(subscriber)
                // **让被放弃的条目可以复活**：出队时若无人订阅只会复位 Scheduled，
                // 这里看到 false 就重新排队；少了这段，那张卡片会永远停在"生成中"。
                if (!entry.scheduled) {
                    entry.scheduled = true
                    enqueueLocked(entry)
                }
            }

            lease = object : Lease {
                override fun release() {
                    synchronized(lock) {
                        entry.subscribers.remove(subscriber)
                    }
                }
            }
        }

        // 回调必须在锁外：回调里可能再次 subscribe（同一个键），锁内调用会死锁。
        immediate?.let { safeInvoke(onResult, it) }
        return lease!!
    }

    /**
     * 同步取出并处理一个任务。生产侧由 [concurrency] 个 worker 循环调用；
     * 测试可手动驱动，完全确定。
     */
    fun drainOnce(decoder: Decoder): DrainOutcome {
        val entry: Entry

        synchronized(lock) {
            if (active >= concurrency) return DrainOutcome(DrainKind.BUSY)

            // 队列有空位时把溢出缓冲补进来，保持先进先出。
            while (queue.size < queueCapacity && overflow.isNotEmpty()) {
                queue.addLast(overflow.removeFirst())
            }

            if (queue.isEmpty()) return DrainOutcome(DrainKind.IDLE)

            entry = queue.removeFirst()

            if (entry.completed != null) {
                entry.scheduled = false
                return DrainOutcome(DrainKind.SKIPPED)
            }

            if (entry.subscribers.isEmpty()) {
                // 只复位，不写终态、不摘除（两条都踩过坑：写终态会污染成永久失败）。
                entry.scheduled = false
                entry.processing = false
                return DrainOutcome(DrainKind.ABANDONED)
            }

            if (entry.processing) {
                return DrainOutcome(DrainKind.SKIPPED)
            }

            entry.processing = true
            active++
        }

        val pixels = estimateDecodePixels(entry.request)
        val acquired = pixelBudget.tryAcquire(pixels)

        if (acquired == null) {
            synchronized(lock) {
                entry.processing = false
                active--
                queue.addLast(entry) // 退让：放回队尾，不丢请求
            }
            return DrainOutcome(DrainKind.DEFERRED)
        }

        val result = try {
            decoder.decode(entry.request)
        } catch (ex: Throwable) {
            ThumbResult(entry.request, ThumbStatus.FAILED, null, ex.message ?: ex::class.simpleName)
        } finally {
            pixelBudget.release(acquired)
        }

        val targets = synchronized(lock) {
            // **先置 Completed 再清 Processing**：反过来会留出一个空窗，
            // 重复 WorkItem 看到"没人解、也没完成"就又解一遍。
            entry.completed = result
            entry.scheduled = false
            entry.processing = false
            active--
            val copy = entry.subscribers.toList()
            entry.subscribers.clear()
            copy
        }

        if (result.isSuccess) {
            ledger.add(entry.request.cacheKey, result.image!!.byteSize)
        }

        for (subscriber in targets) {
            safeInvoke(subscriber.callback, result)
        }

        if (!result.isSuccess) {
            synchronized(lock) {
                if (entry.subscribers.isEmpty()) {
                    entries.remove(entry.request.cacheKey)
                }
            }
        }

        return DrainOutcome(DrainKind.COMPLETED, result)
    }

    /**
     * 按用途裁剪内存缓存：该用途驻留总量超过 [budgetBytes] 时按 LRU 逐出到预算内。
     *
     * 三条保护规则，缺一条就出问题：
     *   · [keepKey] 是正在显示的那一档，绝不逐出（逐了会闪一下再重解）；
     *   · 仍有订阅者的条目不逐出（可能正在解码或即将回调）；
     *   · 只逐指定用途（网格与详图各管各的，别互相踩）。
     *
     * @return 实际逐出的条目数与释放字节数。
     */
    fun trimPurpose(purpose: ThumbPurpose, keepKey: String?, budgetBytes: Long): TrimOutcome {
        if (budgetBytes <= 0) return TrimOutcome(0, 0)

        val totalSynchronized = synchronized(lock) {
            var total = 0L
            for (entry in entries.values) {
                if (entry.request.purpose != purpose) continue
                val image = entry.completed?.image ?: continue
                if (!image.isDisposed) total += image.byteSize
            }
            total
        }

        if (totalSynchronized <= budgetBytes) return TrimOutcome(0, 0)

        var total = totalSynchronized
        var evicted = 0
        var freed = 0L

        for (key in ledger.coldest(entries.size)) {
            if (total <= budgetBytes) break
            if (key == keepKey) continue

            synchronized(lock) {
                val entry = entries[key] ?: return@synchronized
                if (entry.request.purpose != purpose) return@synchronized
                if (entry.subscribers.isNotEmpty()) return@synchronized
                val image = entry.completed?.image ?: return@synchronized
                if (image.isDisposed) return@synchronized

                val bytes = image.byteSize
                image.dispose()
                ledger.remove(key)
                entries.remove(key)
                total -= bytes
                evicted++
                freed += bytes
            }
        }

        return TrimOutcome(evicted, freed)
    }

    data class TrimOutcome(val evicted: Int, val freedBytes: Long)

    /** 清空内存缓存（不影响磁盘）：只释放无订阅者的已完成条目。 */
    fun clearMemory(): Int {
        var cleared = 0
        synchronized(lock) {
            val iterator = entries.entries.iterator()
            while (iterator.hasNext()) {
                val (key, entry) = iterator.next()
                val image = entry.completed?.image ?: continue
                if (entry.subscribers.isNotEmpty()) continue
                if (image.isDisposed) continue
                image.dispose()
                ledger.remove(key)
                iterator.remove()
                cleared++
            }
        }
        return cleared
    }

    private fun enqueueLocked(entry: Entry) {
        if (queue.size < queueCapacity) {
            queue.addLast(entry)
        } else {
            // 队满：进溢出缓冲，由 [drainOnce] 补投。**不能丢**——丢了这张卡片永远空白。
            overflow.addLast(entry)
        }
    }

    private fun safeInvoke(callback: (ThumbResult) -> Unit, result: ThumbResult) {
        try {
            callback(result)
        } catch (_: Throwable) {
            // 单个订阅者回调抛异常不影响其他订阅者。
        }
    }

    private class Entry(val request: ThumbRequest) {
        val subscribers = ArrayList<Subscriber>()
        var scheduled = false
        var processing = false
        var completed: ThumbResult? = null
    }

    private class Subscriber(val callback: (ThumbResult) -> Unit)

    companion object {
        /**
         * 估算一次解码**实际要占**的像素：**按目标档位算，不按源图算**。
         *
         * 桌面修正过两次：直接返回源像素会让 300 MP 的图连最小档都判超预算
         * （一张都不给，卡片显示"图片过大"），也会让 140 MP 独占 1.4 亿、
         * 两张同时解必然撞预算。实际产物不会超过 edge²，故取 min(源像素, edge²)。
         */
        fun estimateDecodePixels(request: ThumbRequest): Long {
            val target = request.edge.toLong() * request.edge
            val w = request.sourceWidth
            val h = request.sourceHeight
            if (w != null && h != null && w > 0 && h > 0) {
                return minOf(w.toLong() * h, target)
            }
            // 尺寸未知（视频源常这样）：同样不外推，按目标档位算。
            return minOf(12_000_000L, target)
        }
    }
}