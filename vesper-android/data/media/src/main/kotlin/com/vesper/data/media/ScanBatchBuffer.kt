package com.vesper.data.media

import com.vesper.core.model.AssetEntry

/**
 * 批次缓冲。**取走时换新列表**，避免调用方继续往里追加已发出的批次。
 *
 * 桌面注释里记了这条的原因：曾经 `Take()` 返回同一个 List 实例，
 * 后续 `Add` 会把已经交给 UI 的批次悄悄改长——UI 那边正在遍历，轻则重复项，重则并发修改异常。
 *
 * 不按时间片凑批：时间片会让大目录的首屏变慢（桌面实测结论），
 * 所以判据只有"攒够 [capacity] 项"与"扫描结束"。
 */
class ScanBatchBuffer(val capacity: Int = DEFAULT_CAPACITY) {

    private var items: ArrayList<AssetEntry> = ArrayList(capacity.coerceAtLeast(1))

    val count: Int get() = items.size

    /** 加入一项。返回 true 表示已攒够一批，调用方应立即 [take]。 */
    fun add(entry: AssetEntry): Boolean {
        items.add(entry)
        return items.size >= capacity
    }

    val isNotEmpty: Boolean get() = items.isNotEmpty()

    /** 取走当前这批，内部换成一个新列表。 */
    fun take(): List<AssetEntry> {
        val taken = items
        items = ArrayList(capacity.coerceAtLeast(1))
        return taken
    }

    companion object {
        /** 与桌面一致：每批 64 项。 */
        const val DEFAULT_CAPACITY: Int = 64
    }
}