package com.vesper.data.media

import com.vesper.core.layout.ThumbKey
import com.vesper.core.model.AssetEntry
import com.vesper.core.model.ScanBatch
import com.vesper.core.model.SessionId

/**
 * 扫描结果合并器：把异步到达的批次合成一份稳定列表。
 *
 * 与桌面 `GridViewModel.LoadAsync` 逐条对齐的 5 条语义：
 *  ① **过期会话的批次一律丢弃**：不追加、不计数、不改任何 UI 状态
 *     （用户已经切到别的目录，晚到的旧批次混进来会让列表"自己长东西"）；
 *  ② 追加式加载按**规范化路径**去重，重复只计数不追加；
 *  ③ 替换式加载清空重建（打开新文件夹、刷新）；
 *  ④ 收到终批即停止，后续批次不再接收；
 *  ⑤ 已载入列表的顺序 = 到达顺序，**不做二次排序**（排序是视图层的事，
 *     在这里排会让"增量追加"把用户正在看的位置打乱）。
 *
 * 纯逻辑：不碰线程、不碰 IO，批次由平台层送来，这里只决定"收下还是丢掉"。
 */
class ScanMerger {

    data class Outcome(
        val accepted: Int,
        val skipped: Int,
        val outdated: Boolean,
        val finished: Boolean,
    )

    private var session: SessionId? = null
    private var appendMode: Boolean = false
    private var finishedFlag: Boolean = false

    private val loaded = ArrayList<AssetEntry>()
    private var identities: HashSet<String>? = null

    var addedCount: Int = 0
        private set

    var skippedCount: Int = 0
        private set

    val finished: Boolean get() = finishedFlag

    /** 已载入的项（含被筛掉的）。返回只读视图，避免外部改到内部状态。 */
    val items: List<AssetEntry> get() = loaded

    val totalCount: Int get() = loaded.size

    /**
     * 开始一次加载。
     *
     * [append] 为 true 是**增量追加**：保留已载入项，按路径去重后追加新项
     * （用于"分多次拖入"）。为 false 是替换：清空重建。
     */
    fun begin(session: SessionId, append: Boolean = false) {
        this.session = session
        appendMode = append
        finishedFlag = false
        addedCount = 0
        skippedCount = 0

        if (!append) {
            loaded.clear()
            identities = null
        }
    }

    /**
     * 接收一个批次。**过期会话的批次直接返回 [Outcome.outdated]，不改任何状态。**
     */
    fun accept(batch: ScanBatch): Outcome {
        val current = session
        if (current == null || batch.session != current) {
            return Outcome(accepted = 0, skipped = 0, outdated = true, finished = finishedFlag)
        }
        if (finishedFlag) {
            return Outcome(accepted = 0, skipped = 0, outdated = false, finished = true)
        }

        var accepted = 0
        var skipped = 0
        var justFinished = false

        if (batch.items.isNotEmpty()) {
            if (appendMode) {
                val index = identities ?: HashSet<String>(loaded.size * 2).also { identities = it }
                if (index.isEmpty() && loaded.isNotEmpty()) {
                    for (entry in loaded) index.add(ThumbKey.normalizeIdentity(entry.path))
                }
                for (entry in batch.items) {
                    val identity = ThumbKey.normalizeIdentity(entry.path)
                    if (!index.add(identity)) {
                        skipped++
                        continue
                    }
                    loaded.add(entry)
                    accepted++
                }
            } else {
                loaded.addAll(batch.items)
                accepted = batch.items.size
            }
        }

        if (batch.isFinal) {
            finishedFlag = true
            justFinished = true
        }

        addedCount += accepted
        skippedCount += skipped
        return Outcome(accepted, skipped, outdated = false, finished = justFinished)
    }

    /**
     * 状态栏文案。**与桌面逐字对齐**：右侧还有一行"可见 N 项"，
     * 两个数字并排时必须有各自含义（载入总数 vs 筛选后可见）。
     */
    fun statusText(): String = if (appendMode) {
        "已添加 $addedCount 项（忽略 $skippedCount 项重复）· 共 $totalCount 项"
    } else {
        "已载入 $totalCount 项"
    }
}