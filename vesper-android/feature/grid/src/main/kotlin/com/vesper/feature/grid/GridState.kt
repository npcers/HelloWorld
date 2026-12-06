package com.vesper.feature.grid

import com.vesper.core.model.AssetEntry
import com.vesper.core.model.AssetId
import com.vesper.core.model.FilterEngine
import com.vesper.core.model.FilterOutcome
import com.vesper.core.model.ScanBatch
import com.vesper.core.model.SelectionModel
import com.vesper.core.model.SessionId
import com.vesper.core.model.SortField
import com.vesper.core.model.SortSpec
import com.vesper.data.media.ScanMerger

/**
 * 网格状态机的可测内核：**排序 → 筛选 → 可见集 → 选择清理 → 计数**。
 *
 * 桌面 `GridViewModel` 把这件事和 WPF 控件写在一起（4,000 多行），Android 拆开：
 * 本类只做纯逻辑，Compose 那边只读 [visible] 与计数、转发手势。
 *
 * 逐条对齐桌面的 6 条行为：
 *  ① 排序只改**可见顺序**，不改上游 `all` 的顺序（否则刷新会丢用户的排序）；
 *  ② 筛选结果无效/超时时**保留上一次有效可见集合**——不能变成空，也不能变成全集，
 *     否则用户按着 Ctrl 再点删除，范围就被悄悄放大了；
 *  ③ 每次可见集合变化都要 `SetVisible`，把已不可见的选择剔除（核心不变量）；
 *  ④ 计数值（可见/选中）在每次重建后同步，供状态栏与批量按钮判断；
 *  ⑤ 追加式加载按稳定 ID 保留选择（同路径同 ID 在 `AssetIdAllocator` 里保证）；
 *  ⑥ 排序/筛选变化**不主动清空选择**，只按可见性剔除。
 */
class GridState(
    private val merger: ScanMerger = ScanMerger(),
    private val filterEngine: FilterEngine = FilterEngine(),
) {

    /** 当前可见顺序（已排序 + 已筛选）。Compose 列表只读它。 */
    var visible: List<AssetEntry> = emptyList()
        private set

    val selection = SelectionModel()

    var sortSpec: SortSpec = SortSpec.DEFAULT
        private set

    var query: String? = null
        private set

    var useRegex: Boolean = false
        private set

    /** 筛选失败时的提示（正则无效/超时）。成功时为 null。 */
    var filterMessage: String? = null
        private set

    val visibleCount: Int get() = visible.size
    val selectedCount: Int get() = selection.count
    /** 已载入总数（含被筛掉的）。 */
    val totalCount: Int get() = merger.totalCount

    val allItems: List<AssetEntry> get() = merger.items

    fun begin(session: SessionId, append: Boolean = false) {
        merger.begin(session, append)
    }

    /** 接收一个批次。返回 true 表示列表发生变化、调用方应重建。 */
    fun acceptBatch(batch: ScanBatch): Boolean {
        val outcome = merger.accept(batch)
        if (outcome.outdated) return false
        if (outcome.accepted > 0) {
            rebuild()
        }
        return outcome.accepted > 0
    }

    fun setSort(field: SortField, descending: Boolean = sortSpec.descending) {
        sortSpec = SortSpec(field, descending)
        rebuild()
    }

    fun setDescending(descending: Boolean) {
        sortSpec = sortSpec.copy(descending = descending)
        rebuild()
    }

    fun setFilter(query: String?, useRegex: Boolean = this.useRegex) {
        this.query = query
        this.useRegex = useRegex
        rebuild()
    }

    /**
     * 重建可见集。排序在副本上做，筛选失败时保留上一次结果。
     *
     * 注意顺序：**先排序再筛选**。反过来会让筛选在全集上做、排序只作用在命中项上，
     * 结果是"筛选后的顺序"与"排序字段"对不上（桌面早先就是这个顺序，改过一次）。
     */
    fun rebuild() {
        val sorted = sortSpec.apply(merger.items)
        val result = filterEngine.apply(sorted, query, useRegex)

        filterMessage = result.message

        // 无效或超时：**保留上一次有效可见集合**，避免批量操作范围被悄悄放大。
        if (result.outcome == FilterOutcome.APPLIED) {
            visible = result.items
        }

        // 每次可见集合变化都要同步给选择模型：不可见项被剔除，锚点失效即置空。
        selection.setVisible(visible)
    }

    fun click(id: AssetId) {
        selection.toggle(id)
    }

    fun shiftClick(id: AssetId) {
        selection.extendTo(id)
    }

    fun selectSingle(id: AssetId) {
        selection.selectSingle(id)
    }

    fun selectAll() {
        selection.selectAll()
    }

    fun invert() {
        selection.invert()
    }

    fun clearSelection() {
        selection.clear()
    }

    /** 状态栏文案：两个数字必须各有含义（载入总数 vs 可见数）。 */
    fun statusText(): String {
        val base = merger.statusText()
        val visiblePart = "可见 $visibleCount 项"
        return if (selectedCount > 0) "$base · $visiblePart · 已选 $selectedCount" else "$base · $visiblePart"
    }
}