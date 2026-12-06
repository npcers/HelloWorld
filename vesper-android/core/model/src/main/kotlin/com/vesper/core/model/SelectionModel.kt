package com.vesper.core.model

/**
 * 选择模型。以资产 ID 为键，与行号、容器无关，因此虚拟化回收不会影响选择。
 *
 * **核心不变量：选择永远不包含当前可见集合之外的项。**
 * 切换筛选即清除不可见选择，并用集合表达跨视图累积。
 */
class SelectionModel {

    private val selected = LinkedHashSet<AssetId>()

    /** 当前可见顺序，全选、Shift 区间都以它为准。 */
    private var visible: List<AssetEntry> = emptyList()

    /** 锚点：Shift 扩选的起点。锚点消失后置空。 */
    var anchor: AssetId? = null
        private set

    val count: Int get() = selected.size

    val selectedIds: Set<AssetId> get() = selected

    fun isSelected(id: AssetId): Boolean = selected.contains(id)

    /** 可见集合变化时调用：清除已不可见的选择，但保留仍可见的锚点。 */
    fun setVisible(visible: List<AssetEntry>) {
        this.visible = visible

        val alive = HashSet<AssetId>(visible.size)
        for (entry in visible) alive.add(entry.id)

        selected.removeAll { !alive.contains(it) }

        val currentAnchor = anchor
        if (currentAnchor != null && !alive.contains(currentAnchor)) {
            anchor = null
        }
    }

    /** 单选（清空后选一项），并把它设为锚点。 */
    fun selectSingle(id: AssetId) {
        selected.clear()
        if (exists(id)) {
            selected.add(id)
            anchor = id
        }
    }

    /**
     * 整体替换为给定这批项（按给定顺序）。
     *
     * 与逐个 [toggle] 的区别：这是"设定"而不是"切换"，
     * 用于临时借选区（右键操作单选目标）之后原样还原。
     * 不在可见集合里的项会被丢弃——不变量仍然成立。
     */
    fun set(entries: List<AssetEntry>) {
        selected.clear()
        anchor = null
        for (entry in entries) {
            if (exists(entry.id)) {
                selected.add(entry.id)
                if (anchor == null) anchor = entry.id
            }
        }
    }

    /** 切换一项（单击），并把它设为锚点。不清其他已选项。 */
    fun toggle(id: AssetId) {
        if (!exists(id)) return
        if (!selected.remove(id)) {
            selected.add(id)
        }
        anchor = id
    }

    /**
     * Shift 扩选：把从锚点到目标的区间**并入**当前选择，而不是替换或清空。
     *
     * 反选语义：当目标项**本身已被选中**时，Shift 点击对区间内的项做取消，
     * 这样"Shift 加一段"与"Shift 撤一段"用同一手势，符合资源管理器与看图工具的习惯。
     * 区间内原本未选中的项在反选模式下保持原状，不产生"越撤越多"的意外。
     */
    fun extendTo(target: AssetId) {
        val targetIndex = indexOf(target)
        if (targetIndex < 0) return

        val currentAnchor = anchor
        val anchorIndex = if (currentAnchor == null) -1 else indexOf(currentAnchor)

        if (anchorIndex < 0) {
            // 没有有效锚点：只处理目标这一项，不清空已有选择。
            if (!selected.contains(target)) selected.add(target)
            anchor = target
            return
        }

        val from = minOf(anchorIndex, targetIndex)
        val to = maxOf(anchorIndex, targetIndex)

        // 目标已选 → 本区间做取消；目标未选 → 本区间做加入。
        val remove = selected.contains(target)

        for (i in from..to) {
            val id = visible[i].id
            if (remove) selected.remove(id) else selected.add(id)
        }
    }

    /** 全选当前可见集合。 */
    fun selectAll() {
        selected.clear()
        for (entry in visible) selected.add(entry.id)
        if (visible.isNotEmpty()) anchor = visible[0].id
    }

    /** 反选当前可见集合。 */
    fun invert() {
        val next = ArrayList<AssetId>(visible.size)
        for (entry in visible) {
            if (!selected.contains(entry.id)) next.add(entry.id)
        }
        selected.clear()
        selected.addAll(next)
    }

    fun clear() {
        selected.clear()
        anchor = null
    }

    /** 按可见顺序返回已选项，供批量操作固化快照。 */
    fun snapshot(): List<AssetEntry> {
        val result = ArrayList<AssetEntry>(selected.size)
        for (entry in visible) {
            if (selected.contains(entry.id)) result.add(entry)
        }
        return result
    }

    private fun exists(id: AssetId): Boolean = indexOf(id) >= 0

    private fun indexOf(id: AssetId): Int {
        for (i in visible.indices) {
            if (visible[i].id == id) return i
        }
        return -1
    }
}