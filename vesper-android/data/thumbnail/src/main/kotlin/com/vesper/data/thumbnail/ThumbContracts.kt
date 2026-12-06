package com.vesper.data.thumbnail

import com.vesper.core.layout.ThumbKey
import com.vesper.core.layout.ThumbPurpose
import com.vesper.core.model.FileStamp

/**
 * 一次缩略图请求。不可变，可安全跨线程传递。
 *
 * 与桌面 `Vesper.Imaging.ThumbRequest` 同构。[cacheKey] **只能**由 [ThumbKey] 生成，
 * 调用方不得自拼（桌面踩过：一处小写路径、一处正斜杠，同一张图算出两个键，
 * 于是"有 768 还去生成 512"）。
 */
data class ThumbRequest(
    val assetId: String,
    val sourcePath: String,
    /** 持久来源标识，用于生成缓存键。不能用随机会话 ID。 */
    val sourceIdentity: String,
    val stamp: FileStamp,
    val purpose: ThumbPurpose,
    val edge: Int,
    /** 源像素尺寸；未知为 null，交给解码器探测。 */
    val sourceWidth: Int? = null,
    val sourceHeight: Int? = null,
) {
    val cacheKey: String get() = ThumbKey.forName(sourceIdentity, stamp, purpose, edge)
}

/** 缩略图终态。失败有明确原因，便于 UI 区分"无预览"与"还在生成"。 */
enum class ThumbStatus {
    SUCCESS,
    NOT_FOUND,
    UNSUPPORTED,
    TOO_LARGE,
    FAILED,
}

/**
 * 一张可用图像。位图对象由平台层负责（Android 为 `Bitmap`），
 * 这里只携带**账本需要的真实字节数**与几何信息，因此本模块零 Android 依赖、可单测。
 */
class ThumbImage(
    val byteSize: Long,
    val pixelWidth: Int,
    val pixelHeight: Int,
    val hasAlpha: Boolean,
    /** 平台层对象（Bitmap）。纯逻辑层不触碰它，只负责随条目一起释放引用。 */
    val payload: Any? = null,
) {
    @Volatile
    var isDisposed: Boolean = false
        private set

    fun dispose() {
        isDisposed = true
    }
}

/** 一次请求的结果。 */
data class ThumbResult(
    val request: ThumbRequest,
    val status: ThumbStatus,
    val image: ThumbImage? = null,
    val error: String? = null,
) {
    val isSuccess: Boolean get() = status == ThumbStatus.SUCCESS && image != null
}

/** 缓存统计。 */
data class CacheInfo(val fileCount: Long, val totalBytes: Long, val directory: String)

/** 订阅租约：调用方释放时只解除自己的订阅。 */
fun interface Lease {
    fun release()
}