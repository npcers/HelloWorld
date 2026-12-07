package com.vesper.app.imaging

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.media.MediaMetadataRetriever
import android.net.Uri
import android.os.Build
import com.vesper.core.model.MediaKind
import com.vesper.core.model.MediaTypes
import com.vesper.data.thumbnail.ThumbImage
import com.vesper.data.thumbnail.ThumbRequest
import com.vesper.data.thumbnail.ThumbResult
import com.vesper.data.thumbnail.ThumbStatus
import com.vesper.data.thumbnail.ThumbnailScheduler
import java.io.File
import java.io.FileOutputStream

/**
 * 平台解码器：图片走 `ImageDecoder`（API 28+）/ `BitmapFactory` 回退，视频走 `MediaMetadataRetriever`。
 *
 * 三条与纯逻辑层的分工：
 *  - 调度（并发/预算/合并/放弃）全在 `ThumbnailScheduler`，本类只实现"给一张请求，出一张图"；
 *  - 档位由 `ThumbBuckets` 决定，本类只按 `request.edge` 缩，**不做自己的尺寸策略**；
 *  - 缓存键由 `ThumbKey` 生成，本类只用 `request.cacheKey` 当文件名，**绝不自拼**。
 *
 * ⚠️ 已修的真机问题：媒体类型判定原来只看扩展名，而 MediaStore/SAF 给的路径是
 * `content://media/external/file/12345` 这种**没有扩展名**的 URI，于是视频全被判成 Unknown、
 * 走进图片解码器、每次失败显示"无预览"。现在 content:// 一律先问 MIME。
 */
