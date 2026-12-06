package com.vesper.app.media

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.content.ContextCompat

/**
 * 媒体读取权限的分版本判定。
 *
 * ⚠️ 骨架代码：**未编译、未真机**。本机调试要验证的三条在类尾列出。
 *
 * 版本矩阵（Android 官方口径）：
 * | SDK | 需要的权限 |
 * |---|---|
 * | 33+ (Android 13) | READ_MEDIA_IMAGES / READ_MEDIA_VIDEO |
 * | 34+ (Android 14) | 同上；另有 READ_MEDIA_VISUAL_USER_SELECTED（部分授权，可不申请） |
 * | ≤32 | READ_EXTERNAL_STORAGE |
 *
 * 说明为什么 34 不主动申请"部分授权"：
 * 部分授权下只能读到用户勾选的那几张，`MediaStore` 查询会**静默**少给结果，
 * 用户会以为"我的照片丢了"。产品上正确做法是先按普通权限申请，
 * 被拒后再解释并引导去设置里改成"全部允许"；把部分授权当作默认会让首屏看起来是空的。
 */
object MediaPermissions {

    /** 需要一起申请的权限列表（按当前 SDK 决定）。 */
    fun required(sdkInt: Int = Build.VERSION.SDK_INT): Array<String> = when {
        sdkInt >= 33 -> arrayOf(
            Manifest.permission.READ_MEDIA_IMAGES,
            Manifest.permission.READ_MEDIA_VIDEO,
        )

        else -> arrayOf(Manifest.permission.READ_EXTERNAL_STORAGE)
    }

    /** 是否已拿到"能扫全部媒体"的权限。 */
    fun hasFullAccess(context: Context): Boolean =
        required().all { permission ->
            ContextCompat.checkSelfPermission(context, permission) == PackageManager.PERMISSION_GRANTED
        }

    /**
     * 是否处于"部分授权"（Android 14 起）。返回 true 时应当提示：
     * "你现在只允许访问部分照片，列表里可能不完整"。
     * 13 及以下永远返回 false。
     */
    fun isPartialAccess(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < 34) return false
        val selected = ContextCompat.checkSelfPermission(
            context,
            Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED,
        ) == PackageManager.PERMISSION_GRANTED
        return selected && !hasFullAccess(context)
    }

    // ⚠️ 本机需验证：
    // 1) Android 13 设备上只申请 READ_MEDIA_IMAGES 时，视频是否确实读不到；
    // 2) Android 14 "选择部分照片" 之后 isPartialAccess 是否如预期返回 true；
    // 3) Android 12 及以下 READ_EXTERNAL_STORAGE 被拒后，是否有可用的空态引导。
}