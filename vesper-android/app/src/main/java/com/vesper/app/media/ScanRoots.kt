package com.vesper.app.media

import android.content.Context
import android.content.SharedPreferences

/**
 * 用户选过的目录（SAF 文档树）持久化。
 *
 * 为什么不用数据库/DataStore：这里只有"一串 URI"，且必须在**首帧之前**同步读出来
 * （否则首屏会先扫全部媒体、再切到用户选的目录，列表会闪一次）。
 * 读一个 string 在启动时是微秒级，`apply()` 写不阻塞主线程。
 *
 * ⚠️ 只存 URI 字符串；**权限必须另外持久化**：`takePersistableUriPermission` 失败时
 * 重启后这个树读不了，此时必须当作"没选过"，否则首屏会扫一个读不了的树、
 * 结果是空列表——比不选更糟（用户会以为自己的照片没了）。
 */
class ScanRoots(context: Context) {

    private val prefs: SharedPreferences =
        context.applicationContext.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    /** 已持久化授权的树 URI（按选择顺序）。 */
    fun uris(): List<String> = prefs.getString(KEY, null)
        ?.split('\n')
        ?.filter { it.isNotBlank() }
        ?: emptyList()

    /** 状态栏用的短标签：优先取 document id 里冒号后的目录名。 */
    fun labels(): List<String> = uris().map { label(it) }

    fun add(uri: String) {
        val current = uris()
        if (current.contains(uri)) return
        save(current + uri)
    }

    fun clear() {
        save(emptyList())
    }

    private fun save(list: List<String>) {
        prefs.edit().putString(KEY, list.joinToString("\n")).apply()
    }

    /**
     * `content://com.android.externalstorage.documents/tree/primary%3ADCIM` →
     * 解码后取最后一段 `primary:DCIM`，冒号后即 `DCIM`。
     */
    private fun label(uri: String): String {
        val decoded = runCatching { android.net.Uri.decode(uri) }.getOrNull() ?: uri
        val tail = decoded.substringAfterLast('/', decoded)
        return tail.substringAfterLast(':').ifBlank { tail }
    }

    private companion object {
        const val PREFS = "vesper.roots"
        const val KEY = "saf_tree_uris"
    }
}