package com.vesper.core.model

/**
 * 单个文件操作的结果。
 *
 * **为什么用枚举而不是 Boolean**：设计文档要求"把失败设计成正常结果"——
 * 用户需要知道哪些成功、哪些失败、哪些根本没做。Boolean 会把这四种压成一个 false。
 */
enum class OperationOutcome {
    /** 尚未处理（用户取消或中断）。 */
    NOT_PROCESSED,

    /** 操作成功，目标已就位。 */
    SUCCEEDED,

    /** 源与目标指向同一文件，无需操作。**不计入成功数。** */
    SAME_FILE,

    /** 已复制，但源文件未能删除（跨卷移动的中间态）。 */
    COPIED_SOURCE_REMAINS,

    /** 目标已存在且未允许覆盖，跳过。 */
    SKIPPED_EXISTING,

    /** 没有权限。 */
    ACCESS_DENIED,

    /** 源文件不存在。 */
    SOURCE_MISSING,

    /** 磁盘空间不足。 */
    DISK_FULL,

    /** 跨卷复制过程中断，目标不完整。 */
    COPY_INTERRUPTED,

    /** 回收站不可用。**绝不因此降级为永久删除。** */
    RECYCLE_UNAVAILABLE,

    /** 用户取消。 */
    CANCELED,

    /** 其他未分类失败。 */
    FAILED,

    /** 磁盘状态不确定，需人工核实（如删除后无法确认）。 */
    INDETERMINATE,
}

/** 一项操作的完整结果。包含源/目标与原因：用户要能定位到底哪个文件出了什么问题。 */
data class FileOperationResult(
    val sourcePath: String,
    /** 目标路径。重命名/移动/复制时有值；回收站操作可能为 null。 */
    val targetPath: String? = null,
    val outcome: OperationOutcome,
    /** 面向用户的原因说明。成功时为 null。 */
    val message: String? = null,
    /** 异常详情，供日志与"查看详情"。 */
    val detail: String? = null,
) {
    /** 是否计为成功（SameFile 不算成功，因为它什么也没做）。 */
    val isSuccess: Boolean get() = outcome == OperationOutcome.SUCCEEDED

    /** 是否需要用户关注。 */
    val needsAttention: Boolean
        get() = outcome != OperationOutcome.SUCCEEDED && outcome != OperationOutcome.SAME_FILE
}

/** 操作类型。 */
enum class FileOperationKind {
    COPY,
    MOVE,
    RENAME,
    RECYCLE,

    /**
     * 复制为：把一个文件另存到用户指定的**完整路径**（可改名）。
     * 与 COPY 的区别只有目标语义；**明确不是格式转换**（原格式另存）。
     */
    COPY_AS,

    /**
     * 永久删除：**不可恢复**，直接从磁盘抹掉。
     *
     * 独立成一个 Kind，而不是让 RECYCLE 在失败时偷偷降级：
     * 回收站不可用时自动改永久删除，是"用户以为可恢复、实际不可"——
     * 这条界限必须由用户显式跨过（界面层会先弹一次确认）。
     */
    DELETE_PERMANENT,
}

/** 重名处理策略。 */
enum class ConflictPolicy {
    /** 跳过，保留原目标文件。**默认。** */
    SKIP,

    /** 保留两份：自动改名追加序号。 */
    KEEP_BOTH,

    /** 覆盖目标。仅在用户明确选择时使用。 */
    OVERWRITE,
}

/** 一次操作的请求描述。 */
data class FileOperationRequest(
    val kind: FileOperationKind,
    /** 待处理的源文件路径（已凝固的快照，执行期间不变）。 */
    val sources: List<String>,
    /** 目标目录（复制/移动）或完整新路径（重命名/另存）。 */
    val destination: String? = null,
    /** 重名策略。默认跳过，**绝不静默覆盖**。 */
    val conflict: ConflictPolicy = ConflictPolicy.SKIP,
)

/**
 * 一次批量操作的整体结果。
 *
 * 汇总文案按设计文档措辞规范：「已回收 8，失败 1，未处理 3」——而不是「部分成功」。
 * 用户需要确切数字，模糊措辞会让人不敢继续。
 */
data class BatchOperationResult(
    val kind: FileOperationKind,
    val items: List<FileOperationResult>,
) {
    /** 成功项数量。 */
    val succeededCount: Int get() = items.count { it.isSuccess }

    /** 失败项数量（含跳过、无权限、磁盘满等）。 */
    val failedCount: Int
        get() = items.count {
            it.outcome != OperationOutcome.SUCCEEDED &&
                it.outcome != OperationOutcome.SAME_FILE &&
                it.outcome != OperationOutcome.NOT_PROCESSED &&
                it.outcome != OperationOutcome.CANCELED
        }

    /** 未处理项数量（用户取消或中断留下的）。 */
    val notProcessedCount: Int
        get() = items.count {
            it.outcome == OperationOutcome.NOT_PROCESSED || it.outcome == OperationOutcome.CANCELED
        }

    /** 无需操作项数量（源目标相同）。 */
    val sameFileCount: Int get() = items.count { it.outcome == OperationOutcome.SAME_FILE }

    /** 是否有任何需要用户注意的项。 */
    val hasProblems: Boolean get() = failedCount > 0 || notProcessedCount > 0

    /**
     * 面向用户的一句话总结。数字必须准确，
     * **不能把"复制了但没删源"算成"已移动"**（那正是跨卷移动失败时的状态）。
     */
    val summary: String
        get() {
            val verb = when (kind) {
                FileOperationKind.COPY -> "已复制"
                FileOperationKind.MOVE -> "已移动"
                FileOperationKind.RENAME -> "已重命名"
                FileOperationKind.RECYCLE -> "已回收"
                FileOperationKind.COPY_AS -> "已另存为"
                FileOperationKind.DELETE_PERMANENT -> "已永久删除"
            }

            val parts = ArrayList<String>()
            parts.add("$verb $succeededCount")

            // "已复制但源仍在"单独计数，绝不并入成功。
            val remains = items.count { it.outcome == OperationOutcome.COPIED_SOURCE_REMAINS }
            if (remains > 0) parts.add("源仍在 $remains")
            if (sameFileCount > 0) parts.add("无需操作 $sameFileCount")
            if (failedCount > 0) parts.add("失败 $failedCount")
            if (notProcessedCount > 0) parts.add("未处理 $notProcessedCount")
            if (items.any { it.outcome == OperationOutcome.INDETERMINATE }) parts.add("部分待核实")

            return parts.joinToString("，")
        }
}