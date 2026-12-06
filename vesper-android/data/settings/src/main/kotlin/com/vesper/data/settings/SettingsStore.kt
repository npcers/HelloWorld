package com.vesper.data.settings

import java.nio.file.Files
import java.nio.file.Path
import java.nio.file.StandardCopyOption
import java.time.ZoneOffset
import java.time.ZonedDateTime
import java.time.format.DateTimeFormatter

/**
 * 应用设置的持久化。**零依赖**：只用 `java.nio.file` 与本模块手写的 JSON。
 *
 * 为什么用 JSON 而不是数据库：设置项少、结构易变、需要人眼可读与手工修复。
 *
 * 写入策略：**先写临时文件，再原子替换**。直接覆盖写有个致命窗口——写到一半断电
 * 会留下半个文件，下次启动解析失败，用户所有设置归零。
 *
 * 读取策略：**任何异常都不抛出**，一律隔离坏文件并回默认值。
 * 设置丢失可接受，启动失败不可接受。
 */
class SettingsStore(
    private val path: Path,
    private val timestamp: () -> String = { defaultTimestamp() },
) {

    val filePath: Path get() = path

    /** 读取设置。文件不存在、损坏、或来自更高版本时都返回默认值。 */
    fun load(): AppSettings {
        if (!Files.exists(path)) return AppSettings.DEFAULT

        val text = try {
            Files.readString(path, Charsets.UTF_8)
        } catch (_: Exception) {
            quarantine("corrupt")
            return AppSettings.DEFAULT
        }

        val root = try {
            Json.parse(text)
        } catch (_: JsonFormatException) {
            quarantine("corrupt")
            return AppSettings.DEFAULT
        }

        val decoded = try {
            SettingsCodec.decode(root)
        } catch (_: IllegalArgumentException) {
            quarantine("corrupt")
            return AppSettings.DEFAULT
        }

        // 高于本程序的版本：**不猜结构**，隔离并保留原文件，回默认值。
        if (decoded.version > AppSettings.CURRENT_VERSION) {
            quarantine("version")
            return AppSettings.DEFAULT
        }

        return decoded.normalized()
    }

    /**
     * 保存设置。失败抛异常由调用方决定怎么提示（Android 侧通常提示一次并继续）。
     *
     * 三步：建目录 → 写 `.tmp` → 原子替换。替换失败时回退普通替换（某些 SAF 卷不支持原子移动）。
     */
    fun save(settings: AppSettings) {
        val parent = path.parent
        if (parent != null) {
            Files.createDirectories(parent)
        }

        val payload = Json.write(SettingsCodec.encode(settings.normalized()), pretty = true)
        val temp = path.resolveSibling(path.fileName.toString() + ".tmp")

        Files.writeString(temp, payload, Charsets.UTF_8)

        try {
            Files.move(temp, path, StandardCopyOption.ATOMIC_MOVE, StandardCopyOption.REPLACE_EXISTING)
        } catch (_: Exception) {
            // 回退：非原子替换。至少保证"要么旧文件、要么新文件"，不留半个文件。
            try {
                Files.move(temp, path, StandardCopyOption.REPLACE_EXISTING)
            } catch (ex: Exception) {
                runCatching { Files.deleteIfExists(temp) }
                throw ex
            }
        }
    }

    /**
     * 把有问题的文件改名保留，避免下次启动又踩同一个坑。
     *
     * 命名 `<文件名>.<原因>.<yyyyMMdd-HHmmss>.bak`，与桌面一致；
     * 改名失败不阻止启动。
     */
    fun quarantine(reason: String): Path? {
        if (!Files.exists(path)) return null
        val backup = path.resolveSibling("${path.fileName}.$reason.${timestamp()}.bak")
        return try {
            Files.move(path, backup, StandardCopyOption.REPLACE_EXISTING)
            backup
        } catch (_: Exception) {
            null
        }
    }

    companion object {
        private fun defaultTimestamp(): String =
            ZonedDateTime.now(ZoneOffset.UTC).format(DateTimeFormatter.ofPattern("yyyyMMdd-HHmmss"))
    }
}

/**
 * 设置 ↔ JSON 的映射。
 *
 * **宽容读取**：缺字段用默认值、类型不符也用默认值（例如手改成字符串的 `CellSize`）。
 * 理由与读取策略一致：配置坏一个字段不该让整份设置作废。
 *
 * **写出时键名排序**（由 [Json.write] 保证），因此同一份设置永远得到同一段文本，
 * 便于用户 diff 与测试断言。
 */
object SettingsCodec {

