package com.fsc.android

import org.json.JSONObject

/**
 * Rust 内核（libfsc_android.so）的 JNI 入口。
 * 控制面统一走 [api]（JSON 进 / JSON 出），数据面用 [read] 读明文区间。
 */
object Native {
    init {
        System.loadLibrary("fsc_android")
    }

    @JvmStatic
    external fun api(method: String, params: String): String

    @JvmStatic
    external fun read(handle: Long, offset: Long, buf: ByteArray, off: Int, len: Int): Int

    /** 调用 Rust api 并返回 data 字段（JSONObject / JSONArray / 其他）；失败抛异常。 */
    fun data(method: String, params: JSONObject = JSONObject()): Any? {
        val env = JSONObject(api(method, params.toString()))
        if (!env.optBoolean("ok")) throw RuntimeException(env.optString("error", "未知错误"))
        val v = env.opt("data")
        return if (v == JSONObject.NULL) null else v
    }

    fun call(method: String, params: JSONObject = JSONObject()) {
        val env = JSONObject(api(method, params.toString()))
        if (!env.optBoolean("ok")) throw RuntimeException(env.optString("error", "未知错误"))
    }
}
