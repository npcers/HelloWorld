package com.vesper.data.thumbnail

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class CacheTrimPolicyTest {

    private val mb = 1024L * 1024

    private fun files(vararg pairs: Pair<String, Long>): List<CacheFile> =
        pairs.mapIndexed { i, (name, size) -> CacheFile(name, size, lastUsedMillis = i.toLong()) }

    @Test
    fun `未越过上限时一个都不删`() {
        val plan = CacheTrimPolicy.plan(files("a" to 100, "b" to 100), limitBytes = 1000)
        assertTrue(plan.isEmpty)
        assertEquals(200, plan.remainingBytes)
    }

    @Test
    fun `越过上限时削到目标水位 而不是只削到上限`() {
        // 上限 1000、目标 850：总量 1600，必须继续删到 ≤850
        val plan = CacheTrimPolicy.plan(
            files("a" to 400, "b" to 400, "c" to 400, "d" to 400),
            limitBytes = 1000,
            targetBytes = 850,
        )
        assertEquals(listOf("a", "b"), plan.remove, "最久未用的先删，且删到目标水位")
        assertEquals(800, plan.remainingBytes)
        assertEquals(800, plan.removedBytes)
    }

    @Test
    fun `按最近访问时间升序删除`() {
        val list = listOf(
            CacheFile("old", 300, lastUsedMillis = 1),
            CacheFile("new", 300, lastUsedMillis = 99),
            CacheFile("mid", 300, lastUsedMillis = 50),
        )
        val plan = CacheTrimPolicy.plan(list, limitBytes = 500, targetBytes = 300)
        assertEquals(listOf("old", "mid"), plan.remove)
    }

    @Test
    fun `正在写的临时文件不参与删除`() {
        val list = listOf(
            CacheFile("x.jpg.part", 5000, 0),
            CacheFile("a.jpg", 600, 10),
            CacheFile(".hidden", 5000, 0),
        )
        val plan = CacheTrimPolicy.plan(list, limitBytes = 1000, targetBytes = 100)
        assertEquals(listOf("a.jpg"), plan.remove, "临时文件由下次检查自然计入，不能删正在写的")
    }

    @Test
    fun `目标超过上限时按上限削 不完全清空`() {
        // 目标 9999 夹到上限 1000：删除最久未用的 a 后剩 600 ≤ 1000 即停止
        val plan = CacheTrimPolicy.plan(
            files("a" to 600, "b" to 600),
            limitBytes = 1000,
            targetBytes = 9999,
        )
        assertEquals(listOf("a"), plan.remove, "目标离谱时只削到上限，不做无谓的多删")
        assertEquals(600, plan.remainingBytes)
    }

    @Test
    fun `单个文件就超上限时删到只剩其余`() {
        val plan = CacheTrimPolicy.plan(files("a" to 1000), limitBytes = 500, targetBytes = 9999)
        assertEquals(listOf("a"), plan.remove)
        assertEquals(0, plan.remainingBytes)
    }

    @Test
    fun `空清单不炸`() {
        val plan = CacheTrimPolicy.plan(emptyList(), 1000)
        assertTrue(plan.isEmpty)
        assertEquals(0, plan.remainingBytes)
    }

    @Test
    fun `写入节流每 256 次检查一次`() {
        assertFalse(CacheTrimPolicy.shouldCheck(0))
        assertFalse(CacheTrimPolicy.shouldCheck(255))
        assertTrue(CacheTrimPolicy.shouldCheck(256))
    }

    @Test
    fun `默认上限与目标水位符合策略`() {
        assertEquals(512L * mb, CacheLimits.MAX_BYTES)
        assertEquals((512L * mb * 0.85).toLong(), CacheLimits.targetBytes(512L * mb))
        assertEquals(CacheLimits.MIN_BYTES, CacheLimits.normalizeLimit(1))
        assertEquals(CacheLimits.ABSOLUTE_MAX_BYTES, CacheLimits.normalizeLimit(Long.MAX_VALUE))
        assertEquals(CacheLimits.MAX_BYTES, CacheLimits.normalizeLimit(null))
    }
}