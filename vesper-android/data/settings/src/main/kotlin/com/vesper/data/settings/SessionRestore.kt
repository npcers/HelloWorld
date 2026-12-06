package com.vesper.data.settings

/** 恢复出来的一个项目。 */
data class RestoredProject(
    val root: String,
    val selected: List<String>,
    val scrollOffset: Double,
)

/** 恢复出来的现场。 */
data class RestoredSession(
    val projects: List<RestoredProject>,
    val activeIndex: Int,
)

/**
 * 会话恢复规则。**纯函数**，不碰文件系统，便于把所有边界一次测完。
 *
 * 三条规则来自桌面（`AppState` 恢复现场的实际行为）：
 *  ① 只有"记住现场"开启时才恢复；
 *  ② 滚动位置只在"恢复列表位置"开启时恢复——视口尺寸一变，
 *     同一个像素值落在完全不同的位置，恢复它反而让人以为列表自己滚了；
 *  ③ 当前项目序号必须钳进有效范围：项目被删掉/移走后，旧下标会越界。
 */
object SessionRestore {

    fun restore(settings: AppSettings): RestoredSession? {
        if (!settings.rememberSession) return null

        val snapshot = settings.session ?: return null

        val projects = snapshot.projects
            .filter { it.root.isNotBlank() }
            .map { project ->
                RestoredProject(
                    root = project.root,
                    selected = project.selected.filter { it.isNotBlank() }.distinct(),
                    scrollOffset = if (settings.rememberListPosition) {
                        project.scrollOffset.coerceAtLeast(0.0)
                    } else {
                        0.0
                    },
                )
            }

        if (projects.isEmpty()) return null

        return RestoredSession(
            projects = projects,
            activeIndex = snapshot.activeIndex.coerceIn(0, projects.size - 1),
        )
    }
}