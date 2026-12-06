package com.vesper.core.layout

/**
 * 卡片视觉度量：由一个"卡片大小"基准值统一推导。
 *
 * 圆角、阴影、底部信息栏如果各写各的常数，卡片放大后圆角会显得越来越小、
 * 信息栏会显得越来越挤。这里让它们随基准等比变化，视觉比例才稳定。
 *
 * 基准 [targetTileSize] 是期望的图块高度（DIP）。实际行高由宽度与宽高比决定，
 * 但视觉细节按这个基准推导，因此拖动滑块时"整张卡片看起来一起变大"。
 */
data class CardMetrics(val targetTileSize: Double) {

    /** 底部信息栏高度（DIP）。**固定值，不随卡片大小变化**，全项目唯一定义处。 */
    val infoBarHeight: Double get() = FIXED_INFO_BAR_HEIGHT

    /**
     * 卡片圆角半径：基准 × 0.05，向上取整。
     * 取整方向很重要：70 × 0.05 = 3.5，向下取整会得到 3 这种边缘发虚的值。
     */
    val cornerRadius: Double get() = maxOf(MIN_CORNER_RADIUS, kotlin.math.ceil(targetTileSize * CORNER_RATIO))

    /** 阴影模糊半径。 */
    val shadowBlur: Double get() = maxOf(2.0, targetTileSize * SHADOW_BLUR_RATIO)

    /** 阴影位移。 */
    val shadowDepth: Double get() = maxOf(1.0, targetTileSize * SHADOW_DEPTH_RATIO)

    companion object {
        /** 滑块下限：小图模式。 */
        const val MIN_TILE_SIZE: Double = 70.0

        /** 滑块上限：大图模式。 */
        const val MAX_TILE_SIZE: Double = 320.0

        /** 默认值。 */
        const val DEFAULT_TILE_SIZE: Double = 170.0

        /**
         * 底部信息栏高度（DIP），固定值。
         *
         * 卡片总高 = 图块高 + 信息栏高；图片宽高比只作用于图块部分，
         * 忘了扣掉它算出的图块比例就会偏小，图片要么被裁、要么留白。
         */
        const val FIXED_INFO_BAR_HEIGHT: Double = 15.0

        private const val CORNER_RATIO = 0.05
        private const val MIN_CORNER_RADIUS = 4.0
        private const val SHADOW_BLUR_RATIO = 0.032
        private const val SHADOW_DEPTH_RATIO = 0.016

        /**
         * 末行多名卡片时的行高容差（相对上一行行高的倍数）。
         * **只有一条公式，没有"降级分支"**：末行行高 = min(拉满所需, 锚点 × 容差)。
         */
        const val LAST_ROW_TOLERANCE: Double = 1.25

        /**
         * 末行只有一张卡片时的容差。
         * **与 [LAST_ROW_TOLERANCE] 取值相同**：末行不论几张，一律按"锚点 × 1.25"。
         * 保留独立名字是为了让"单图"这个情形可见可调。
         */
        const val LAST_ROW_TOLERANCE_SINGLE: Double = LAST_ROW_TOLERANCE

        /** 由基准值构造，自动钳制到允许区间。 */
        fun from(tileSize: Double): CardMetrics =
            CardMetrics(tileSize.coerceIn(MIN_TILE_SIZE, MAX_TILE_SIZE))

        /** 默认度量。 */
        val DEFAULT: CardMetrics get() = from(DEFAULT_TILE_SIZE)
    }
}