    fun encode(settings: AppSettings): JsonValue.Obj {
        val fields = LinkedHashMap<String, JsonValue>()
        fields["Version"] = JsonValue.Num(settings.version.toString())
        fields["RememberLastFolder"] = JsonValue.Bool(settings.rememberLastFolder)
        settings.lastFolder?.let { fields["LastFolder"] = JsonValue.Str(it) }
        fields["RememberSession"] = JsonValue.Bool(settings.rememberSession)
        fields["CellSize"] = JsonValue.Num(settings.cellSize.toString())
        fields["ShowLabel"] = JsonValue.Bool(settings.showLabel)
        fields["UseRegex"] = JsonValue.Bool(settings.useRegex)
        fields["Theme"] = JsonValue.Str(settings.theme)
        fields["SortField"] = JsonValue.Num(settings.sortField.toString())
        fields["SortDescending"] = JsonValue.Bool(settings.sortDescending)
        fields["RememberListPosition"] = JsonValue.Bool(settings.rememberListPosition)
        settings.cacheDirectory?.let { fields["CacheDirectory"] = JsonValue.Str(it) }
        settings.cacheLimitBytes?.let { fields["CacheLimitBytes"] = JsonValue.Num(it.toString()) }
        settings.collectionsDirectory?.let { fields["CollectionsDirectory"] = JsonValue.Str(it) }

        settings.session?.let { session ->
            fields["Session"] = JsonValue.Obj(
                mapOf(
                    "Projects" to JsonValue.Arr(
                        session.projects.map { project ->
                            JsonValue.Obj(
                                mapOf(
                                    "Root" to JsonValue.Str(project.root),
                                    "Selected" to JsonValue.Arr(project.selected.map { JsonValue.Str(it) }),
                                    "ScrollOffset" to JsonValue.Num(project.scrollOffset.toString()),
                                ),
                            )
                        },
                    ),
                    "ActiveIndex" to JsonValue.Num(session.activeIndex.toString()),
                ),
            )
        }

        return JsonValue.Obj(fields)
    }

    fun decode(value: JsonValue): AppSettings {
        if (value !is JsonValue.Obj) throw IllegalArgumentException("设置根节点必须是对象")

        val defaults = AppSettings.DEFAULT

        return AppSettings(
            version = int(value["Version"]) ?: defaults.version,
            rememberLastFolder = bool(value["RememberLastFolder"]) ?: defaults.rememberLastFolder,
            lastFolder = str(value["LastFolder"]),
            // 迁移：旧文件只有 RememberLastFolder，没有 RememberSession 时，
            // 若用户当初开着"记住上次目录"，就把"记住整个现场"也置上，
            // 避免升级后"记住目录"突然失效（桌面同一条迁移逻辑）。
            rememberSession = bool(value["RememberSession"])
                ?: bool(value["RememberLastFolder"])
                ?: defaults.rememberSession,
            cellSize = double(value["CellSize"]) ?: defaults.cellSize,
            showLabel = bool(value["ShowLabel"]) ?: defaults.showLabel,
            useRegex = bool(value["UseRegex"]) ?: defaults.useRegex,
            theme = str(value["Theme"]) ?: defaults.theme,
            sortField = int(value["SortField"]) ?: defaults.sortField,
            sortDescending = bool(value["SortDescending"]) ?: defaults.sortDescending,
            rememberListPosition = bool(value["RememberListPosition"]) ?: defaults.rememberListPosition,
            cacheDirectory = str(value["CacheDirectory"]),
            cacheLimitBytes = long(value["CacheLimitBytes"]),
            collectionsDirectory = str(value["CollectionsDirectory"]),
            session = decodeSession(value["Session"]),
        )
    }

    private fun decodeSession(node: JsonValue?): SessionSnapshot? {
        if (node !is JsonValue.Obj) return null
        val projectsNode = node["Projects"]
        val projects = if (projectsNode is JsonValue.Arr) {
            projectsNode.items.mapNotNull { item ->
                if (item !is JsonValue.Obj) return@mapNotNull null
                val root = str(item["Root"]) ?: return@mapNotNull null
                val selected = (item["Selected"] as? JsonValue.Arr)
                    ?.items
                    ?.mapNotNull { it as? JsonValue.Str }
                    ?.map { it.value }
                    ?: emptyList()
                SessionProject(
                    root = root,
                    selected = selected,
                    scrollOffset = double(item["ScrollOffset"]) ?: 0.0,
                )
            }
        } else {
            emptyList()
        }

        return SessionSnapshot(
            projects = projects,
            activeIndex = int(node["ActiveIndex"]) ?: 0,
        )
    }

    private fun bool(node: JsonValue?): Boolean? = (node as? JsonValue.Bool)?.value

    private fun str(node: JsonValue?): String? {
        if (node !is JsonValue.Str) return null
        return node.value.takeIf { it.isNotEmpty() }
    }

    private fun int(node: JsonValue?): Int? =
        (node as? JsonValue.Num)?.toLongOrNull()?.let { clampToInt(it) }

    private fun long(node: JsonValue?): Long? = (node as? JsonValue.Num)?.toLongOrNull()

    private fun double(node: JsonValue?): Double? =
        (node as? JsonValue.Num)?.toDoubleOrNull()?.takeIf { it.isFinite() }

    private fun clampToInt(value: Long): Int =
        if (value > Int.MAX_VALUE) Int.MAX_VALUE else if (value < Int.MIN_VALUE) Int.MIN_VALUE else value.toInt()
}