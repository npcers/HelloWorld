package com.vesper.core.model.media

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class CompareSyncStateTest {

    @Test
    fun `默认联动 两侧同源`() {
        val state = CompareSyncState()
        assertTrue(state.isLinked)
        state.setFocus(0.3, 0.7)
        assertEquals(0.3 to 0.7, state.focusFor(left = true))
        assertEquals(0.3 to 0.7, state.focusFor(left = false))
    }

    @Test
    fun `关闭联动 两侧焦点对齐当前共享焦点 画面不跳`() {
        val state = CompareSyncState()
        state.setFocus(0.25, 0.75)
        state.onLinkChanged(false)

        assertFalse(state.isLinked)
        assertEquals(0.25 to 0.75, state.focusFor(left = true))
        assertEquals(0.25 to 0.75, state.focusFor(left = false))
    }

    @Test
    fun `不联动时 拖动只影响自己一侧`() {
        val state = CompareSyncState()
        state.onLinkChanged(false)
        val before = state.focusFor(left = false)

        state.applyDrag(deltaX = 100.0, deltaY = 0.0, imageWidth = 1000, imageHeight = 1000, zoom = 1.0, dpiScale = 1.0, left = true)

        assertEquals(before, state.focusFor(left = false), "另一侧必须纹丝不动")
        assertTrue(state.focusFor(left = true).first < 0.5, "拖动应改变本侧焦点")
    }

    @Test
    fun `焦点被钳在零到一`() {
        val state = CompareSyncState()
        state.setFocus(-1.0, 2.0)
        assertEquals(0.0, state.focusX)
        assertEquals(1.0, state.focusY)
    }

    @Test
    fun `同比例不同像素得到同样的可见区域`() {
        val state = CompareSyncState()
        state.setFocus(0.5, 0.5)

        val big = state.toOffset(4000, 3000, 400.0, 400.0, 1.0, 1.0, left = true)
        val small = state.toOffset(800, 600, 400.0, 400.0, 1.0, 1.0, left = true)

        // 两者都远大于视口，焦点居中 → 偏移都是"视口一半 − 图像一半"
        assertEquals((400.0 - 4000) / 2, big.first, 1e-9)
        assertEquals((400.0 - 800) / 2, small.first, 1e-9)
    }

    @Test
    fun `图像小于视口时锁定居中`() {
        val state = CompareSyncState()
        state.setFocus(0.0, 0.0)
        val (x, y) = state.toOffset(100, 50, 400.0, 400.0, 1.0, 1.0)
        assertEquals(150.0, x, 1e-9)
        assertEquals(175.0, y, 1e-9)
    }

    @Test
    fun `图像大于视口时不露白边`() {
        val state = CompareSyncState()
        state.setFocus(1.0, 1.0)
        val (x, y) = state.toOffset(4000, 4000, 400.0, 400.0, 1.0, 1.0)
        assertEquals(400.0 - 4000, x, 1e-9)
        assertEquals(400.0 - 4000, y, 1e-9)
    }

    @Test
    fun `非正尺寸返回零偏移`() {
        val state = CompareSyncState()
        assertEquals(0.0 to 0.0, state.toOffset(0, 100, 400.0, 400.0, 1.0, 1.0))
    }

    @Test
    fun `同比例判定容许半百分点误差`() {
        assertTrue(CompareSyncState.isSameAspect(4000, 3000, 800, 600))
        assertTrue(CompareSyncState.isSameAspect(4000, 3000, 4001, 3000))
        assertFalse(CompareSyncState.isSameAspect(4000, 3000, 1000, 1000))
        assertFalse(CompareSyncState.isSameAspect(0, 3000, 800, 600))
    }

    @Test
    fun `DPI 与倍率参与偏移换算`() {
        val state = CompareSyncState()
        state.setFocus(0.5, 0.5)
        // zoom 2 / dpi 2 → 显示尺寸等于源尺寸
        val (x, _) = state.toOffset(1000, 1000, 2000.0, 2000.0, 2.0, 2.0)
        // display 1000 < viewport 2000 → 居中
        assertEquals(500.0, x, 1e-9)
    }

    @Test
    fun `重置焦点回到中心`() {
        val state = CompareSyncState()
        state.setFocus(0.9, 0.1)
        state.onLinkChanged(false)
        state.resetFocus()
        assertEquals(0.5, state.focusX)
        assertEquals(0.5, state.leftFocusX)
        assertEquals(0.5, state.rightFocusY)
    }
}