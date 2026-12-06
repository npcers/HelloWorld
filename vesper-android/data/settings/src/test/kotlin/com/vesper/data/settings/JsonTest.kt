package com.vesper.data.settings

import org.junit.jupiter.api.Assertions.assertEquals
import org.junit.jupiter.api.Assertions.assertTrue
import org.junit.jupiter.api.Test
import org.junit.jupiter.api.assertThrows

class JsonTest {

    @Test
    fun `对象与数组往返 包含中文与转义字符`() {
        val value = JsonValue.Obj(
            mapOf(
                "标题" to JsonValue.Str("素材 \"A\"\\B\n第二行\t制表"),
                "数量" to JsonValue.Num("42"),
                "开关" to JsonValue.Bool(true),
                "空值" to JsonValue.Null,
                "列表" to JsonValue.Arr(listOf(JsonValue.Str("一"), JsonValue.Num("2.5"))),
            ),
        )

        val text = Json.write(value)
        val parsed = Json.parse(text)

        assertEquals(value, parsed, "写出去再读回来必须完全一致")
    }

    @Test
    fun `控制字符被转义而不是原样写出`() {
        val text = Json.write(JsonValue.Str("\u0001\u001f"))
        assertTrue(text.contains("\\u0001"), "低位控制字符必须转义，否则设置文件会变成二进制")
        assertEquals(JsonValue.Str("\u0001\u001f"), Json.parse(text))
    }

    @Test
    fun `键名排序 同一份数据两次输出完全一致`() {
        val a = JsonValue.Obj(mapOf("b" to JsonValue.Num("2"), "a" to JsonValue.Num("1")))
        assertEquals(Json.write(a), Json.write(a))
        assertTrue(Json.write(a).indexOf("\"a\"") < Json.write(a).indexOf("\"b\""))
    }

    @Test
    fun `大整数不经过 double 丢精度`() {
        val parsed = Json.parse("""{"n":9007199254740993}""") as JsonValue.Obj
        assertEquals(9007199254740993L, (parsed["n"] as JsonValue.Num).toLongOrNull())
    }

    @Test
    fun `非法 JSON 抛出带位置的格式错误`() {
        assertThrows<JsonFormatException> { Json.parse("{") }
        assertThrows<JsonFormatException> { Json.parse("[1,") }
        assertThrows<JsonFormatException> { Json.parse("""{"a":}""") }
        assertThrows<JsonFormatException> { Json.parse("tru") }
        assertThrows<JsonFormatException> { Json.parse("""{"a":1} 多余""") }
        assertThrows<JsonFormatException> { Json.parse("\"未闭合") }
    }

    @Test
    fun `裸控制字符在字符串里被拒绝`() {
        assertThrows<JsonFormatException> { Json.parse("\"换行\n在里面\"") }
    }

    @Test
    fun `空对象与空数组`() {
        assertEquals(JsonValue.Obj(emptyMap()), Json.parse("{}"))
        assertEquals(JsonValue.Arr(emptyList()), Json.parse("[]"))
        assertEquals("{}", Json.write(JsonValue.Obj(emptyMap()), pretty = false))
        assertEquals("[]", Json.write(JsonValue.Arr(emptyList()), pretty = false))
    }

    @Test
    fun `紧凑输出不含换行`() {
        val text = Json.write(JsonValue.Obj(mapOf("a" to JsonValue.Num("1"))), pretty = false)
        assertEquals("""{"a":1}""", text)
    }
}