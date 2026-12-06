package com.vesper.core.model

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class FileOperationContractsTest {

    private fun ok(src: String) = FileOperationResult(src, outcome = OperationOutcome.SUCCEEDED)
    private fun remains(src: String) = FileOperationResult(src, outcome = OperationOutcome.COPIED_SOURCE_REMAINS)
    private fun same(src: String) = FileOperationResult(src, outcome = OperationOutcome.SAME_FILE)
    private fun failed(src: String) = FileOperationResult(src, outcome = OperationOutcome.ACCESS_DENIED)
    private fun notProcessed(src: String) = FileOperationResult(src, outcome = OperationOutcome.NOT_PROCESSED)
    private fun canceled(src: String) = FileOperationResult(src, outcome = OperationOutcome.CANCELED)

    @Test
    fun `重名策略默认跳过 绝不静默覆盖`() {
        val request = FileOperationRequest(FileOperationKind.COPY, listOf("/a.jpg"))
        assertEquals(ConflictPolicy.SKIP, request.conflict)
        assertEquals(ConflictPolicy.SKIP.ordinal, 0, "默认值必须是枚举首项，避免反序列化落到覆盖")
    }

    @Test
    fun `汇总文案按逐项数字 不用部分成功`() {
        val batch = BatchOperationResult(
            FileOperationKind.RECYCLE,
            listOf(ok("1"), ok("2"), failed("3"), notProcessed("4")),
        )
        assertEquals("已回收 2，失败 1，未处理 1", batch.summary)
        assertTrue(batch.hasProblems)
    }

    @Test
    fun `复制但源仍在 单独计数 绝不并入成功`() {
        val batch = BatchOperationResult(
            FileOperationKind.MOVE,
            listOf(ok("1"), remains("2")),
        )
        assertEquals(1, batch.succeededCount)
        // 桌面口径：CopiedSourceRemains 同时计入"源仍在"与"失败"两处，
        // 因为跨卷移动失败时源确实没删——数字必须实说，不能算成已移动。
        assertEquals(1, batch.failedCount)
        assertEquals("已移动 1，源仍在 1，失败 1", batch.summary)
        assertFalse(batch.items[1].isSuccess)
        assertTrue(batch.items[1].needsAttention)
    }

    @Test
    fun `源目标相同不算成功 也不算失败`() {
        val batch = BatchOperationResult(FileOperationKind.COPY, listOf(same("1")))
        assertEquals(0, batch.succeededCount)
        assertEquals(0, batch.failedCount)
        assertEquals(1, batch.sameFileCount)
        assertFalse(batch.hasProblems)
        assertEquals("已复制 0，无需操作 1", batch.summary)
    }

    @Test
    fun `取消计入未处理 不计失败`() {
        val batch = BatchOperationResult(FileOperationKind.DELETE_PERMANENT, listOf(canceled("1")))
        assertEquals(0, batch.failedCount)
        assertEquals(1, batch.notProcessedCount)
        assertEquals("已永久删除 0，未处理 1", batch.summary)
    }

    @Test
    fun `状态不确定会提示待核实`() {
        val batch = BatchOperationResult(
            FileOperationKind.RECYCLE,
            listOf(ok("1"), FileOperationResult("2", outcome = OperationOutcome.INDETERMINATE)),
        )
        assertTrue(batch.summary.endsWith("部分待核实"))
    }

    @Test
    fun `每种操作类型都有自己的动词`() {
        val kinds = mapOf(
            FileOperationKind.COPY to "已复制",
            FileOperationKind.MOVE to "已移动",
            FileOperationKind.RENAME to "已重命名",
            FileOperationKind.RECYCLE to "已回收",
            FileOperationKind.COPY_AS to "已另存为",
            FileOperationKind.DELETE_PERMANENT to "已永久删除",
        )
        for ((kind, verb) in kinds) {
            // 汇总文案永远是"动词 + 数字"：空批次也要如实写 0，不能只剩一个动词
            assertEquals("$verb 0", BatchOperationResult(kind, emptyList()).summary)
        }
    }

    @Test
    fun `回收站不可用是独立结果 不是永久删除的替代`() {
        val result = FileOperationResult("/a.jpg", outcome = OperationOutcome.RECYCLE_UNAVAILABLE)
        assertTrue(result.needsAttention)
        // 枚举里永久删除是独立 Kind，回收站失败不能被改写为它
        assertFalse(result.outcome == OperationOutcome.SUCCEEDED)
    }
}