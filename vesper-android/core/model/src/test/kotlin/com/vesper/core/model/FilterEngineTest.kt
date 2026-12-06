package com.vesper.core.model

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertNotNull
import org.junit.jupiter.api.Assertions.assertNull
import org.junit.jupiter.api.Assertions.assertSame
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test

class FilterEngineTest {

    private fun entry(name: String): AssetEntry = AssetEntry(
        id = AssetId.new(),
        path = "/photos/$name",
        displayName = name,
        kind = MediaKind.Image,
        stamp = FileStamp(1L, 0L),
    )

    private val source = listOf(entry("IMG_001.JPG"), entry("IMG_002.png"), entry("客户A签约.jpg"))

    @Test
    fun `空白查询不过滤 原样返回`() {
        val engine = FilterEngine()
        val result = engine.apply(source, "  ", useRegex = false)
        assertEquals(FilterOutcome.APPLIED, result.outcome)
        assertSame(source, result.items)
    }

    @Test
    fun `普通匹配不区分大小写`() {
        val result = FilterEngine().apply(source, "img_00", useRegex = false)
        assertEquals(FilterOutcome.APPLIED, result.outcome)
        assertEquals(2, result.items.size)
    }

    @Test
    fun `匹配中文文件名`() {
        val result = FilterEngine().apply(source, "客户", useRegex = false)
        assertEquals(1, result.items.size)
        assertEquals("客户A签约.jpg", result.items[0].displayName)
    }

    @Test
    fun `正则无效时保留上一次结果 绝不变成全部匹配`() {
        val engine = FilterEngine()
        val result = engine.apply(source, "([a-z", useRegex = true)

        assertEquals(FilterOutcome.INVALID_PATTERN, result.outcome)
        assertSame(source, result.items, "失败语义必须返回入参，不能悄悄返回空或全集")
        assertNotNull(result.message)
    }

    @Test
    fun `正则有效时按正则匹配`() {
        val result = FilterEngine().apply(source, "^IMG_\\d+$", useRegex = true)
        // 正则针对 displayName（含扩展名），因此 ^IMG_\d+$ 不应命中带 .jpg 的名字
        assertEquals(FilterOutcome.APPLIED, result.outcome)
        assertEquals(0, result.items.size)

        val withExt = FilterEngine().apply(source, "^IMG_\\d+\\.(jpg|png)$", useRegex = true)
        assertEquals(2, withExt.items.size)
    }

    @Test
    fun `普通模式不把正则元字符当语法`() {
        val result = FilterEngine().apply(listOf(entry("a(b.jpg")), "a(", useRegex = false)
        assertEquals(FilterOutcome.APPLIED, result.outcome)
        assertEquals(1, result.items.size)
        assertNull(result.message)
    }
}