package com.vesper.app.media

import android.content.ContentUris
import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.MediaStore
import com.vesper.core.model.AssetEntry
import com.vesper.core.model.FileStamp
import com.vesper.core.model.LibraryReader
import com.vesper.core.model.MediaKind
import com.vesper.core.model.MediaTypes
import com.vesper.core.model.ScanBatch
import com.vesper.core.model.ScanRequest
import com.vesper.data.media.AssetIdAllocator
import com.vesper.data.media.ScanBatchBuffer

/**
 * 双通道扫描：MediaStore（相对路径前缀）与 SAF（文档树）。
 *
 * ⚠️ 骨架代码：**未编译、未真机**。本机要验证的点在文件末尾。
 *
 * 为什么要两条通道：
 *  - MediaStore 快、有系统索引，但**只看得到系统认可的媒体**，且 RELATIVE_PATH 在
 *    某些厂商 ROM 上缺失；
 *  - SAF 能读任意目录（用户授权的树），但逐个 `DocumentsContract` 查询慢一个量级。
 * 生产顺序应是"先 MediaStore 出首屏，SAF 补缺"，本骨架先按 root 类型二选一。
 *
 * 与纯逻辑层的关系：本类只负责"把系统数据变成 ScanBatch"，合并、去重、会话过期丢弃
 * 全在 `ScanMerger` 里（已单测），所以这里不做任何去重判断。
 */
