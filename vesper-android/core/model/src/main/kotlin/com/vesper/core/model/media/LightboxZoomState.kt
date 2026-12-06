package com.vesper.core.model.media

import kotlin.math.abs
import kotlin.math.min

/**
 * 灯箱的缩放与平移状态。
 *
 * 核心约定：[zoom] 是**相对原始像素**的倍率，1.0 严格等于一个源像素对一个物理设备像素。
 * 这样"100%"才有确定含义，而不是随 DPI 或窗口大小漂移。
 *
 * 与 DIP 的关系：控件按 DIP 排版，所以显示尺寸 = 源像素 × zoom ÷ dpiScale。
 * 跨 DPI 屏幕时只改 dpiScale，zoom 语义不变。
 */
class LightboxZoomState {

    private var _zoom: Double = 1.0

    /** 相对原始像素的倍率。1.0 为一个源像素对应一个设备像素。 */
    var zoom: Double
        get() = _zoom
        set(value) {
            _zoom = value.coerceIn(MIN_ZOOM, MAX_ZOOM)
        }

    /** 是否为 100% 真实像素（允许浮点误差）。 */
    val isActualSize: Boolean get() = abs(_zoom - 1.0) < 0.001

    /** 放大到下一个档位。 */
    fun zoomIn() {
        for (stop in STOPS) {
            if (stop > _zoom + 0.001) {
                zoom = stop
                return
            }
        }
        zoom = MAX_ZOOM
    }

    /** 缩小到上一个档位。 */
    fun zoomOut() {
        for (i in STOPS.indices.reversed()) {
            if (STOPS[i] < _zoom - 0.001) {
                zoom = STOPS[i]
                return
            }
        }
        zoom = MIN_ZOOM
    }

    /**
     * 按比例连续缩放（滚轮 / 双指缩放用）。
     *
     * 与档位式不同：档位序列跨度很大（0.5 → 0.75 就是 1.5 倍），
     * 一格滚轮跳一档，锚点再怎么算都会觉得"画面猛地窜一下"。
     * 连续缩放按固定比例连乘，手感才跟得上手指位置。factor > 1 放大，< 1 缩小。
     */
    fun zoomBy(factor: Double) {
        if (factor <= 0 || factor.isNaN() || factor.isInfinite()) return
        zoom = _zoom * factor
    }

    fun reset() {
        zoom = 1.0
    }

    companion object {
        const val MIN_ZOOM: Double = 0.05
        const val MAX_ZOOM: Double = 16.0

        /**
         * 灯箱"适合窗口"的留白系数：画面最多占视口的 90%。
         * 留 10% 不是为好看：图正好贴边时看不出到底有没有超出边界，
         * 留一点白，一眼就知道图片是完整的。
         */
        const val FIT_MARGIN: Double = 0.9

        /** 用户可按档位循环的倍率序列，含 1.0。 */
        val STOPS: DoubleArray = doubleArrayOf(0.05, 0.1, 0.25, 0.5, 0.75, 1.0, 1.5, 2.0, 3.0, 4.0, 8.0, 16.0)

        /**
         * 把源图装进视口所需的倍率（相对原始像素）。
         *
         * 两条规则，按顺序判：
         *   1. **装得下就 1:1** —— 宽高都不超过视口时按实际尺寸显示，不放大也不为留白而缩；
         *   2. **装不下就缩到 90%** —— 超出哪个方向就按哪个方向压（都超出时取更紧的那一边）。
         *
         * [margin] 默认 1.0（贴满视口），灯箱传 [FIT_MARGIN]；对比视图两个并排小窗仍用 1.0。
         */
        fun fitZoom(
            sourceWidth: Int,
            sourceHeight: Int,
            viewportWidthDip: Double,
            viewportHeightDip: Double,
            dpiScale: Double,
            margin: Double = 1.0,
        ): Double {
            if (sourceWidth <= 0 || sourceHeight <= 0 || viewportWidthDip <= 0 || viewportHeightDip <= 0) {
                return 1.0
            }

            val viewportWidthPx = viewportWidthDip * dpiScale
            val viewportHeightPx = viewportHeightDip * dpiScale

            // 1:1 的含义是"一个源像素对一个物理像素"，所以这里比的是物理像素。
            if (sourceWidth <= viewportWidthPx && sourceHeight <= viewportHeightPx) {
                return 1.0.clamp()
            }

            val usable = margin.coerceIn(0.1, 1.0)
            val scale = min(
                viewportWidthPx * usable / sourceWidth,
                viewportHeightPx * usable / sourceHeight,
            )
            return scale.clamp()
        }

        private fun Double.clamp(): Double = coerceIn(MIN_ZOOM, MAX_ZOOM)
    }
}