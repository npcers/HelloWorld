package com.fsc.android

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/** 纯函数单测（不依赖 Android 运行时）：名称净化、类型判断、大小格式化、面包屑、链接提取。 */
class UtilsTest {
    private fun item(name: String, mime: String = "", kind: String = "file", size: Long = 10) =
        Item(key = "/$name", name = name, kind = kind, size = size, mtime = 0, mime = mime)

    @Test
    fun sanitizeExportName_replacesIllegalAndTrims() {
        assertEquals("a_b_c_.txt", sanitizeExportName("a/b\\c:.txt"))
        assertEquals("name", sanitizeExportName("  name...  "))
        assertEquals("file", sanitizeExportName(""))
        assertEquals("file", sanitizeExportName("."))
        assertEquals("file", sanitizeExportName(".."))
        assertEquals(200, sanitizeExportName("x".repeat(300)).length)
        assertEquals("a_b", sanitizeExportName("a\u0001b"))
    }

    @Test
    fun extOf_handlesDotfilesAndNoExt() {
        assertEquals("TXT", extOf("a.txt"))
        assertEquals("JPG", extOf("photo.JPG"))
        assertEquals("", extOf("noext"))
        assertEquals("", extOf(".gitignore"))
        assertEquals("", extOf("trailing."))
    }

    @Test
    fun mediaAndTextClassification() {
        val img = item("a.PNG")
        val vid = item("b.mp4")
        val txt = item("c.md")
        val bin = item("d.bin", mime = "application/octet-stream")
        val dir = item("folder", kind = "dir")

        assertTrue(isImage(img))
        assertFalse(isImage(vid))
        assertTrue(isVideo(vid))
        assertFalse(isVideo(img))
        assertTrue(isText(txt))
        assertTrue(isText(item("readme", mime = "text/plain")))
        assertFalse(isText(bin))
        assertFalse(isText(img))
        assertFalse(isText(dir))
        assertTrue(isDoc(bin))
        assertFalse(isDoc(dir))
    }

    @Test
    fun badgeAndSizeFormatting() {
        assertEquals("DIR", badgeOf(item("dir", kind = "dir")))
        assertEquals("PNG", badgeOf(item("a.png")))
        assertEquals("IMG", badgeOf(item("photo", mime = "image/jpeg")))
        assertEquals("512 B", fmtSize(512))
        assertEquals("1.5 KB", fmtSize(1536))
        assertEquals("2.0 MB", fmtSize(2L * 1024 * 1024))
        assertEquals("1.50 GB", fmtSize(1024L * 1024 * 1024 * 3 / 2))
    }

    @Test
    fun trailOf_buildsBreadcrumbs() {
        assertEquals(listOf("/" to "云上时光"), trailOf("/"))
        assertEquals(
            listOf("/" to "云上时光", "/a" to "a", "/a/b" to "b"),
            trailOf("/a/b"),
        )
    }

    @Test
    fun firstUrl_extractsHttpUrlFromText() {
        assertEquals(
            "https://auth.alipan.com/login?x=1",
            firstUrl("请扫码或打开 https://auth.alipan.com/login?x=1 确认授权"),
        )
        assertEquals(null, firstUrl("没有链接"))
    }
}
