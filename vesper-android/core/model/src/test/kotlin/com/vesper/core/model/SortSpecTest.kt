package com.vesper.core.model

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class SortSpecTest {

    private var seq = 0

    private fun entry(
        name: String,
        path: String = "/photos/$name",
        size: Long = 0,
        modified: Long = 0,
        kind: MediaKind = MediaKind.Image,
    ): AssetEntry = AssetEntry(
        id = AssetId.new(),
        path = path,
        displayName = name,
        kind = kind,
        stamp = FileStamp(size, modified),
    )

    @Test
    fun `自然排序 图2 在 图10 之前`() {
        val list = listOf(entry("图10.jpg"), entry("图2.jpg"), entry("图1.jpg"))
        val sorted = SortSpec().apply(list)
        assertEquals(listOf("图1.jpg", "图2.jpg", "图10.jpg"), sorted.map { it.displayName })
    }

    @Test
    fun `自然排序 前导零不影响数值比较`() {
        val list = listOf(entry("a10.jpg"), entry("a002.jpg"), entry("a2.jpg"))
        val sorted = SortSpec().apply(list)
        assertEquals(listOf("a002.jpg", "a2.jpg", "a10.jpg"), sorted.map { it.displayName })
    }

    @Test
    fun `同键按完整路径打破平局 两次排序一致`() {
        val a1 = entry("same.jpg", path = "/b/same.jpg")
        val a2 = entry("same.jpg", path = "/a/same.jpg")
        val first = SortSpec().apply(listOf(a1, a2))
        val second = SortSpec().apply(listOf(a2, a1))
        assertEquals(first.map { it.path }, second.map { it.path })
        assertEquals(listOf("/a/same.jpg", "/b/same.jpg"), first.map { it.path })
    }

    @Test
    fun `降序只反转主键 同键仍按路径升序`() {
        val list = listOf(entry("a.jpg", size = 10), entry("b.jpg", size = 30), entry("c.jpg", size = 10))
        val sorted = SortSpec(SortField.SIZE, descending = true).apply(list)
        assertEquals("b.jpg", sorted[0].displayName)
        assertEquals(listOf("a.jpg", "c.jpg"), sorted.drop(1).map { it.displayName })
    }

    @Test
    fun `排序不修改原始列表`() {
        val list = mutableListOf(entry("b.jpg"), entry("a.jpg"))
        val snapshot = list.toList()
        SortSpec().apply(list)
        assertEquals(snapshot, list)
    }

    @Test
    fun `类型排序 先大类后格式 再名称`() {
        val list = listOf(
            entry("z.mp4", kind = MediaKind.Video),
            entry("b.png"),
            entry("a.jpg"),
            entry("a.mp4", kind = MediaKind.Video),
        )
        val sorted = SortSpec(SortField.KIND).apply(list)
        // 图片（Image 序号 1）整体在视频（Video 序号 2）之前；图片内 JPG 先于 PNG
        assertEquals(
            listOf("a.jpg", "b.png", "a.mp4", "z.mp4"),
            sorted.map { it.displayName },
        )
    }

    @Test
    fun `按来源排序 同一目录相邻 父目录在子目录之前`() {
        val list = listOf(
            entry("s1.jpg", path = "/S/A/sub/x.jpg"),
            entry("s2.jpg", path = "/S/B/y.jpg"),
            entry("s3.jpg", path = "/S/A/z.jpg"),
        )
        val sorted = SortSpec(SortField.SOURCE).apply(list)
        // A 组（含子目录）在 B 组之前；A 组内按目录层级 + 名称
        assertEquals(
            listOf("/S/A/z.jpg", "/S/A/sub/x.jpg", "/S/B/y.jpg"),
            sorted.map { it.path },
        )
    }

    @Test
    fun `字段序号夹紧 不写死上限`() {
        assertEquals(SortField.SOURCE, SortFields.clamp(99))
        assertEquals(SortField.NAME, SortFields.clamp(-3))
        assertEquals(SortFields.MAX_INDEX, SortField.SOURCE.ordinal)
    }

    @Test
    fun `空列表与单元素不炸`() {
        assertTrue(SortSpec().apply(emptyList()).isEmpty())
        assertEquals(1, SortSpec().apply(listOf(entry("a.jpg"))).size)
    }

    @Test
    fun `大小与修改时间按数值比较`() {
        val bySize = SortSpec(SortField.SIZE).apply(
            listOf(entry("big.jpg", size = 900), entry("small.jpg", size = 9)),
        )
        assertEquals(listOf("small.jpg", "big.jpg"), bySize.map { it.displayName })

        val byTime = SortSpec(SortField.MODIFIED).apply(
            listOf(entry("new.jpg", modified = 200), entry("old.jpg", modified = 100)),
        )
        assertEquals(listOf("old.jpg", "new.jpg"), byTime.map { it.displayName })
    }
}