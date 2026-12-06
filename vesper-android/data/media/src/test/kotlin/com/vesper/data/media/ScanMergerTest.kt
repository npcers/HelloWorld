package com.vesper.data.media

import com.vesper.core.model.AssetEntry
import com.vesper.core.model.AssetId
import com.vesper.core.model.FileStamp
import com.vesper.core.model.MediaKind
import com.vesper.core.model.ScanBatch
import com.vesper.core.model.SessionId
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class ScanMergerTest {

    private val session = SessionId(1)
    private val oldSession = SessionId(0)

    private fun entry(path: String, name: String = path.substringAfterLast('/')) = AssetEntry(
        id = AssetId.new(),
        path = path,
        displayName = name,
        kind = MediaKind.Image,
        stamp = FileStamp(1, 0),
        sourceRoot = "/photos",
    )

    private fun batch(vararg entries: AssetEntry, session: SessionId = this.session, final: Boolean = false) =
        ScanBatch(session, "/photos", entries.toList(), final)

    @Test
    fun `替换式加载按到达顺序累积`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)

        merger.accept(batch(entry("/photos/a.jpg"), entry("/photos/b.jpg")))
        merger.accept(batch(entry("/photos/c.jpg")))

        assertEquals(
            listOf("/photos/a.jpg", "/photos/b.jpg", "/photos/c.jpg"),
            merger.items.map { it.path },
        )
        assertEquals(3, merger.totalCount)
        assertEquals(3, merger.addedCount)
        assertEquals(0, merger.skippedCount)
    }

    @Test
    fun `过期会话的批次被丢弃 且不改任何计数`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)
        merger.accept(batch(entry("/photos/a.jpg")))

        val outcome = merger.accept(batch(entry("/photos/旧.jpg"), session = oldSession))

        assertTrue(outcome.outdated)
        assertEquals(0, outcome.accepted)
        assertEquals(1, merger.totalCount, "旧批次不能混进列表")
        assertEquals(1, merger.addedCount)
        assertFalse(merger.finished)
    }

    @Test
    fun `未开始就接收批次同样视为过期`() {
        val merger = ScanMerger()
        val outcome = merger.accept(batch(entry("/photos/a.jpg")))
        assertTrue(outcome.outdated)
        assertEquals(0, merger.totalCount)
    }

    @Test
    fun `追加式加载按规范化路径去重`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)
        merger.accept(batch(entry("/photos/a.jpg")))

        merger.begin(SessionId(2), append = true)
        val outcome = merger.accept(batch(entry("/photos/a.jpg"), entry("/photos/b.jpg"), session = SessionId(2)))

        assertEquals(1, outcome.accepted)
        assertEquals(1, outcome.skipped, "同路径重复只计数不追加")
        assertEquals(2, merger.totalCount)
        assertEquals("已添加 1 项（忽略 1 项重复）· 共 2 项", merger.statusText())
    }

    @Test
    fun `分隔符不同但指向同一文件时算重复`() {
        val merger = ScanMerger()
        merger.begin(session, append = true)
        merger.accept(batch(entry("/photos/a.jpg")))
        val outcome = merger.accept(batch(entry("\\photos\\a.jpg")))

        assertEquals(0, outcome.accepted)
        assertEquals(1, outcome.skipped)
    }

    @Test
    fun `Android 大小写不同不算重复`() {
        val merger = ScanMerger()
        merger.begin(session, append = true)
        merger.accept(batch(entry("/photos/A.jpg")))
        val outcome = merger.accept(batch(entry("/photos/a.jpg")))

        assertEquals(1, outcome.accepted)
        assertEquals(0, outcome.skipped)
        assertEquals(2, merger.totalCount)
    }

    @Test
    fun `终批后停止接收`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)
        merger.accept(batch(entry("/photos/a.jpg"), final = true))
        assertTrue(merger.finished)

        val outcome = merger.accept(batch(entry("/photos/晚到.jpg")))
        assertEquals(0, outcome.accepted)
        assertTrue(outcome.finished)
        assertEquals(1, merger.totalCount)
    }

    @Test
    fun `空批次不改列表 终批空批次也能收尾`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)

        val empty = merger.accept(batch())
        assertEquals(0, empty.accepted)
        assertEquals(0, merger.totalCount)
        assertFalse(merger.finished)

        val finalEmpty = merger.accept(batch(final = true))
        assertTrue(finalEmpty.finished)
        assertTrue(merger.finished)
    }

    @Test
    fun `替换式加载会清空上次结果`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)
        merger.accept(batch(entry("/旧/a.jpg")))

        merger.begin(SessionId(9), append = false)
        merger.accept(batch(entry("/新/b.jpg"), session = SessionId(9)))

        assertEquals(listOf("/新/b.jpg"), merger.items.map { it.path })
        assertEquals(1, merger.addedCount)
    }

    @Test
    fun `状态文案与桌面逐字对齐`() {
        val merger = ScanMerger()
        merger.begin(session, append = false)
        merger.accept(batch(entry("/a.jpg"), entry("/b.jpg")))
        assertEquals("已载入 2 项", merger.statusText())

        val appendMerger = ScanMerger()
        appendMerger.begin(session, append = true)
        appendMerger.accept(batch(entry("/a.jpg"), entry("/a.jpg")))
        assertEquals("已添加 1 项（忽略 1 项重复）· 共 1 项", appendMerger.statusText())
    }

    @Test
    fun `条目保留来源根 散文件来源为自身`() {
        val loose = AssetEntry(
            id = AssetId.new(),
            path = "/downloads/x.jpg",
            displayName = "x.jpg",
            kind = MediaKind.Image,
            stamp = FileStamp(1, 0),
            sourceRoot = "/downloads/x.jpg",
        )
        val merger = ScanMerger()
        merger.begin(session, append = false)
        merger.accept(batch(loose))

        assertEquals("/downloads/x.jpg", merger.items.single().sourceRoot)
    }
}