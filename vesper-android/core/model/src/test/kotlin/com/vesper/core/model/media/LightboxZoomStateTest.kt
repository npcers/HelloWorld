package com.vesper.core.model.media

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class LightboxZoomStateTest {

    @Test
    fun `倍率被钳在合法区间`() {
        val state = LightboxZoomState()
        state.zoom = 0.0
        assertEquals(LightboxZoomState.MIN_ZOOM, state.zoom)
        state.zoom = 100.0
        assertEquals(LightboxZoomState.MAX_ZOOM, state.zoom)
    }

    @Test
    fun `100 百分比判定容许浮点误差`() {
        val state = LightboxZoomState()
        assertTrue(state.isActualSize)
        state.zoom = 1.0005
        assertTrue(state.isActualSize)
        state.zoom = 1.01
        assertFalse(state.isActualSize)
    }

    @Test
    fun `档位放大从 1 到 1_5 再到 2`() {
        val state = LightboxZoomState()
        state.zoomIn()
        assertEquals(1.5, state.zoom, 1e-9)
        state.zoomIn()
        assertEquals(2.0, state.zoom, 1e-9)
    }

    @Test
    fun `档位缩小从 1 到 0_75`() {
        val state = LightboxZoomState()
        state.zoomOut()
        assertEquals(0.75, state.zoom, 1e-9)
    }

    @Test
    fun `到顶到底后不越界`() {
        val state = LightboxZoomState()
        state.zoom = LightboxZoomState.MAX_ZOOM
        state.zoomIn()
        assertEquals(LightboxZoomState.MAX_ZOOM, state.zoom)

        state.zoom = LightboxZoomState.MIN_ZOOM
        state.zoomOut()
        assertEquals(LightboxZoomState.MIN_ZOOM, state.zoom)
    }

    @Test
    fun `连续缩放按比例连乘 非法因子被忽略`() {
        val state = LightboxZoomState()
        state.zoomBy(1.2)
        assertEquals(1.2, state.zoom, 1e-9)
        state.zoomBy(1.2)
        assertEquals(1.44, state.zoom, 1e-9)

        state.zoomBy(0.0)
        state.zoomBy(Double.NaN)
        state.zoomBy(-2.0)
        assertEquals(1.44, state.zoom, 1e-9)
    }

    @Test
    fun `装得下就一比一 不放大`() {
        // 1000×800 源，视口 600×600 DIP @2x = 1200×1200 物理像素 → 装得下
        assertEquals(
            1.0,
            LightboxZoomState.fitZoom(1000, 800, 600.0, 600.0, 2.0, LightboxZoomState.FIT_MARGIN),
            1e-9,
        )
    }

    @Test
    fun `装不下就按 90 百分比压缩 取更紧的方向`() {
        // 4000×2000 源，视口 500×500 DIP @1x：宽方向 500*0.9/4000=0.1125，高方向 0.225 → 取 0.1125
        assertEquals(
            0.1125,
            LightboxZoomState.fitZoom(4000, 2000, 500.0, 500.0, 1.0, LightboxZoomState.FIT_MARGIN),
            1e-9,
        )
    }

    @Test
    fun `非法尺寸回落一比一`() {
        assertEquals(1.0, LightboxZoomState.fitZoom(0, 100, 500.0, 500.0, 1.0), 1e-9)
        assertEquals(1.0, LightboxZoomState.fitZoom(100, 100, 0.0, 500.0, 1.0), 1e-9)
    }

    @Test
    fun `重置回到一比一`() {
        val state = LightboxZoomState()
        state.zoom = 4.0
        state.reset()
        assertEquals(1.0, state.zoom, 1e-9)
        assertTrue(state.isActualSize)
    }
}

class SeekAccumulatorTest {

    @Test
    fun `连按累积成一次跳转 保住用户意图`() {
        val acc = SeekAccumulator()
        // 在 10s 处连按 5 次 +5s
        acc.add(10_000, 5_000, 60_000)
        acc.add(10_000, 5_000, 60_000)
        acc.add(10_000, 5_000, 60_000)
        assertEquals(25_000, acc.pendingTargetMs)
        assertEquals(25_000, acc.tryTake(10_000))
        assertFalse(acc.hasPending)
    }

    @Test
    fun `累积被夹紧在时长内`() {
        val acc = SeekAccumulator()
        acc.add(55_000, 10_000, 60_000)
        assertEquals(60_000, acc.pendingTargetMs)
        assertEquals(60_000, acc.tryTake(55_000))
    }

    @Test
    fun `向前越界夹到零`() {
        val acc = SeekAccumulator()
        acc.add(3_000, -10_000, 60_000)
        assertEquals(0, acc.pendingTargetMs)
    }

    @Test
    fun `时长未知不设上界`() {
        val acc = SeekAccumulator()
        acc.add(3_000, 500_000, 0)
        assertEquals(503_000, acc.pendingTargetMs)
    }

    @Test
    fun `绝对定位会重置累积基准`() {
        val acc = SeekAccumulator()
        acc.add(10_000, 5_000, 60_000)
        acc.setTo(30_000, 60_000)
        assertEquals(30_000, acc.pendingTargetMs)
        acc.add(30_000, 2_000, 60_000)
        assertEquals(32_000, acc.pendingTargetMs)
    }

    @Test
    fun `无累积时取不出值`() {
        val acc = SeekAccumulator()
        assertEquals(null, acc.tryTake(0))
        assertFalse(acc.hasPending)
    }

    @Test
    fun `目标与当前位置相同不发 seek 省掉固定成本`() {
        val acc = SeekAccumulator()
        acc.add(5_000, 0, 60_000)
        assertEquals(null, acc.tryTake(5_000))
    }

    @Test
    fun `重置丢弃累积`() {
        val acc = SeekAccumulator()
        acc.add(1_000, 5_000, 60_000)
        acc.reset()
        assertFalse(acc.hasPending)
        assertEquals(null, acc.tryTake(1_000))
    }

    @Test
    fun `安卓窗口建议值低于桌面`() {
        assertTrue(SeekAccumulator.ANDROID_WINDOW_MS in 150..200)
        assertEquals(350L, SeekAccumulator.DEFAULT_WINDOW_MS)
    }
}