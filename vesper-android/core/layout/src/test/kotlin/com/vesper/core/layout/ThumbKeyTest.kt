package com.vesper.core.layout

import com.vesper.core.model.FileStamp
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows

class ThumbKeyTest {

    private val stamp = FileStamp(1_234_567L, 638_000_000_000_000_000L)

    @Test
    fun `同一输入得到同一键 可跨进程重算`() {
        val a = ThumbKey.forName("/storage/emulated/0/DCIM/a.jpg", stamp, ThumbPurpose.GRID, 512)
        val b = ThumbKey.forName("/storage/emulated/0/DCIM/a.jpg", stamp, ThumbPurpose.GRID, 512)
        assertEquals(a, b)
    }

    @Test
    fun `键格式为 用途字母 加 32 位小写十六进制 加 下划线 加 档位`() {
        val key = ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.DETAIL, 1536)
        assertTrue(Regex("^d[0-9a-f]{32}_1536$").matches(key), "实际键：$key")
    }

    @Test
    fun `用途进键 三种用途互不复用`() {
        val grid = ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.GRID, 512)
        val poster = ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.POSTER, 512)
        val detail = ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.DETAIL, 512)

        assertNotEquals(grid, poster)
        assertNotEquals(grid, detail)
        assertNotEquals(poster, detail)
        assertNotEquals(grid.substring(1), detail.substring(1), "哈希部分也应不同，不能只靠前缀区分")
    }

    @Test
    fun `档位与文件戳进键 变化即失效`() {
        val base = ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.GRID, 512)
        assertNotEquals(base, ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.GRID, 768))
        assertNotEquals(base, ThumbKey.forName("/a/b.jpg", stamp.copy(length = 1), ThumbPurpose.GRID, 512))
        assertNotEquals(
            base,
            ThumbKey.forName("/a/b.jpg", stamp.copy(lastWriteUtcTicks = 1), ThumbPurpose.GRID, 512),
        )
    }

    @Test
    fun `路径规范化 反斜杠与尾斜杠得到同一键`() {
        val a = ThumbKey.forName("C:\\photos\\a.jpg", stamp, ThumbPurpose.GRID, 512)
        val b = ThumbKey.forName("C:/photos/a.jpg", stamp, ThumbPurpose.GRID, 512)
        val c = ThumbKey.forName("C:/photos/a.jpg/", stamp, ThumbPurpose.GRID, 512)
        assertEquals(a, b)
        assertEquals(b, c)
    }

    @Test
    fun `Android 大小写敏感 A 与 a 必须是两个键`() {
        val upper = ThumbKey.forName("/photos/A.jpg", stamp, ThumbPurpose.GRID, 512)
        val lower = ThumbKey.forName("/photos/a.jpg", stamp, ThumbPurpose.GRID, 512)
        assertNotEquals(upper, lower)
    }

    @Test
    fun `非法输入必须抛异常`() {
        assertThrows<IllegalArgumentException> {
            ThumbKey.forName("   ", stamp, ThumbPurpose.GRID, 512)
        }
        assertThrows<IllegalArgumentException> {
            ThumbKey.forName("/a/b.jpg", stamp, ThumbPurpose.GRID, 0)
        }
    }

    @Test
    fun `安卓策略版本从 1 起 与桌面解耦`() {
        assertEquals(1, ThumbKey.POLICY_VERSION)
    }
}