class AndroidThumbDecoder(
    private val context: Context,
    private val cacheDir: File,
) : ThumbnailScheduler.Decoder {

    init {
        cacheDir.mkdirs()
    }

    override fun decode(request: ThumbRequest): ThumbResult {
        val cached = readFromDisk(request)
        if (cached != null) {
            return ThumbResult(request, ThumbStatus.SUCCESS, cached)
        }

        val kind = kindOf(request.sourcePath)
        val bitmap = when (kind) {
            MediaKind.Video -> decodeVideoFrame(request)
            else -> decodeImage(request)
        } ?: return ThumbResult(request, ThumbStatus.UNSUPPORTED, null, "无法解码：$kind")

        val image = ThumbImage(
            byteSize = bitmap.allocationByteCount.toLong(),
            pixelWidth = bitmap.width,
            pixelHeight = bitmap.height,
            hasAlpha = bitmap.hasAlpha(),
            payload = bitmap,
        )

        // 写盘失败不影响"显示成功"：缓存是加速手段，不是前置条件（桌面同口径）。
        runCatching { writeToDisk(request, bitmap) }

        return ThumbResult(request, ThumbStatus.SUCCESS, image)
    }

    /**
     * 判断媒体类型。
     *
     * `content://` 路径没有扩展名：`content://media/external/file/12345`、
     * `content://com.android.externalstorage.documents/document/primary%3ADCIM%2F1.mp4`
     * （后者虽然有 %2F1.mp4，但 `classify` 只看最后一段里的 `.`，解码后不可靠）。
     * 所以 content:// 先问 `ContentResolver.getType`，拿不到再退回扩展名。
     */
    private fun kindOf(path: String): MediaKind {
        val uri = Uri.parse(path)
        if (uri.scheme == "content") {
            val mime = runCatching { context.contentResolver.getType(uri) }.getOrNull()
            when {
                mime == null -> Unit
                mime.startsWith("video/") -> return MediaKind.Video
                mime.startsWith("image/") -> return MediaKind.Image
            }
        }
        return MediaTypes.classify(path)
    }

    /** 磁盘命中：只读一次，失败就当没有（损坏的缓存不该让卡片变灰）。 */
    private fun readFromDisk(request: ThumbRequest): ThumbImage? {
        for (ext in listOf("png", "jpg")) {
            val file = File(cacheDir, "${request.cacheKey}.$ext")
            if (!file.isFile) continue
            val bitmap = runCatching { BitmapFactory.decodeFile(file.absolutePath) }.getOrNull() ?: continue
            if (bitmap.width <= 0 || bitmap.height <= 0) continue

            // 触碰访问时间：磁盘修剪按 LRU 删，不 touch 会把刚看过的删掉。
            file.setLastModified(System.currentTimeMillis())

            return ThumbImage(
                byteSize = bitmap.allocationByteCount.toLong(),
                pixelWidth = bitmap.width,
                pixelHeight = bitmap.height,
                hasAlpha = bitmap.hasAlpha(),
                payload = bitmap,
            )
        }
        return null
    }

    private fun writeToDisk(request: ThumbRequest, bitmap: Bitmap) {
        val ext = if (bitmap.hasAlpha()) "png" else "jpg"
        val format = if (ext == "png") Bitmap.CompressFormat.PNG else Bitmap.CompressFormat.JPEG
        val target = File(cacheDir, "${request.cacheKey}.$ext")
        val temp = File(cacheDir, "${request.cacheKey}.$ext.tmp")

        FileOutputStream(temp).use { out ->
            bitmap.compress(format, 88, out)
        }
        // 原子替换：写一半被打断时不会留下能读的"半个 jpg"。
        if (!temp.renameTo(target)) {
            temp.copyTo(target, overwrite = true)
            temp.delete()
        }

        // TODO(生产): 这里只做单文件写；容量检查应按桌面策略"每 256 次写入检查一次"，
        // 用 `CacheTrimPolicy.plan()` 生成删除清单后在后台线程执行，绝不在解码线程里全目录扫描。
    }

    private fun decodeImage(request: ThumbRequest): Bitmap? {
        val uri = Uri.parse(request.sourcePath)

        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            return runCatching {
                val source = ImageDecoder.createSource(context.contentResolver, uri)
                ImageDecoder.decodeBitmap(source) { decoder, info, _ ->
                    decoder.allocator = ImageDecoder.ALLOCATOR_SOFTWARE
                    decoder.isMutableRequired = false

                    val width = info.size.width
                    val height = info.size.height
                    if (width > 0 && height > 0) {
                        // 只缩不放：源比档位小的时候按原尺寸出。
                        val scale = minOf(
                            request.edge.toFloat() / width,
                            request.edge.toFloat() / height,
                            1f,
                        )
                        if (scale < 1f) {
                            decoder.setTargetSize(
                                (width * scale).toInt().coerceAtLeast(1),
                                (height * scale).toInt().coerceAtLeast(1),
                            )
                        }
                    }
                }
            }.getOrNull()
        }

        // API 26–27 回退：inSampleSize 只能取 2 的幂，档位精度差一点，能看就行。
        return runCatching {
            val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            context.contentResolver.openInputStream(uri)?.use {
                BitmapFactory.decodeStream(it, null, bounds)
            }
            val sample = sampleSize(bounds.outWidth, bounds.outHeight, request.edge)
            val options = BitmapFactory.Options().apply { inSampleSize = sample }
            context.contentResolver.openInputStream(uri)?.use {
                BitmapFactory.decodeStream(it, null, options)
            }
        }.getOrNull()
    }

    private fun decodeVideoFrame(request: ThumbRequest): Bitmap? {
        val uri = Uri.parse(request.sourcePath)
        // 不用 `use {}`：MediaMetadataRetriever 的 close() 是 API 29 才有的，
        // minSdk 26 的设备上会在运行时 NoSuchMethodError。显式 release() 才是安全写法。
        val retriever = MediaMetadataRetriever()
        return runCatching {
            retriever.setDataSource(context, uri)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O_MR1) {
                retriever.getScaledFrameAtTime(
                    0L,
                    MediaMetadataRetriever.OPTION_CLOSEST_SYNC,
                    request.edge,
                    request.edge,
                )
            } else {
                retriever.getFrameAtTime(0L, MediaMetadataRetriever.OPTION_CLOSEST_SYNC)
            }
        }.also {
            runCatching { retriever.release() }
        }.getOrNull()
    }

    private fun sampleSize(width: Int, height: Int, edge: Int): Int {
        if (width <= 0 || height <= 0 || edge <= 0) return 1
        var sample = 1
        var longEdge = maxOf(width, height)
        while (longEdge / 2 >= edge) {
            sample *= 2
            longEdge /= 2
        }
        return sample
    }

    // ⚠️ 仍需真机验证：
    // 1) ImageDecoder 对 HEIC/AVIF 的 targetSize 是否保留 EXIF 方向（竖拍照片的方向）；
    // 2) `getScaledFrameAtTime` 对旋转视频（ROTATION_90）是否已自动转正；
    // 3) `allocationByteCount` 与账本预算的对应关系（软件位图是否按 ARGB_8888 计）；
    // 4) 缓存目录在 `cacheDir` 被系统清理后能否自愈（每次 decode 都会 mkdirs）。
}