package com.vesper.core.model

/**
 * 一个集合。真源是磁盘（或 SAF）上的文件夹：`视图集合/名称`。
 *
 * **没有 Id，名字就是身份。** "数据库记录 + 自增 Id + 加入时间"那套与文件夹
 * 并行存在过一段时间，两套身份必然漂移；桌面已在 2026-12-03 整体移除。
 */
data class CollectionFolder(
    val name: String,
    val directoryPath: String,
    val fileCount: Int,
)

/** 复制进集合的结果。跳过的不算失败——多半是同名同大小的同一份文件。 */
data class CollectionCopyResult(
    val added: Int,
    val skipped: Int,
    val problems: List<String> = emptyList(),
) {
    companion object {
        val EMPTY: CollectionCopyResult = CollectionCopyResult(0, 0, emptyList())
    }
}

/**
 * 集合存储：把一个集合当成一个文件夹来管。
 *
 * 集合**真的把文件复制一份进来**，而不是只登记一个标记——
 * 好处是集合可被别的程序直接使用，代价是占双份空间，且副本与原件从此各自独立。
 */
interface CollectionStore {

    /** 集合的根目录（Android 侧为 SAF 树或应用私有目录，后续可在设置里改）。 */
    val rootDirectory: String

    /** 根目录不可用时的原因；null 表示可用。 */
    val unavailableReason: String?

    /** 列出全部集合，按名称排序。 */
    fun list(): List<CollectionFolder>

    /** 新建集合（建目录）。名称非法或已存在时抛 [IllegalStateException]。 */
    fun create(name: String): CollectionFolder

    /** 改名（目录改名）。 */
    fun rename(currentName: String, newName: String): CollectionFolder

    /** 列出集合里的素材文件（绝对路径 / URI，按名称排序）。 */
    fun listFiles(name: String): List<String>

    /** 把源文件**复制**进来。重名但大小相同视为已存在。 */
    fun addFiles(name: String, sourcePaths: List<String>): CollectionCopyResult

    /**
     * 把集合内的副本移入回收站，返回成功数。
     *
     * **只接受位于该集合目录内的路径**：传进来别的路径一律忽略，
     * 避免"移出集合"误删用户的原件。回收站不可用时不降级为永久删除。
     */
    fun removeFiles(name: String, filePaths: List<String>): Int

    /** 删除整个集合（目录移入回收站，可还原）。 */
    fun deleteToRecycle(name: String)
}