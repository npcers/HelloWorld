package com.vesper.core.layout

import com.vesper.core.model.AssetEntry
import kotlin.math.max
import kotlin.math.min

/** 行内一项：素材下标 + 宽高比。 */
data class RowItem(val index: Int, val aspect: Double)

/**
 * 一行：只记录成员与宽高比之和，**不含像素宽度**。
 * 具体宽度由实际布局宽度推出，因此不存在"预算宽度与实际布局宽度不一致"的问题。
 */
data class FlowRow(val items: List<RowItem>, val aspectSum: Double) {
    val count: Int get() = items.size
}

/**
 * 等高流水排布的分组规则。
 *
 * 关键设计：这里**只决定"哪些图共处一行"**，不决定像素宽度与行高。
 * 行高在真实布局宽度下计算（[rowHeightForRow]）：
 *   行高 = (可用宽度 − 间距总和) / 宽高比之和
 * 于是每行宽度精确等于可用宽度，左右自然对齐，间距恒等，而各行行高可以不同。
 */
object FlowLayout {

    /** 目标行高。仅用于分组，最终行高由实际宽度决定。 */
    const val TARGET_ROW_HEIGHT: Double = 140.0

    const val MIN_ROW_HEIGHT: Double = 48.0

    const val MAX_TILES_PER_ROW: Int = 24

    /** 宽高比允许区间。极端比例会把整行高度推到不可用。 */
    const val MIN_ASPECT: Double = 0.32

    const val MAX_ASPECT: Double = 6.0

    /**
     * 按目标行高与估算宽度分组。
     *
     * [availableWidth] 只影响"分几行、每行放几张"，不影响正确性——
     * 真正宽度与行高由布局阶段用实测宽度重新计算。即使估算偏差几十像素，
     * 也只是分组略有不同，绝不会造成裁切。
     */
    fun build(
        items: List<AssetEntry>,
        availableWidth: Double,
        targetRowHeight: Double,
        gap: Double,
    ): List<FlowRow> {
        if (items.isEmpty()) return emptyList()

        // 分组目标只用于"一行放几张"，钳到滑块合法范围即可。
        val target = targetRowHeight.coerceIn(MIN_ROW_HEIGHT, CardMetrics.MAX_TILE_SIZE)
        val spacing = max(0.0, gap)
        val width = max(1.0, availableWidth)

        val rows = ArrayList<FlowRow>()
        var current = ArrayList<RowItem>(MAX_TILES_PER_ROW)
        var aspectSum = 0.0

        for (i in items.indices) {
            val aspect = normalize(items[i].aspectRatio)
            val projected = (aspectSum + aspect) * target + (spacing * current.size)

            if (current.isNotEmpty() && (projected > width || current.size >= MAX_TILES_PER_ROW)) {
                rows.add(FlowRow(current, aspectSum))
                current = ArrayList(MAX_TILES_PER_ROW)
                aspectSum = 0.0
            }

            current.add(RowItem(i, aspect))
            aspectSum += aspect
        }

        if (current.isNotEmpty()) {
            rows.add(FlowRow(current, aspectSum))
        }

        return rows
    }

    /**
     * 求末行应使用的行高上限（`null` 表示不限制）。
     *
     * 这是末行策略的**唯一入口**，只有一条公式，没有分支降级：
     *
     *     上限 = 锚点 × 容差
     *     锚点 = 上一行行高 ?? 滑块目标值
     *
     * 锚点回落滑块值的原因：列表只有一行（只拖入一张图）时没有"上一行"，
     * 而滑块值恰好是用户明确表达过的"期望图块高度"，是唯一合理的替代。
     *
     * **"整个列表只有一行"同样收缩，不设例外**：拖入 3 张图时这一行既是首行也是末行，
     * 仍按滑块值定上限——网格观感来自"卡片大小与滑块一致"，而不是"铺满宽度"。
     * 想看大图应该进灯箱。
     */
    fun resolveLastRowCap(
        previousRowHeight: Double?,
        targetRowHeight: Double,
        lastRowCount: Int,
    ): Double {
        val anchor = if (previousRowHeight != null && previousRowHeight > 0) {
            previousRowHeight
        } else {
            max(MIN_ROW_HEIGHT, targetRowHeight)
        }

        // 末行不论几张，容差一致（1.25）；保留 lastRowCount 参数是为了让
        // "按张数差异化"这条口子留着可调，但当前不区分——规则越少越不容易出矛盾。
        val tolerance = if (lastRowCount <= 1) {
            CardMetrics.LAST_ROW_TOLERANCE_SINGLE
        } else {
            CardMetrics.LAST_ROW_TOLERANCE
        }

        return max(MIN_ROW_HEIGHT, anchor * tolerance)
    }

