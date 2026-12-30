package com.fsc.android

/**
 * Rust 核心与内置 WebDAV 模块的 JNI 入口（libfsc_android.so）。
 * 网盘模块编译在进程里，不起子进程；明文只在内存里。
 */
object Native {
    init {
        System.loadLibrary("fsc_android")
    }

    /** 连接网盘。成功返回空串，失败返回错误文字。 */
    @JvmStatic
    external fun connect(url: String, user: String, pass: String): String

    /** 列目录，返回 JSON 数组；出错时返回错误文字（不是 JSON）。 */
    @JvmStatic
    external fun list(path: String): String

    /** 打开一个文件，返回句柄；失败返回 -1。 */
    @JvmStatic
    external fun open(path: String): Long

    /** 句柄对应的原始信息（JSON：name、mime、size）；句柄无效返回空串。 */
    @JvmStatic
    external fun info(handle: Long): String

    /** 读明文区间到 buf[off..off+len]，返回读到的字节数；出错返回 -1。 */
    @JvmStatic
    external fun read(handle: Long, offset: Long, buf: ByteArray, off: Int, len: Int): Int

    @JvmStatic
    external fun close(handle: Long)
}
