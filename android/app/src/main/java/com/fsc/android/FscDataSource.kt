package com.fsc.android

import android.net.Uri
import androidx.annotation.OptIn
import androidx.media3.common.C
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.TransferListener
import java.io.IOException

/**
 * Media3 的数据源：按区间向 Rust 核心要明文。
 *
 * 外面不包缓存层，播放器的磁盘缓存是关着的，明文只在内存里。
 * 句柄由界面持有，这里不关：拖动时播放器会重新打开数据源，句柄要留着。
 */
@OptIn(UnstableApi::class)
class FscDataSource(private val handle: Long, private val uri: Uri) : DataSource {
    private var position = 0L

    /** 还没读的字节数；`C.LENGTH_UNSET`（是 int）表示长度未知。 */
    private var remaining = C.LENGTH_UNSET.toLong()

    override fun open(dataSpec: DataSpec): Long {
        position = dataSpec.position
        remaining = dataSpec.length
        return remaining
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (length == 0) {
            return 0
        }
        if (remaining == 0L) {
            return C.RESULT_END_OF_INPUT
        }
        val want = if (remaining == C.LENGTH_UNSET.toLong()) length else minOf(length.toLong(), remaining).toInt()
        val n = Native.read(handle, position, buffer, offset, want)
        if (n < 0) {
            // Rust 侧读取失败（网络中断/解密错误）：抛 IOException，让播放器进入错误态而不是误判为播放结束。
            throw IOException("读取网盘数据失败（网络或解密错误）")
        }
        if (n == 0) {
            return C.RESULT_END_OF_INPUT
        }
        position += n
        if (remaining != C.LENGTH_UNSET.toLong()) {
            remaining -= n
        }
        return n
    }

    override fun getUri(): Uri = uri

    override fun close() = Unit

    // 不用传输监听：不统计带宽，也不做缓存。
    override fun addTransferListener(transferListener: TransferListener) = Unit
}
