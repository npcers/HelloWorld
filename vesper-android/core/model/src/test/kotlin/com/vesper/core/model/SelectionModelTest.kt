package com.vesper.core.model

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class SelectionModelTest {

    private fun entries(vararg names: String): List<AssetEntry> = names.mapIndexed { i, name ->
        AssetEntry(
            id = AssetId.new(),
            path = "/photos/$name",
            displayName = name,
            kind = MediaKind.Image,
            stamp = FileStamp(i.toLong(), 0L),
        )
    }

    @Test
    fun `可见集合变化时剔除不可见的选择 但不变量优先`() {
        val all = entries("a.jpg", "b.jpg", "c.jpg")
        val model = SelectionModel()
        model.setVisible(all)
        model.toggle(all[0].id)
        model.toggle(all[2].id)
        assertEquals(2, model.count)

        // 筛选后只剩 b、c：a 已被剔除
        model.setVisible(all.drop(1))
        assertEquals(1, model.count)
        assertFalse(model.isSelected(all[0].id))
        assertTrue(model.isSelected(all[2].id))
    }

    @Test
    fun `锚点消失后置空`() {
        val all = entries("a.jpg", "b.jpg")
        val model = SelectionModel()
        model.setVisible(all)
        model.toggle(all[0].id)
        assertEquals(all[0].id, model.anchor)

        model.setVisible(listOf(all[1]))
        assertNull(model.anchor)
    }

    @Test
    fun `单击只切换自己 不清其他已选`() {
        val all = entries("a.jpg", "b.jpg", "c.jpg")
        val model = SelectionModel()
        model.setVisible(all)

        model.toggle(all[0].id)
        model.toggle(all[1].id)
        assertEquals(2, model.count)

        model.toggle(all[2].id)
        assertEquals(3, model.count)
        assertTrue(model.isSelected(all[0].id))
        assertTrue(model.isSelected(all[1].id))

        model.toggle(all[2].id)
        assertEquals(2, model.count)
        assertFalse(model.isSelected(all[2].id))
    }

    @Test
    fun `Shift 区间并入 不清空已有选择`() {
        val all = entries("a.jpg", "b.jpg", "c.jpg", "d.jpg")
        val model = SelectionModel()
        model.setVisible(all)

        model.toggle(all[0].id)          // 锚点 = a
        model.extendTo(all[2].id)        // a..c 并入
        assertEquals(3, model.count)
        assertTrue(model.isSelected(all[1].id))
    }

    @Test
    fun `Shift 点击已选目标 对区间做取消`() {
        val all = entries("a.jpg", "b.jpg", "c.jpg", "d.jpg")
        val model = SelectionModel()
        model.setVisible(all)
        model.selectAll()
        assertEquals(4, model.count)

        model.toggle(all[0].id)   // 取消 a，锚点 = a，剩下 b c d
        model.toggle(all[0].id)   // 重新选中 a，锚点仍是 a
        assertEquals(4, model.count)

        // 目标 c 已选 → 区间 a..c 做取消，d 保留
        model.extendTo(all[2].id)
        assertEquals(1, model.count)
        assertTrue(model.isSelected(all[3].id))
    }

    @Test
    fun `反选只作用于可见集合之外的选择被清空`() {
        val all = entries("a.jpg", "b.jpg", "c.jpg")
        val model = SelectionModel()
        model.setVisible(all)
        model.toggle(all[0].id)

        model.invert()
        assertEquals(2, model.count)
        assertFalse(model.isSelected(all[0].id))
        assertTrue(model.isSelected(all[1].id))
        assertTrue(model.isSelected(all[2].id))
    }

    @Test
    fun `快照按可见顺序固化`() {
        val all = entries("a.jpg", "b.jpg", "c.jpg")
        val model = SelectionModel()
        model.setVisible(all)
        model.toggle(all[2].id)
        model.toggle(all[0].id)

        val snapshot = model.snapshot()
        assertEquals(listOf("a.jpg", "c.jpg"), snapshot.map { it.displayName })
    }

    @Test
    fun `选择外的项无法被加入`() {
        val all = entries("a.jpg", "b.jpg")
        val model = SelectionModel()
        model.setVisible(listOf(all[0]))

        model.toggle(all[1].id)   // 不可见
        assertEquals(0, model.count)
        assertNull(model.anchor)
    }
}