package com.vesper.data.settings

/**
 * 极简 JSON 值模型与编解码。
 *
 * **为什么手写而不是引 kotlinx.serialization**：`:data:settings` 要能被纯 JVM 单测直连编译，
 * 而 serialization 需要 Kotlin 编译器插件；本沙箱的 kotlinc 直连路线没有插件，
 * 引了也编不过。设置文件的结构很小（一层对象 + 一层数组），手写解析器反而更容易锁死行为。
 *
 * 只支持 JSON 的全部标量（含 `\uXXXX` 转义）与两种容器，不支持注释——
 * 设置文件是人眼可读的，但**不是**用来手写注释的；解析失败会走隔离而不是猜。
 */
sealed class JsonValue {

    data class Obj(val fields: Map<String, JsonValue>) : JsonValue() {
        operator fun get(key: String): JsonValue? = fields[key]
    }

    data class Arr(val items: List<JsonValue>) : JsonValue()

    data class Str(val value: String) : JsonValue()

    /** 数字保留原始串，取用时才转，避免大整数过 double 丢精度。 */
    data class Num(val raw: String) : JsonValue() {
        fun toLongOrNull(): Long? = raw.toLongOrNull()
        fun toDoubleOrNull(): Double? = raw.toDoubleOrNull()
    }

    data class Bool(val value: Boolean) : JsonValue()

    data object Null : JsonValue()
}

/** 解析失败。带位置，便于把损坏文件定位到人。 */
class JsonFormatException(message: String) : Exception(message)

object Json {

    fun parse(text: String): JsonValue {
        val parser = Parser(text)
        parser.skipWhitespace()
        val value = parser.readValue()
        parser.skipWhitespace()
        if (!parser.atEnd()) {
            throw JsonFormatException("JSON 结束后还有多余内容（位置 ${parser.position}）")
        }
        return value
    }

    /** 序列化。[pretty] 为真时两空格缩进，便于用户手工查看与修复。 */
    fun write(value: JsonValue, pretty: Boolean = true): String {
        val sb = StringBuilder(256)
        writeValue(value, sb, if (pretty) 0 else -1)
        return sb.toString()
    }

    private fun writeValue(value: JsonValue, sb: StringBuilder, indent: Int) {
        when (value) {
            is JsonValue.Obj -> {
                if (value.fields.isEmpty()) {
                    sb.append("{}")
                    return
                }
                sb.append('{')
                val keys = value.fields.keys.sorted()
                keys.forEachIndexed { i, key ->
                    if (i > 0) sb.append(',')
                    newline(sb, if (indent < 0) -1 else indent + 1)
                    writeString(key, sb)
                    sb.append(':')
                    if (indent >= 0) sb.append(' ')
                    writeValue(value.fields.getValue(key), sb, if (indent >= 0) indent + 1 else -1)
                }
                newline(sb, indent)
                sb.append('}')
            }

            is JsonValue.Arr -> {
                if (value.items.isEmpty()) {
                    sb.append("[]")
                    return
                }
                sb.append('[')
                value.items.forEachIndexed { i, item ->
                    if (i > 0) sb.append(',')
                    newline(sb, if (indent < 0) -1 else indent + 1)
                    writeValue(item, sb, if (indent >= 0) indent + 1 else -1)
                }
                newline(sb, indent)
                sb.append(']')
            }

            is JsonValue.Str -> writeString(value.value, sb)

            is JsonValue.Num -> sb.append(value.raw)

            is JsonValue.Bool -> sb.append(if (value.value) "true" else "false")

            JsonValue.Null -> sb.append("null")
        }
    }

    private fun newline(sb: StringBuilder, indent: Int) {
        if (indent < 0) return
        sb.append('\n')
        repeat(indent) { sb.append("  ") }
    }

