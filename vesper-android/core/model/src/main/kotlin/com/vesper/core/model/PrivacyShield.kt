package com.vesper.core.model

/**
 * 演示遮挡状态。
 *
 * **遮挡不是加密。** 它唯一的目的：让别人从背后看屏幕时看不到素材内容。
 * 不承诺清除系统已生成的缩略图、不承诺清历史、不能阻止屏幕录制
 * （Android 侧可选叠加 `FLAG_SECURE`，那由界面层决定，不在本类职责内）。
 *
 * 因此这个类的职责很窄：记住"是否处于遮挡"，把文件名换成「项目 003」这样的匿名编号。
 * **不限制任何操作入口**——右键「默认打开」照样把文件交给外部程序。
 */
class PrivacyShield {

    private val anonymousByKey = HashMap<String, Int>()
    private var nextAnonymous: Int = ANONYMOUS_START

    /** 是否处于遮挡状态。 */
    var isEnabled: Boolean = false
        private set

    /**
     * 开启或关闭遮挡。返回切换后的状态。
     *
     * 关闭时**不清空匿名映射**：用户可能反复开关，保持同一张图对应同一个编号，
     * 避免"刚才第 3 项现在变第 7 项"的困惑。
     */
    fun setEnabled(enabled: Boolean): Boolean {
        isEnabled = enabled
        return isEnabled
    }

    fun toggle(): Boolean = setEnabled(!isEnabled)

    /**
     * 把素材标识换成匿名编号，如「项目 003」。
     *
     * 遮挡关闭时原样返回原始名称；开启时**绝不返回任何来自原名的字符**——
     * 包括长度、后缀、路径片段，因为"IMG_20231120_客户A签约.jpg"
     * 这类名字光看后缀和长度就能泄露信息。
     */
    fun anonymizeName(assetKey: String, originalName: String): String {
        if (!isEnabled) return originalName
        return "项目 ${anonymousFor(assetKey).toString().padStart(3, '0')}"
    }

    /** 取得某个素材的匿名编号。同一个 key 永远得到同一个编号。 */
    fun anonymousFor(assetKey: String): Int =
        anonymousByKey.getOrPut(assetKey) { nextAnonymous++ }

    private companion object {
        /**
         * 匿名编号的起始值。用固定起点而非随机，
         * 是为了让用户在遮挡状态下仍能稳定引用"第 3 项"跟同事沟通位置。
         */
        const val ANONYMOUS_START = 1
    }
}