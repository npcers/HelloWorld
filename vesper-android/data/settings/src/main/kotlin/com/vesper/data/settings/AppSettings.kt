package com.vesper.data.settings

/**
 * 应用设置。
 *
 * **只放"用户偏好"，不放"用户劳动"。** 命名集合是劳动成果（有独立存储），
 * 这里放的是可以重置而不心疼的配置。
 *
 * 与桌面 `AppSettings` 的差异（Android 无窗口）：
 *   · 去掉窗口宽高/坐标/位置标记与"允许多实例"；
 *   · 新增 [rememberListPosition]，作为"是否恢复列表滚动位置"的开关
 *     （桌面用 RememberWindowSize 间接控制，因为列表高度依赖窗口尺寸；
 *      Android 的 RecyclerView 位置同样依赖视口高度，所以语义照搬、名字改成看得懂的）。
 */
data class AppSettings(
    /** 结构版本，写入时自动更新。 */
    val version: Int = CURRENT_VERSION,

    /** 是否记住上次打开的目录（已被 [rememberSession] 取代，保留只为兼容旧文件）。 */
    val rememberLastFolder: Boolean = true,

    /** 上次打开的目录。仅在旧开关为真时用于恢复。 */
    val lastFolder: String? = null,

    /** 是否记住整个工作现场：多个项目 + 各自选区 + 浏览进度。 */
    val rememberSession: Boolean = true,

    /** 卡片大小（70–320）。 */
    val cellSize: Double = 170.0,

    /** 是否显示文件名。 */
    val showLabel: Boolean = true,

    /** 是否启用正则筛选。**默认不启用**：正则对多数用户是噪音。 */
    val useRegex: Boolean = false,

    /** 浅色 / 深色主题。 */
    val theme: String = "Light",

    /** 排序字段：0=名称 1=大小 2=修改时间 3=类型 4=来源。 */
    val sortField: Int = 0,

    /** 是否降序排列。 */
    val sortDescending: Boolean = false,

    /** 是否恢复列表滚动位置（依赖视口高度，视口一变同一像素值就没有意义）。 */
    val rememberListPosition: Boolean = true,

    /** 缩略图缓存目录。null = 用默认位置。 */
    val cacheDirectory: String? = null,

    /** 缓存上限（字节）。null = 用默认值；越界值读取时夹回区间。 */
    val cacheLimitBytes: Long? = null,

    /** 命名集合根目录。null = 默认位置；支持相对路径（以应用数据目录为基准）。 */
    val collectionsDirectory: String? = null,

    /** 上次关闭前的完整现场。仅在 [rememberSession] 为真时用于恢复。 */
    val session: SessionSnapshot? = null,
) {
    /**
     * 归一化：把可能的越界值夹回合法区间，**不抛异常**。
     * 设置坏掉不该让应用打不开——这与缓存上限、像素预算的口径一致。
     */
    fun normalized(): AppSettings = copy(
        cellSize = cellSize.coerceIn(70.0, 320.0),
        sortField = sortField.coerceIn(0, 4),
        version = CURRENT_VERSION,
    )

    companion object {
        /** 当前结构版本。字段语义变化时递增（与桌面各自演进，互不覆盖）。 */
        const val CURRENT_VERSION: Int = 1

        val DEFAULT: AppSettings = AppSettings()
    }
}

/**
 * 一份"关掉程序再打开，应该回到哪儿"的记录。
 *
 * 设计意图：用户可能同时看几个不相关的目录（素材库 + 临时对比用的文件夹），
 * 只记住"最后那个"会丢掉其余。所以存一个列表而不是单值。
 */
data class SessionSnapshot(
    /** 各个已打开的项目（按载入顺序）。 */
    val projects: List<SessionProject> = emptyList(),
    /** 最近一次是第几个项目（恢复后默认展示它）。 */
    val activeIndex: Int = 0,
)

/** 单个项目的现场：根路径 + 选区 + 浏览进度。 */
data class SessionProject(
    /** 项目根路径（文件夹，或单个文件所在目录）。 */
    val root: String = "",
    /** 该项目下已勾选的项（绝对路径 / URI）。 */
    val selected: List<String> = emptyList(),
    /**
     * 竖向滚动位置（像素）。仅在"恢复列表位置"开启时有意义——
     * 列表高度依赖视口，视口一变，同一个像素值落在完全不同的位置。
     */
    val scrollOffset: Double = 0.0,
)