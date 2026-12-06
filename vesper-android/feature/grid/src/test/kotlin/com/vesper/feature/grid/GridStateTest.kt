package com.vesper.feature.grid

import com.vesper.core.model.AssetEntry
import com.vesper.core.model.AssetId
import com.vesper.core.model.FileStamp
import com.vesper.core.model.MediaKind
import com.vesper.core.model.ScanBatch
import com.vesper.core.model.SessionId
import com.vesper.core.model.SortField
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class GridStateTest {

    private val session = SessionId(1)

    private fun entry(name: String, size: Long = 100, id: AssetId = AssetId.new()) = AssetEntry(
        id = id,
        path = "/photos/$name",
        displayName = name,
        kind = MediaKind.Image,
        stamp = FileStamp(size, 0),
    )

    private fun batch(vararg entries: AssetEntry, session: SessionId = this.session, final: Boolean = false) =
        ScanBatch(session, "/photos", entries.toList(), final)

    private fun state(vararg entries: AssetEntry): GridState {
        val s = GridState()
        s.begin(session)
        s.acceptBatch(batch(*entries, final = true))
        return s
    }

    @Test
    fun `载入后按名称排序 计数同步`() {
        val s = state(entry("c.jpg"), entry("a.jpg"), entry("b.jpg"))

        assertEquals(listOf("a.jpg", "b.jpg", "c.jpg"), s.visible.map { it.displayName })
        assertEquals(3, s.visibleCount)
        assertEquals(3, s.totalCount)
        assertEquals(0, s.selectedCount)
        assertEquals("已载入 3 项 · 可见 3 项", s.statusText())
    }

    @Test
    fun `排序只改可见顺序 不改上游载入顺序`() {
        val s = state(entry("c.jpg", size = 300), entry("a.jpg", size = 100), entry("b.jpg", size = 200))

        s.setSort(SortField.SIZE, descending = true)

        assertEquals(listOf("c.jpg", "b.jpg", "a.jpg"), s.visible.map { it.displayName })
        assertEquals(listOf("c.jpg", "a.jpg", "b.jpg"), s.allItems.map { it.displayName }, "上游顺序不能被排序改写")
    }

    @Test
    fun `筛选命中按名称自然排序`() {
        val s = state(entry("IMG10.jpg"), entry("IMG2.jpg"), entry("other.png"))
        s.setFilter("IMG", useRegex = false)

        assertEquals(listOf("IMG2.jpg", "IMG10.jpg"), s.visible.map { it.displayName })
        assertEquals(3, s.totalCount, "被筛掉的仍计入载入总数")
        assertEquals(2, s.visibleCount)
    }

    @Test
    fun `正则无效时保留上一次可见集 不放大范围`() {
        val s = state(entry("a.jpg"), entry("b.jpg"), entry("c.jpg"))
        s.setFilter("b", useRegex = false)
        assertEquals(1, s.visibleCount)

        s.setFilter("([a-z", useRegex = true)

        assertEquals(1, s.visibleCount, "无效正则不能变成空集，更不能变成全集")
        assertEquals("b.jpg", s.visible.single().displayName)
        assertNotNull(s.filterMessage)
    }

    @Test
    fun `筛选变化后不可见选择被剔除`() {
        val s = state(entry("a.jpg"), entry("b.jpg"), entry("c.jpg"))
        s.selectAll()
        assertEquals(3, s.selectedCount)

        s.setFilter("a", useRegex = false)

        assertEquals(1, s.visibleCount)
        assertEquals(1, s.selectedCount, "选择永远不含不可见项")
        assertTrue(s.selection.isSelected(s.visible[0].id))
    }

    @Test
    fun `排序变化不主动清空选择`() {
        val s = state(entry("a.jpg", size = 1), entry("b.jpg", size = 2))
        s.click(s.visible[1].id)
        assertEquals(1, s.selectedCount)

        s.setSort(SortField.SIZE, descending = true)

        assertEquals(2, s.visibleCount)
        assertEquals(1, s.selectedCount, "排序只改顺序，选择应按 ID 保留")
        assertTrue(s.selection.isSelected(s.visible[0].id))
    }

    @Test
    fun `追加加载后同 ID 项仍保持选中`() {
        val fixed = AssetId.new()
        val s = state(entry("a.jpg", id = fixed))

        s.click(fixed)
        assertEquals(1, s.selectedCount)

        s.begin(SessionId(2), append = true)
        s.acceptBatch(batch(entry("a.jpg", id = fixed), entry("b.jpg"), session = SessionId(2)))

        assertEquals(1, s.selectedCount, "同路径再次出现（ID 稳定）时选择不能丢")
        assertEquals(2, s.visibleCount)
    }

    @Test
    fun `单击与 Shift 扩展委托选择模型`() {
        val s = state(entry("a.jpg"), entry("b.jpg"), entry("c.jpg"), entry("d.jpg"))
        val ids = s.visible.map { it.id }

        s.click(ids[0])
        s.shiftClick(ids[2])
        assertEquals(3, s.selectedCount)

        s.shiftClick(ids[2])   // 目标已选 → 区间取消
        assertEquals(0, s.selectedCount)
    }

    @Test
    fun `反选与清空`() {
        val s = state(entry("a.jpg"), entry("b.jpg"))
        s.click(s.visible[0].id)

        s.invert()
        assertEquals(1, s.selectedCount)
        assertTrue(s.selection.isSelected(s.visible[1].id))

        s.clearSelection()
        assertEquals(0, s.selectedCount)
    }

    @Test
    fun `状态文案带选中数`() {
        val s = state(entry("a.jpg"), entry("b.jpg"))
        s.click(s.visible[0].id)
        assertEquals("已载入 2 项 · 可见 2 项 · 已选 1", s.statusText())
    }

    @Test
    fun `过期批次被忽略 列表与计数不变`() {
        val s = state(entry("a.jpg"))

        val changed = s.acceptBatch(batch(entry("旧.jpg"), session = SessionId(0)))

        assertFalse(changed)
        assertEquals(1, s.visibleCount)
        assertEquals(1, s.totalCount)
    }

    @Test
    fun `空状态文案不炸`() {
        val s = GridState()
        assertEquals(0, s.visibleCount)
        assertEquals("已载入 0 项 · 可见 0 项", s.statusText())
    }
}