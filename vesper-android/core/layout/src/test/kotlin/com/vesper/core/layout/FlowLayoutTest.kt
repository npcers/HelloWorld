package com.vesper.core.layout

import com.vesper.core.model.AssetEntry
import com.vesper.core.model.AssetId
import com.vesper.core.model.FileStamp
import com.vesper.core.model.MediaKind
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import kotlin.math.abs

class FlowLayoutTest {

    private fun entry(index: Int, width: Int?, height: Int?): AssetEntry = AssetEntry(
        id = AssetId.new(),
        path = "/photos/img$index.jpg",
        displayName = "img$index.jpg",
        kind = MediaKind.Image,
        stamp = FileStamp(1000L + index, 0L),
        pixelWidth = width,
        pixelHeight = height,
    )

    @Test
    fun `空列表不产生行`() {
        assertTrue(FlowLayout.build(emptyList(), 1000.0, 170.0, 8.0).isEmpty())
    }

    @Test
    fun `每行宽度精确等于可用宽度`() {
        val items = (1..12).map { entry(it, 4000, 3000) }
        val rows = FlowLayout.build(items, 1000.0, 170.0, 8.0)

        assertTrue(rows.size >= 2)
        for (row in rows.dropLast(1)) {
            val height = FlowLayout.rowHeightForRow(row, 1000.0, 8.0)
            val width = FlowLayout.widthAt(row, height, 8.0)
            assertTrue(abs(width - 1000.0) < 1e-6, "行宽 ${width} 应精确填满 1000")
        }
    }

    @Test
    fun `估算张数与真实分组一致 同比例时`() {
        // tilesInRow 的语义是"该图按同一比例重复填一行能有几张"，因此对拍要用同比例列表；
        // 混合比例时它只是估算（桌面同样如此），不能当作真实行内张数断言。
        val items = (1..12).map { entry(it, 4000, 3000) }
        val rows = FlowLayout.build(items, 1000.0, 170.0, 8.0)

        assertEquals(3, rows.size, "12 张 4:3 图在 1000 宽下应为每行 4 张")
        for (row in rows) {
            for (item in row.items) {
                val estimated = FlowLayout.tilesInRow(item.aspect, 1000.0, 170.0, 8.0)
                assertEquals(row.count, estimated, "下标 ${item.index} 的估算张数应与所在行一致")
            }
        }
    }

    @Test
    fun `混合比例时估算结果仍在合法范围内`() {
        // 混合比例不做"估算 = 真实"的断言，只锁住边界：1..上限、且几何行高不超过末行上限
        val aspects = listOf(4000 to 3000, 3000 to 4000, 1920 to 1080, 1000 to 1000)
        for ((w, h) in aspects) {
            val aspect = w.toDouble() / h
            val count = FlowLayout.tilesInRow(aspect, 1000.0, 170.0, 8.0)
            assertTrue(count in 1..FlowLayout.MAX_TILES_PER_ROW, "估算张数 $count 应落在允许范围")
        }
    }

    @Test
    fun `末行上限只有一条公式 锚点乘一点二五`() {
        // 上一行 200 → 250
        assertEquals(250.0, FlowLayout.resolveLastRowCap(200.0, 170.0, 4), 1e-9)
        // 没有上一行 → 回落滑块值 170 × 1.25 = 212.5
        assertEquals(212.5, FlowLayout.resolveLastRowCap(null, 170.0, 3), 1e-9)
        // 单张与多张容差相同（1.25），不存在 1.0 分支
        assertEquals(
            FlowLayout.resolveLastRowCap(200.0, 170.0, 3),
            FlowLayout.resolveLastRowCap(200.0, 170.0, 1),
            1e-9,
        )
        // 锚点非正 → 回落滑块值
        assertEquals(212.5, FlowLayout.resolveLastRowCap(0.0, 170.0, 2), 1e-9)
    }

    @Test
    fun `估算行高不会超过末行上限`() {
        // 单张竖图，可用宽度很大：几何行高会很大，必须被上限压住
        val height = FlowLayout.rowHeightFor(0.75, 4000.0, 170.0, 8.0)
        val cap = FlowLayout.resolveLastRowCap(170.0, 170.0, 1)
        assertTrue(height <= cap + 1e-9, "行高 $height 不应超过上限 $cap")
    }

    @Test
    fun `极端宽高比被钳到允许区间`() {
        // 0 或 NaN → 4:3
        val fallback = FlowLayout.tilesInRow(0.0, 1000.0, 170.0, 8.0)
        val fourThree = FlowLayout.tilesInRow(4.0 / 3.0, 1000.0, 170.0, 8.0)
        assertEquals(fourThree, fallback)

        // 极扁的图按 6.0 处理，不会独占一行之外还继续加
        val wide = FlowLayout.tilesInRow(100.0, 1000.0, 170.0, 8.0)
        val maxAspect = FlowLayout.tilesInRow(6.0, 1000.0, 170.0, 8.0)
        assertEquals(maxAspect, wide)
    }

    @Test
    fun `单行不超过张数上限`() {
        val items = (1..40).map { entry(it, 100, 100) }
        val rows = FlowLayout.build(items, 100_000.0, 70.0, 4.0)
        assertTrue(rows.all { it.count <= FlowLayout.MAX_TILES_PER_ROW })
    }

    @Test
    fun `行高不低于下限`() {
        // 极宽可用宽度 + 极小目标值，几何行高仍被 MIN_ROW_HEIGHT 托住
        val row = FlowLayout.build(listOf(entry(1, 4000, 3000)), 10.0, 70.0, 8.0).first()
        assertTrue(FlowLayout.rowHeightForRow(row, 10.0, 8.0) >= FlowLayout.MIN_ROW_HEIGHT)
    }
}