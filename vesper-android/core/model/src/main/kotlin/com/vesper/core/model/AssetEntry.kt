package com.vesper.core.model

import java.util.UUID

/**
 * 应用内稳定的素材身份。与路径解耦，命名集合以此为键。
 *
 * 桌面端为 `readonly record struct AssetId(Guid)`；Android 侧保留 UUID，
 * 但**绝不**把扫描时新生成的 ID 写进缓存键（键必须能跨进程重启重算）。
 */
data class AssetId(val value: UUID) {
    override fun toString(): String = value.toString().replace("-", "")

    companion object {
        fun new(): AssetId = AssetId(UUID.randomUUID())
    }
}

/** 一次目录会话的标识。切换目录即换值，用于丢弃旧会话的晚到结果。 */
data class SessionId(val value: Long)

/**
 * 文件状态戳：长度 + UTC 修改时间（100ns tick，与桌面同口径）。
 *
 * 用 ticks 而不是 Instant，是为了让跨端对拍时键输入完全一致。
 */
data class FileStamp(val length: Long, val lastWriteUtcTicks: Long) {
    val keyPart: String get() = "$length:$lastWriteUtcTicks"

    companion object {
        /** .NET ticks 起点（0001-01-01）到 Unix epoch 的差值。 */
        private const val EPOCH_TICKS = 621_355_968_000_000_000L

        /** 由毫秒时间戳构造，便于 Android 侧（File.lastModified）使用。 */
        fun fromEpochMillis(length: Long, epochMillis: Long): FileStamp =
            FileStamp(length, EPOCH_TICKS + epochMillis * 10_000L)
    }
}

/** 媒体大类。 */
enum class MediaKind {
    Unknown,
    Image,
    Video,
}

/**
 * 一条可浏览素材。尺寸未知时为 null，**绝不伪造 1×1**，
 * 避免布局与直通判断用错数据。
 */
data class AssetEntry(
    val id: AssetId,
    /** 被选中的目录项路径（绝对路径），文件操作以它为准。 */
    val path: String,
    val displayName: String,
    val kind: MediaKind,
    val stamp: FileStamp,
    /** 方向校正后的像素宽度；未知为 null。 */
    val pixelWidth: Int? = null,
    /** 方向校正后的像素高度；未知为 null。 */
    val pixelHeight: Int? = null,
    /**
     * 这个条目来自哪个来源：文件夹来源记该文件夹绝对路径，
     * 散文件来源记文件自己的绝对路径。为空表示来源未知，排序归入"未分组"。
     */
    val sourceRoot: String? = null,
) {
    /** 不带扩展名的显示名。文件名区只显示这一段，后缀另用角标表达。 */
    val stem: String
        get() {
            val dot = displayName.lastIndexOf('.')
            // 与 suffix 同一判定：无点、点在首位、点在末尾都不算后缀。
            return if (dot <= 0 || dot == displayName.length - 1) displayName else displayName.substring(0, dot)
        }

    /**
     * 带点的大写后缀，如 ".JPG"；无扩展名时为空串。
     * 以点开头的隐藏文件（.gitignore）视为无扩展名。
     */
    val suffix: String
        get() {
            val dot = displayName.lastIndexOf('.')
            if (dot <= 0 || dot == displayName.length - 1) return ""
            return displayName.substring(dot).uppercase()
        }

    /** 不含点号的大写后缀，如 "JPG"。角标里显示这个。 */
    val suffixLabel: String get() = if (suffix.isNotEmpty()) suffix.substring(1) else ""

    /**
     * 用于排版的宽高比（宽/高）。已知尺寸时用真实比例；
     * 未知时按类型给保守默认：视频 16:9，其余 4:3。绝不返回 0 或负数。
     */
    val aspectRatio: Double
        get() {
            val w = pixelWidth
            val h = pixelHeight
            if (w != null && w > 0 && h != null && h > 0) {
                return w.toDouble() / h
            }
            return if (kind == MediaKind.Video) 16.0 / 9.0 else 4.0 / 3.0
        }
}