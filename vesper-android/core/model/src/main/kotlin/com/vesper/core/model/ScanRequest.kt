package com.vesper.core.model

/** 扫描请求。刷新时携带的选项决定白名单与子目录行为。 */
data class ScanRequest(
    /** 所属会话。UI 只接受与当前会话一致的批次。 */
    val session: SessionId,
    /** 要扫描的根（绝对路径或 content tree URI）。可含多个。 */
    val roots: List<String>,
    /** 是否递归子目录。 */
    val recurseSubdirectories: Boolean = true,
    /** 是否包含非媒体文件（文本等）。默认关闭。 */
    val includeNonMedia: Boolean = false,
    /** 散文件：不经目录枚举，直接加入列表。 */
    val looseFiles: List<String> = emptyList(),
)

/** 一批扫描结果。UI 按批合并，不逐项刷新。 */
data class ScanBatch(
    val session: SessionId,
    val root: String,
    val items: List<AssetEntry>,
    val isFinal: Boolean,
)

/**
 * 扫描能力的唯一入口。实现必须在后台线程工作。
 *
 * Android 侧由 `:data:media` 用 `callbackFlow` 实现（MediaStore 查询 + SAF 树遍历双通道）；
 * 这里保持纯 JVM 接口，不引入协程依赖，让 core 模块可被任意宿主复用。
 */
interface LibraryReader {
    fun scan(request: ScanRequest, onBatch: (ScanBatch) -> Boolean)
}