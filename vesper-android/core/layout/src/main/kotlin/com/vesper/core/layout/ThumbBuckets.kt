package com.vesper.core.layout

import kotlin.math.ceil
import kotlin.math.max
import kotlin.math.min

/** 缩略图用途。用途进入缓存键，Grid / Poster / Detail 互不覆盖。 */
enum class ThumbPurpose {
    /** 网格卡片。 */
    GRID,

    /** 视频静态海报。 */
    POSTER,

    /** 灯箱与对比的详图。 */
    DETAIL;

    /** 进缓存键的用途字母；与桌面一致（g / p / d），便于两端排查时对照。 */
    val tag: String
        get() = when (this) {
            GRID -> "g"
            POSTER -> "p"
            DETAIL -> "d"
        }
}

/**
 * 缩略图档位策略：以物理像素为入口，按内部档位向上取整，
 * 避免为每张图各自生成一套尺寸。
 */
object ThumbBuckets {

    /**
     * 内部档位（长边物理像素）。三种用途共用同一套，共 **12 档，从 256 起**。
     *
     * 高端必须覆盖到"源图的可能尺寸"，否则大图在灯箱 100% 时会糊：
     * 现在补到 8192 / 12288，覆盖 140 MP 图（长边 13663）。
     */
    val EDGES: IntArray = intArrayOf(256, 384, 512, 768, 1024, 1536, 2048, 3072, 4096, 6144, 8192, 12288)

    /** 最小档：低于它的需求一律钳到这里。 */
    const val MIN_EDGE: Int = 256

    /** 兜底上限（必须出现在 [EDGES] 里）。 */
    const val MAX_EDGE: Int = 12288

    /**
     * 把需要的物理像素长边向上取到最近的档位。
     *
     * 传 0 或负数按最小档处理，不返回 0，避免生成无效键。
     * **超出档位表时直接用需求值本身，不截断**——截到 [MAX_EDGE] 会让超大图在 100% 时糊，
     * 调用方已用 min(needed, sourceLong) 钳过，不会产生超过源图的荒唐请求。
     */
    fun snapUp(requiredLongEdge: Int): Int {
        if (requiredLongEdge <= EDGES[0]) {
            return EDGES[0]
        }
        for (edge in EDGES) {
            if (edge >= requiredLongEdge) {
                return edge
            }
        }
        return if (requiredLongEdge > MAX_EDGE) requiredLongEdge else MAX_EDGE
    }

    /**
     * 按格内可用空间、源尺寸与 DPI 比例计算请求档位。
     * 只返回不超过源长边的档位：不做无意义放大。
     *
     * @throws IllegalArgumentException 任一输入非正数时抛出（与桌面 ArgumentOutOfRange 对应）。
     */
    fun forBox(
        boxWidthDip: Double,
        boxHeightDip: Double,
        dpiScale: Double,
        sourceWidth: Int,
        sourceHeight: Int,
        minEdge: Int = MIN_EDGE,
    ): Int {
        require(sourceWidth > 0 && sourceHeight > 0) { "源尺寸必须为正数。" }
        require(boxWidthDip > 0 && boxHeightDip > 0) { "可用空间必须为正数。" }
        require(dpiScale > 0) { "DPI 比例必须为正数。" }

        val boxWidthPx = boxWidthDip * dpiScale
        val boxHeightPx = boxHeightDip * dpiScale

        val fill = min(boxWidthPx / sourceWidth, boxHeightPx / sourceHeight)
        val longEdge = ceil(max(sourceWidth, sourceHeight) * min(fill, 1.0)).toInt()

        val lowerBound = max(minEdge, EDGES[0])
        return max(lowerBound, snapUp(longEdge))
    }

    /**
     * 是否值得直通原图：源长边不超过请求档位时不重新编码。
     * 注意这是"不编码"，不是"直接把源 URI 绑到控件"。
     */
    fun shouldPassthrough(sourceWidth: Int?, sourceHeight: Int?, edge: Int): Boolean {
        if (sourceWidth == null || sourceWidth <= 0) return false
        if (sourceHeight == null || sourceHeight <= 0) return false
        return max(sourceWidth, sourceHeight) <= edge
    }
}