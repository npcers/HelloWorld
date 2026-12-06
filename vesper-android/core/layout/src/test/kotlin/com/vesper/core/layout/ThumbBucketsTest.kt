package com.vesper.core.layout

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows

class ThumbBucketsTest {

    @Test
    fun `档位表为 12 档且从 256 起`() {
        assertEquals(12, ThumbBuckets.EDGES.size)
        assertEquals(256, ThumbBuckets.EDGES.first())
        assertEquals(12288, ThumbBuckets.EDGES.last())
        assertEquals(ThumbBuckets.MAX_EDGE, ThumbBuckets.EDGES.last())
        assertEquals(ThumbBuckets.MIN_EDGE, ThumbBuckets.EDGES.first())
    }

    @Test
    fun `向上取档 不向下`() {
        assertEquals(256, ThumbBuckets.snapUp(0))
        assertEquals(256, ThumbBuckets.snapUp(-5))
        assertEquals(256, ThumbBuckets.snapUp(256))
        assertEquals(384, ThumbBuckets.snapUp(257))
        assertEquals(384, ThumbBuckets.snapUp(300))
        assertEquals(512, ThumbBuckets.snapUp(400))
        assertEquals(12288, ThumbBuckets.snapUp(12288))
    }

    @Test
    fun `超出档位表直接用需求值 不截断`() {
        assertEquals(13663, ThumbBuckets.snapUp(13663))
        assertEquals(20000, ThumbBuckets.snapUp(20000))
    }

    @Test
    fun `按可用空间算档位 不超过源尺寸`() {
        // 2 倍 DPI，200 DIP 格，4000×3000 源：物理 400px，fill = 0.1 → 长边 400 → 512 档
        assertEquals(512, ThumbBuckets.forBox(200.0, 200.0, 2.0, 4000, 3000))

        // 源比格小：fill 被钳到 1.0，长边 = 源长边，向上取档
        assertEquals(384, ThumbBuckets.forBox(500.0, 500.0, 2.0, 300, 200))

        // 极小格：不得低于最小档
        assertEquals(256, ThumbBuckets.forBox(1.0, 1.0, 1.0, 4000, 3000))
    }

    @Test
    fun `非法输入必须抛异常 不能静默返回`() {
        assertThrows<IllegalArgumentException> { ThumbBuckets.forBox(100.0, 100.0, 1.0, 0, 300) }
        assertThrows<IllegalArgumentException> { ThumbBuckets.forBox(0.0, 100.0, 1.0, 400, 300) }
        assertThrows<IllegalArgumentException> { ThumbBuckets.forBox(100.0, 100.0, 0.0, 400, 300) }
    }

    @Test
    fun `直通判定 源长边不超过档位才直通`() {
        assertTrue(ThumbBuckets.shouldPassthrough(1000, 800, 1024))
        assertTrue(ThumbBuckets.shouldPassthrough(1024, 600, 1024))
        assertFalse(ThumbBuckets.shouldPassthrough(1025, 600, 1024))
        assertFalse(ThumbBuckets.shouldPassthrough(null, 600, 1024))
        assertFalse(ThumbBuckets.shouldPassthrough(0, 600, 1024))
    }

    @Test
    fun `用途字母与桌面一致`() {
        assertEquals("g", ThumbPurpose.GRID.tag)
        assertEquals("p", ThumbPurpose.POSTER.tag)
        assertEquals("d", ThumbPurpose.DETAIL.tag)
    }
}