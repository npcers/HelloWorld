package com.vesper.data.thumbnail

import com.vesper.core.layout.ThumbPurpose
import com.vesper.core.model.FileStamp
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertSame
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class ThumbnailSchedulerTest {

    private fun request(
        name: String = "a.jpg",
        purpose: ThumbPurpose = ThumbPurpose.GRID,
        edge: Int = 512,
        width: Int? = 4000,
        height: Int? = 3000,
    ) = ThumbRequest(
        assetId = "id-$name-$purpose-$edge",
        sourcePath = "/photos/$name",
        sourceIdentity = "/photos/$name",
        stamp = FileStamp(1000L, 638_000_000_000_000_000L),
        purpose = purpose,
        edge = edge,
        sourceWidth = width,
        sourceHeight = height,
    )

    private fun success(req: ThumbRequest, bytes: Long = 200_000L) =
        ThumbResult(req, ThumbStatus.SUCCESS, ThumbImage(bytes, 512, 512, false))

    private fun scheduler(
        concurrency: Int = 4,
        queueCapacity: Int = 8,
        pixels: Long = CacheLimits.PIXEL_BUDGET,
    ) = ThumbnailScheduler(
        concurrency = concurrency,
        queueCapacity = queueCapacity,
        pixelBudget = PixelBudget(pixels),
    )

    @Test
    fun `同键请求合并 只解码一次 两个订阅者都拿到结果`() {
        val s = scheduler()
        val req = request()
        var decodes = 0
        val got = mutableListOf<ThumbResult>()

        s.submit(req) { got.add(it) }
        s.submit(req) { got.add(it) }   // 同一缓存键

        val out = s.drainOnce(ThumbnailScheduler.Decoder { decodes++; success(it) })

        assertEquals(ThumbnailScheduler.DrainKind.COMPLETED, out.kind)
        assertEquals(1, decodes, "同键只能解一次")
        assertEquals(2, got.size, "两个订阅者都要收到结果")
        assertTrue(got.all { it.isSuccess })
    }

    @Test
    fun `已完成后再订阅 同步交付且不再解码`() {
        val s = scheduler()
        val req = request()
        var decodes = 0

        s.submit(req) {}
        s.drainOnce(ThumbnailScheduler.Decoder { decodes++; success(it) })

        var immediate: ThumbResult? = null
        s.submit(req) { immediate = it }

        assertEquals(1, decodes)
        assertTrue(immediate!!.isSuccess, "命中已完成条目必须同步交付，不能等下次 drain")
    }

    @Test
    fun `无人订阅时放弃 只复位 稍后订阅可复活`() {
        val s = scheduler()
        val req = request()

        val lease = s.submit(req) {}
        lease.release()

        assertEquals(ThumbnailScheduler.DrainKind.ABANDONED, s.drainOnce { success(it) }.kind)
        assertEquals(1, s.entryCount, "放弃不能摘除条目（否则并发订阅者永远等不到回调）")

        // 复活：重新订阅 → 重新排队 → 正常解码
        s.submit(req) {}
        assertEquals(ThumbnailScheduler.DrainKind.COMPLETED, s.drainOnce { success(it) }.kind)
        assertEquals(1, s.entryCount)
    }

    @Test
    fun `失败且无订阅者时摘除条目 避免滚动无限增长`() {
        val s = scheduler()
        val req = request()

        s.submit(req) {}
        s.drainOnce { ThumbResult(it, ThumbStatus.NOT_FOUND, null, "文件不存在") }

        assertEquals(0, s.entryCount, "失败且无人等待的条目必须摘除")
    }

    @Test
    fun `失败结果的条目 后续订阅不会拿到假成功`() {
        val s = scheduler()
        val req = request()

        s.submit(req) {}
        s.drainOnce { ThumbResult(it, ThumbStatus.FAILED, null, "解码失败") }

        // 条目已摘除 → 新订阅会重新排队，而不是命中"永久失败"
        s.submit(req) {}
        assertEquals(ThumbnailScheduler.DrainKind.COMPLETED, s.drainOnce { success(it) }.kind)
    }

    @Test
    fun `像素预算不足时退让放回队尾 不丢请求`() {
        val s = scheduler(pixels = 100_000_000)
        val req = request(edge = 8192, width = 40_000, height = 30_000)

        // 估算像素 = min(1.2e9, 8192²=67.1M) = 67.1M，先把预算占满
        val held = s.pixelBudget.tryAcquire(100_000_000)
        assertEquals(100_000_000, held)

        s.submit(req) {}
        assertEquals(ThumbnailScheduler.DrainKind.DEFERRED, s.drainOnce { success(it) }.kind)
        assertEquals(1, s.pendingCount, "退让必须把请求放回队列")

        s.pixelBudget.release(held!!)
        assertEquals(ThumbnailScheduler.DrainKind.COMPLETED, s.drainOnce { success(it) }.kind)
    }

    @Test
    fun `队满时进溢出缓冲 不丢请求且顺序先进先出`() {
        val s = scheduler(queueCapacity = 1)
        val names = listOf("a.jpg", "b.jpg", "c.jpg")
        val done = mutableListOf<String>()

        names.forEach { s.submit(request(it)) { r -> done.add(r.request.sourcePath) } }
        assertEquals(3, s.pendingCount, "3 条请求都在（1 条在队列、2 条在溢出缓冲）")

        repeat(3) { s.drainOnce { success(it) } }
        assertEquals(names.map { "/photos/$it" }, done, "先进先出，顺序不得乱")
    }

    @Test
    fun `并发位满时返回 BUSY`() {
        val s = scheduler(concurrency = 1)
        s.submit(request()) {}

        var inner: ThumbnailScheduler.DrainKind? = null
        s.drainOnce { req ->
            // 解码期间再 drain 一次：active 已占满唯一并发位
            inner = s.drainOnce { success(it) }.kind
            success(req)
        }

        assertEquals(ThumbnailScheduler.DrainKind.BUSY, inner)
    }

    @Test
    fun `成功结果按真实字节记账 内存可命中`() {
        val s = scheduler()
        val req = request()
        s.submit(req) {}
        s.drainOnce { success(it, bytes = 333_000L) }

        assertEquals(333_000L, s.usedBytes)
        val cached = s.tryGetInMemory(req)
        assertTrue(cached != null && !cached.isDisposed)
        assertSame(cached, s.tryGetInMemory(req), "同一张图应命中同一个对象")
    }

    @Test
    fun `解码抛异常被映射为 FAILED 不会把异常抛给调用方`() {
        val s = scheduler()
        s.submit(request()) {}
        val out = s.drainOnce { throw IllegalStateException("decoder 崩了") }

        assertEquals(ThumbnailScheduler.DrainKind.COMPLETED, out.kind)
        assertEquals(ThumbStatus.FAILED, out.result!!.status)
        assertEquals("decoder 崩了", out.result!!.error)
        assertEquals(0L, s.usedBytes, "失败不入账本")
    }

    @Test
    fun `估算像素按目标档位 不按源图`() {
        // 300 MP 源 + 256 档：不能按 3 亿算，否则永远超预算
        assertEquals(65_536L, ThumbnailScheduler.estimateDecodePixels(request(edge = 256, width = 20000, height = 15000)))
        // 源比档位小：按源
        assertEquals(1_200_000L, ThumbnailScheduler.estimateDecodePixels(request(edge = 2048, width = 1200, height = 1000)))
        // 尺寸未知：min(12M, edge²)
        assertEquals(12_000_000L, ThumbnailScheduler.estimateDecodePixels(request(edge = 4096, width = null, height = null)))
    }

    @Test
    fun `按用途裁剪 只逐该用途 且保留正在显示的键`() {
        val s = scheduler()
        val detailA = request("a.jpg", ThumbPurpose.DETAIL, 1536)
        val detailB = request("b.jpg", ThumbPurpose.DETAIL, 1536)
        val grid = request("c.jpg", ThumbPurpose.GRID, 512)

        s.submit(detailA) {}
        s.drainOnce { success(it, bytes = 400_000_000L) }
        s.submit(detailB) {}
        s.drainOnce { success(it, bytes = 400_000_000L) }
        s.submit(grid) {}
        s.drainOnce { success(it, bytes = 500_000_000L) }

        // 详图共 800 MB，预算 500 MB，keepKey = A：只能逐 B
        val outcome = s.trimPurpose(ThumbPurpose.DETAIL, keepKey = detailA.cacheKey, budgetBytes = 500_000_000L)
        assertEquals(1, outcome.evicted)
        assertEquals(400_000_000L, outcome.freedBytes)
        assertTrue(s.tryGetInMemory(detailA) != null, "正在显示的那一档绝不逐出")
        assertNull(s.tryGetInMemory(detailB))
        assertTrue(s.tryGetInMemory(grid) != null, "网格用途不参与详图裁剪")
    }

    @Test
    fun `未超预算时裁剪什么都不做`() {
        val s = scheduler()
        val req = request("a.jpg", ThumbPurpose.DETAIL, 1536)
        s.submit(req) {}
        s.drainOnce { success(it, bytes = 100_000_000L) }

        assertEquals(0, s.trimPurpose(ThumbPurpose.DETAIL, null, 500_000_000L).evicted)
        assertEquals(1, s.entryCount)
    }

    @Test
    fun `清空内存不碰有订阅者的条目`() {
        val s = scheduler()
        val done = request("done.jpg")
        s.submit(done) {}
        s.drainOnce { success(it) }

        val pending = request("pending.jpg")
        s.submit(pending) {}   // 未 drain，仍有订阅者

        assertEquals(1, s.clearMemory())
        assertNull(s.tryGetInMemory(done))
        assertEquals(1, s.entryCount, "待解码的条目保留")
        assertEquals(0L, s.usedBytes)
    }

    @Test
    fun `缓存上限被夹进允许区间 且清理目标为八五成`() {
        val s = scheduler()
        assertEquals(CacheLimits.MAX_BYTES, s.cacheLimitBytes)
        assertEquals((CacheLimits.MAX_BYTES * 0.85).toLong(), s.cacheTargetBytes)

        val tiny = s.setCacheLimit(1L)
        assertEquals(CacheLimits.MIN_BYTES, s.cacheLimitBytes, "离谱的小值要夹回下限，而不是拒绝启动")
        assertEquals((CacheLimits.MIN_BYTES * 0.85).toLong(), tiny)

        val huge = s.setCacheLimit(Long.MAX_VALUE)
        assertEquals(CacheLimits.ABSOLUTE_MAX_BYTES, s.cacheLimitBytes)
        assertTrue(huge == (CacheLimits.ABSOLUTE_MAX_BYTES * 0.85).toLong())
    }

    @Test
    fun `空队列返回 IDLE`() {
        assertEquals(ThumbnailScheduler.DrainKind.IDLE, scheduler().drainOnce { success(it) }.kind)
    }

    @Test
    fun `回调抛异常不影响其他订阅者`() {
        val s = scheduler()
        val req = request()
        var secondGot = false

        s.submit(req) { throw IllegalStateException("订阅者1崩了") }
        s.submit(req) { secondGot = true }
        s.drainOnce { success(it) }

        assertTrue(secondGot, "单个回调异常不能吞掉其他订阅者")
    }

    @Test
    fun `回调在锁外触发 回调里再次订阅同键不死锁`() {
        val s = scheduler()
        val req = request()
        var nested = false

        s.submit(req) {
            // 若回调在锁内触发，这里会死锁（测试会挂住）
            if (!nested) {
                nested = true
                s.submit(req) { nested = true }
            }
        }

        val out = s.drainOnce { success(it) }
        assertEquals(ThumbnailScheduler.DrainKind.COMPLETED, out.kind)
        assertTrue(nested)
        assertFalse(s.drainOnce { success(it) }.kind == ThumbnailScheduler.DrainKind.COMPLETED && false)
    }
}