package com.vesper.data.settings

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.nio.file.Files
import java.nio.file.Path

class SettingsStoreTest {

    @TempDir
    lateinit var dir: Path

    private fun store(name: String = "settings.json", stamp: String = "20261203-120000") =
        SettingsStore(dir.resolve(name)) { stamp }

    @Test
    fun `文件不存在时返回默认值 不创建文件`() {
        val s = store()
        assertEquals(AppSettings.DEFAULT, s.load())
        assertFalse(Files.exists(s.filePath))
    }

    @Test
    fun `保存后读回完全一致 含中文与嵌套会话`() {
        val s = store()
        val settings = AppSettings(
            cellSize = 220.0,
            theme = "Dark",
            sortField = 4,
            sortDescending = true,
            rememberListPosition = false,
            cacheDirectory = "/存储/缩略图缓存",
            cacheLimitBytes = 512L * 1024 * 1024,
            collectionsDirectory = "视图集合",
            session = SessionSnapshot(
                projects = listOf(
                    SessionProject("/存储/DCIM", listOf("/存储/DCIM/a.jpg", "/存储/DCIM/图 2.jpg"), 1200.5),
                    SessionProject("/存储/素材/B", emptyList(), 0.0),
                ),
                activeIndex = 1,
            ),
        )

        s.save(settings)
        val loaded = s.load()

        assertEquals(settings.normalized(), loaded)
    }

    @Test
    fun `原子写不留下临时文件`() {
        val s = store()
        s.save(AppSettings.DEFAULT)

        val leftovers = Files.list(dir).use { stream ->
            stream.map { it.fileName.toString() }.toList()
        }
        assertEquals(listOf("settings.json"), leftovers, "目录里不能有 .tmp 残留")
        assertTrue(Files.readString(s.filePath).contains("\"Version\""))
    }

    @Test
    fun `半截文件被隔离并回默认值`() {
        val s = store()
        Files.writeString(s.filePath, "{ \"Version\": 1, \"Cell")

        assertEquals(AppSettings.DEFAULT, s.load())
        assertFalse(Files.exists(s.filePath), "坏文件必须改名，否则下次启动又踩同一个坑")

        val backup = dir.resolve("settings.json.corrupt.20261203-120000.bak")
        assertTrue(Files.exists(backup), "隔离文件名要带原因与时间戳")
        assertTrue(Files.readString(backup).startsWith("{ \"Version\": 1"), "备份要保留原始内容以便排查")
    }

    @Test
    fun `更高版本被隔离 不猜结构`() {
        val s = store()
        Files.writeString(
            s.filePath,
            """{"Version":99,"CellSize":200,"未知字段":{"a":[1,2]}}""",
        )

        assertEquals(AppSettings.DEFAULT, s.load())
        assertTrue(Files.exists(dir.resolve("settings.json.version.20261203-120000.bak")))
    }

    @Test
    fun `缺字段用默认值 未知字段被忽略`() {
        val s = store()
        Files.writeString(s.filePath, """{"Version":1,"CellSize":200,"未来字段":"x"}""")

        val loaded = s.load()
        assertEquals(200.0, loaded.cellSize)
        assertEquals(AppSettings.DEFAULT.theme, loaded.theme)
        assertEquals(AppSettings.DEFAULT.showLabel, loaded.showLabel)
        assertEquals(AppSettings.DEFAULT.rememberSession, loaded.rememberSession)
    }

    @Test
    fun `类型不符的字段回默认 不让整份设置作废`() {
        val s = store()
        Files.writeString(
            s.filePath,
            """{"Version":1,"CellSize":"很大","ShowLabel":"yes","SortField":3,"UseRegex":true}""",
        )

        val loaded = s.load()
        assertEquals(AppSettings.DEFAULT.cellSize, loaded.cellSize, "字符串尺寸应回默认，而不是导致整份重置")
        assertEquals(AppSettings.DEFAULT.showLabel, loaded.showLabel)
        assertEquals(3, loaded.sortField, "同一文件里合法字段必须保住")
        assertTrue(loaded.useRegex)
    }

    @Test
    fun `越界值被夹回区间`() {
        val s = store()
        Files.writeString(s.filePath, """{"Version":1,"CellSize":1000,"SortField":99}""")

        val loaded = s.load()
        assertEquals(320.0, loaded.cellSize)
        assertEquals(4, loaded.sortField)
    }

    @Test
    fun `旧文件只有记住目录时 迁移为记住现场`() {
        val s = store()
        Files.writeString(s.filePath, """{"Version":1,"RememberLastFolder":true,"LastFolder":"/存储/A"}""")

        val loaded = s.load()
        assertTrue(loaded.rememberSession, "升级后不能让原来的'记住目录'突然失效")
        assertEquals("/存储/A", loaded.lastFolder)
    }

    @Test
    fun `显式关闭记住现场时 不被迁移覆盖`() {
        val s = store()
        Files.writeString(
            s.filePath,
            """{"Version":1,"RememberLastFolder":true,"RememberSession":false}""",
        )

        assertFalse(s.load().rememberSession, "用户明确关掉的开关不能被'迁移'重新打开")
    }

    @Test
    fun `保存会规范化越界值并写当前版本`() {
        val s = store()
        s.save(AppSettings(cellSize = 5000.0, sortField = -7, version = 99))

        val text = Files.readString(s.filePath)
        assertTrue(text.contains("\"Version\": 1"))
        val loaded = s.load()
        assertEquals(320.0, loaded.cellSize)
        assertEquals(0, loaded.sortField)
    }

    @Test
    fun `父目录不存在时自动创建`() {
        val nested = dir.resolve("深层/配置/settings.json")
        val s = SettingsStore(nested)
        s.save(AppSettings(theme = "Dark"))
        assertTrue(Files.exists(nested))
        assertEquals("Dark", s.load().theme)
    }

    @Test
    fun `隔离时原文件不存在则返回空`() {
        val s = store()
        assertNull(s.quarantine("corrupt"))
    }

    @Test
    fun `无法读取的目录不会让 load 抛异常`() {
        // 把"设置文件"位置做成目录，读取必然失败
        val weird = dir.resolve("as-dir")
        Files.createDirectory(weird)
        val s = SettingsStore(weird)

        // 不抛异常即可；返回值必须是可用的默认值
        val loaded = s.load()
        assertNotNull(loaded)
        assertEquals(AppSettings.DEFAULT.cellSize, loaded.cellSize)
    }
}