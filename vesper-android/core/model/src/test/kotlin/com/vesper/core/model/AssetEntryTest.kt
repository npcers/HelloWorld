package com.vesper.core.model

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertNotEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class AssetEntryTest {

    private fun entry(
        name: String,
        width: Int? = null,
        height: Int? = null,
        kind: MediaKind = MediaKind.Image,
    ) = AssetEntry(
        id = AssetId.new(),
        path = "/photos/$name",
        displayName = name,
        kind = kind,
        stamp = FileStamp(1L, 2L),
        pixelWidth = width,
        pixelHeight = height,
    )

    @Test
    fun `后缀判定 无点与点在首尾都不算`() {
        assertEquals(".JPG", entry("a.JPG").suffix)
        assertEquals("JPG", entry("a.JPG").suffixLabel)
        assertEquals("", entry("noext").suffix)
        assertEquals("", entry(".gitignore").suffix, "以点开头的隐藏文件不算后缀")
        assertEquals("", entry("trailing.").suffix, "点在末尾不算后缀")
    }

    @Test
    fun `stem 去扩展名 与 suffix 同一判定`() {
        assertEquals("a", entry("a.JPG").stem)
        assertEquals("a.b", entry("a.b.png").stem)
        assertEquals(".gitignore", entry(".gitignore").stem)
        assertEquals("trailing.", entry("trailing.").stem)
    }

    @Test
    fun `尺寸未知时按类型给保守默认 绝不返回零`() {
        assertEquals(4.0 / 3.0, entry("a.jpg").aspectRatio, 1e-9)
        assertEquals(16.0 / 9.0, entry("v.mp4", kind = MediaKind.Video).aspectRatio, 1e-9)
        assertTrue(entry("a.jpg").aspectRatio > 0)
    }

    @Test
    fun `已知尺寸用真实比例`() {
        assertEquals(1.5, entry("a.jpg", 3000, 2000).aspectRatio, 1e-9)
        assertEquals(4.0 / 3.0, entry("a.jpg", 0, 0).aspectRatio, 1e-9, "零尺寸视为未知，回落默认") 
    }

    @Test
    fun `FileStamp 由毫秒构造的 ticks 与桌面口径一致`() {
        val stamp = FileStamp.fromEpochMillis(1024L, 1_700_000_000_000L)
        assertEquals(1024L, stamp.length)
        assertEquals(621_355_968_000_000_000L + 17_000_000_000_000_000L, stamp.lastWriteUtcTicks)
    }

    @Test
    fun `AssetId 字符串无连字符且唯一`() {
        val a = AssetId.new()
        val b = AssetId.new()
        assertNotEquals(a, b)
        assertFalse(a.toString().contains("-"))
        assertEquals(32, a.toString().length)
    }
}

class MediaTypesTest {

    @Test
    fun `图片与视频分类不区分扩展名大小写`() {
        assertEquals(MediaKind.Image, MediaTypes.classify("/a/IMG.JPG"))
        assertEquals(MediaKind.Image, MediaTypes.classify("/a/RAW.CR3"))
        assertEquals(MediaKind.Video, MediaTypes.classify("/a/clip.MOV"))
        assertEquals(MediaKind.Unknown, MediaTypes.classify("/a/readme.txt"))
        assertEquals(MediaKind.Unknown, MediaTypes.classify("/a/noext"))
    }

    @Test
    fun `隐藏文件与末尾点不算扩展名`() {
        assertEquals("", MediaTypes.extensionOf("/a/.gitignore"))
        assertEquals("", MediaTypes.extensionOf("/a/trailing."))
    }

    @Test
    fun `扩展名白名单与桌面同源 且顺序稳定`() {
        val all = MediaTypes.ALL_EXTENSIONS
        assertEquals(all.sorted(), all, "顺序必须稳定（sorted）")
        assertTrue(all.contains(".heic"))
        assertTrue(all.contains(".mp4"))
        assertEquals(31, all.size, "13 基础图片 + 11 RAW + 7 视频 = 31 类")
    }

    @Test
    fun `浏览白名单 默认排除非媒体`() {
        assertTrue(MediaTypes.isBrowsable("/a/x.jpg", includeNonMedia = false))
        assertFalse(MediaTypes.isBrowsable("/a/x.txt", includeNonMedia = false))
        assertTrue(MediaTypes.isBrowsable("/a/x.txt", includeNonMedia = true))
    }

    @Test
    fun `视频扩展名判定`() {
        assertTrue(MediaTypes.isVideoExtension(".MP4"))
        assertFalse(MediaTypes.isVideoExtension(".jpg"))
        assertFalse(MediaTypes.isVideoExtension(""))
    }
}

class PrivacyShieldTest {

    @Test
    fun `关闭时原样返回原名`() {
        val shield = PrivacyShield()
        assertEquals("客户A签约.jpg", shield.anonymizeName("k1", "客户A签约.jpg"))
    }

    @Test
    fun `开启时不泄露任何原名线索 编号稳定三位`() {
        val shield = PrivacyShield()
        shield.setEnabled(true)
        val first = shield.anonymizeName("k1", "IMG_20231120_客户A签约.jpg")
        assertEquals("项目 001", first)

        // 完全不包含原名的字符、长度、后缀
        assertFalse(first.contains("IMG"))
        assertFalse(first.contains("jpg"))
        assertEquals(first.length, shield.anonymizeName("k2", "a.jpg").length, "极长与极短名字输出同长度")

        // 同一 key 反复取号不变
        assertEquals(first, shield.anonymizeName("k1", "另一个名字.jpg"))
        assertEquals("项目 002", shield.anonymizeName("k2", "a.jpg"))
    }

    @Test
    fun `关闭再开启 编号不重置`() {
        val shield = PrivacyShield()
        shield.setEnabled(true)
        shield.anonymizeName("k1", "x.jpg")
        shield.setEnabled(false)
        shield.setEnabled(true)
        assertEquals(1, shield.anonymousFor("k1"))
        assertEquals("项目 001", shield.anonymizeName("k1", "x.jpg"))
    }

    @Test
    fun `toggle 返回切换后的状态`() {
        val shield = PrivacyShield()
        assertTrue(shield.toggle())
        assertTrue(shield.isEnabled)
        assertFalse(shield.toggle())
    }
}