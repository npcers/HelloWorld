package com.vesper.app.grid

import android.os.Handler
import android.os.Looper
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import com.vesper.core.model.AssetEntry
import com.vesper.data.thumbnail.Lease
import com.vesper.data.thumbnail.ThumbRequest
import com.vesper.data.thumbnail.ThumbResult
import com.vesper.data.thumbnail.ThumbnailScheduler

/**
 * 缩略图与 Compose 的粘合层：**订阅租约的生命周期必须绑在条目上**。
 *
 * ⚠️ 骨架代码：**未编译、未真机**。本机要验证的点在文件末尾。
 *
 * 为什么必须显式 release：
 * 调度器的语义是"最后一个订阅者离开，尚未开始的工作才取消"。若卡片滚出屏幕却不 release，
 * 那些请求会照常解码（一张大图 1.5 秒），白占 4 个并发位中的 1 个——用户正在看的那一屏就慢了。
 * 桌面的对应实现是 `Lease` + `IDisposable.Dispose`；Compose 侧对应 `DisposableEffect`。
 */
class ThumbStore(
    private val scheduler: ThumbnailScheduler,
    private val requestOf: (AssetEntry) -> ThumbRequest,
) {

    private val main = Handler(Looper.getMainLooper())
    private val images = mutableStateMapOf<String, ImageBitmap>()
    private val leases = HashMap<String, Lease>()
    private val failed = mutableStateMapOf<String, Boolean>()

    fun image(entry: AssetEntry): ImageBitmap? = images[entry.id.toString()]

    fun hasFailed(entry: AssetEntry): Boolean = failed[entry.id.toString()] == true

    /** 卡片进入组合时调用。重复调用安全（已订阅则直接返回）。 */
    fun subscribe(entry: AssetEntry) {
        val key = entry.id.toString()
        if (leases.containsKey(key) || images.containsKey(key)) return

        val lease = scheduler.submit(requestOf(entry)) { result ->
            // 调度器的回调在 worker 线程：Compose 状态只能在主线程改。
            main.post { apply(entry, result) }
        }
        leases[key] = lease
    }

    /** 卡片离开组合（或列表销毁）时调用。**必须调用**，见类注释。 */
    fun release(entry: AssetEntry) {
        val key = entry.id.toString()
        leases.remove(key)?.release()
    }

    private fun apply(entry: AssetEntry, result: ThumbResult) {
        val key = entry.id.toString()
        if (result.isSuccess) {
            val bitmap = (result.image?.payload as? android.graphics.Bitmap)
                ?.asImageBitmap()
            if (bitmap != null) {
                images[key] = bitmap
                failed.remove(key)
            }
        } else {
            failed[key] = true
        }
    }

    fun clear() {
        val snapshot = leases.values.toList()
        leases.clear()
        snapshot.forEach { runCatching { it.release() } }
        images.clear()
        failed.clear()
    }

    // ⚠️ 本机需验证：
    // 1) 快速上下滚动时 Leases 数量是否收敛（不收敛就是 DisposableEffect 没绑对 key）；
    // 2) 回调 post 到主线程后，条目已被回收时是否还会写入 images（本骨架会，需加 id 校验）；
    // 3) 内存账本是否随条目回收下降（调度器只在 trim 时释放，滚动不自动释放）。
}