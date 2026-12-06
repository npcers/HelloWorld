package com.vesper.data.thumbnail

import java.util.concurrent.TimeUnit
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock

/**
 * 在途解码像素预算。
 *
 * **超预算时在这里等，而不是直接拒绝**：拒绝会让 300 MP 的图连最小档都显示不出来。
 *
 * **单张超过总预算时钳到预算**（它必须独占跑，否则永远排不上）：
 * 调用方拿到的是实际记账值，释放时必须原样传回。
 *
 * 与桌面对照：桌面用 `Monitor.Wait(_pixelGate, 100)` 定时醒来以响应取消；
 * 这里用 [ReentrantLock] + `Condition.awaitNanos`，同样每 100 ms 醒一次检查中断，
 * 并且提供**非阻塞** [tryAcquire] 给"可退让"的调度路径（拿不到就把它放回队尾）。
 */
class PixelBudget(budget: Long) {

    /**
     * 与桌面 `Math.Max(1_000_000, pixelBudget)` 同口径：过小的值**抬到下限**，
     * 不拒绝构造。理由与缓存上限一致——配置被手改成离谱值时，夹回区间比"打不开"好。
     */
    val budget: Long = budget.coerceAtLeast(1_000_000L)

    private val lock = ReentrantLock()
    private val available = lock.newCondition()
    private var inflight = 0L

    val inflightPixels: Long get() = lock.withLock { inflight }

    /**
     * 非阻塞申请。返回实际记账像素数；名额不足返回 null（调用方自行退让）。
     */
    fun tryAcquire(pixels: Long): Long? {
        val need = pixels.coerceIn(1, budget)
        lock.withLock {
            if (inflight + need > budget) return null
            inflight += need
            return need
        }
    }

    /**
     * 阻塞申请，最多等待 [timeoutMs]。
     *
     * 返回记账像素数；超时或被中断返回 null。wait 循环以 100 ms 为粒度，
     * 与桌面 `Monitor.Wait(…, 100)` 的醒来看齐。
     */
    fun acquire(pixels: Long, timeoutMs: Long = 15_000L): Long? {
        val need = pixels.coerceIn(1, budget)
        val deadline = System.nanoTime() + timeoutMs * 1_000_000L
        lock.withLock {
            while (inflight + need > budget) {
                val remain = deadline - System.nanoTime()
                if (remain <= 0) return null
                try {
                    available.await(minOf(remain, 100_000_000L), TimeUnit.NANOSECONDS)
                } catch (_: InterruptedException) {
                    Thread.currentThread().interrupt()
                    return null
                }
            }
            inflight += need
            return need
        }
    }

    fun release(pixels: Long) {
        lock.withLock {
            inflight -= pixels
            if (inflight < 0) inflight = 0
            available.signalAll()
        }
    }
}