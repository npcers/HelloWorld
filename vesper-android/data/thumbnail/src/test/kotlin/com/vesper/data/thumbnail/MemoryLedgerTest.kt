package com.vesper.data.thumbnail

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows

class MemoryLedgerTest {

    @Test
    fun `重复记入同一键不累加`() {
        val ledger = MemoryLedger()
        assertTrue(ledger.add("k1", 1000))
        assertFalse(ledger.add("k1", 1000), "同一张图被解两次不能让读数虚高")
        assertEquals(1000, ledger.usedBytes)
        assertEquals(1, ledger.count)
    }

    @Test
    fun `零或负字节直接忽略`() {
        val ledger = MemoryLedger()
        assertFalse(ledger.add("k1", 0))
        assertFalse(ledger.add("k1", -5))
        assertEquals(0, ledger.usedBytes)
    }

    @Test
    fun `空键必须报错 不能静默记入`() {
        assertThrows<IllegalArgumentException> { MemoryLedger().add("", 10) }
    }

    @Test
    fun `移除后读数归零`() {
        val ledger = MemoryLedger()
        ledger.add("k1", 800)
        ledger.add("k2", 200)
        assertEquals(1000, ledger.usedBytes)

        assertEquals(800, ledger.remove("k1"))
        assertEquals(200, ledger.usedBytes)
        assertEquals(0, ledger.remove("不存在"))
    }

    @Test
    fun `最久未用按访问顺序返回`() {
        val ledger = MemoryLedger()
        ledger.add("a", 10)
        ledger.add("b", 10)
        ledger.add("c", 10)

        ledger.touch("a")   // 访问 a 后，最冷的是 b
        assertEquals(listOf("b", "c", "a"), ledger.coldest(3))
        assertEquals(listOf("b"), ledger.coldest(1))
        assertEquals(emptyList<String>(), ledger.coldest(0))
    }

    @Test
    fun `对未记入的键 touch 不会凭空产生条目`() {
        val ledger = MemoryLedger()
        ledger.touch("ghost")
        assertEquals(0, ledger.count)
        assertEquals(null, ledger.bytesOf("ghost"))
    }

    @Test
    fun `清空后读数与条目都归零`() {
        val ledger = MemoryLedger()
        ledger.add("a", 10)
        ledger.clear()
        assertEquals(0, ledger.usedBytes)
        assertEquals(0, ledger.count)
    }
}

class PixelBudgetTest {

    private val oneMillion = 1_000_000L

    @Test
    fun `单张超过总预算时钳到预算 独占跑`() {
        val budget = PixelBudget(oneMillion)
        val acquired = budget.tryAcquire(300_000_000)
        assertEquals(oneMillion, acquired, "超预算必须钳到预算，否则这张图永远排不上")
        budget.release(acquired!!)
        assertEquals(0, budget.inflightPixels)
    }

    @Test
    fun `超预算时非阻塞申请返回空`() {
        val budget = PixelBudget(oneMillion)
        assertEquals(600_000, budget.tryAcquire(600_000))
        assertNull(budget.tryAcquire(600_000))
        assertEquals(600_000, budget.inflightPixels)
        assertEquals(400_000, budget.tryAcquire(400_000), "剩余名额仍可用")
    }

    @Test
    fun `释放后名额恢复`() {
        val budget = PixelBudget(oneMillion)
        val a = budget.tryAcquire(oneMillion)
        assertNull(budget.tryAcquire(1))
        budget.release(a!!)
        assertEquals(1, budget.tryAcquire(1))
    }

    @Test
    fun `阻塞申请在超时后返回空 而不是永久挂住`() {
        val budget = PixelBudget(oneMillion)
        budget.tryAcquire(oneMillion)
        val start = System.nanoTime()
        assertNull(budget.acquire(500, timeoutMs = 50))
        val elapsedMs = (System.nanoTime() - start) / 1_000_000
        assertTrue(elapsedMs in 40..2000, "应在约 50 ms 后超时返回，实际 $elapsedMs ms")
    }

    @Test
    fun `预算过小被抬到下限 不拒绝构造`() {
        // 与桌面 Math.Max(1_000_000, pixelBudget) 同口径
        assertEquals(oneMillion, PixelBudget(999).budget)
        assertEquals(oneMillion, PixelBudget(-5).budget)
    }

    @Test
    fun `负值请求按一像素计 不产生负记账`() {
        val budget = PixelBudget(oneMillion)
        assertEquals(1, budget.tryAcquire(-100))
        assertEquals(1, budget.inflightPixels)
    }
}