    /**
     * 求"某张图所在行有几张"。**分组判据的唯一实现**，与 [build] 完全同构。
     *
     * 抽出它是为了让"估算档位"与"真实分组"不可能再对不上 —— 这个坑踩过两次：
     *   · 第一次：估算钳到 480，真实不限
     *   · 第二次：估算假设"独占整行"，真实一行 6 张，档位虚高 6 倍
     * 两次根因都是"估算自己另写一套规则"，所以这里不提供第二种算法。
     */
    fun tilesInRow(
        aspect: Double,
        availableWidth: Double,
        targetRowHeight: Double,
        gap: Double,
    ): Int {
        val a = normalize(aspect)
        val target = targetRowHeight.coerceIn(MIN_ROW_HEIGHT, CardMetrics.MAX_TILE_SIZE)
        val spacing = max(0.0, gap)
        val width = max(1.0, availableWidth)

        var count = 0
        var aspectSum = 0.0

        while (count < MAX_TILES_PER_ROW) {
            val projected = (aspectSum + a) * target + (spacing * count)
            if (count > 0 && projected > width) break
            count++
            aspectSum += a
        }

        return max(1, count)
    }

    /**
     * **求某张图所在行的真实行高（DIP）—— 估算档位必须用它。**
     *
     * 步骤与真实布局一致：① 本行几张（[tilesInRow]）② 行高 = (可用宽 − 间距) / 宽高比之和
     * ③ 套末行放大上限（[resolveLastRowCap]）。估算与布局共用这一条路径，
     * 所以不可能再出现"估算 978 / 实际 158"这类偏差。
     */
    fun rowHeightFor(
        aspect: Double,
        availableWidth: Double,
        targetRowHeight: Double,
        gap: Double,
    ): Double {
        val a = normalize(aspect)
        val count = tilesInRow(a, availableWidth, targetRowHeight, gap)
        val spacing = max(0.0, gap)
        val width = max(1.0, availableWidth)

        val gaps = spacing * (count - 1)
        var height = max(1.0, width - gaps) / (a * count)
        height = max(MIN_ROW_HEIGHT, height)

        // 末行放宽：与真实布局用同一个上限函数，规则只有一处。
        val cap = resolveLastRowCap(targetRowHeight, targetRowHeight, count)
        return min(height, cap)
    }

    /**
     * 求"给定一整行"的填满行高。**只做几何计算，不套末行上限。**
     *
     * 与 [rowHeightFor] 的分工：本方法算"填满宽度需要多高"，是纯几何量；
     * [rowHeightFor] 额外套"末行 1.25 放大上限"，用于估算单张图的档位。
     * 布局对普通行用本方法（保证精确填满），只对末行再套上限。
     */
    fun rowHeightForRow(row: FlowRow, availableWidth: Double, gap: Double): Double {
        if (row.count == 0 || row.aspectSum <= 0) return MIN_ROW_HEIGHT

        val spacing = max(0.0, gap)
        val width = max(1.0, availableWidth)

        val gaps = spacing * (row.count - 1)
        val height = max(1.0, width - gaps) / row.aspectSum
        return max(MIN_ROW_HEIGHT, height)
    }

    /** 该行在给定行高下的总宽，用于校验"是否精确填满"。 */
    fun widthAt(row: FlowRow, height: Double, gap: Double): Double =
        (height * row.aspectSum) + (gap * max(0, row.count - 1))

    private fun normalize(aspect: Double): Double {
        if (aspect.isNaN() || aspect.isInfinite() || aspect <= 0) {
            return 4.0 / 3.0
        }
        return aspect.coerceIn(MIN_ASPECT, MAX_ASPECT)
    }
}