    private fun writeString(value: String, sb: StringBuilder) {
        sb.append('"')
        for (ch in value) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                else -> if (ch < ' ') {
                    sb.append("\\u").append(ch.code.toString(16).padStart(4, '0'))
                } else {
                    sb.append(ch)
                }
            }
        }
        sb.append('"')
    }

    private class Parser(private val text: String) {
        var position: Int = 0
            private set

        fun atEnd(): Boolean = position >= text.length

        fun skipWhitespace() {
            while (position < text.length && text[position].isWhitespace()) position++
        }

        fun readValue(): JsonValue {
            if (atEnd()) throw JsonFormatException("JSON 意外结束")
            return when (val ch = text[position]) {
                '{' -> readObject()
                '[' -> readArray()
                '"' -> JsonValue.Str(readString())
                't', 'f' -> readBoolean()
                'n' -> readNull()
                else -> if (ch == '-' || ch.isDigit()) readNumber() else {
                    throw JsonFormatException("位置 $position 出现非法字符 '$ch'")
                }
            }
        }

        private fun readObject(): JsonValue.Obj {
            expect('{')
            val fields = LinkedHashMap<String, JsonValue>()
            skipWhitespace()
            if (peek() == '}') {
                position++
                return JsonValue.Obj(fields)
            }
            while (true) {
                skipWhitespace()
                val key = readString()
                skipWhitespace()
                expect(':')
                skipWhitespace()
                fields[key] = readValue()
                skipWhitespace()
                when (peek()) {
                    ',' -> position++
                    '}' -> {
                        position++
                        return JsonValue.Obj(fields)
                    }

                    else -> throw JsonFormatException("位置 $position 期望 ',' 或 '}'")
                }
            }
        }

        private fun readArray(): JsonValue.Arr {
            expect('[')
            val items = ArrayList<JsonValue>()
            skipWhitespace()
            if (peek() == ']') {
                position++
                return JsonValue.Arr(items)
            }
            while (true) {
                skipWhitespace()
                items.add(readValue())
                skipWhitespace()
                when (peek()) {
                    ',' -> position++
                    ']' -> {
                        position++
                        return JsonValue.Arr(items)
                    }

                    else -> throw JsonFormatException("位置 $position 期望 ',' 或 ']'")
                }
            }
        }

        private fun readString(): String {
            expect('"')
            val sb = StringBuilder()
            while (true) {
                if (atEnd()) throw JsonFormatException("字符串未闭合")
                val ch = text[position++]
                when {
                    ch == '"' -> return sb.toString()
                    ch == '\\' -> {
                        if (atEnd()) throw JsonFormatException("转义未完成")
                        when (val esc = text[position++]) {
                            '"' -> sb.append('"')
                            '\\' -> sb.append('\\')
                            '/' -> sb.append('/')
                            'b' -> sb.append('\b')
                            'f' -> sb.append('\u000C')
                            'n' -> sb.append('\n')
                            'r' -> sb.append('\r')
                            't' -> sb.append('\t')
                            'u' -> {
                                if (position + 4 > text.length) throw JsonFormatException("\\u 转义不完整")
                                val hex = text.substring(position, position + 4)
                                val code = hex.toIntOrNull(16)
                                    ?: throw JsonFormatException("非法 \\u 转义：$hex")
                                sb.append(code.toChar())
                                position += 4
                            }

                            else -> throw JsonFormatException("非法转义 '\\$esc'（位置 ${position - 1}）")
                        }
                    }

                    ch < ' ' -> throw JsonFormatException("字符串中出现未转义控制字符（位置 ${position - 1}）")
                    else -> sb.append(ch)
                }
            }
        }

        private fun readBoolean(): JsonValue.Bool {
            return when {
                text.startsWith("true", position) -> {
                    position += 4
                    JsonValue.Bool(true)
                }

                text.startsWith("false", position) -> {
                    position += 5
                    JsonValue.Bool(false)
                }

                else -> throw JsonFormatException("位置 $position 期望 true / false")
            }
        }

        private fun readNull(): JsonValue {
            if (text.startsWith("null", position)) {
                position += 4
                return JsonValue.Null
            }
            throw JsonFormatException("位置 $position 期望 null")
        }

        private fun readNumber(): JsonValue.Num {
            val start = position
            if (peek() == '-') position++
            while (!atEnd() && text[position].isDigit()) position++
            if (!atEnd() && text[position] == '.') {
                position++
                while (!atEnd() && text[position].isDigit()) position++
            }
            if (!atEnd() && (text[position] == 'e' || text[position] == 'E')) {
                position++
                if (!atEnd() && (text[position] == '+' || text[position] == '-')) position++
                while (!atEnd() && text[position].isDigit()) position++
            }
            val raw = text.substring(start, position)
            if (raw == "-" || raw.isEmpty() || raw.toDoubleOrNull() == null) {
                throw JsonFormatException("位置 $start 的数字格式错误：$raw")
            }
            return JsonValue.Num(raw)
        }

        private fun peek(): Char {
            if (atEnd()) throw JsonFormatException("JSON 意外结束")
            return text[position]
        }

        private fun expect(ch: Char) {
            if (atEnd() || text[position] != ch) {
                throw JsonFormatException("位置 $position 期望 '$ch'")
            }
            position++
        }
    }
}