class MediaStoreScanner(
    private val context: Context,
    private val allocator: AssetIdAllocator = AssetIdAllocator(),
    private val batchSize: Int = ScanBatchBuffer.DEFAULT_CAPACITY,
) : LibraryReader {

    override fun scan(request: ScanRequest, onBatch: (ScanBatch) -> Boolean) {
        // ① 散文件（分享/拖入）：来源是文件自己。
        if (request.looseFiles.isNotEmpty()) {
            if (!scanLooseFiles(request, onBatch)) return
        }

        // ② 每个 root：content:// 走 SAF，其余按 RELATIVE_PATH 前缀走 MediaStore。
        for (root in request.roots) {
            val keepGoing = if (root.startsWith("content://")) {
                scanTree(root, request, onBatch)
            } else {
                scanMediaStore(root, request, onBatch)
            }
            if (!keepGoing) return
        }

        // ③ 终批：空前缀 + 空列表，`ScanMerger` 靠它收尾。
        onBatch(ScanBatch(request.session, "", emptyList(), isFinal = true))
    }

    private fun scanLooseFiles(request: ScanRequest, onBatch: (ScanBatch) -> Boolean): Boolean {
        val buffer = ScanBatchBuffer(batchSize)
        for (path in request.looseFiles) {
            val uri = runCatching { Uri.parse(path) }.getOrNull() ?: continue
            val entry = entryFor(uri, request.includeNonMedia, sourceRoot = path) ?: continue
            if (buffer.add(entry)) {
                if (!onBatch(ScanBatch(request.session, "", buffer.take(), false))) return false
            }
        }
        return if (buffer.isNotEmpty) {
            onBatch(ScanBatch(request.session, "", buffer.take(), false))
        } else {
            true
        }
    }

    /**
     * MediaStore 通道。[root] 是 RELATIVE_PATH 前缀（如 `DCIM/`、`Pictures/微信/`）。
     * 传空串表示"全部媒体"。
     */
    private fun scanMediaStore(root: String, request: ScanRequest, onBatch: (ScanBatch) -> Boolean): Boolean {
        val collection = MediaStore.Files.getContentUri(MediaStore.VOLUME_EXTERNAL)

        val projection = arrayOf(
            MediaStore.MediaColumns._ID,
            MediaStore.MediaColumns.DISPLAY_NAME,
            MediaStore.MediaColumns.SIZE,
            MediaStore.MediaColumns.DATE_MODIFIED,
            // MEDIA_TYPE 只挂在 Files.FileColumns 上，MediaColumns 没有这个常量。
            MediaStore.Files.FileColumns.MEDIA_TYPE,
            MediaStore.MediaColumns.WIDTH,
            MediaStore.MediaColumns.HEIGHT,
            MediaStore.MediaColumns.RELATIVE_PATH,
        )

        val mediaTypes = if (request.includeNonMedia) {
            null
        } else {
            "${MediaStore.Files.FileColumns.MEDIA_TYPE} IN (" +
                "${MediaStore.Files.FileColumns.MEDIA_TYPE_IMAGE}," +
                "${MediaStore.Files.FileColumns.MEDIA_TYPE_VIDEO})"
        }

        val prefix = root.trimEnd('/')
        val selection = if (prefix.isEmpty()) {
            mediaTypes
        } else {
            val pathClause = "${MediaStore.MediaColumns.RELATIVE_PATH} LIKE ?"
            if (mediaTypes == null) pathClause else "$mediaTypes AND $pathClause"
        }
        val args = if (prefix.isEmpty()) null else arrayOf("$prefix%")

        val buffer = ScanBatchBuffer(batchSize)
        try {
            context.contentResolver.query(collection, projection, selection, args, null)?.use { cursor ->
                val idCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns._ID)
                val nameCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.DISPLAY_NAME)
                val sizeCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.SIZE)
                val modCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.DATE_MODIFIED)
                val typeCol = cursor.getColumnIndexOrThrow(MediaStore.Files.FileColumns.MEDIA_TYPE)
                val widthCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.WIDTH)
                val heightCol = cursor.getColumnIndexOrThrow(MediaStore.MediaColumns.HEIGHT)

                while (cursor.moveToNext()) {
                    val id = cursor.getLong(idCol)
                    val name = cursor.getString(nameCol) ?: continue
                    val size = cursor.getLong(sizeCol)
                    val modifiedSeconds = cursor.getLong(modCol)
                    val mediaType = cursor.getInt(typeCol)

                    val kind = when (mediaType) {
                        MediaStore.Files.FileColumns.MEDIA_TYPE_IMAGE -> MediaKind.Image
                        MediaStore.Files.FileColumns.MEDIA_TYPE_VIDEO -> MediaKind.Video
                        else -> MediaTypes.classify(name)
                    }
                    if (kind == MediaKind.Unknown && !request.includeNonMedia) continue

                    val uri = ContentUris.withAppendedId(collection, id)
                    val stamp = FileStamp.fromEpochMillis(size, modifiedSeconds * 1000L)
                    val entry = AssetEntry(
                        id = allocator.nextFor(uri.toString(), stamp.length, stamp.lastWriteUtcTicks),
                        path = uri.toString(),
                        displayName = name,
                        kind = kind,
                        stamp = stamp,
                        pixelWidth = cursor.getInt(widthCol).takeIf { it > 0 },
                        pixelHeight = cursor.getInt(heightCol).takeIf { it > 0 },
                        sourceRoot = prefix.ifEmpty { null },
                    )

                    if (buffer.add(entry)) {
                        if (!onBatch(ScanBatch(request.session, root, buffer.take(), false))) return false
                    }
                }
            }
        } catch (_: SecurityException) {
            // 没有权限：交给上层的空态/引导，扫描本身不抛给 UI。
            return true
        }

        return if (buffer.isNotEmpty) {
            onBatch(ScanBatch(request.session, root, buffer.take(), false))
        } else {
            true
        }
    }

    /**
     * SAF 通道：递归遍历用户授权的文档树。
     *
     * 用显式栈而不是递归：深层目录（素材库常见 6–8 层）递归会把栈打满，
     * 且中途取消时无法干净退出。栈上限 64 层，超过即跳过并记一条 TODO 日志。
     */
    private fun scanTree(treeUriString: String, request: ScanRequest, onBatch: (ScanBatch) -> Boolean): Boolean {
        val treeUri = Uri.parse(treeUriString)
        val rootDocId = runCatching { DocumentsContract.getTreeDocumentId(treeUri) }.getOrNull() ?: return true

        val projection = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE,
            DocumentsContract.Document.COLUMN_SIZE,
            DocumentsContract.Document.COLUMN_LAST_MODIFIED,
        )

        val buffer = ScanBatchBuffer(batchSize)
        val stack = ArrayDeque<Pair<String, Int>>()
        stack.addLast(rootDocId to 0)

        while (stack.isNotEmpty()) {
            val (docId, depth) = stack.removeLast()
            if (depth > MAX_SAF_DEPTH) continue

            val childrenUri = DocumentsContract.buildChildDocumentsUriUsingTree(treeUri, docId)
            try {
                context.contentResolver.query(childrenUri, projection, null, null, null)?.use { cursor ->
                    val idCol = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DOCUMENT_ID)
                    val nameCol = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_DISPLAY_NAME)
                    val mimeCol = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_MIME_TYPE)
                    val sizeCol = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_SIZE)
                    val modCol = cursor.getColumnIndexOrThrow(DocumentsContract.Document.COLUMN_LAST_MODIFIED)

                    while (cursor.moveToNext()) {
                        val childId = cursor.getString(idCol)
                        val name = cursor.getString(nameCol) ?: continue
                        val mime = cursor.getString(mimeCol) ?: ""

                        if (mime == DocumentsContract.Document.MIME_TYPE_DIR) {
                            if (request.recurseSubdirectories) stack.addLast(childId to depth + 1)
                            continue
                        }

                        val kind = MediaTypes.classify(name)
                        if (kind == MediaKind.Unknown && !request.includeNonMedia) continue

                        val size = cursor.getLong(sizeCol)
                        val modified = cursor.getLong(modCol)
                        val uri = DocumentsContract.buildDocumentUriUsingTree(treeUri, childId)
                        val stamp = FileStamp.fromEpochMillis(size, modified)

                        val entry = AssetEntry(
                            id = allocator.nextFor(uri.toString(), stamp.length, stamp.lastWriteUtcTicks),
                            path = uri.toString(),
                            displayName = name,
                            kind = kind,
                            stamp = stamp,
                            sourceRoot = treeUriString,
                        )

                        if (buffer.add(entry)) {
                            if (!onBatch(ScanBatch(request.session, treeUriString, buffer.take(), false))) {
                                return false
                            }
                        }
                    }
                }
            } catch (_: SecurityException) {
                continue
            }
        }

        return if (buffer.isNotEmpty) {
            onBatch(ScanBatch(request.session, treeUriString, buffer.take(), false))
        } else {
            true
        }
    }

    /** 单个 URI 的条目（散文件 / 分享入口）。尺寸留空，由解码器探测。 */
    private fun entryFor(uri: Uri, includeNonMedia: Boolean, sourceRoot: String): AssetEntry? {
        val name = uri.lastPathSegment?.substringAfterLast('/') ?: return null
        val kind = MediaTypes.classify(name)
        if (kind == MediaKind.Unknown && !includeNonMedia) return null

        val stamp = FileStamp(0L, 0L)
        return AssetEntry(
            id = allocator.nextFor(uri.toString(), stamp.length, stamp.lastWriteUtcTicks),
            path = uri.toString(),
            displayName = name,
            kind = kind,
            stamp = stamp,
            sourceRoot = sourceRoot,
        )
    }

    private companion object {
        /** SAF 递归上限。超过即跳过——这比"栈溢出"或"扫一整晚"都好。 */
        const val MAX_SAF_DEPTH = 64
    }

    // ⚠️ 本机需验证：
    // 1) 部分厂商 ROM 的 RELATIVE_PATH 缺失导致根过滤失效（三星/小米部分机型）；
    // 2) MediaStore.WIDTH/HEIGHT 对 HEIC 是否为 0（若为 0 会退回 4:3 排版）；
    // 3) SAF 树在重启后是否需要重新 `takePersistableUriPermission`（本骨架未持久化授权）；
    // 4) `DocumentsContract` 查询一万个文件的耗时——生产应改成"MediaStore 先出首屏、SAF 后台补缺"。
}