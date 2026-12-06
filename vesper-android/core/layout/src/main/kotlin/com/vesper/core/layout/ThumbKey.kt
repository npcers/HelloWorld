package com.vesper.core.layout

import com.vesper.core.model.FileStamp
import java.security.MessageDigest

/**
 * 缓存键：把来源、文件戳、用途、档位和策略版本编成稳定输入，再哈希成文件名。
 *
 * 键必须能跨进程重启重算，所以**不能包含扫描时新生成的随机 Guid**。
 * 与桌面键**故意不同命名空间**（"vesper-android"），不复用桌面活动缓存：
 * 缩略图缓存键跨平台不可复用，PolicyVersion 各自演进。
 */
object ThumbKey {

    /**
     * 方向 / 色彩 / 编码策略版本。改变任一处理方式都要递增，使旧产物失效。
     *
     * **Android 侧重置为 1**：与桌面（3）解耦，因为解码器与缩放算法不同。
     */
    const val POLICY_VERSION: Int = 1

    /**
     * 生成缓存文件名（不含扩展名）：`用途字母 + 32 位十六进制 + "_" + 档位`。
     *
     * @param sourceIdentity 持久来源标识：优先 content URI / 卷+文件 ID，退化时为规范路径。
     * @param stamp 文件长度与 UTC 修改时间。
     * @param purpose 用途。
     * @param edge 档位长边。
     * @throws IllegalArgumentException 来源为空或档位非正时抛出。
     */
    fun forName(
        sourceIdentity: String,
        stamp: FileStamp,
        purpose: ThumbPurpose,
        edge: Int,
    ): String {
        require(sourceIdentity.isNotBlank()) { "来源标识不能为空。" }
        require(edge > 0) { "档位必须为正数。" }

        // **在这里统一规范化，调用方不必记得做。**
        // 曾有一处传小写路径、另一处传统一正斜杠的路径，同一张图算出两个键：
        // 网格生成了 g..._512，进灯箱又生成一份内容重复的 d..._512。
        val normalized = normalizeIdentity(sourceIdentity)

        val payload = buildString(normalized.length + 64) {
            append("vesper-android").append(SEP)
            append(POLICY_VERSION).append(SEP)
            append(normalized).append(SEP)
            append(stamp.length).append(SEP)
            append(stamp.lastWriteUtcTicks).append(SEP)
            append(purpose.ordinal).append(SEP)
            append(edge)
        }

        val bytes = MessageDigest.getInstance("SHA-256")
            .digest(payload.toByteArray(Charsets.UTF_8))

        // 文件名带上**用途**，不能只有哈希 + 档位：
        // 否则 Grid 与 Detail 的缓存文件在文件管理器里长得一模一样，
        // 用户全屏看详图却只注意到 `_512`，误判为"详图只生成了 512 档"。
        return purpose.tag + hexLower(bytes, 16) + "_" + edge
    }

    /**
     * 统一来源标识写法。
     *
     * 与桌面差异（有意）：**不做"Windows 下转小写"**。Android 为大小写敏感文件系统，
     * 转小写会把 `A.jpg` 与 `a.jpg` 两个真实存在的文件合并成一个缓存键。
     * 只做：反斜杠转正斜杠（兼容 Excel/Windows 来源的路径）、去尾斜杠。
     */
    fun normalizeIdentity(path: String): String {
        if (path.isBlank()) return ""
        return path.replace('\\', '/').trimEnd('/')
    }

    private const val SEP = '\u0001'

    private fun hexLower(bytes: ByteArray, count: Int): String {
        val sb = StringBuilder(count * 2)
        for (i in 0 until count) {
            val v = bytes[i].toInt() and 0xFF
            sb.append(HEX[v ushr 4]).append(HEX[v and 0x0F])
        }
        return sb.toString()
    }

    private val HEX = "0123456789abcdef".toCharArray()
}