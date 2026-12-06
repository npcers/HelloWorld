package com.vesper.data.settings

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Test

class SessionRestoreTest {

    private fun settings(
        rememberSession: Boolean = true,
        rememberListPosition: Boolean = true,
        projects: List<SessionProject> = listOf(SessionProject("/A")),
        activeIndex: Int = 0,
    ) = AppSettings(
        rememberSession = rememberSession,
        rememberListPosition = rememberListPosition,
        session = SessionSnapshot(projects, activeIndex),
    )

    @Test
    fun `关闭记住现场时不恢复`() {
        assertNull(SessionRestore.restore(settings(rememberSession = false)))
    }

    @Test
    fun `没有快照或快照为空时不恢复`() {
        assertNull(SessionRestore.restore(AppSettings(session = null)))
        assertNull(SessionRestore.restore(AppSettings(session = SessionSnapshot(emptyList(), 0))))
    }

    @Test
    fun `根路径为空的项目被过滤 全空则不恢复`() {
        val restored = SessionRestore.restore(
            settings(projects = listOf(SessionProject("  "), SessionProject("/B"))),
        )
        assertEquals(1, restored!!.projects.size)
        assertEquals("/B", restored.projects[0].root)

        assertNull(SessionRestore.restore(settings(projects = listOf(SessionProject("")))))
    }

    @Test
    fun `选区去重保序 并剔除空白`() {
        val restored = SessionRestore.restore(
            settings(
                projects = listOf(
                    SessionProject("/A", listOf("/a.jpg", " ", "/a.jpg", "/b.jpg")),
                ),
            ),
        )!!
        assertEquals(listOf("/a.jpg", "/b.jpg"), restored.projects[0].selected)
    }

    @Test
    fun `关闭恢复列表位置时 滚动位置归零`() {
        val restored = SessionRestore.restore(
            settings(
                rememberListPosition = false,
                projects = listOf(SessionProject("/A", emptyList(), 4800.0)),
            ),
        )!!
        assertEquals(0.0, restored.projects[0].scrollOffset)

        val kept = SessionRestore.restore(
            settings(
                rememberListPosition = true,
                projects = listOf(SessionProject("/A", emptyList(), 4800.0)),
            ),
        )!!
        assertEquals(4800.0, kept.projects[0].scrollOffset)
    }

    @Test
    fun `负滚动位置夹到零`() {
        val restored = SessionRestore.restore(
            settings(projects = listOf(SessionProject("/A", emptyList(), -120.0))),
        )!!
        assertEquals(0.0, restored.projects[0].scrollOffset)
    }

    @Test
    fun `当前项目序号越界时钳进有效范围`() {
        val restored = SessionRestore.restore(
            settings(projects = listOf(SessionProject("/A"), SessionProject("/B")), activeIndex = 9),
        )!!
        assertEquals(1, restored.activeIndex)

        val negative = SessionRestore.restore(
            settings(projects = listOf(SessionProject("/A")), activeIndex = -3),
        )!!
        assertEquals(0, negative.activeIndex)
    }

    @Test
    fun `项目被删掉后仍能恢复到剩余项目`() {
        // 快照里 3 个项目，其中 2 个根路径已失效（空白），只剩 1 个
        val restored = SessionRestore.restore(
            settings(
                projects = listOf(
                    SessionProject("/A"),
                    SessionProject(""),
                    SessionProject(""),
                ),
                activeIndex = 2,
            ),
        )
        assertNotNull(restored)
        assertEquals(1, restored!!.projects.size)
        assertEquals(0, restored.activeIndex)
    }
}