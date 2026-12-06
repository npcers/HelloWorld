package com.vesper.data.media

import com.vesper.core.model.AssetEntry
import com.vesper.core.model.AssetId
import com.vesper.core.model.FileStamp
import com.vesper.core.model.MediaKind
import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertFalse
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class ScanBatchBufferTest {

    private fun entry(name: String) = AssetEntry(
        id = AssetId.new(),
        path = "/photos/$name",
        displayName = name,
        kind = MediaKind.Image,
        stamp = FileStamp(1, 0),
    )

    @Test
    fun `攒够容量即提示取走`() {
        val buffer = ScanBatchBuffer(capacity = 2)
        assertFalse(buffer.add(entry("a.jpg")))
        assertEquals(1, buffer.count)
        assertTrue(buffer.add(entry("b.jpg")))
        assertEquals(2, buffer.count)
    }

    @Test
    fun `取走后换新列表 已发出的批次不会被继续追加`() {
        val buffer = ScanBatchBuffer(capacity = 2)
        buffer.add(entry("a.jpg"))
        buffer.add(entry("b.jpg"))

        val taken = buffer.take()
        assertEquals(2, taken.size)
        assertEquals(0, buffer.count)

        buffer.add(entry("c.jpg"))
        assertEquals(2, taken.size, "已交给 UI 的列表长度不能被后续追加改掉")
        assertEquals("c.jpg", buffer.take().single().displayName)
    }

    @Test
    fun `默认每批六十四项`() {
        assertEquals(64, ScanBatchBuffer.DEFAULT_CAPACITY)
        assertEquals(64, ScanBatchBuffer().capacity)
    }

    @Test
    fun `容量为零时至少攒一项 不会永远攒不满`() {
        val buffer = ScanBatchBuffer(capacity = 0)
        assertTrue(buffer.add(entry("a.jpg")))
        assertEquals(1, buffer.take().size)
    }

    @Test
    fun `空缓冲取走得到空列表`() {
        val buffer = ScanBatchBuffer()
        assertFalse(buffer.isNotEmpty)
        assertTrue(buffer.take().isEmpty())
    }
}