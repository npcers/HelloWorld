package com.vesper.data.media

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Test

class AssetIdAllocatorTest {

    @Test
    fun `同一路径在进程内保持同一 ID`() {
        val alloc = AssetIdAllocator()
        val a = alloc.nextFor("/storage/DCIM/a.jpg", 100, 1)
        val b = alloc.nextFor("/storage/DCIM/a.jpg", 999, 2)
        assertEquals(a, b, "文件改了大小也不该换 ID，否则刷新后选择会丢")
        assertEquals(1, alloc.size)
    }

    @Test
    fun `不同路径得到不同 ID`() {
        val alloc = AssetIdAllocator()
        assertNotEquals(
            alloc.nextFor("/a.jpg", 1, 1),
            alloc.nextFor("/b.jpg", 1, 1),
        )
    }

    @Test
    fun `分隔符与尾斜杠被规范化`() {
        val alloc = AssetIdAllocator()
        val a = alloc.nextFor("C:\\photos\\a.jpg", 1, 1)
        val b = alloc.nextFor("C:/photos/a.jpg", 1, 1)
        val c = alloc.nextFor("C:/photos/a.jpg/", 1, 1)
        assertEquals(a, b)
        assertEquals(b, c)
        assertEquals(1, alloc.size)
    }

    @Test
    fun `Android 大小写敏感 A 与 a 是两个身份`() {
        val alloc = AssetIdAllocator()
        assertNotEquals(
            alloc.nextFor("/photos/A.jpg", 1, 1),
            alloc.nextFor("/photos/a.jpg", 1, 1),
            "转小写会把两个真实文件合并成一个 ID，选择与缓存键都会错",
        )
        assertEquals(2, alloc.size)
    }

    @Test
    fun `清空后重新分配`() {
        val alloc = AssetIdAllocator()
        val first = alloc.nextFor("/a.jpg", 1, 1)
        alloc.clear()
        assertEquals(0, alloc.size)
        assertNotEquals(first, alloc.nextFor("/a.jpg", 1, 1))
    }

    @Test
    fun `规范化只做分隔符 不动其余字符`() {
        assertEquals("a/b", AssetIdAllocator.normalizePath("a\\b"))
        assertEquals("a/b", AssetIdAllocator.normalizePath("a/b/"))
        assertEquals("", AssetIdAllocator.normalizePath("  "))
        assertEquals("/A b/中文.jpg", AssetIdAllocator.normalizePath("/A b/中文.jpg"))
    }
}