package com.vesper.core.layout

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Test

class CardMetricsTest {

    @Test
    fun `基准值被钳到滑块范围`() {
        assertEquals(CardMetrics.MIN_TILE_SIZE, CardMetrics.from(10.0).targetTileSize)
        assertEquals(CardMetrics.MAX_TILE_SIZE, CardMetrics.from(1000.0).targetTileSize)
        assertEquals(170.0, CardMetrics.DEFAULT.targetTileSize)
    }

    @Test
    fun `圆角按基准百分之五向上取整 下限为四`() {
        assertEquals(4.0, CardMetrics.from(70.0).cornerRadius)   // 3.5 → 4
        assertEquals(9.0, CardMetrics.from(170.0).cornerRadius)  // 8.5 → 9
        assertEquals(16.0, CardMetrics.from(320.0).cornerRadius) // 16
    }

    @Test
    fun `信息栏高度固定 不随卡片缩放`() {
        assertEquals(15.0, CardMetrics.from(70.0).infoBarHeight)
        assertEquals(15.0, CardMetrics.from(320.0).infoBarHeight)
    }

    @Test
    fun `阴影随基准等比 且有下限`() {
        assertEquals(2.24, CardMetrics.from(70.0).shadowBlur, 1e-9)   // 70 × 0.032
        assertEquals(5.44, CardMetrics.from(170.0).shadowBlur, 1e-9)
        assertEquals(1.12, CardMetrics.from(70.0).shadowDepth, 1e-9)  // 70 × 0.016
        assertEquals(2.72, CardMetrics.from(170.0).shadowDepth, 1e-9)
    }

    @Test
    fun `末行容差单张与多张同值`() {
        assertEquals(1.25, CardMetrics.LAST_ROW_TOLERANCE)
        assertEquals(CardMetrics.LAST_ROW_TOLERANCE, CardMetrics.LAST_ROW_TOLERANCE_SINGLE)
    }
}