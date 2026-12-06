package com.vesper.core.model.media

import kotlin.math.abs
import kotlin.math.max

/**
 * 双图对比的视图同步状态。
 *
 * 设计约束：
 *   - 左边固定为参考，右边是候选
 *   - 默认联动焦点位置与放大倍率
 *   - 不同尺寸的图按**方向校正后的归一化坐标**同步，不是按像素坐标
 *   - 两侧各自限界，不能因为一侧能拖得更远就把另一侧拖出画面
 *   - **绝不拉伸来制造一致**：不同比例就老实并排
 *
 * 为什么用归一化：4000×3000 与 800×600 同比例，归一化焦点 (0.5, 0.5)
 * 在两张图上都指向画面中心；若用像素坐标，4000 宽的图 x=2000 是中心，
 * 800 宽的图 x=2000 已经出界。
 */
class CompareSyncState {

    /** 联动是否开启。用户可临时关闭以单独查看一侧。 */
    var isLinked: Boolean = true
        private set

    /** 归一化焦点，范围 [0,1]。(0,0) 是左上角，(1,1) 是右下角。**联动时两侧都读这一个值。** */
    var focusX: Double = 0.5
        private set
    var focusY: Double = 0.5
        private set

    /**
     * 关闭联动后两侧各自的焦点。初值等于共享焦点，
     * 于是"刚关掉联动"的那一刻画面不会跳。
     *
     * 为什么必须分开存：不联动时一个值喂两侧，无论怎么拖都同步——
     * 那不是"独立"，只是"拖动无效"。
     */
    var leftFocusX: Double = 0.5
        private set
    var leftFocusY: Double = 0.5
        private set
    var rightFocusX: Double = 0.5
        private set
    var rightFocusY: Double = 0.5
        private set

    /** 设置归一化焦点。超出范围时钳制，不抛异常——拖动越界是正常操作。 */
    fun setFocus(x: Double, y: Double) {
        focusX = x.coerceIn(0.0, 1.0)
        focusY = y.coerceIn(0.0, 1.0)
    }

    fun resetFocus() {
        focusX = 0.5
        focusY = 0.5
        leftFocusX = 0.5
        leftFocusY = 0.5
        rightFocusX = 0.5
        rightFocusY = 0.5
    }

    /** 取某一侧当前生效的焦点。联动时两侧同源，不联动时各用各的。 */
    fun focusFor(left: Boolean): Pair<Double, Double> =
        if (isLinked) {
            focusX to focusY
        } else if (left) {
            leftFocusX to leftFocusY
        } else {
            rightFocusX to rightFocusY
        }

    /**
     * 联动开关切换时调用：关掉联动就把两侧焦点对齐到当前共享焦点
     * （否则画面会突然跳到两侧各自残留的旧位置）；打开联动则把共享焦点
     * 留给用户下一次拖动，不强行覆盖。
     */
    fun onLinkChanged(linked: Boolean) {
        if (linked) {
            isLinked = true
            return
        }
        leftFocusX = focusX
        leftFocusY = focusY
        rightFocusX = focusX
        rightFocusY = focusY
        isLinked = false
    }

    /**
     * 把某侧的归一化焦点换算成该侧的像素偏移。
     *
     * 返回"该侧图像左上角相对视口左上角的偏移（DIP）"，已考虑该侧自身倍率与 DPI。
     * 关键：每侧用自己的尺寸算，因此同比例不同像素的两张图会显示同样的区域；
     * 不同比例时各自居中裁剪，不做拉伸。
     */
    fun toOffset(
        imageWidth: Int,
        imageHeight: Int,
        viewportWidth: Double,
        viewportHeight: Double,
        zoom: Double,
        dpiScale: Double,
        left: Boolean = true,
    ): Pair<Double, Double> {
        if (imageWidth <= 0 || imageHeight <= 0 || viewportWidth <= 0 || viewportHeight <= 0) {
            return 0.0 to 0.0
        }

        val (fx, fy) = focusFor(left)
        val scale = zoom / max(0.01, dpiScale)
        val displayWidth = imageWidth * scale
        val displayHeight = imageHeight * scale

        // 要让焦点落在视口中心，图像左上角应偏移多少。
        var offsetX = viewportWidth / 2 - fx * displayWidth
        var offsetY = viewportHeight / 2 - fy * displayHeight

        // 各自限界：图像比视口小时居中，比视口大时不许露白。
        offsetX = clampAxis(offsetX, displayWidth, viewportWidth)
        offsetY = clampAxis(offsetY, displayHeight, viewportHeight)

        return offsetX to offsetY
    }

    /**
     * 从某一侧的实际拖动量反推归一化焦点。
     *
     * 用**该侧**图像尺寸把像素位移换算成归一化变化：
     * 联动时写共享焦点，两侧一起动；不联动时只写该侧，另一侧纹丝不动。
     */
    fun applyDrag(
        deltaX: Double,
        deltaY: Double,
        imageWidth: Int,
        imageHeight: Int,
        zoom: Double,
        dpiScale: Double,
        left: Boolean = true,
    ) {
        if (imageWidth <= 0 || imageHeight <= 0) return

        val scale = zoom / max(0.01, dpiScale)
        val displayWidth = imageWidth * scale
        val displayHeight = imageHeight * scale
        if (displayWidth <= 0 || displayHeight <= 0) return

        val (currentX, currentY) = focusFor(left)

        // 向右拖动图像，意味着视野向左移动，焦点变小。
        val nextX = (currentX - (deltaX / displayWidth)).coerceIn(0.0, 1.0)
        val nextY = (currentY - (deltaY / displayHeight)).coerceIn(0.0, 1.0)

        if (isLinked) {
            setFocus(nextX, nextY)
            return
        }

        if (left) {
            leftFocusX = nextX
            leftFocusY = nextY
        } else {
            rightFocusX = nextX
            rightFocusY = nextY
        }
    }

    private fun clampAxis(offset: Double, displaySize: Double, viewportSize: Double): Double {
        if (displaySize <= viewportSize) {
            return (viewportSize - displaySize) / 2
        }
        return offset.coerceIn(viewportSize - displaySize, 0.0)
    }

    companion object {
        /**
         * 两侧比例是否一致。不一致时尺寸栏会注明"仅并排"。
         * 判定用方向校正后的宽高比，容许 0.5% 误差以吸收 EXIF 舍入。
         */
        fun isSameAspect(w1: Int, h1: Int, w2: Int, h2: Int): Boolean {
            if (w1 <= 0 || h1 <= 0 || w2 <= 0 || h2 <= 0) return false
            val r1 = w1.toDouble() / h1
            val r2 = w2.toDouble() / h2
            return abs(r1 - r2) / max(r1, r2) < 0.005
        }
    }
}