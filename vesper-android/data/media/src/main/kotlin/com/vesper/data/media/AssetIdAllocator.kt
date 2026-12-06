package com.vesper.data.media

import com.vesper.core.model.AssetId

/**
 * 资产 ID 分配。同一路径在本次进程内保持同一 ID，避免刷新后选择被当成新对象。
 *
 * 与桌面差异（有意）：桌面把路径 `ToLowerInvariant()` 后当键，因为 Windows 大小写不敏感；
 * Android 文件系统大小写敏感，`A.jpg` 与 `a.jpg` 是两个真实存在的文件，
 * 转小写会把它们合并成同一个 ID —— 选择、缓存键、集合归组都会跟着错。
 * 因此这里**只统一分隔符**，保留大小写（与 `ThumbKey.normalizeIdentity` 的口径一致）。
 */
class AssetIdAllocator {

    private val lock = Any()
    private val ids = HashMap<String, AssetId>()

    val size: Int get() = synchronized(lock) { ids.size }

    /**
     * 取得该路径的稳定 ID。首次见到时分配新 ID，之后一律返回同一个。
     *
     * [length] 与 [ticks] 目前不参与身份计算：桌面同样的签名参数只用于把
     * "同一路径被替换成不同内容"交给上层判断，ID 本身仍按路径稳定
     * （否则文件一改，选择就丢）。参数保留是为了平台层以后要区分时不必改签名。
     */
    fun nextFor(path: String, @Suppress("UNUSED_PARAMETER") length: Long, @Suppress("UNUSED_PARAMETER") ticks: Long): AssetId {
        val key = normalizePath(path)
        synchronized(lock) {
            return ids.getOrPut(key) { AssetId.new() }
        }
    }

    fun clear() {
        synchronized(lock) { ids.clear() }
    }

    companion object {
        /**
         * 路径规范化：反斜杠转正斜杠、去尾斜杠。
         * **不转小写**（Android 大小写敏感，见类注释）。
         */
        fun normalizePath(path: String): String =
            if (path.isBlank()) "" else path.replace('\\', '/').trimEnd('/')
    }
}