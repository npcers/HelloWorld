package com.vesper.core.model

/**
 * 媒体类型判定。扩展名只是入口，实际能否解码由提供器决定
 * （Android 侧：MediaStore 的 MIME + 解码器能力探测）。
 */
object MediaTypes {

    private val IMAGE_EXTENSIONS = hashSetOf(
        ".jpg", ".jpeg", ".jpe", ".jfif", ".png", ".bmp", ".gif", ".tif", ".tiff",
        ".webp", ".heic", ".heif", ".avif",
        ".dng", ".cr2", ".cr3", ".nef", ".arw", ".orf", ".rw2", ".raf", ".pef", ".srw", ".raw",
    )

    private val VIDEO_EXTENSIONS = hashSetOf(
        ".mp4", ".m4v", ".mov", ".webm", ".avi", ".wmv", ".mkv",
    )

    /**
     * 全部可浏览扩展名（含点、小写、顺序固定）。
     *
     * 供 MIME type / intent-filter 与浏览白名单共用：两处必须同源，
     * 否则会出现"能收到分享但列表里看不到"或"能打开但不是分享目标"的错位。
     * HashSet 的枚举顺序不保证，这里显式排序，让注册结果每次一致。
     */
    val ALL_EXTENSIONS: List<String> =
        (IMAGE_EXTENSIONS + VIDEO_EXTENSIONS).map { it.lowercase() }.sorted()

    /** 这个扩展名是否是视频。 */
    fun isVideoExtension(extension: String): Boolean =
        extension.isNotEmpty() && VIDEO_EXTENSIONS.contains(extension.lowercase())

    /** 取小写扩展名（含点）。无扩展名返回空串。 */
    fun extensionOf(path: String): String {
        val slash = path.lastIndexOfAny(charArrayOf('/', '\\'))
        val name = if (slash >= 0) path.substring(slash + 1) else path
        val dot = name.lastIndexOf('.')
        // 以点开头的隐藏文件不算有扩展名。
        if (dot <= 0 || dot == name.length - 1) return ""
        return name.substring(dot).lowercase()
    }

    fun classify(path: String): MediaKind {
        val ext = extensionOf(path)
        if (ext.isEmpty()) return MediaKind.Unknown
        if (IMAGE_EXTENSIONS.contains(ext)) return MediaKind.Image
        return if (VIDEO_EXTENSIONS.contains(ext)) MediaKind.Video else MediaKind.Unknown
    }

    /** 是否纳入浏览列表。 */
    fun isBrowsable(path: String, includeNonMedia: Boolean): Boolean =
        includeNonMedia || classify(path) != MediaKind.Unknown
}