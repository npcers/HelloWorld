@file:OptIn(
    androidx.compose.foundation.ExperimentalFoundationApi::class,
    androidx.compose.material3.ExperimentalMaterial3Api::class,
)

package com.fsc.android

import android.Manifest
import android.app.Activity
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ContentUris
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ActivityInfo
import android.content.pm.PackageManager
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.media.AudioAttributes
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.provider.OpenableColumns
import android.os.Bundle
import android.os.Environment
import android.util.LruCache
import android.view.WindowManager
import android.widget.ImageView
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.itemsIndexed
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.core.content.FileProvider
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.media3.ui.PlayerView
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileInputStream
import java.nio.ByteBuffer
import java.security.MessageDigest
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import kotlin.coroutines.resume

// ───────── 赛博主题色 ─────────
val NIGHT = Color(0xFF06070D)
val PANEL = Color(0xFF0B0E1C)
val CARD = Color(0xFF0D1122)
val LINE = Color(0x3800F0FF)
val LINE_PINK = Color(0xB3FF2BD6)
val CYAN = Color(0xFF00F0FF)
val PINK = Color(0xFFFF2BD6)
val INK = Color(0xFFE9F3FF)
val SOFT = Color(0xFF97A3C2)
val FAINT = Color(0xFF566180)
val MONO = FontFamily.Monospace

data class ChannelInfo(val id: String, val name: String)
data class SessionInfo(val session: Long, val url: String, val label: String, val channel: String)
data class AccountInfo(
    val channel: String,
    val url: String,
    val label: String,
    val connected: Boolean,
    val remark: String = "",
)
data class Item(
    val key: String,
    val name: String,
    val kind: String,
    val size: Long,
    val mtime: Long,
    val mime: String,
    val dir: String = "",
) {
    val isDir: Boolean get() = kind == "dir"
}

/** 系统文件选择器选中的待上传文件（不复制内容，只记录 URI 与元数据）。 */
data class PickedFile(val uri: Uri, val name: String, val size: Long, val mime: String)

/** 当前长任务（上传/导出）的进度快照（批量时逐个文件处理，index 从 0 开始）。 */
data class TaskProgress(val total: Int, val index: Int, val name: String, val done: Long, val size: Long)

/** 已导出到用户可见位置（下载目录/应用专属目录）的文件。 */
data class ExportedFile(val uri: Uri, val name: String, val mime: String)

/** 一次导出任务的结果汇总。 */
data class ExportResult(val files: List<ExportedFile>, val dirLabel: String, val errors: List<String>)

/** 导出展开后的单个待导出文件及其在导出目录树中的相对子目录。 */
data class ExportEntry(val item: Item, val relDir: String)

/** 共享设置（与桌面 settings.json 同字段；安卓设置页可改分块/分片上限）。 */
data class AppSettings(
    val chunkMb: Int = 1,
    val partMb: Int = 300,
    val parallel: Int = 2,
) {
    fun toJson(): JSONObject = JSONObject()
        .put("chunkMb", chunkMb)
        .put("partMb", partMb)
        .put("parallel", parallel)
}

fun parseSettings(raw: Any?): AppSettings {
    val o = raw as? JSONObject ?: return AppSettings()
    return AppSettings(
        chunkMb = o.optInt("chunkMb", 1),
        partMb = o.optInt("partMb", 300),
        parallel = o.optInt("parallel", 2),
    )
}

// ───────── 数据/工具 ─────────

fun parseChannels(raw: Any?): List<ChannelInfo> {
    val arr = raw as? JSONArray ?: return emptyList()
    val out = ArrayList<ChannelInfo>()
    for (i in 0 until arr.length()) {
        val o = arr.optJSONObject(i) ?: continue
        out.add(ChannelInfo(o.optString("id"), o.optString("name")))
    }
    return out
}

fun parseItems(raw: Any?): List<Item> {
    val arr = raw as? JSONArray ?: return emptyList()
    val out = ArrayList<Item>()
    for (i in 0 until arr.length()) {
        val o = arr.optJSONObject(i) ?: continue
        out.add(
            Item(
                key = o.optString("key"),
                name = o.optString("name"),
                kind = o.optString("kind", "file"),
                size = o.optLong("size"),
                mtime = o.optLong("mtime"),
                mime = o.optString("mime"),
                dir = o.optString("dir"),
            )
        )
    }
    return out
}

suspend fun apiIO(method: String, params: JSONObject = JSONObject()): Any? =
    withContext(Dispatchers.IO) { Native.data(method, params) }

suspend fun apiOpen(session: Long, key: String): Long {
    val o = withContext(Dispatchers.IO) {
        Native.data("open", JSONObject().put("session", session).put("key", key))
    } as JSONObject
    return o.getLong("handle")
}

fun readAllPlain(handle: Long, size: Int): ByteArray {
    val out = ByteArray(size)
    var off = 0
    while (off < size) {
        val want = minOf(65536, size - off)
        val n = Native.read(handle, off.toLong(), out, off, want)
        if (n <= 0) break
        off += n
    }
    return if (off == size) out else out.copyOf(off)
}

fun decodeSampled(bytes: ByteArray, maxDim: Int): Bitmap? {
    if (bytes.isEmpty()) return null
    val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
    BitmapFactory.decodeByteArray(bytes, 0, bytes.size, bounds)
    if (bounds.outWidth <= 0 || bounds.outHeight <= 0) return null
    var sample = 1
    while (bounds.outWidth / sample > maxDim || bounds.outHeight / sample > maxDim) sample *= 2
    val opts = BitmapFactory.Options().apply { inSampleSize = sample }
    return runCatching { BitmapFactory.decodeByteArray(bytes, 0, bytes.size, opts) }.getOrNull()
}

const val MAX_IMAGE_BYTES = 40L * 1024 * 1024

/** 网页登录/验证最多往返次数（原硬编码 4 步会误杀多步验证流程）。 */
const val MAX_AUTH_STEPS = 12

sealed class ImageState {
    object Loading : ImageState()
    data class Loaded(val bitmap: ImageBitmap) : ImageState()
    data class Error(val message: String) : ImageState()
}

/** 缩略图缓存：内存 LRU + 磁盘（cacheDir/thumbs，JPEG 压缩）；key 由文件身份（session/key/size/mtime/尺寸）哈希。 */
object ThumbCache {
    private val mem = object : LruCache<String, Bitmap>(24 * 1024) {
        override fun sizeOf(key: String, value: Bitmap): Int = (value.byteCount / 1024).coerceAtLeast(1)
    }

    fun keyOf(session: Long, item: Item, maxDim: Int): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest("$session|${item.key}|${item.size}|${item.mtime}|$maxDim".toByteArray())
        return digest.joinToString("") { "%02x".format(it) }.take(32)
    }

    fun memGet(key: String): Bitmap? = mem.get(key)

    fun memPut(key: String, bmp: Bitmap) {
        mem.put(key, bmp)
    }

    private fun diskFile(ctx: Context, key: String): File =
        File(File(ctx.cacheDir, "thumbs").apply { mkdirs() }, "$key.jpg")

    fun diskGet(ctx: Context, key: String): Bitmap? = runCatching {
        val f = diskFile(ctx, key)
        if (!f.isFile || f.length() <= 0) null else BitmapFactory.decodeFile(f.absolutePath)
    }.getOrNull()

    fun diskPut(ctx: Context, key: String, bmp: Bitmap) {
        runCatching {
            val f = diskFile(ctx, key)
            val tmp = File(f.parentFile, "${f.name}.tmp")
            tmp.outputStream().use { bmp.compress(Bitmap.CompressFormat.JPEG, 85, it) }
            if (!tmp.renameTo(f)) {
                f.delete()
                tmp.renameTo(f)
            }
        }
    }
}

/** 读取图片明文并采样解码；带缩略图缓存与明确错误原因（供查看器展示与重试）。 */
suspend fun loadImageState(ctx: Context?, session: Long, item: Item, maxDim: Int): ImageState {
    if (item.isDir || !isImage(item)) return ImageState.Error("不是可预览的图片")
    if (item.size <= 0) return ImageState.Error("文件为空")
    if (item.size > MAX_IMAGE_BYTES) return ImageState.Error("图片过大（${fmtSize(item.size)}），暂不支持预览")
    val cacheKey = ThumbCache.keyOf(session, item, maxDim)
    ThumbCache.memGet(cacheKey)?.let { return ImageState.Loaded(it.asImageBitmap()) }
    val useDisk = ctx != null && maxDim <= 512
    return withContext(Dispatchers.IO) {
        if (useDisk) {
            ThumbCache.diskGet(ctx!!, cacheKey)?.let { bmp ->
                ThumbCache.memPut(cacheKey, bmp)
                return@withContext ImageState.Loaded(bmp.asImageBitmap())
            }
        }
        try {
            val h = Native.data("open", JSONObject().put("session", session).put("key", item.key)) as JSONObject
            val handle = h.getLong("handle")
            val bytes = try {
                readAllPlain(handle, item.size.toInt())
            } finally {
                runCatching { Native.data("close", JSONObject().put("handle", handle)) }
            }
            if (bytes.size.toLong() < item.size) {
                return@withContext ImageState.Error("读取不完整（网络或解密错误）")
            }
            val bmp = decodeSampled(bytes, maxDim)
                ?: return@withContext ImageState.Error("图片解码失败（格式不支持或文件已损坏）")
            ThumbCache.memPut(cacheKey, bmp)
            if (useDisk) ThumbCache.diskPut(ctx!!, cacheKey, bmp)
            ImageState.Loaded(bmp.asImageBitmap())
        } catch (e: Throwable) {
            ImageState.Error("加载失败：${e.message ?: "网络或解密错误"}")
        }
    }
}

suspend fun loadImage(ctx: Context?, session: Long, item: Item, maxDim: Int): ImageBitmap? =
    (loadImageState(ctx, session, item, maxDim) as? ImageState.Loaded)?.bitmap

/** 读取整份明文（GIF 动图用）；失败或长度不足返回 null。 */
suspend fun readAllPlainForItem(session: Long, item: Item): ByteArray? =
    withContext(Dispatchers.IO) {
        runCatching {
            val h = Native.data("open", JSONObject().put("session", session).put("key", item.key)) as JSONObject
            val handle = h.getLong("handle")
            val bytes = try {
                readAllPlain(handle, item.size.toInt())
            } finally {
                runCatching { Native.data("close", JSONObject().put("handle", handle)) }
            }
            if (bytes.size.toLong() < item.size) null else bytes
        }.getOrNull()
    }

/** GIF 动图解码（Android 9+ 用 ImageDecoder 播放动画；低版本由调用方回退首帧位图）。 */
suspend fun loadAnimatedGif(session: Long, item: Item): android.graphics.drawable.Drawable? {
    if (Build.VERSION.SDK_INT < 28) return null
    if (item.size <= 0 || item.size > MAX_IMAGE_BYTES) return null
    val bytes = readAllPlainForItem(session, item) ?: return null
    return withContext(Dispatchers.IO) {
        runCatching {
            ImageDecoder.decodeDrawable(ImageDecoder.createSource(ByteBuffer.wrap(bytes)))
        }.getOrNull()
    }
}

fun extOf(name: String): String {
    val dot = name.lastIndexOf('.')
    return if (dot in 1 until name.length - 1) name.substring(dot + 1).uppercase(Locale.ROOT) else ""
}

fun isImage(it: Item): Boolean =
    !it.isDir && (it.mime.startsWith("image/") || extOf(it.name) in setOf("JPG", "JPEG", "PNG", "GIF", "WEBP", "BMP"))

fun isVideo(it: Item): Boolean =
    !it.isDir && (it.mime.startsWith("video/") || extOf(it.name) in setOf("MP4", "WEBM", "MKV", "MOV", "M4V", "3GP"))

fun isDoc(it: Item): Boolean = !it.isDir && !isImage(it) && !isVideo(it)

const val MAX_TEXT_BYTES = 1L * 1024 * 1024
private val TEXT_EXTS = setOf(
    "TXT", "MD", "MARKDOWN", "JSON", "XML", "CSV", "LOG", "INI", "CONF", "TOML", "YAML", "YML",
    "JS", "TS", "KT", "JAVA", "RS", "PY", "C", "H", "CPP", "HPP", "CS", "GO", "SH", "BAT", "PS1",
    "HTML", "HTM", "CSS", "SQL", "SRT", "ASS", "PROPERTIES", "GRADLE", "CFG", "LICENSE",
)

fun isText(it: Item): Boolean =
    !it.isDir && !isImage(it) && !isVideo(it) &&
        (it.mime.startsWith("text/") ||
            it.mime in setOf("application/json", "application/xml", "application/javascript", "application/x-yaml", "application/toml") ||
            extOf(it.name) in TEXT_EXTS)

sealed class TextState {
    object Loading : TextState()
    data class Loaded(val text: String) : TextState()
    data class Error(val message: String) : TextState()
}

/** 读取文本文件明文（上限 1 MB，UTF-8 解码，非法字节替换为 �）。 */
suspend fun loadTextState(session: Long, item: Item): TextState {
    if (item.isDir) return TextState.Error("不是文件")
    if (item.size > MAX_TEXT_BYTES) return TextState.Error("文本过大（${fmtSize(item.size)}），仅支持 1 MB 以内")
    if (item.size == 0L) return TextState.Loaded("")
    val bytes = readAllPlainForItem(session, item)
        ?: return TextState.Error("读取失败（网络或解密错误）")
    return TextState.Loaded(String(bytes, Charsets.UTF_8))
}

fun badgeOf(it: Item): String {
    if (it.isDir) return "DIR"
    val ext = extOf(it.name)
    if (ext.length in 1..5) return ext
    return when {
        it.mime.startsWith("image/") -> "IMG"
        it.mime.startsWith("video/") -> "VID"
        it.mime.startsWith("text/") -> "TXT"
        else -> "FILE"
    }
}

fun fmtSize(n: Long): String {
    if (n < 1024) return "$n B"
    val kb = n / 1024.0
    if (kb < 1024) return String.format(Locale.ROOT, "%.1f KB", kb)
    val mb = kb / 1024.0
    if (mb < 1024) return String.format(Locale.ROOT, "%.1f MB", mb)
    return String.format(Locale.ROOT, "%.2f GB", mb / 1024.0)
}

fun fmtTime(sec: Long): String {
    if (sec <= 0) return "—"
    return SimpleDateFormat("MM-dd HH:mm", Locale.getDefault()).format(Date(sec * 1000))
}

fun queryDisplayName(ctx: Context, uri: Uri): String? =
    runCatching {
        ctx.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
            if (c.moveToFirst()) c.getString(0) else null
        }
    }.getOrNull()

/** 读取所选文件的显示名与大小（大小未知时返回 -1，由调用方或 Rust 侧 fstat 兜底）。 */
fun queryFileInfo(ctx: Context, uri: Uri): Pair<String, Long> {
    var name: String? = null
    var size = -1L
    runCatching {
        ctx.contentResolver.query(
            uri,
            arrayOf(OpenableColumns.DISPLAY_NAME, OpenableColumns.SIZE),
            null,
            null,
            null,
        )?.use { c ->
            if (c.moveToFirst()) {
                val nameIdx = c.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (nameIdx >= 0 && !c.isNull(nameIdx)) name = c.getString(nameIdx)
                val sizeIdx = c.getColumnIndex(OpenableColumns.SIZE)
                if (sizeIdx >= 0 && !c.isNull(sizeIdx)) size = c.getLong(sizeIdx)
            }
        }
    }
    return Pair(name ?: "file_${System.currentTimeMillis()}", size)
}

// 导出落盘名净化：替换非法字符、去掉结尾的点/空格、拒绝 `.`/`..`，与桌面端 export_name 对齐。
fun sanitizeExportName(name: String): String {
    val cleaned = buildString {
        for (ch in name.trim()) {
            val bad = ch.code < 0x20 || ch in "\\/:*?\"<>|"
            append(if (bad) '_' else ch)
        }
    }.trimEnd('.', ' ')
    if (cleaned.isEmpty() || cleaned == "." || cleaned == "..") return "file"
    return cleaned.take(200)
}

fun uniqueDest(dir: File, name: String): File {
    val safe = sanitizeExportName(name)
    var f = File(dir, safe)
    if (!f.exists()) return f
    val dot = safe.lastIndexOf('.')
    val stem = if (dot > 0) safe.substring(0, dot) else safe
    val ext = if (dot > 0) safe.substring(dot) else ""
    var i = 2
    while (f.exists()) {
        f = File(dir, "$stem（$i）$ext")
        i++
    }
    return f
}

fun prefs(ctx: Context) = ctx.getSharedPreferences("fsc_prefs", Context.MODE_PRIVATE)

/** 由逻辑路径构造面包屑（名称取路径末段；根为工作目录名）。 */
fun trailOf(path: String): List<Pair<String, String>> {
    val out = ArrayList<Pair<String, String>>()
    out.add("/" to "云上时光")
    if (path != "/" && path.isNotEmpty()) {
        var cur = ""
        for (p in path.split('/').filter { it.isNotEmpty() }) {
            cur += "/$p"
            out.add(cur to p)
        }
    }
    return out
}

fun guessMimeByName(name: String): String = when (extOf(name).lowercase(Locale.ROOT)) {
    "jpg", "jpeg" -> "image/jpeg"
    "png" -> "image/png"
    "gif" -> "image/gif"
    "webp" -> "image/webp"
    "bmp" -> "image/bmp"
    "mp4" -> "video/mp4"
    "webm" -> "video/webm"
    "mkv" -> "video/x-matroska"
    "mov" -> "video/quicktime"
    "m4v" -> "video/x-m4v"
    "mp3" -> "audio/mpeg"
    "txt" -> "text/plain"
    "pdf" -> "application/pdf"
    "zip" -> "application/zip"
    else -> "application/octet-stream"
}

/**
 * 把已解密完成的临时文件发布到用户可见位置：
 * - Android 10+：MediaStore Downloads（`下载/云上时光[/子目录]`），无需存储权限，文件管理器/相册可见；
 * - Android 9 及以下：退回应用专属外部下载目录（通过 FileProvider 提供打开/分享 URI）。
 * 发布失败会删除半截目标并抛出异常，调用方负责清理临时文件。
 */
fun publishToDownloads(ctx: Context, src: File, name: String, mime: String, relDir: String): Uri {
    val resolver = ctx.contentResolver
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        val relative = buildString {
            append(Environment.DIRECTORY_DOWNLOADS).append("/云上时光")
            if (relDir.isNotEmpty()) append("/").append(relDir)
            append("/")
        }
        val values = ContentValues().apply {
            put(MediaStore.Downloads.DISPLAY_NAME, name)
            put(MediaStore.Downloads.MIME_TYPE, mime)
            put(MediaStore.Downloads.RELATIVE_PATH, relative)
            put(MediaStore.Downloads.IS_PENDING, 1)
        }
        val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
            ?: throw RuntimeException("无法在下载目录创建文件")
        try {
            val out = resolver.openOutputStream(uri) ?: throw RuntimeException("无法写入下载目录")
            out.use { o -> FileInputStream(src).use { i -> i.copyTo(o) } }
            val done = ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }
            resolver.update(uri, done, null, null)
            return uri
        } catch (e: Throwable) {
            runCatching { resolver.delete(uri, null, null) }
            throw e
        }
    }
    val base = File(ctx.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS), "云上时光")
    val dir = if (relDir.isEmpty()) base else File(base, relDir)
    dir.mkdirs()
    val dest = uniqueDest(dir, name)
    try {
        src.inputStream().use { i -> dest.outputStream().use { o -> i.copyTo(o) } }
    } catch (e: Throwable) {
        runCatching { dest.delete() }
        throw e
    }
    return FileProvider.getUriForFile(ctx, ctx.packageName + ".fileprovider", dest)
}

/** 清除已导出的明文：MediaStore 中本应用导出的「下载/云上时光」条目、旧版应用专属目录与导出临时文件。 */
fun clearExported(ctx: Context): Int {
    var removed = 0
    runCatching {
        ctx.cacheDir.listFiles { f -> f.name.startsWith("export-tmp-") }?.forEach { f ->
            if (f.deleteRecursively()) removed++
        }
    }
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        runCatching {
            val resolver = ctx.contentResolver
            val collection = MediaStore.Downloads.EXTERNAL_CONTENT_URI
            val cursor = resolver.query(
                collection,
                arrayOf(MediaStore.Downloads._ID),
                "${MediaStore.Downloads.RELATIVE_PATH} LIKE ?",
                arrayOf("${Environment.DIRECTORY_DOWNLOADS}/云上时光%"),
                null,
            )
            cursor?.use { c ->
                while (c.moveToNext()) {
                    val uri = ContentUris.withAppendedId(collection, c.getLong(0))
                    runCatching { if (resolver.delete(uri, null, null) > 0) removed++ }
                }
            }
        }
    }
    runCatching {
        val legacy = ctx.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS)
        legacy?.listFiles()?.forEach { f ->
            if (f.deleteRecursively()) removed++
        }
    }
    return removed
}

/** 清除应用缓存（cacheDir / externalCacheDir 下的临时导出、缩略图等）。 */
fun clearAppCache(ctx: Context): Int {
    var removed = 0
    fun wipe(dir: File?) {
        dir?.listFiles()?.forEach { f -> if (f.deleteRecursively()) removed++ }
    }
    runCatching { wipe(ctx.cacheDir) }
    runCatching { wipe(ctx.externalCacheDir) }
    return removed
}

fun openExported(ctx: Context, file: ExportedFile) {
    runCatching {
        val intent = Intent(Intent.ACTION_VIEW)
            .setDataAndType(file.uri, file.mime)
            .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        ctx.startActivity(Intent.createChooser(intent, "打开").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
    }.onFailure { toast(ctx, "没有可打开该文件的应用") }
}

fun shareExported(ctx: Context, files: List<ExportedFile>) {
    if (files.isEmpty()) return
    runCatching {
        val intent = if (files.size == 1) {
            Intent(Intent.ACTION_SEND)
                .putExtra(Intent.EXTRA_STREAM, files[0].uri)
                .setType(files[0].mime)
        } else {
            Intent(Intent.ACTION_SEND_MULTIPLE)
                .putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(files.map { it.uri }))
                .setType("*/*")
        }
        intent.addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        ctx.startActivity(Intent.createChooser(intent, "分享").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
    }.onFailure { toast(ctx, "没有可分享的应用") }
}

/** 导出完成通知（Android 13+ 未授予通知权限时静默跳过，应用内结果对话框仍可用）。 */
fun postExportNotification(ctx: Context, count: Int, first: ExportedFile?) {
    if (Build.VERSION.SDK_INT >= 33 &&
        ContextCompat.checkSelfPermission(ctx, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
    ) {
        return
    }
    runCatching {
        val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            nm.createNotificationChannel(
                NotificationChannel("fsc_export", "导出完成", NotificationManager.IMPORTANCE_DEFAULT)
            )
        }
        val intent = if (first != null) {
            Intent(Intent.ACTION_VIEW)
                .setDataAndType(first.uri, first.mime)
                .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        } else {
            ctx.packageManager.getLaunchIntentForPackage(ctx.packageName)
        }
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        val pi = intent?.let { PendingIntent.getActivity(ctx, 0, it, flags) }
        val notif = NotificationCompat.Builder(ctx, "fsc_export")
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle("导出完成")
            .setContentText("已导出 $count 个文件到 下载/云上时光")
            .setAutoCancel(true)
            .apply { if (pi != null) setContentIntent(pi) }
            .build()
        NotificationManagerCompat.from(ctx).notify(1001, notif)
    }
}

/** 上传完成通知（Android 13+ 未授予通知权限时静默跳过）。 */
fun postUploadNotification(ctx: Context, count: Int, failed: Int) {
    if (Build.VERSION.SDK_INT >= 33 &&
        ContextCompat.checkSelfPermission(ctx, Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED
    ) {
        return
    }
    runCatching {
        val nm = ctx.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            nm.createNotificationChannel(
                NotificationChannel("fsc_upload", "上传完成", NotificationManager.IMPORTANCE_DEFAULT)
            )
        }
        val intent = ctx.packageManager.getLaunchIntentForPackage(ctx.packageName)
        val flags = PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        val pi = intent?.let { PendingIntent.getActivity(ctx, 1, it, flags) }
        val text = "已上传 $count 个文件" + if (failed > 0) "，失败 $failed 个" else ""
        val notif = NotificationCompat.Builder(ctx, "fsc_upload")
            .setSmallIcon(android.R.drawable.stat_sys_upload_done)
            .setContentTitle("上传完成")
            .setContentText(text)
            .setAutoCancel(true)
            .apply { if (pi != null) setContentIntent(pi) }
            .build()
        NotificationManagerCompat.from(ctx).notify(1002, notif)
    }
}

fun paletteFor(key: String): List<Color> {
    var sum = 0
    for (ch in key) sum = (sum * 31 + ch.code) and 0x7FFFFFFF
    val palettes = listOf(
        listOf(Color(0xFF0D3C4C), Color(0xFF24B7C7)),
        listOf(Color(0xFF3D1540), Color(0xFFB32AA8)),
        listOf(Color(0xFF1A2A5C), Color(0xFF617EEA)),
        listOf(Color(0xFF0B3A2F), Color(0xFF22B58C)),
        listOf(Color(0xFF3A2440), Color(0xFFD06BD6)),
        listOf(Color(0xFF10304A), Color(0xFF3F9AD8)),
    )
    return palettes[sum % palettes.size]
}

@Composable
fun T(
    text: String,
    color: Color = INK,
    size: TextUnit = 12.sp,
    weight: FontWeight = FontWeight.Normal,
    mono: Boolean = false,
    modifier: Modifier = Modifier,
    maxLines: Int = Int.MAX_VALUE,
) {
    Text(
        text = text,
        color = color,
        fontSize = size,
        fontWeight = weight,
        fontFamily = if (mono) MONO else FontFamily.Default,
        maxLines = maxLines,
        overflow = TextOverflow.Ellipsis,
        modifier = modifier,
    )
}

@Composable
fun ChipBtn(text: String, active: Boolean = false, modifier: Modifier = Modifier, onClick: () -> Unit) {
    Box(
        modifier
            .clip(RoundedCornerShape(2.dp))
            .background(if (active) CYAN else Color(0xFF070912))
            .border(1.dp, if (active) CYAN else LINE, RoundedCornerShape(2.dp))
            .clickable { onClick() }
            .padding(horizontal = 9.dp, vertical = 6.dp),
        contentAlignment = Alignment.Center,
    ) {
        T(
            text,
            color = if (active) Color(0xFF061018) else SOFT,
            size = 10.sp,
            mono = true,
            weight = if (active) FontWeight.Bold else FontWeight.Normal,
            maxLines = 1,
        )
    }
}

@Composable
fun NeonBtn(text: String, modifier: Modifier = Modifier, enabled: Boolean = true, onClick: () -> Unit) {
    Box(
        modifier
            .clip(RoundedCornerShape(2.dp))
            .background(if (enabled) CYAN.copy(alpha = 0.14f) else Color.Transparent)
            .border(1.dp, if (enabled) CYAN else FAINT, RoundedCornerShape(2.dp))
            .clickable(enabled = enabled) { onClick() }
            .padding(horizontal = 14.dp, vertical = 10.dp),
        contentAlignment = Alignment.Center,
    ) {
        T(text, color = if (enabled) CYAN else FAINT, size = 12.sp, weight = FontWeight.Bold, mono = true)
    }
}

@Composable
fun CyberInput(
    value: String,
    onValue: (String) -> Unit,
    placeholder: String,
    modifier: Modifier = Modifier,
    password: Boolean = false,
) {
    var visible by remember { mutableStateOf(false) }
    Row(
        modifier
            .height(38.dp)
            .clip(RoundedCornerShape(2.dp))
            .background(Color(0xFF070912))
            .border(1.dp, LINE, RoundedCornerShape(2.dp))
            .padding(horizontal = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        BasicTextField(
            value = value,
            onValueChange = onValue,
            singleLine = true,
            textStyle = TextStyle(color = INK, fontSize = 12.sp, fontFamily = MONO),
            visualTransformation = if (password && !visible) PasswordVisualTransformation() else VisualTransformation.None,
            modifier = Modifier.weight(1f),
            decorationBox = { inner ->
                Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.CenterStart) {
                    if (value.isEmpty()) T(placeholder, color = FAINT, size = 11.sp, mono = true)
                    inner()
                }
            },
        )
        if (password) {
            Box(
                Modifier.padding(start = 6.dp).clickable { visible = !visible },
                contentAlignment = Alignment.Center,
            ) {
                T(if (visible) "隐藏" else "显示", color = SOFT, size = 9.sp, mono = true)
            }
        }
    }
}

@Composable
fun CyberDialog(title: String, onClose: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
    // 对话框打开时返回键关闭对话框，而不是退出应用。
    BackHandler { onClose() }
    Box(
        Modifier
            .fillMaxSize()
            .background(Color(0xCC03040A))
            .clickable { onClose() }
            .padding(24.dp),
        contentAlignment = Alignment.Center,
    ) {
        Column(
            Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(3.dp))
                .background(PANEL)
                .border(1.dp, CYAN.copy(alpha = 0.5f), RoundedCornerShape(3.dp))
                .clickable(enabled = false) {}
                .padding(16.dp),
        ) {
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                T(title, color = CYAN, size = 14.sp, weight = FontWeight.Bold, modifier = Modifier.weight(1f))
                Box(Modifier.size(24.dp).clickable { onClose() }, contentAlignment = Alignment.Center) {
                    T("×", color = SOFT, size = 16.sp)
                }
            }
            Spacer(Modifier.height(10.dp))
            content()
        }
    }
}

/** 长任务（上传/导出/删除）进度浮层：当前文件名、进度条、百分比与取消按钮。 */
@Composable
fun TaskProgressOverlay(title: String, prog: TaskProgress, counts: Boolean = false, onCancel: () -> Unit) {
    Box(
        Modifier.fillMaxSize().background(Color(0x9903040A)),
        contentAlignment = Alignment.Center,
    ) {
        Column(
            Modifier.fillMaxWidth().padding(24.dp)
                .clip(RoundedCornerShape(3.dp)).background(PANEL)
                .border(1.dp, CYAN, RoundedCornerShape(3.dp)).padding(16.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            T(title, color = CYAN, size = 11.sp, mono = true)
            Spacer(Modifier.height(6.dp))
            T(prog.name, color = INK, size = 12.sp, weight = FontWeight.Bold, maxLines = 1)
            Spacer(Modifier.height(10.dp))
            val frac = if (prog.size > 0) (prog.done.toFloat() / prog.size.toFloat()).coerceIn(0f, 1f) else 0f
            Box(
                Modifier.fillMaxWidth().height(6.dp)
                    .clip(RoundedCornerShape(2.dp)).background(Color(0xFF070912)),
            ) {
                Box(Modifier.fillMaxWidth(frac).fillMaxHeight().background(CYAN))
            }
            Spacer(Modifier.height(6.dp))
            T(
                if (counts) "${prog.done} / ${prog.size} 项 · ${(frac * 100).toInt()}%"
                else "${fmtSize(prog.done)} / ${if (prog.size > 0) fmtSize(prog.size) else "…"} · ${(frac * 100).toInt()}%",
                color = SOFT,
                size = 10.sp,
                mono = true,
            )
            Spacer(Modifier.height(10.dp))
            NeonBtn("取消", modifier = Modifier.fillMaxWidth()) { onCancel() }
        }
    }
}

fun toast(ctx: android.content.Context, msg: String) {
    Toast.makeText(ctx, msg, Toast.LENGTH_SHORT).show()
}

// ───────── Activity ─────────

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // 屏幕保护（禁止截屏/最近任务预览）：可在设置页开关，默认关闭。
        if (prefs(this).getBoolean("flag_secure", false)) {
            window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        }
        // 清理旧版本上传/导出留在 cache 的临时明文（上传已流式化；导出临时目录异常退出也可能残留）。
        runCatching {
            cacheDir.listFiles { f -> f.name.startsWith("fsc-upload-") || f.name.startsWith("export-tmp-") }
                ?.forEach { it.deleteRecursively() }
        }
        setContent {
            MaterialTheme(
                colorScheme = darkColorScheme(
                    background = NIGHT,
                    surface = PANEL,
                    primary = CYAN,
                    onPrimary = Color(0xFF061018),
                    onSurface = INK,
                    onBackground = INK,
                )
            ) {
                Box(Modifier.fillMaxSize().background(NIGHT).navigationBarsPadding()) {
                    App()
                }
            }
        }
    }
}

@Composable
fun App() {
    val ctx = LocalContext.current
    val appPrefs = remember(ctx) { prefs(ctx) }
    val scope = rememberCoroutineScope()
    var initialized by remember { mutableStateOf(false) }
    var channels by remember { mutableStateOf<List<ChannelInfo>>(emptyList()) }
    var sessions by remember { mutableStateOf<List<SessionInfo>>(emptyList()) }
    var accounts by remember { mutableStateOf<List<AccountInfo>>(emptyList()) }
    var activeSession by remember { mutableStateOf<Long?>(null) }
    var activeLabel by remember { mutableStateOf("") }
    var showConnect by remember { mutableStateOf(false) }
    var drawerOpen by remember { mutableStateOf(false) }
    var viewerItems by remember { mutableStateOf<List<Item>>(emptyList()) }
    var viewerIndex by remember { mutableIntStateOf(0) }
    var viewerAction by remember { mutableStateOf<Pair<String, Item>?>(null) }
    var bootError by remember { mutableStateOf("") }
    var settings by remember { mutableStateOf(AppSettings()) }
    var settingsOpen by remember { mutableStateOf(false) }
    var maintOpen by remember { mutableStateOf(false) }
    var manageAccount by remember { mutableStateOf<AccountInfo?>(null) }
    var loginJob by remember { mutableStateOf<Job?>(null) }
    var loginChannel by remember { mutableStateOf("") }

    var quotaText by remember { mutableStateOf("") }
    LaunchedEffect(drawerOpen, activeSession) {
        val sid = activeSession
        if (!drawerOpen || sid == null) return@LaunchedEffect
        quotaText = ""
        quotaText = runCatching {
            val q = apiIO("quota", JSONObject().put("session", sid)) as? JSONObject
            val used = q?.optLong("used", -1) ?: -1
            val total = q?.optLong("total", -1) ?: -1
            if (used >= 0 && total > 0) "容量：${fmtSize(used)} / ${fmtSize(total)}" else ""
        }.getOrDefault("")
    }

    var loginCont by remember { mutableStateOf<CancellableContinuation<String?>?>(null) }
    val loginLauncher = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { res ->
        val outcome = res.data?.getStringExtra("outcome")
        val c = loginCont
        loginCont = null
        c?.resume(outcome)
    }

    suspend fun refreshAccounts() {
        val d = apiIO("accounts") as? JSONObject ?: return
        val sesArr = d.optJSONArray("sessions") ?: JSONArray()
        val accArr = d.optJSONArray("accounts") ?: JSONArray()
        val newSessions = ArrayList<SessionInfo>()
        for (i in 0 until sesArr.length()) {
            val o = sesArr.optJSONObject(i) ?: continue
            newSessions.add(SessionInfo(o.optLong("session"), o.optString("url"), o.optString("label"), o.optString("channel")))
        }
        val newAccounts = ArrayList<AccountInfo>()
        for (i in 0 until accArr.length()) {
            val o = accArr.optJSONObject(i) ?: continue
            newAccounts.add(
                AccountInfo(
                    o.optString("channel"),
                    o.optString("url"),
                    o.optString("label"),
                    o.optBoolean("connected"),
                    o.optString("remark"),
                )
            )
        }
        sessions = newSessions
        accounts = newAccounts
        if (activeSession != null && newSessions.none { it.session == activeSession }) {
            activeSession = newSessions.firstOrNull()?.session
            activeLabel = newSessions.firstOrNull()?.label ?: ""
        }
        if (activeSession == null && newSessions.isNotEmpty() && !showConnect) {
            activeSession = newSessions.first().session
            activeLabel = newSessions.first().label
        }
        if (newSessions.isEmpty() && activeSession == null) showConnect = true
    }

    suspend fun clearPendingAuth(channel: String) {
        withContext(Dispatchers.IO) {
            runCatching { Native.data("auth_cancel", JSONObject().put("channel", channel)) }
        }
    }

    fun cancelLogin() {
        val channel = loginChannel
        loginJob?.cancel()
        loginJob = null
        scope.launch {
            if (channel.isNotEmpty()) clearPendingAuth(channel)
            toast(ctx, "已取消登录")
        }
    }

    suspend fun runWebLogin(req: JSONObject): String? {
        val intent = Intent(ctx, WebLoginActivity::class.java).putExtra("request", req.toString())
        return suspendCancellableCoroutine { cont ->
            loginCont = cont
            loginLauncher.launch(intent)
        }
    }

    suspend fun doConnect(channel: String, url: String, username: String, password: String, extra: String, remark: String): JSONObject {
        val res = apiIO(
            "connect",
            JSONObject()
                .put("channel", channel)
                .put("url", url)
                .put("username", username)
                .put("password", password)
                .put("extra", extra)
                .put("remark", remark),
        ) as JSONObject
        activeSession = res.getLong("session")
        activeLabel = res.optString("label")
        showConnect = false
        appPrefs.edit().putString("last_url", res.optString("url", url)).apply()
        refreshAccounts()
        return res
    }

    suspend fun authLoop(channel: String, op: String, params: JSONObject, onMessage: (String) -> Unit): JSONObject {
        var reply = apiIO("auth", JSONObject().put("channel", channel).put("op", op).put("params", params)) as JSONObject
        var step = 0
        while (reply.optString("status") == "need_webview" && step < MAX_AUTH_STEPS) {
            val req = reply.optJSONObject("webview") ?: break
            onMessage("请在打开的页面完成验证…")
            val outcome = runWebLogin(req) ?: throw RuntimeException("已取消验证")
            reply = apiIO(
                "auth",
                JSONObject().put("channel", channel).put("op", "webview_result").put("params", JSONObject(outcome)),
            ) as JSONObject
            step++
        }
        return reply
    }

    suspend fun doWebAuth(channel: String, onMessage: (String) -> Unit) {
        var reply = apiIO(
            "auth",
            JSONObject().put("channel", channel).put("op", "webview_login").put("params", JSONObject()),
        ) as JSONObject
        var step = 0
        while (reply.optString("status") == "need_webview" && step < MAX_AUTH_STEPS) {
            val req = reply.optJSONObject("webview") ?: break
            onMessage("请在打开的页面完成登录…")
            val outcome = runWebLogin(req) ?: throw RuntimeException("已取消登录")
            reply = apiIO(
                "auth",
                JSONObject().put("channel", channel).put("op", "webview_result").put("params", JSONObject(outcome)),
            ) as JSONObject
            step++
        }
        val st = reply.optString("status")
        if (st == "connected") {
            val acc = reply.optJSONObject("account") ?: throw RuntimeException("登录回执缺少账号信息")
            doConnect(channel, acc.optString("url"), acc.optString("username"), acc.optString("password"), acc.optString("extra"), "")
        } else {
            throw RuntimeException(reply.optString("message").ifEmpty { "登录未完成（$st）" })
        }
    }

    suspend fun doBaidu(
        appName: String,
        appKey: String,
        appSecret: String,
        onQr: (String, ImageBitmap?) -> Unit,
    ) {
        val form = JSONObject().put("app_name", appName.trim()).put("app_key", appKey.trim()).put("secret_key", appSecret.trim())
        onQr("正在保存应用配置…", null)
        apiIO("auth", JSONObject().put("channel", "baidu").put("op", "form_login").put("params", form))
        var reply = apiIO(
            "auth",
            JSONObject().put("channel", "baidu").put("op", "qr_start").put("params", JSONObject()),
        ) as JSONObject
        var polls = 0
        while (polls < 150) {
            val st = reply.optString("status")
            if (st == "connected") break
            if (st == "expired" || st == "error") {
                throw RuntimeException(reply.optString("message").ifEmpty { "授权失败" })
            }
            onQr(reply.optString("message"), decodeDataUrl(reply.optString("image")))
            delay(2000)
            reply = apiIO(
                "auth",
                JSONObject().put("channel", "baidu").put("op", "qr_poll").put("params", JSONObject()),
            ) as JSONObject
            polls++
        }
        if (reply.optString("status") != "connected") throw RuntimeException("授权超时，请重试")
        val acc = reply.optJSONObject("account") ?: throw RuntimeException("登录回执缺少账号信息")
        onQr("授权成功，正在连接…", null)
        doConnect("baidu", acc.optString("url"), acc.optString("username"), acc.optString("password"), acc.optString("extra"), "")
    }

    LaunchedEffect(Unit) {
        try {
            withContext(Dispatchers.IO) {
                Native.data("init", JSONObject().put("dataDir", ctx.filesDir.absolutePath + "/fsc"))
                val ch = Native.data("channels")
                channels = parseChannels(ch)
                settings = parseSettings(Native.data("settings_get"))
            }
            refreshAccounts()
            if (sessions.isEmpty()) {
                // 冷启动自动重连上次使用的空间（账号仍在已保存列表时）。
                val lastUrl = appPrefs.getString("last_url", "") ?: ""
                val acc = if (lastUrl.isNotEmpty()) accounts.firstOrNull { it.url == lastUrl } else null
                if (acc != null) {
                    try {
                        val res = doConnectSaved(lastUrl)
                        activeSession = res.getLong("session")
                        activeLabel = res.optString("label")
                        showConnect = false
                    } catch (e: Throwable) {
                        showConnect = true
                    }
                } else {
                    showConnect = true
                }
            }
        } catch (e: Throwable) {
            bootError = e.message ?: "初始化失败"
        }
        initialized = true
    }

    if (!initialized) {
        Box(Modifier.fillMaxSize().background(NIGHT), contentAlignment = Alignment.Center) {
            T(if (bootError.isEmpty()) "正在初始化…" else bootError, color = if (bootError.isEmpty()) SOFT else PINK, mono = true)
        }
        return
    }

    Box(Modifier.fillMaxSize().background(NIGHT)) {
        if (showConnect || activeSession == null) {
            ConnectScreen(
                channels = channels,
                accounts = accounts,
                canBack = sessions.isNotEmpty(),
                onBack = { showConnect = false },
                onSavedConnect = { url ->
                    scope.launch {
                        try {
                            val res = doConnectSaved(url)
                            activeSession = res.getLong("session")
                            activeLabel = res.optString("label")
                            showConnect = false
                            appPrefs.edit().putString("last_url", res.optString("url", url)).apply()
                            refreshAccounts()
                        } catch (e: Throwable) {
                            toast(ctx, "连接失败：${e.message}")
                        }
                    }
                },
                onWebdavConnect = { url, user, pass, remark, setStatus, setBusy ->
                    scope.launch {
                        setBusy(true)
                        setStatus("正在连接，请稍候…")
                        try {
                            doConnect("webdav", url, user, pass, "", remark)
                        } catch (e: Throwable) {
                            setStatus("连接失败：${e.message}")
                        } finally {
                            setBusy(false)
                        }
                    }
                },
                onWebAuth = { channel, setStatus, setBusy ->
                    loginJob?.cancel()
                    loginChannel = channel
                    loginJob = scope.launch {
                        setBusy(true)
                        setStatus("")
                        try {
                            doWebAuth(channel) { msg -> setStatus(msg) }
                        } catch (e: CancellationException) {
                            setStatus("已取消登录")
                            clearPendingAuth(channel)
                        } catch (e: Throwable) {
                            setStatus("登录失败：${e.message}")
                            clearPendingAuth(channel)
                        } finally {
                            setBusy(false)
                            loginJob = null
                        }
                    }
                },
                onSmsSend = { channel, phone, setStatus, setBusy ->
                    loginJob?.cancel()
                    loginChannel = channel
                    loginJob = scope.launch {
                        setBusy(true)
                        setStatus("")
                        try {
                            val r = authLoop(channel, "sms_send", JSONObject().put("phone", phone)) { msg -> setStatus(msg) }
                            setStatus(r.optString("message").ifEmpty { "验证码已发送，请查收短信" })
                        } catch (e: CancellationException) {
                            setStatus("已取消")
                        } catch (e: Throwable) {
                            setStatus("发送验证码失败：${e.message}")
                        } finally {
                            setBusy(false)
                            loginJob = null
                        }
                    }
                },
                onSmsLogin = { channel, phone, code, setStatus, setBusy ->
                    loginJob?.cancel()
                    loginChannel = channel
                    loginJob = scope.launch {
                        setBusy(true)
                        setStatus("")
                        try {
                            val r = authLoop(channel, "sms_login", JSONObject().put("phone", phone).put("code", code)) { msg -> setStatus(msg) }
                            if (r.optString("status") == "connected") {
                                val acc = r.optJSONObject("account") ?: throw RuntimeException("登录回执缺少账号信息")
                                doConnect(channel, acc.optString("url"), acc.optString("username"), acc.optString("password"), acc.optString("extra"), "")
                            } else {
                                setStatus(r.optString("message").ifEmpty { "登录未完成（${r.optString("status")}）" })
                            }
                        } catch (e: CancellationException) {
                            setStatus("已取消登录")
                            clearPendingAuth(channel)
                        } catch (e: Throwable) {
                            setStatus("登录失败：${e.message}")
                            clearPendingAuth(channel)
                        } finally {
                            setBusy(false)
                            loginJob = null
                        }
                    }
                },
                onFormLogin = { channel, username, password, setStatus, setBusy ->
                    loginJob?.cancel()
                    loginChannel = channel
                    loginJob = scope.launch {
                        setBusy(true)
                        setStatus("")
                        try {
                            val r = authLoop(channel, "form_login", JSONObject().put("username", username).put("password", password)) { msg -> setStatus(msg) }
                            if (r.optString("status") == "connected") {
                                val acc = r.optJSONObject("account") ?: throw RuntimeException("登录回执缺少账号信息")
                                doConnect(channel, acc.optString("url"), acc.optString("username"), acc.optString("password"), acc.optString("extra"), "")
                            } else {
                                setStatus(r.optString("message").ifEmpty { "登录未完成（${r.optString("status")}）" })
                            }
                        } catch (e: CancellationException) {
                            setStatus("已取消登录")
                            clearPendingAuth(channel)
                        } catch (e: Throwable) {
                            setStatus("登录失败：${e.message}")
                            clearPendingAuth(channel)
                        } finally {
                            setBusy(false)
                            loginJob = null
                        }
                    }
                },
                onBaiduAuth = { a, b, c, onQr, setBusy ->
                    loginJob?.cancel()
                    loginChannel = "baidu"
                    loginJob = scope.launch {
                        setBusy(true)
                        try {
                            doBaidu(a, b, c) { msg, bmp -> onQr(msg, bmp) }
                        } catch (e: CancellationException) {
                            onQr("已取消授权", null)
                            clearPendingAuth("baidu")
                        } catch (e: Throwable) {
                            onQr("登录失败：${e.message}", null)
                            clearPendingAuth("baidu")
                        } finally {
                            setBusy(false)
                            loginJob = null
                        }
                    }
                },
                onCancelLogin = { cancelLogin() },
                onManageAccount = { acc -> manageAccount = acc },
                onClearPending = { ch -> scope.launch { clearPendingAuth(ch) } },
            )
        } else {
            val sid = activeSession ?: return@Box
            val activeUrl = sessions.firstOrNull { it.session == sid }?.url ?: activeLabel
            BrowseScreen(
                sessionId = sid,
                label = activeLabel,
                storeKey = activeUrl,
                onMenu = { drawerOpen = true },
                onOpenViewer = { list, idx ->
                    viewerItems = list
                    viewerIndex = idx
                },
                externalAction = viewerAction,
                onExternalAction = { viewerAction = null },
                parallel = settings.parallel,
            )
            if (drawerOpen) {
                DrawerOverlay(
                    sessions = sessions,
                    accounts = accounts,
                    activeUrl = activeUrl,
                    onClose = { drawerOpen = false },
                    onSelectSession = { s ->
                        activeSession = s.session
                        activeLabel = s.label
                        appPrefs.edit().putString("last_url", s.url).apply()
                        drawerOpen = false
                    },
                    onAddAccount = {
                        drawerOpen = false
                        showConnect = true
                    },
                    onSavedConnect = { url ->
                        drawerOpen = false
                        scope.launch {
                            try {
                                val res = doConnectSaved(url)
                                activeSession = res.getLong("session")
                                activeLabel = res.optString("label")
                                appPrefs.edit().putString("last_url", res.optString("url", url)).apply()
                                refreshAccounts()
                                toast(ctx, "已连接：${res.optString("label")}")
                            } catch (e: Throwable) {
                                toast(ctx, "连接失败：${e.message}")
                            }
                        }
                    },
                    onClearExported = {
                        drawerOpen = false
                        scope.launch {
                            val n = withContext(Dispatchers.IO) { clearExported(ctx) }
                            toast(ctx, if (n > 0) "已清除 $n 项导出明文" else "没有可清除的导出文件")
                        }
                    },
                    onOpenSettings = {
                        drawerOpen = false
                        settingsOpen = true
                    },
                    onOpenMaintenance = {
                        drawerOpen = false
                        maintOpen = true
                    },
                    quotaText = quotaText,
                    onManageAccount = { acc ->
                        drawerOpen = false
                        manageAccount = acc
                    },
                    onDisconnectSession = { s ->
                        drawerOpen = false
                        scope.launch {
                            runCatching { apiIO("logout", JSONObject().put("session", s.session)) }
                            refreshAccounts()
                            toast(ctx, "已断开当前空间")
                        }
                    },
                )
            }
        }
        if (viewerItems.isNotEmpty()) {
            ViewerOverlay(
                sessionId = activeSession ?: 0L,
                items = viewerItems,
                startIndex = viewerIndex,
                onClose = { viewerItems = emptyList() },
                onAction = { action, item ->
                    viewerItems = emptyList()
                    viewerAction = action to item
                },
            )
        }
        if (settingsOpen) {
            SettingsDialog(
                initial = settings,
                dataDir = ctx.filesDir.absolutePath + "/fsc",
                onClose = { settingsOpen = false },
                onSave = { next ->
                    scope.launch {
                        try {
                            val saved = parseSettings(apiIO("settings_set", next.toJson()))
                            settings = saved
                            toast(ctx, "设置已保存")
                            settingsOpen = false
                        } catch (e: Throwable) {
                            toast(ctx, "保存设置失败：${e.message}")
                        }
                    }
                },
                onClearExported = {
                    scope.launch {
                        val n = withContext(Dispatchers.IO) { clearExported(ctx) }
                        toast(ctx, if (n > 0) "已清除 $n 项导出明文" else "没有可清除的导出文件")
                    }
                },
                onClearCache = {
                    scope.launch {
                        val n = withContext(Dispatchers.IO) { clearAppCache(ctx) }
                        toast(ctx, if (n > 0) "已清理 $n 项缓存" else "缓存已是空的")
                    }
                },
            )
        }
        if (maintOpen) {
            val sid = activeSession
            if (sid != null) {
                MaintenanceDialog(sessionId = sid, onClose = { maintOpen = false })
            } else {
                maintOpen = false
            }
        }
        val ma = manageAccount
        if (ma != null) {
            val sid = sessions.firstOrNull { it.url == ma.url }?.session
            AccountDialog(
                account = ma,
                connected = sid != null,
                onClose = { manageAccount = null },
                onSaveRemark = { remark ->
                    scope.launch {
                        try {
                            apiIO("update_account", JSONObject().put("url", ma.url).put("remark", remark))
                            refreshAccounts()
                            manageAccount = null
                            toast(ctx, "已更新备注")
                        } catch (e: Throwable) {
                            toast(ctx, "更新失败：${e.message}")
                        }
                    }
                },
                onDisconnect = {
                    if (sid != null) {
                        scope.launch {
                            try {
                                apiIO("logout", JSONObject().put("session", sid))
                                refreshAccounts()
                                manageAccount = null
                                toast(ctx, "已断开连接")
                            } catch (e: Throwable) {
                                toast(ctx, "断开失败：${e.message}")
                            }
                        }
                    }
                },
                onDelete = {
                    scope.launch {
                        try {
                            apiIO("remove_account", JSONObject().put("url", ma.url))
                            if (appPrefs.getString("last_url", "") == ma.url) appPrefs.edit().remove("last_url").apply()
                            refreshAccounts()
                            manageAccount = null
                            toast(ctx, "已删除账号")
                        } catch (e: Throwable) {
                            toast(ctx, "删除失败：${e.message}")
                        }
                    }
                },
            )
        }
    }
}

suspend fun doConnectSaved(url: String): JSONObject {
    return apiIO("connect_saved", JSONObject().put("url", url)) as JSONObject
}

fun firstUrl(text: String): String? =
    Regex("https?://[^\\s，。）)]+").find(text)?.value

fun openExternalUrl(ctx: Context, url: String) {
    runCatching {
        ctx.startActivity(Intent(Intent.ACTION_VIEW, Uri.parse(url)))
    }.onFailure { toast(ctx, "没有可打开该链接的浏览器") }
}

fun decodeDataUrl(image: String?): ImageBitmap? {
    if (image.isNullOrEmpty()) return null
    val comma = image.indexOf(',')
    val b64 = if (image.startsWith("data:") && comma >= 0) image.substring(comma + 1) else image
    return runCatching {
        val bytes = android.util.Base64.decode(b64, android.util.Base64.DEFAULT)
        BitmapFactory.decodeByteArray(bytes, 0, bytes.size)?.asImageBitmap()
    }.getOrNull()
}

/** 设置页：加密分块/物理分片上限（共享设置，桌面同格式 JSON）、缓存与导出清理。 */
@Composable
fun SettingsDialog(
    initial: AppSettings,
    dataDir: String,
    onClose: () -> Unit,
    onSave: (AppSettings) -> Unit,
    onClearExported: () -> Unit,
    onClearCache: () -> Unit,
) {
    var chunkMb by remember { mutableIntStateOf(initial.chunkMb) }
    var partMb by remember { mutableIntStateOf(initial.partMb) }
    var parallel by remember { mutableIntStateOf(initial.parallel) }
    CyberDialog(title = "设置", onClose = onClose) {
        T("加密分块大小（MiB，影响随机读取粒度）", color = FAINT, size = 10.sp, mono = true)
        Spacer(Modifier.height(6.dp))
        Row(
            Modifier.horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            for (v in listOf(1, 2, 4, 8, 16, 32, 64)) {
                ChipBtn("${v}M", active = chunkMb == v) { chunkMb = v }
            }
        }
        Spacer(Modifier.height(10.dp))
        T("物理分片上限（MiB，大文件拆成多个密文文件；0 表示不拆分）", color = FAINT, size = 10.sp, mono = true)
        Spacer(Modifier.height(6.dp))
        Row(
            Modifier.horizontalScroll(rememberScrollState()),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            for (v in listOf(0, 64, 128, 300, 512, 1024)) {
                ChipBtn(if (v == 0) "不拆分" else "${v}M", active = partMb == v) { partMb = v }
            }
        }
        Spacer(Modifier.height(6.dp))
        T("渠道声明了更小上限时按渠道上限执行；新设置对之后的上传生效。", color = FAINT, size = 9.sp)
        Spacer(Modifier.height(10.dp))
        T("并行上传数（批量上传时同时上传的文件数）", color = FAINT, size = 10.sp, mono = true)
        Spacer(Modifier.height(6.dp))
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (v in listOf(1, 2, 3, 4, 6)) {
                ChipBtn("${v}", active = parallel == v) { parallel = v }
            }
        }
        Spacer(Modifier.height(12.dp))
        T("数据目录：$dataDir", color = FAINT, size = 9.sp, mono = true, maxLines = 2)
        Spacer(Modifier.height(10.dp))
        val ctx = LocalContext.current
        val appPrefs = remember(ctx) { prefs(ctx) }
        var secure by remember { mutableStateOf(appPrefs.getBoolean("flag_secure", false)) }
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            T("屏幕保护（禁止截屏/最近任务预览）", color = FAINT, size = 10.sp, mono = true, modifier = Modifier.weight(1f))
            ChipBtn(if (secure) "开" else "关", active = secure) {
                secure = !secure
                appPrefs.edit().putBoolean("flag_secure", secure).apply()
                val w = (ctx as? Activity)?.window
                if (w != null) {
                    if (secure) w.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
                    else w.clearFlags(WindowManager.LayoutParams.FLAG_SECURE)
                }
            }
        }
        Spacer(Modifier.height(10.dp))
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            ChipBtn("清理缓存") { onClearCache() }
            ChipBtn("清除已导出文件") { onClearExported() }
        }
        Spacer(Modifier.height(12.dp))
        NeonBtn("保存", modifier = Modifier.fillMaxWidth()) {
            onSave(AppSettings(chunkMb = chunkMb, partMb = partMb, parallel = parallel))
        }
        Spacer(Modifier.height(6.dp))
        NeonBtn("取消", modifier = Modifier.fillMaxWidth()) { onClose() }
    }
}

/** 维护与校验：扫描当前空间根目录索引/分片、清理孤儿文件、用候选索引修复正式索引。 */
@Composable
fun MaintenanceDialog(sessionId: Long, onClose: () -> Unit) {
    val scope = rememberCoroutineScope()
    var busy by remember { mutableStateOf(false) }
    var busyText by remember { mutableStateOf("") }
    var report by remember { mutableStateOf<JSONObject?>(null) }
    var message by remember { mutableStateOf("") }
    var error by remember { mutableStateOf("") }

    fun scan() {
        scope.launch {
            busy = true
            busyText = "正在扫描索引与分片…"
            error = ""
            try {
                report = apiIO("maintain_scan", JSONObject().put("session", sessionId).put("dir", "/")) as? JSONObject
            } catch (e: Throwable) {
                error = "扫描失败：${e.message}"
            } finally {
                busy = false
            }
        }
    }

    fun cleanOrphans() {
        scope.launch {
            busy = true
            busyText = "正在清理孤儿文件…"
            message = ""
            error = ""
            try {
                val r = apiIO(
                    "maintain_clean_orphans",
                    JSONObject().put("session", sessionId).put("dir", "/"),
                ) as JSONObject
                message = r.optString("message")
                report = apiIO("maintain_scan", JSONObject().put("session", sessionId).put("dir", "/")) as? JSONObject
            } catch (e: Throwable) {
                error = "清理失败：${e.message}"
            } finally {
                busy = false
            }
        }
    }

    fun repair(candidate: String) {
        scope.launch {
            busy = true
            busyText = "正在修复索引…"
            message = ""
            error = ""
            try {
                val r = apiIO(
                    "maintain_repair_index",
                    JSONObject().put("session", sessionId).put("dir", "/").put("candidate", candidate),
                ) as JSONObject
                message = r.optString("message")
                report = apiIO("maintain_scan", JSONObject().put("session", sessionId).put("dir", "/")) as? JSONObject
            } catch (e: Throwable) {
                error = "修复失败：${e.message}"
            } finally {
                busy = false
            }
        }
    }

    fun rebuildDirSizes() {
        scope.launch {
            busy = true
            busyText = "正在重建目录大小…"
            message = ""
            error = ""
            try {
                val r = apiIO("maintain_rebuild_dir_sizes", JSONObject().put("session", sessionId)) as JSONObject
                message = r.optString("message")
                report = apiIO("maintain_scan", JSONObject().put("session", sessionId).put("dir", "/")) as? JSONObject
            } catch (e: Throwable) {
                error = "重建目录大小失败：${e.message}"
            } finally {
                busy = false
            }
        }
    }

    LaunchedEffect(sessionId) { scan() }

    CyberDialog(title = "维护与校验", onClose = onClose) {
        if (busy) {
            T(busyText, color = CYAN, size = 10.sp, mono = true)
            Spacer(Modifier.height(8.dp))
        }
        if (error.isNotEmpty()) {
            T(error, color = PINK, size = 10.sp, mono = true)
            Spacer(Modifier.height(6.dp))
        }
        if (message.isNotEmpty()) {
            T(message, color = CYAN, size = 10.sp, mono = true)
            Spacer(Modifier.height(6.dp))
        }
        val r = report
        if (r != null) {
            T("目录 ${r.optInt("dirs")} · 文件 ${r.optInt("files")} · 分片 ${r.optInt("parts")}", color = SOFT, size = 10.sp, mono = true)
            Spacer(Modifier.height(8.dp))
            val broken = r.optJSONArray("broken") ?: JSONArray()
            T("异常条目：${broken.length()}", color = if (broken.length() > 0) PINK else CYAN, size = 10.sp, mono = true)
            for (i in 0 until minOf(broken.length(), 6)) {
                val b = broken.optJSONObject(i) ?: continue
                T("· ${b.optString("name")}：${b.optString("reason")}", color = PINK, size = 9.sp, mono = true, maxLines = 2)
            }
            if (broken.length() > 6) {
                T("… 其余 ${broken.length() - 6} 项", color = FAINT, size = 9.sp, mono = true)
            }
            Spacer(Modifier.height(8.dp))
            val orphans = r.optJSONArray("orphans") ?: JSONArray()
            T("孤儿文件：${orphans.length()}", color = if (orphans.length() > 0) Color(0xFFFFB86B) else CYAN, size = 10.sp, mono = true)
            for (i in 0 until minOf(orphans.length(), 5)) {
                T("· ${orphans.optString(i)}", color = SOFT, size = 9.sp, mono = true, maxLines = 1)
            }
            if (orphans.length() > 5) {
                T("… 其余 ${orphans.length() - 5} 项", color = FAINT, size = 9.sp, mono = true)
            }
            if (orphans.length() > 0) {
                Spacer(Modifier.height(6.dp))
                NeonBtn("清理孤儿（${orphans.length()}）", modifier = Modifier.fillMaxWidth(), enabled = !busy) { cleanOrphans() }
            }
            val cands = r.optJSONArray("indexCandidates") ?: JSONArray()
            if (cands.length() > 0) {
                Spacer(Modifier.height(8.dp))
                T("可恢复的索引候选", color = CYAN, size = 10.sp, mono = true)
                for (i in 0 until minOf(cands.length(), 5)) {
                    val c = cands.optJSONObject(i) ?: continue
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        T(
                            "${c.optString("name")}（${c.optInt("entries")} 条）",
                            color = SOFT,
                            size = 9.sp,
                            mono = true,
                            modifier = Modifier.weight(1f),
                            maxLines = 1,
                        )
                        ChipBtn("修复") { if (!busy) repair(c.optString("path")) }
                    }
                }
            }
            Spacer(Modifier.height(8.dp))
        } else if (!busy && error.isEmpty()) {
            T("尚未扫描", color = FAINT, size = 10.sp, mono = true)
            Spacer(Modifier.height(8.dp))
        }
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            ChipBtn("重新扫描") { if (!busy) scan() }
            ChipBtn("重建目录大小") { if (!busy) rebuildDirSizes() }
            ChipBtn("关闭") { onClose() }
        }
    }
}

/** 账号管理：改备注、断开当前空间（保留账号）、删除账号。 */
@Composable
fun AccountDialog(
    account: AccountInfo,
    connected: Boolean,
    onClose: () -> Unit,
    onSaveRemark: (String) -> Unit,
    onDisconnect: () -> Unit,
    onDelete: () -> Unit,
) {
    var remark by remember(account.url) { mutableStateOf(account.remark) }
    var confirmDelete by remember(account.url) { mutableStateOf(false) }
    CyberDialog(title = "账号管理", onClose = onClose) {
        T(account.label, color = INK, size = 12.sp, weight = FontWeight.Bold)
        Spacer(Modifier.height(4.dp))
        T("渠道：${account.channel}", color = SOFT, size = 10.sp, mono = true)
        T("地址：${account.url}", color = FAINT, size = 9.sp, mono = true, maxLines = 2)
        Spacer(Modifier.height(10.dp))
        T("备注名", color = FAINT, size = 10.sp, mono = true)
        Spacer(Modifier.height(6.dp))
        CyberInput(remark, { remark = it }, "留空则使用用户名/地址", Modifier.fillMaxWidth())
        Spacer(Modifier.height(10.dp))
        NeonBtn("保存备注", modifier = Modifier.fillMaxWidth(), enabled = remark.trim() != account.remark) {
            onSaveRemark(remark.trim())
        }
        if (connected) {
            Spacer(Modifier.height(6.dp))
            NeonBtn("断开当前空间（保留账号）", modifier = Modifier.fillMaxWidth()) { onDisconnect() }
        }
        Spacer(Modifier.height(6.dp))
        if (!confirmDelete) {
            NeonBtn("删除账号", modifier = Modifier.fillMaxWidth()) { confirmDelete = true }
        } else {
            T("确认删除该账号及其保存的登录信息？", color = PINK, size = 11.sp)
            Spacer(Modifier.height(6.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                NeonBtn("确认删除", modifier = Modifier.weight(1f)) { onDelete() }
                NeonBtn("取消", modifier = Modifier.weight(1f)) { confirmDelete = false }
            }
        }
        Spacer(Modifier.height(6.dp))
        NeonBtn("关闭", modifier = Modifier.fillMaxWidth()) { onClose() }
    }
}

// ───────── 连接 / 登录页 ─────────

@Composable
fun ConnectScreen(
    channels: List<ChannelInfo>,
    accounts: List<AccountInfo>,
    canBack: Boolean,
    onBack: () -> Unit,
    onWebdavConnect: (String, String, String, String, (String) -> Unit, (Boolean) -> Unit) -> Unit,
    onSavedConnect: (String) -> Unit,
    onWebAuth: (String, (String) -> Unit, (Boolean) -> Unit) -> Unit,
    onSmsSend: (String, String, (String) -> Unit, (Boolean) -> Unit) -> Unit,
    onSmsLogin: (String, String, String, (String) -> Unit, (Boolean) -> Unit) -> Unit,
    onFormLogin: (String, String, String, (String) -> Unit, (Boolean) -> Unit) -> Unit,
    onBaiduAuth: (String, String, String, (String, ImageBitmap?) -> Unit, (Boolean) -> Unit) -> Unit,
    onCancelLogin: () -> Unit = {},
    onManageAccount: (AccountInfo) -> Unit = {},
    onClearPending: (String) -> Unit = {},
) {
    val ctx = LocalContext.current
    BackHandler(enabled = canBack) { onBack() }
    var selected by remember { mutableStateOf(channels.firstOrNull()?.id ?: "webdav") }
    var smsCountdown by remember { mutableIntStateOf(0) }
    var url by remember { mutableStateOf("") }
    var user by remember { mutableStateOf("") }
    var pass by remember { mutableStateOf("") }
    var remark by remember { mutableStateOf("") }
    var status by remember { mutableStateOf("") }
    var busy by remember { mutableStateOf(false) }
    var bName by remember { mutableStateOf("") }
    var bKey by remember { mutableStateOf("") }
    var bSecret by remember { mutableStateOf("") }
    var baiduLoaded by remember { mutableStateOf(false) }
    var qrBitmap by remember { mutableStateOf<ImageBitmap?>(null) }
    var smsPhone by remember { mutableStateOf("") }
    var smsCode by remember { mutableStateOf("") }
    var lUser by remember { mutableStateOf("") }
    var lPass by remember { mutableStateOf("") }

    LaunchedEffect(smsCountdown) {
        if (smsCountdown > 0) {
            delay(1000)
            smsCountdown--
        }
    }
    LaunchedEffect(status) {
        // 发送验证码失败时解除冷却，避免用户被白等 60 秒。
        if (smsCountdown > 0 && (status.contains("失败") || status.contains("错误"))) smsCountdown = 0
    }
    LaunchedEffect(selected) {
        if (selected == "baidu" && !baiduLoaded) {
            baiduLoaded = true
            runCatching {
                val reply = apiIO(
                    "auth",
                    JSONObject().put("channel", "baidu").put("op", "form_values").put("params", JSONObject()),
                ) as JSONObject
                val msg = reply.optString("message")
                if (msg.isNotBlank()) {
                    val vals = JSONObject(msg)
                    bName = vals.optString("app_name")
                    bKey = vals.optString("app_key")
                    bSecret = vals.optString("secret_key")
                }
            }
        }
    }

    Column(
        Modifier
            .fillMaxSize()
            .background(NIGHT)
            .verticalScroll(rememberScrollState())
            .statusBarsPadding()
            .padding(horizontal = 16.dp)
            .padding(top = 14.dp, bottom = 24.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            if (canBack) {
                Box(Modifier.size(32.dp).clickable { onBack() }, contentAlignment = Alignment.Center) {
                    T("‹", color = CYAN, size = 22.sp)
                }
            }
            Column(Modifier.weight(1f)) {
                T("云上时光", color = INK, size = 22.sp, weight = FontWeight.ExtraBold, mono = true)
                Spacer(Modifier.height(2.dp))
                T("SECURE CLOUD DRIVE · ANDROID", color = CYAN, size = 8.sp, mono = true)
            }
        }
        Spacer(Modifier.height(14.dp))
        T("选择网盘渠道", color = FAINT, size = 10.sp, mono = true)
        Spacer(Modifier.height(8.dp))
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (ch in channels) {
                ChipBtn(ch.name, active = selected == ch.id, modifier = Modifier.weight(1f)) {
                    if (selected != ch.id) {
                        onClearPending(selected)
                        selected = ch.id
                        status = ""
                        qrBitmap = null
                    }
                }
            }
        }
        Spacer(Modifier.height(14.dp))
        Column(
            Modifier
                .fillMaxWidth()
                .clip(RoundedCornerShape(3.dp))
                .background(PANEL)
                .border(1.dp, LINE, RoundedCornerShape(3.dp))
                .padding(14.dp),
        ) {
            val channelName = channels.firstOrNull { it.id == selected }?.name ?: selected
            when (selected) {
                "webdav" -> {
                    T("WebDAV 账号登录", color = CYAN, size = 12.sp, weight = FontWeight.Bold, mono = true)
                    Spacer(Modifier.height(10.dp))
                    CyberInput(url, { url = it }, "https://dav.example.com/remote.php/dav/files/我", Modifier.fillMaxWidth())
                    Spacer(Modifier.height(8.dp))
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        CyberInput(user, { user = it }, "用户名", Modifier.weight(1f))
                        CyberInput(pass, { pass = it }, "密码", Modifier.weight(1f), password = true)
                    }
                    Spacer(Modifier.height(8.dp))
                    CyberInput(remark, { remark = it }, "备注名（可选）", Modifier.fillMaxWidth())
                    Spacer(Modifier.height(12.dp))
                    NeonBtn(
                        if (busy) "连接中…" else "连接 WebDAV",
                        modifier = Modifier.fillMaxWidth(),
                        enabled = !busy && url.isNotBlank(),
                    ) {
                        onWebdavConnect(url, user, pass, remark, { status = it }, { busy = it })
                    }
                    if (status.isNotEmpty()) {
                        Spacer(Modifier.height(8.dp))
                        T(status, color = SOFT, size = 11.sp)
                    }
                }
                "baidu" -> {
                    T("百度网盘 · 开放平台应用", color = CYAN, size = 12.sp, weight = FontWeight.Bold, mono = true)
                    Spacer(Modifier.height(4.dp))
                    T("需先在 pan.baidu.com/union 创建应用，填写应用名称 / AppKey / SecretKey。", color = FAINT, size = 10.sp)
                    Spacer(Modifier.height(10.dp))
                    CyberInput(bName, { bName = it }, "应用名称", Modifier.fillMaxWidth())
                    Spacer(Modifier.height(8.dp))
                    CyberInput(bKey, { bKey = it }, "AppKey", Modifier.fillMaxWidth())
                    Spacer(Modifier.height(8.dp))
                    CyberInput(bSecret, { bSecret = it }, "SecretKey", Modifier.fillMaxWidth(), password = true)
                    Spacer(Modifier.height(12.dp))
                    NeonBtn(
                        if (busy) "请扫码授权…" else "扫码授权",
                        modifier = Modifier.fillMaxWidth(),
                        enabled = !busy && bName.isNotBlank() && bKey.isNotBlank() && bSecret.isNotBlank(),
                    ) {
                        onBaiduAuth(bName, bKey, bSecret, { msg, bmp ->
                            status = msg
                            qrBitmap = bmp
                        }, { busy = it })
                    }
                    if (qrBitmap != null) {
                        Spacer(Modifier.height(12.dp))
                        Box(Modifier.fillMaxWidth().height(196.dp), contentAlignment = Alignment.Center) {
                            Image(qrBitmap!!, contentDescription = "授权二维码", modifier = Modifier.fillMaxHeight())
                        }
                    }
                    val authUrl = firstUrl(status)
                    if (busy && authUrl != null) {
                        Spacer(Modifier.height(8.dp))
                        ChipBtn("打开授权页（浏览器）") { openExternalUrl(ctx, authUrl) }
                    }
                    if (status.isNotEmpty()) {
                        Spacer(Modifier.height(10.dp))
                        T(status, color = SOFT, size = 11.sp)
                    }
                }
                else -> {
                    T("$channelName · 登录", color = CYAN, size = 12.sp, weight = FontWeight.Bold, mono = true)
                    Spacer(Modifier.height(10.dp))
                    if (selected == "lanzou") {
                        T("账号密码登录", color = FAINT, size = 10.sp, mono = true)
                        Spacer(Modifier.height(6.dp))
                        CyberInput(lUser, { lUser = it }, "账号（邮箱/手机号）", Modifier.fillMaxWidth())
                        Spacer(Modifier.height(8.dp))
                        CyberInput(lPass, { lPass = it }, "密码", Modifier.fillMaxWidth(), password = true)
                        Spacer(Modifier.height(10.dp))
                        NeonBtn(
                            if (busy) "登录中…" else "账号登录",
                            modifier = Modifier.fillMaxWidth(),
                            enabled = !busy && lUser.isNotBlank() && lPass.isNotBlank(),
                        ) {
                            status = ""
                            onFormLogin(selected, lUser.trim(), lPass, { status = it }, { busy = it })
                        }
                        Spacer(Modifier.height(14.dp))
                        T("或", color = FAINT, size = 10.sp, mono = true)
                        Spacer(Modifier.height(8.dp))
                    } else {
                        T("短信验证码登录", color = FAINT, size = 10.sp, mono = true)
                        Spacer(Modifier.height(6.dp))
                        CyberInput(smsPhone, { smsPhone = it }, "手机号", Modifier.fillMaxWidth())
                        Spacer(Modifier.height(8.dp))
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                            CyberInput(smsCode, { smsCode = it }, "验证码", Modifier.weight(1f))
                            NeonBtn(
                                if (smsCountdown > 0) "${smsCountdown}s" else if (busy) "…" else "获取验证码",
                                enabled = !busy && smsPhone.isNotBlank() && smsCountdown == 0,
                            ) {
                                status = ""
                                smsCountdown = 60
                                onSmsSend(selected, smsPhone.trim(), { status = it }, { busy = it })
                            }
                        }
                        Spacer(Modifier.height(10.dp))
                        NeonBtn(
                            if (busy) "登录中…" else "短信登录",
                            modifier = Modifier.fillMaxWidth(),
                            enabled = !busy && smsPhone.isNotBlank() && smsCode.isNotBlank(),
                        ) {
                            status = ""
                            onSmsLogin(selected, smsPhone.trim(), smsCode.trim(), { status = it }, { busy = it })
                        }
                        Spacer(Modifier.height(14.dp))
                        T("或 网页登录", color = FAINT, size = 10.sp, mono = true)
                        Spacer(Modifier.height(8.dp))
                    }
                    NeonBtn(
                        if (busy) "授权中…" else "打开网页登录",
                        modifier = Modifier.fillMaxWidth(),
                        enabled = !busy,
                    ) {
                        status = ""
                        onWebAuth(selected, { status = it }, { busy = it })
                    }
                    T("网页登录在官方页面完成（桌面 UA），验证码/滑块小窗会自动回传；若登录后仍停住请稍等几秒或系统返回键取消。", color = FAINT, size = 9.5.sp)
                    if (status.isNotEmpty()) {
                        Spacer(Modifier.height(10.dp))
                        T(status, color = SOFT, size = 11.sp)
                    }
                }
            }
        }
        if (busy) {
            Spacer(Modifier.height(8.dp))
            ChipBtn("取消当前登录/验证") { onCancelLogin() }
        }
        if (accounts.isNotEmpty()) {
            Spacer(Modifier.height(16.dp))
            T("已保存账号（点击直接连接，⋯ 管理）", color = FAINT, size = 10.sp, mono = true)
            Spacer(Modifier.height(6.dp))
            for (a in accounts) {
                Row(
                    Modifier
                        .fillMaxWidth()
                        .padding(vertical = 4.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(PANEL)
                        .border(1.dp, if (a.connected) LINE_PINK else LINE, RoundedCornerShape(2.dp))
                        .clickable { onSavedConnect(a.url) }
                        .padding(horizontal = 10.dp, vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    T(a.label, color = if (a.connected) Color(0xFFFF8EE8) else INK, size = 12.sp, weight = FontWeight.SemiBold, modifier = Modifier.weight(1f), maxLines = 1)
                    T(if (a.connected) "已连接" else "连接 ›", color = if (a.connected) PINK else CYAN, size = 10.sp, mono = true)
                    Box(
                        Modifier.padding(start = 8.dp).size(28.dp).clickable { onManageAccount(a) },
                        contentAlignment = Alignment.Center,
                    ) {
                        T("⋯", color = SOFT, size = 16.sp)
                    }
                }
            }
        }
    }
}

// ───────── 浏览页（方案 B 主体 + A 工具行） ─────────

@Composable
fun BrowseScreen(
    sessionId: Long,
    label: String,
    storeKey: String,
    onMenu: () -> Unit,
    onOpenViewer: (List<Item>, Int) -> Unit,
    externalAction: Pair<String, Item>? = null,
    onExternalAction: () -> Unit = {},
    parallel: Int = 2,
) {
    val ctx = LocalContext.current
    val appPrefs = remember(ctx) { prefs(ctx) }
    val initPath = remember(sessionId) { appPrefs.getString("path:$storeKey", "/") ?: "/" }
    var path by remember(sessionId) { mutableStateOf(initPath) }
    var trail by remember(sessionId) { mutableStateOf(trailOf(initPath)) }
    var items by remember(sessionId) { mutableStateOf<List<Item>>(emptyList()) }
    var loading by remember(sessionId) { mutableStateOf(true) }
    var error by remember(sessionId) { mutableStateOf("") }
    var reloadTick by remember { mutableIntStateOf(0) }
    var viewMode by remember { mutableStateOf(appPrefs.getString("view_mode", "grid") ?: "grid") }
    var filter by remember { mutableStateOf(appPrefs.getString("filter", "all") ?: "all") }
    var query by remember { mutableStateOf("") }
    var searching by remember { mutableStateOf(false) }
    var globalHits by remember { mutableStateOf<List<Item>?>(null) }
    var globalLoading by remember { mutableStateOf(false) }
    var globalError by remember { mutableStateOf("") }
    var sortBy by remember { mutableStateOf(appPrefs.getString("sort_by", "name") ?: "name") }
    var sortDesc by remember { mutableStateOf(appPrefs.getBoolean("sort_desc", false)) }
    var sortOpen by remember { mutableStateOf(false) }
    var selecting by remember { mutableStateOf(false) }
    var rangeMode by remember { mutableStateOf(false) }
    var anchorIndex by remember { mutableIntStateOf(-1) }
    var selected by remember { mutableStateOf<Set<String>>(emptySet()) }
    var busy by remember { mutableStateOf(false) }
    var busyText by remember { mutableStateOf("") }
    var dialog by remember { mutableStateOf("") }
    var nameInput by remember { mutableStateOf("") }
    var renameTarget by remember { mutableStateOf<Item?>(null) }
    var detailTarget by remember { mutableStateOf<Item?>(null) }
    var taskProgress by remember { mutableStateOf<TaskProgress?>(null) }
    var taskJobId by remember { mutableStateOf("") }
    var uploadJobIds by remember { mutableStateOf<List<String>>(emptyList()) }
    var uploadCancelRequested by remember { mutableStateOf(false) }
    var exportResult by remember { mutableStateOf<ExportResult?>(null) }
    var conflictFiles by remember { mutableStateOf<List<PickedFile>?>(null) }
    var conflictNames by remember { mutableStateOf<List<String>>(emptyList()) }
    val scope = rememberCoroutineScope()

    // 流式加密上传：把 ContentResolver 的 fd 直接交给 Rust 读取（不复制到 cache），
    // 按设置里的并行数同时上传多个文件（每个文件独立 job id，Rust 侧仅索引收尾持锁）；
    // 轮询 job_status 显示总进度，job_cancel 请求取消（取消/失败由 Rust 清理本次已建分片）。
    fun uploadFiles(files: List<PickedFile>, policy: String) {
        if (files.isEmpty()) return
        scope.launch {
            val baseId = "upload-${System.currentTimeMillis()}"
            taskJobId = baseId
            uploadJobIds = emptyList()
            uploadCancelRequested = false
            val totalBytes = files.sumOf { it.size.coerceAtLeast(0) }
            val doneByFile = LongArray(files.size)
            taskProgress = TaskProgress(files.size, 0, files[0].name, 0, totalBytes)
            var finished = 0
            var okCount = 0
            var skipCount = 0
            var cancelled = false
            val errors = ArrayList<String>()
            val jobs = parallel.coerceIn(1, 6)
            val sem = Semaphore(jobs)
            try {
                coroutineScope {
                    files.forEachIndexed { idx, f ->
                        launch {
                            sem.withPermit {
                                if (cancelled || uploadCancelRequested) return@withPermit
                                val job = "$baseId-$idx"
                                uploadJobIds = uploadJobIds + job
                                taskProgress = TaskProgress(
                                    files.size,
                                    finished.coerceAtMost(files.size - 1),
                                    f.name,
                                    doneByFile.sum(),
                                    totalBytes,
                                )
                                val pfd = withContext(Dispatchers.IO) {
                                    runCatching { ctx.contentResolver.openFileDescriptor(f.uri, "r") }.getOrNull()
                                }
                                if (pfd == null) {
                                    errors.add("${f.name}：无法读取所选文件")
                                    return@withPermit
                                }
                                val poll = launch {
                                    while (true) {
                                        delay(200)
                                        if (cancelled || uploadCancelRequested) break
                                        val st = withContext(Dispatchers.IO) {
                                            runCatching {
                                                Native.data("job_status", JSONObject().put("job", job)) as? JSONObject
                                            }.getOrNull()
                                        } ?: continue
                                        doneByFile[idx] = st.optLong("done", doneByFile[idx])
                                        val total = st.optLong("total", 0)
                                        taskProgress = TaskProgress(
                                            files.size,
                                            finished.coerceAtMost(files.size - 1),
                                            f.name,
                                            doneByFile.sum(),
                                            if (totalBytes > 0) totalBytes else total,
                                        )
                                    }
                                }
                                val res = withContext(Dispatchers.IO) {
                                    runCatching {
                                        val p = JSONObject()
                                            .put("session", sessionId)
                                            .put("dir", path)
                                            .put("name", f.name)
                                            .put("mime", f.mime)
                                            .put("fd", pfd.fd)
                                            .put("policy", policy)
                                            .put("job", job)
                                        if (f.size >= 0) p.put("size", f.size)
                                        Native.data("upload", p) as? JSONObject
                                    }
                                }
                                poll.cancel()
                                runCatching { pfd.close() }
                                res.fold(
                                    onSuccess = { obj ->
                                        if (obj?.optBoolean("skipped") == true) skipCount++ else okCount++
                                    },
                                    onFailure = { e ->
                                        val msg = e.message ?: "上传失败"
                                        if (msg.contains("已取消") || uploadCancelRequested) cancelled = true
                                        else errors.add("${f.name}：$msg")
                                    },
                                )
                                if (f.size >= 0) doneByFile[idx] = f.size
                                finished++
                                taskProgress = TaskProgress(
                                    files.size,
                                    finished.coerceAtMost(files.size - 1),
                                    f.name,
                                    doneByFile.sum().coerceAtMost(totalBytes),
                                    totalBytes,
                                )
                            }
                        }
                    }
                }
            } finally {
                taskProgress = null
                taskJobId = ""
                uploadJobIds = emptyList()
            }
            if (uploadCancelRequested) cancelled = true
            reloadTick++
            val parts = ArrayList<String>()
            if (okCount > 0) parts.add("已上传 $okCount 个")
            if (skipCount > 0) parts.add("跳过 $skipCount 个")
            if (errors.isNotEmpty()) parts.add("失败 ${errors.size} 个")
            val head = when {
                cancelled -> "已取消上传（已完成 $okCount 个）"
                parts.isEmpty() -> "未上传任何文件"
                else -> parts.joinToString("，")
            }
            val detail = if (errors.isNotEmpty()) "\n${errors.take(3).joinToString("\n")}" else ""
            toast(ctx, head + detail)
            if (okCount > 0) postUploadNotification(ctx, okCount, errors.size)
        }
    }

    val pickLauncher = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        if (uris.isNotEmpty()) {
            scope.launch {
                busy = true
                busyText = "正在读取文件信息…"
                val picked = try {
                    withContext(Dispatchers.IO) {
                        uris.map { uri ->
                            val (nm, sz) = queryFileInfo(ctx, uri)
                            val mime = ctx.contentResolver.getType(uri) ?: ""
                            val size = if (sz >= 0) sz else {
                                runCatching {
                                    ctx.contentResolver.openFileDescriptor(uri, "r")?.use { it.statSize }
                                }.getOrNull() ?: -1L
                            }
                            PickedFile(uri, nm, size, mime)
                        }
                    }
                } finally {
                    busy = false
                }
                val existing = items.filter { !it.isDir }
                    .map { it.name.trim().lowercase(Locale.getDefault()) }
                    .toSet()
                val conflicts = picked.filter { it.name.trim().lowercase(Locale.getDefault()) in existing }
                if (conflicts.isNotEmpty()) {
                    conflictFiles = picked
                    conflictNames = conflicts.map { it.name }
                } else {
                    uploadFiles(picked, "error")
                }
            }
        }
    }

    fun resetSelection() {
        selecting = false
        rangeMode = false
        anchorIndex = -1
        selected = emptySet()
    }

    fun doRefresh() {
        scope.launch {
            // 刷新：让渠道丢弃内部缓存（直链/列表）并清空浏览引擎目录缓存，再重新读当前目录。
            runCatching { apiIO("refresh", JSONObject().put("session", sessionId)) }
            reloadTick++
        }
    }

    fun runGlobalSearch() {
        val q = query.trim()
        if (q.isEmpty()) {
            toast(ctx, "请输入搜索关键词")
            return
        }
        globalHits = emptyList()
        globalError = ""
        globalLoading = true
        scope.launch {
            try {
                globalHits = parseItems(
                    apiIO("search", JSONObject().put("session", sessionId).put("query", q).put("limit", 200))
                )
            } catch (e: Throwable) {
                globalError = "搜索失败：${e.message}"
                globalHits = emptyList()
            } finally {
                globalLoading = false
            }
        }
    }

    // 导出：支持多选与目录递归。先解密到应用私有临时目录（Rust 侧临时文件+原子改名），
    // 再发布到系统下载目录（Android 10+ MediaStore，低版本应用专属目录），最后清理临时文件。
    // autoShare=true 时（查看器“分享”）导出完成后直接拉起系统分享。
    fun exportItems(targets: List<Item>, autoShare: Boolean = false) {
        if (targets.isEmpty()) return
        scope.launch {
            val jobId = "export-${System.currentTimeMillis()}"
            val tempRoot = File(ctx.cacheDir, "export-tmp-${System.currentTimeMillis()}")
            val exported = ArrayList<ExportedFile>()
            val errors = ArrayList<String>()
            var cancelled = false
            busy = true
            busyText = "正在整理导出列表…"
            try {
                // 展开目录：递归列出目录内全部文件，保留相对子目录结构（空目录不导出）。
                val entries = ArrayList<ExportEntry>()
                val queue = ArrayDeque<Pair<String, String>>()
                for (t in targets) {
                    if (t.isDir) queue.add(t.key to sanitizeExportName(t.name)) else entries.add(ExportEntry(t, ""))
                }
                while (queue.isNotEmpty()) {
                    val (dirKey, relDir) = queue.removeFirst()
                    val children = parseItems(apiIO("list", JSONObject().put("session", sessionId).put("path", dirKey)))
                    for (c in children) {
                        if (c.isDir) queue.add(c.key to "$relDir/${sanitizeExportName(c.name)}")
                        else entries.add(ExportEntry(c, relDir))
                    }
                }
                busy = false
                if (entries.isEmpty()) {
                    toast(ctx, "所选内容里没有可导出的文件")
                    return@launch
                }
                taskJobId = jobId
                taskProgress = TaskProgress(entries.size, 0, entries[0].item.name, 0, entries[0].item.size.coerceAtLeast(0))
                for ((idx, e) in entries.withIndex()) {
                    taskProgress = TaskProgress(entries.size, idx, e.item.name, 0, e.item.size.coerceAtLeast(0))
                    val workDir = if (e.relDir.isEmpty()) tempRoot else File(tempRoot, e.relDir).apply { mkdirs() }
                    val dest = uniqueDest(workDir, e.item.name)
                    val poll = launch {
                        while (true) {
                            delay(200)
                            val st = withContext(Dispatchers.IO) {
                                runCatching {
                                    Native.data("job_status", JSONObject().put("job", jobId)) as? JSONObject
                                }.getOrNull()
                            } ?: continue
                            val cur = taskProgress ?: break
                            if (cur.index == idx) {
                                val total = st.optLong("total", 0)
                                taskProgress = cur.copy(
                                    done = st.optLong("done", cur.done),
                                    size = if (total > 0) total else cur.size,
                                )
                            }
                        }
                    }
                    val res = withContext(Dispatchers.IO) {
                        runCatching {
                            Native.data(
                                "export",
                                JSONObject()
                                    .put("session", sessionId)
                                    .put("key", e.item.key)
                                    .put("dest", dest.absolutePath)
                                    .put("job", jobId),
                            )
                        }
                    }
                    poll.cancel()
                    if (res.isFailure) {
                        val msg = res.exceptionOrNull()?.message ?: "导出失败"
                        if (msg.contains("已取消")) cancelled = true else errors.add("${e.item.name}：$msg")
                        runCatching { dest.delete() }
                        if (cancelled) break
                        continue
                    }
                    val mime = e.item.mime.ifEmpty { guessMimeByName(dest.name) }
                    val pub = withContext(Dispatchers.IO) {
                        runCatching { publishToDownloads(ctx, dest, dest.name, mime, e.relDir) }
                    }
                    pub.onSuccess { uri -> exported.add(ExportedFile(uri, dest.name, mime)) }
                        .onFailure { err -> errors.add("${e.item.name}：${err.message ?: "写入下载目录失败"}") }
                    runCatching { dest.delete() }
                }
            } catch (e: Throwable) {
                errors.add(e.message ?: "导出失败")
            } finally {
                taskProgress = null
                taskJobId = ""
                busy = false
                runCatching { tempRoot.deleteRecursively() }
            }
            if (exported.isNotEmpty()) {
                postExportNotification(ctx, exported.size, exported.first())
                if (autoShare) {
                    shareExported(ctx, exported)
                    if (cancelled) toast(ctx, "已取消导出（已完成 ${exported.size} 个）")
                } else {
                    exportResult = ExportResult(exported, "下载/云上时光", errors)
                    if (cancelled) toast(ctx, "已取消导出（已完成 ${exported.size} 个）")
                }
            } else if (cancelled) {
                toast(ctx, "已取消导出")
            } else if (errors.isNotEmpty()) {
                toast(ctx, "导出失败：${errors.first()}")
            }
            resetSelection()
        }
    }

    fun exportSelected() {
        exportItems(items.filter { selected.contains(it.key) })
    }

    // 查看器内操作：先关闭查看器，再由这里在列表页执行导出/分享/重命名/删除/详情。
    LaunchedEffect(externalAction) {
        val act = externalAction ?: return@LaunchedEffect
        val (action, item) = act
        when (action) {
            "export" -> exportItems(listOf(item))
            "share" -> exportItems(listOf(item), autoShare = true)
            "rename" -> {
                renameTarget = item
                nameInput = item.name
                dialog = "rename"
            }
            "delete" -> {
                selecting = true
                rangeMode = false
                anchorIndex = -1
                selected = setOf(item.key)
                dialog = "delete"
            }
            "detail" -> {
                detailTarget = item
                dialog = "detail"
            }
        }
        onExternalAction()
    }

    LaunchedEffect(sessionId, path, reloadTick) {
        loading = true
        error = ""
        try {
            val raw = apiIO("list", JSONObject().put("session", sessionId).put("path", path))
            items = parseItems(raw)
        } catch (e: Throwable) {
            error = e.message ?: "读取目录失败"
            items = emptyList()
        }
        loading = false
    }
    LaunchedEffect(sessionId, path) {
        resetSelection()
        // 记住每个空间最后浏览的目录，冷启动自动重连后恢复。
        appPrefs.edit().putString("path:$storeKey", path).apply()
    }
    // 视图/筛选/排序偏好持久化（下次启动与切换空间保持一致）。
    LaunchedEffect(viewMode) { appPrefs.edit().putString("view_mode", viewMode).apply() }
    LaunchedEffect(filter) { appPrefs.edit().putString("filter", filter).apply() }
    LaunchedEffect(sortBy) { appPrefs.edit().putString("sort_by", sortBy).apply() }
    LaunchedEffect(sortDesc) { appPrefs.edit().putBoolean("sort_desc", sortDesc).apply() }

    val visible = remember(items, filter, query, sortBy, sortDesc) {
        val q = query.trim().lowercase(Locale.getDefault())
        val filtered = items.filter { it ->
            if (q.isNotEmpty() && !it.name.lowercase(Locale.getDefault()).contains(q)) return@filter false
            if (it.isDir) return@filter true
            when (filter) {
                "image" -> isImage(it)
                "video" -> isVideo(it)
                "document" -> isDoc(it)
                else -> true
            }
        }
        filtered.sortedWith { a, b ->
            if (a.isDir != b.isDir) return@sortedWith if (a.isDir) -1 else 1
            var order = when (sortBy) {
                "size" -> a.size.compareTo(b.size)
                "mtime" -> a.mtime.compareTo(b.mtime)
                "kind" -> badgeOf(a).compareTo(badgeOf(b))
                else -> a.name.compareTo(b.name, ignoreCase = true)
            }
            if (order == 0) order = a.name.compareTo(b.name, ignoreCase = true)
            if (sortDesc) -order else order
        }
    }

    fun handleTap(item: Item, index: Int) {
        if (!selecting) {
            if (item.isDir) {
                trail = trail + (item.key to item.name)
                path = item.key
            } else if (isImage(item) || isVideo(item) || isText(item)) {
                val media = visible.filter { isImage(it) || isVideo(it) || isText(it) }
                val idx = media.indexOfFirst { it.key == item.key }.coerceAtLeast(0)
                if (media.isNotEmpty()) onOpenViewer(media, idx)
            } else {
                toast(ctx, "暂不支持预览 ${item.name}")
            }
        } else {
            if (rangeMode && anchorIndex >= 0) {
                val a = minOf(anchorIndex, index)
                val b = maxOf(anchorIndex, index)
                selected = (a..b).mapNotNull { visible.getOrNull(it)?.key }.toSet()
            } else {
                anchorIndex = index
                selected = setOf(item.key)
            }
        }
    }

    fun handleLong(item: Item, index: Int) {
        selecting = true
        rangeMode = false
        anchorIndex = index
        selected = setOf(item.key)
    }

    fun handleSwipeLeft(item: Item, index: Int) {
        if (!selecting) {
            selecting = true
            rangeMode = true
            anchorIndex = index
            selected = setOf(item.key)
            toast(ctx, "多选模式：点击另一个条目选择两者之间的范围")
        }
    }

    // 返回键：对话框/冲突选择由各自 BackHandler 处理；这里处理多选与子目录返回。
    BackHandler(enabled = selecting || trail.size > 1) {
        when {
            selecting -> resetSelection()
            trail.size > 1 -> {
                trail = trail.dropLast(1)
                path = trail.last().first
            }
        }
    }
    Column(Modifier.fillMaxSize().background(NIGHT).statusBarsPadding()) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(Modifier.size(36.dp).clickable { onMenu() }, contentAlignment = Alignment.Center) {
                T("☰", color = SOFT, size = 18.sp)
            }
            Column(Modifier.weight(1f)) {
                T(label, color = INK, size = 12.sp, weight = FontWeight.Bold, maxLines = 1)
                Row(
                    Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    trail.forEachIndexed { i, (k, n) ->
                        if (i > 0) T(" / ", color = FAINT, size = 9.sp, mono = true)
                        T(
                            n,
                            color = if (i == trail.lastIndex) SOFT else CYAN,
                            size = 9.sp,
                            mono = true,
                            maxLines = 1,
                            modifier = Modifier.clickable {
                                trail = trail.take(i + 1)
                                path = k
                            },
                        )
                    }
                }
            }
            Box(Modifier.size(36.dp).clickable { dialog = "add" }, contentAlignment = Alignment.Center) {
                T("＋", color = CYAN, size = 20.sp)
            }
            Box(Modifier.size(36.dp).clickable { doRefresh() }, contentAlignment = Alignment.Center) {
                T("⟳", color = if (loading) CYAN else SOFT, size = 16.sp)
            }
        }
        if (selecting) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                T("已选 ${selected.size} 项", color = INK, size = 12.sp, weight = FontWeight.Bold, modifier = Modifier.weight(1f))
                ChipBtn("全选") { selected = visible.map { it.key }.toSet() }
                ChipBtn("反选") { selected = visible.map { it.key }.toSet() - selected }
                ChipBtn("取消") { resetSelection() }
            }
        } else {
            // 方案 A 的「全部 · N 项 · 大小 + ▦ ☰」工具行
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 2.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                val labels = listOf("all" to "全部", "image" to "图片", "video" to "视频", "document" to "文档")
                val current = labels.firstOrNull { it.first == filter }?.second ?: "全部"
                Box(Modifier.weight(1f)) {
                    Row(Modifier.clickable { sortOpen = true }, verticalAlignment = Alignment.CenterVertically) {
                        T("$current · ${visible.size} 项 · ${fmtSize(visible.sumOf { it.size })}", color = CYAN, size = 10.sp, mono = true, maxLines = 1)
                        T(" ▾", color = FAINT, size = 9.sp)
                    }
                }
                Box(
                    Modifier.size(30.dp).clip(RoundedCornerShape(2.dp)).background(if (viewMode == "grid") CYAN else Color(0xFF070912)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable { viewMode = "grid" },
                    contentAlignment = Alignment.Center,
                ) { T("▦", color = if (viewMode == "grid") Color(0xFF061018) else SOFT, size = 14.sp) }
                Box(
                    Modifier.size(30.dp).clip(RoundedCornerShape(2.dp)).background(if (viewMode == "list") CYAN else Color(0xFF070912)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable { viewMode = "list" },
                    contentAlignment = Alignment.Center,
                ) { T("☰", color = if (viewMode == "list") Color(0xFF061018) else SOFT, size = 13.sp) }
                Box(Modifier.size(30.dp).clickable { searching = !searching; if (!searching) query = "" }, contentAlignment = Alignment.Center) {
                    T("⌕", color = if (searching) CYAN else SOFT, size = 18.sp)
                }
            }
            if (searching) {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    CyberInput(query, { query = it }, "搜索当前目录…", Modifier.weight(1f))
                    ChipBtn("全局搜索") { runGlobalSearch() }
                }
            }
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (trail.size > 1) {
                    ChipBtn("‹ 上一级") {
                        trail = trail.dropLast(1)
                        path = trail.last().first
                    }
                }
                val names = listOf("all" to "全部", "image" to "图片", "video" to "视频", "document" to "文档")
                for (f in names) {
                    if (f.first == "all" || filter == f.first) {
                        ChipBtn(f.second, active = filter == f.first) { filter = f.first }
                    }
                }
            }
        }
        PullToRefreshBox(
            isRefreshing = loading,
            onRefresh = { doRefresh() },
            modifier = Modifier.weight(1f).fillMaxWidth(),
        ) {
            Box(Modifier.fillMaxSize()) {
                when {
                loading && items.isEmpty() -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    T("正在读取目录…", color = SOFT, size = 12.sp, mono = true)
                }
                error.isNotEmpty() -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    Column(horizontalAlignment = Alignment.CenterHorizontally) {
                        T("读取失败", color = PINK, size = 13.sp, weight = FontWeight.Bold)
                        Spacer(Modifier.height(6.dp))
                        T(error, color = SOFT, size = 11.sp)
                        Spacer(Modifier.height(10.dp))
                        ChipBtn("重试") { reloadTick++ }
                    }
                }
                visible.isEmpty() -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                    T(if (items.isEmpty()) "这里还没有内容" else "没有匹配的条目", color = FAINT, size = 12.sp, mono = true)
                }
                viewMode == "grid" -> LazyVerticalGrid(
                    columns = GridCells.Adaptive(minSize = 150.dp),
                    modifier = Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(8.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    itemsIndexed(visible, key = { _, it -> it.key }) { index, item ->
                        GridCard(
                            sessionId = sessionId,
                            item = item,
                            selected = selected.contains(item.key),
                            selecting = selecting,
                            onTap = { handleTap(item, index) },
                            onLong = { handleLong(item, index) },
                            onSwipeLeft = { handleSwipeLeft(item, index) },
                        )
                    }
                }
                else -> LazyColumn(Modifier.fillMaxSize()) {
                    itemsIndexed(visible, key = { _, it -> it.key }) { index, item ->
                        ListRow(
                            item = item,
                            selected = selected.contains(item.key),
                            onTap = { handleTap(item, index) },
                            onLong = { handleLong(item, index) },
                            onSwipeLeft = { handleSwipeLeft(item, index) },
                        )
                    }
                }
            }
            }
        }
        if (selecting) {
            Row(
                Modifier.fillMaxWidth().background(Color(0xFF0B0E1C)).padding(horizontal = 10.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                val selSize = visible.filter { selected.contains(it.key) }.sumOf { it.size }
                Column(Modifier.weight(1f)) {
                    T(if (rangeMode) "多选（范围）" else "单选（点选）", color = CYAN, size = 9.sp, mono = true)
                    T("${selected.size} 项 · ${fmtSize(selSize)}", color = INK, size = 11.sp, mono = true)
                }
                ChipBtn("导出") { exportSelected() }
                ChipBtn("详情") {
                    val sel = visible.filter { selected.contains(it.key) }
                    if (sel.size != 1) toast(ctx, "请只选中 1 个条目再查看详情")
                    else {
                        detailTarget = sel[0]
                        dialog = "detail"
                    }
                }
                ChipBtn("重命名") {
                    val sel = visible.filter { selected.contains(it.key) }
                    if (sel.size != 1) toast(ctx, "请只选中 1 个条目再重命名")
                    else {
                        renameTarget = sel[0]
                        nameInput = sel[0].name
                        dialog = "rename"
                    }
                }
                ChipBtn("删除") { dialog = "delete" }
            }
        }
    }

    if (busy) {
        Box(
            Modifier.fillMaxSize().background(Color(0x9903040A)).clickable(enabled = false) {},
            contentAlignment = Alignment.Center,
        ) {
            Column(
                Modifier.clip(RoundedCornerShape(3.dp)).background(PANEL).border(1.dp, CYAN, RoundedCornerShape(3.dp)).padding(horizontal = 20.dp, vertical = 16.dp),
                horizontalAlignment = Alignment.CenterHorizontally,
            ) {
                T("◌", color = CYAN, size = 20.sp, mono = true)
                Spacer(Modifier.height(6.dp))
                T(busyText, color = INK, size = 11.sp, mono = true)
            }
        }
    }
    val pendingConflict = conflictFiles
    if (pendingConflict != null) {
        CyberDialog(
            title = "存在同名文件",
            onClose = { conflictFiles = null; conflictNames = emptyList() },
        ) {
            T("当前目录已有 ${conflictNames.size} 个同名文件：", color = INK, size = 12.sp, weight = FontWeight.Bold)
            Spacer(Modifier.height(4.dp))
            T(
                conflictNames.take(5).joinToString("、") + if (conflictNames.size > 5) " 等" else "",
                color = FAINT,
                size = 10.sp,
                maxLines = 2,
            )
            Spacer(Modifier.height(10.dp))
            NeonBtn("自动重命名（保留两者）", modifier = Modifier.fillMaxWidth()) {
                conflictFiles = null
                conflictNames = emptyList()
                uploadFiles(pendingConflict, "rename")
            }
            Spacer(Modifier.height(6.dp))
            NeonBtn("覆盖同名文件", modifier = Modifier.fillMaxWidth()) {
                conflictFiles = null
                conflictNames = emptyList()
                uploadFiles(pendingConflict, "overwrite")
            }
            Spacer(Modifier.height(6.dp))
            NeonBtn("跳过同名文件", modifier = Modifier.fillMaxWidth()) {
                conflictFiles = null
                conflictNames = emptyList()
                uploadFiles(pendingConflict, "skip")
            }
        }
    }
    val tp = taskProgress
    if (tp != null) {
        val isExport = taskJobId.startsWith("export-")
        val isDelete = taskJobId.startsWith("delete-")
        TaskProgressOverlay(
            title = when {
                isExport -> "正在解密导出 ${tp.index + 1}/${tp.total}"
                isDelete -> "正在删除"
                else -> "正在加密上传 ${tp.index + 1}/${tp.total}"
            },
            prog = tp,
            counts = isDelete,
            onCancel = {
                val id = taskJobId
                if (id.isNotEmpty()) {
                    if (id.startsWith("upload-")) uploadCancelRequested = true
                    val jobIds = uploadJobIds + id
                    scope.launch(Dispatchers.IO) {
                        for (jid in jobIds) {
                            runCatching { Native.data("job_cancel", JSONObject().put("job", jid)) }
                        }
                    }
                }
            },
        )
    }
    val er = exportResult
    if (er != null) {
        CyberDialog(title = "导出完成", onClose = { exportResult = null }) {
            T("已导出 ${er.files.size} 个文件到：", color = INK, size = 12.sp, weight = FontWeight.Bold)
            Spacer(Modifier.height(4.dp))
            T(
                "${er.dirLabel}${if (er.errors.isNotEmpty()) "（失败 ${er.errors.size} 个）" else ""}",
                color = SOFT,
                size = 10.sp,
                mono = true,
            )
            Spacer(Modifier.height(6.dp))
            T(
                er.files.take(5).joinToString("、") { it.name } + if (er.files.size > 5) " 等" else "",
                color = FAINT,
                size = 10.sp,
                maxLines = 3,
            )
            if (er.errors.isNotEmpty()) {
                Spacer(Modifier.height(4.dp))
                T(er.errors.take(3).joinToString("\n"), color = PINK, size = 9.sp, maxLines = 3)
            }
            Spacer(Modifier.height(10.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                NeonBtn("打开", modifier = Modifier.weight(1f)) { openExported(ctx, er.files.first()) }
                NeonBtn("分享", modifier = Modifier.weight(1f)) { shareExported(ctx, er.files) }
            }
            Spacer(Modifier.height(6.dp))
            NeonBtn("完成", modifier = Modifier.fillMaxWidth()) { exportResult = null }
        }
    }
    if (dialog == "add") {
        CyberDialog(title = "添加", onClose = { dialog = "" }) {
            NeonBtn("新建目录", modifier = Modifier.fillMaxWidth()) {
                nameInput = ""
                dialog = "newdir"
            }
            Spacer(Modifier.height(8.dp))
            NeonBtn("上传文件（可多选，加密上传）", modifier = Modifier.fillMaxWidth()) {
                dialog = ""
                pickLauncher.launch(arrayOf("*/*"))
            }
            Spacer(Modifier.height(8.dp))
            T("上传文件：系统文件选择器可选多个文件 → 流式读取并加密成密文分片（不落本地明文缓存）→ 上传并更新目录索引；同名可自动重命名/覆盖/跳过，上传中可取消。", color = FAINT, size = 10.sp)
        }
    }
    if (dialog == "newdir") {
        CyberDialog(title = "新建目录", onClose = { dialog = "" }) {
            CyberInput(nameInput, { nameInput = it }, "目录名", Modifier.fillMaxWidth())
            Spacer(Modifier.height(10.dp))
            NeonBtn("创建", modifier = Modifier.fillMaxWidth(), enabled = nameInput.isNotBlank()) {
                val nm = nameInput.trim()
                dialog = ""
                scope.launch {
                    busy = true
                    busyText = "正在新建目录…"
                    try {
                        withContext(Dispatchers.IO) {
                            Native.data("mkdir", JSONObject().put("session", sessionId).put("parent", path).put("name", nm))
                        }
                        reloadTick++
                        toast(ctx, "已新建目录：$nm")
                    } catch (e: Throwable) {
                        toast(ctx, "新建失败：${e.message}")
                    } finally {
                        busy = false
                    }
                }
            }
        }
    }
    if (dialog == "rename") {
        val target = renameTarget
        CyberDialog(title = "重命名", onClose = { dialog = "" }) {
            if (target != null) T("原名称：${target.name}", color = FAINT, size = 10.sp, mono = true)
            Spacer(Modifier.height(8.dp))
            CyberInput(nameInput, { nameInput = it }, "新名称", Modifier.fillMaxWidth())
            Spacer(Modifier.height(10.dp))
            NeonBtn("保存", modifier = Modifier.fillMaxWidth(), enabled = nameInput.isNotBlank() && target != null) {
                val nm = nameInput.trim()
                val key = target?.key ?: return@NeonBtn
                dialog = ""
                scope.launch {
                    busy = true
                    busyText = "正在重命名…"
                    try {
                        withContext(Dispatchers.IO) {
                            Native.data("rename", JSONObject().put("session", sessionId).put("key", key).put("new_name", nm))
                        }
                        resetSelection()
                        reloadTick++
                        toast(ctx, "已重命名为 $nm")
                    } catch (e: Throwable) {
                        toast(ctx, "重命名失败：${e.message}")
                    } finally {
                        busy = false
                    }
                }
            }
        }
    }
    if (dialog == "delete") {
        val keys = visible.filter { selected.contains(it.key) }
        CyberDialog(title = "删除确认", onClose = { dialog = "" }) {
            T("确认删除选中的 ${keys.size} 个条目？", color = INK, size = 12.sp, weight = FontWeight.Bold)
            Spacer(Modifier.height(6.dp))
            T("只修改目录索引；共享的物理分片/目录按引用计数处理，最后一个引用删除时才清理。", color = FAINT, size = 10.sp)
            Spacer(Modifier.height(10.dp))
            NeonBtn("确认删除", modifier = Modifier.fillMaxWidth(), enabled = keys.isNotEmpty()) {
                dialog = ""
                scope.launch {
                    val jobId = "delete-${System.currentTimeMillis()}"
                    taskJobId = jobId
                    taskProgress = TaskProgress(keys.size, 0, "共 ${keys.size} 个条目", 0, keys.size.toLong())
                    val poll = launch {
                        while (true) {
                            delay(200)
                            val st = withContext(Dispatchers.IO) {
                                runCatching {
                                    Native.data("job_status", JSONObject().put("job", jobId)) as? JSONObject
                                }.getOrNull()
                            } ?: continue
                            val cur = taskProgress ?: break
                            taskProgress = cur.copy(done = st.optLong("done", cur.done))
                        }
                    }
                    try {
                        val arr = JSONArray()
                        for (k in keys) arr.put(k.key)
                        val res = withContext(Dispatchers.IO) {
                            runCatching {
                                Native.data(
                                    "delete",
                                    JSONObject().put("session", sessionId).put("keys", arr).put("job", jobId),
                                )
                            }
                        }
                        poll.cancel()
                        res.fold(
                            onSuccess = {
                                resetSelection()
                                toast(ctx, "已删除 ${keys.size} 个条目")
                            },
                            onFailure = { e ->
                                val msg = e.message ?: "删除失败"
                                if (msg.contains("已取消")) toast(ctx, "已取消删除")
                                else toast(ctx, "删除失败：$msg")
                                reloadTick++
                            },
                        )
                    } finally {
                        poll.cancel()
                        taskProgress = null
                        taskJobId = ""
                        reloadTick++
                    }
                }
            }
        }
    }
    val gh = globalHits
    if (gh != null) {
        CyberDialog(title = "全局搜索", onClose = { globalHits = null }) {
            when {
                globalLoading -> T("正在搜索…", color = SOFT, size = 11.sp, mono = true)
                globalError.isNotEmpty() -> T(globalError, color = PINK, size = 11.sp, mono = true)
                gh.isEmpty() -> T("没有匹配的条目", color = FAINT, size = 11.sp, mono = true)
                else -> {
                    T("共 ${gh.size} 条结果（最多显示 200 条）", color = FAINT, size = 10.sp, mono = true)
                    Spacer(Modifier.height(6.dp))
                    Column(
                        Modifier.fillMaxWidth().height(320.dp).verticalScroll(rememberScrollState()),
                    ) {
                        for (hit in gh) {
                            Row(
                                Modifier.fillMaxWidth().clickable {
                                    globalHits = null
                                    if (hit.isDir) {
                                        trail = trail + (hit.key to hit.name)
                                        path = hit.key
                                    } else if (isImage(hit) || isVideo(hit) || isText(hit)) {
                                        onOpenViewer(listOf(hit), 0)
                                    } else {
                                        val parentKey = hit.key.substringBeforeLast('/', "")
                                        val dirKey = if (parentKey.isEmpty()) "/" else parentKey
                                        val dirName = dirKey.substringAfterLast('/').ifEmpty { "根目录" }
                                        trail = listOf("/" to label, dirKey to dirName)
                                        path = dirKey
                                    }
                                }.padding(vertical = 6.dp),
                                verticalAlignment = Alignment.CenterVertically,
                            ) {
                                T(
                                    if (hit.isDir) "▸" else badgeOf(hit),
                                    color = CYAN,
                                    size = 9.sp,
                                    mono = true,
                                    modifier = Modifier.width(32.dp),
                                )
                                Column(Modifier.weight(1f)) {
                                    T(hit.name, color = INK, size = 11.sp, weight = FontWeight.SemiBold, maxLines = 1)
                                    T(hit.dir, color = FAINT, size = 8.sp, mono = true, maxLines = 1)
                                }
                                if (!hit.isDir) T(fmtSize(hit.size), color = FAINT, size = 8.sp, mono = true)
                            }
                        }
                    }
                }
            }
            Spacer(Modifier.height(10.dp))
            NeonBtn("关闭", modifier = Modifier.fillMaxWidth()) { globalHits = null }
        }
    }
    if (dialog == "detail") {
        val target = detailTarget
        CyberDialog(title = "详情", onClose = { dialog = "" }) {
            if (target != null) ItemDetailInfo(target)
            Spacer(Modifier.height(12.dp))
            NeonBtn("关闭", modifier = Modifier.fillMaxWidth()) { dialog = "" }
        }
    }
    if (sortOpen) {
        CyberDialog(title = "排序与筛选", onClose = { sortOpen = false }) {
            T("排序字段", color = FAINT, size = 10.sp, mono = true)
            Spacer(Modifier.height(6.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                for ((k, name) in listOf("name" to "名称", "kind" to "类型", "size" to "大小", "mtime" to "修改时间")) {
                    ChipBtn("$name${if (sortBy == k) (if (sortDesc) " ↓" else " ↑") else ""}", active = sortBy == k) { sortBy = k }
                }
            }
            Spacer(Modifier.height(10.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                ChipBtn("升序", active = !sortDesc) { sortDesc = false }
                ChipBtn("降序", active = sortDesc) { sortDesc = true }
            }
            Spacer(Modifier.height(12.dp))
            T("筛选（类型）", color = FAINT, size = 10.sp, mono = true)
            Spacer(Modifier.height(6.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                for ((k, name) in listOf("all" to "全部", "image" to "图片", "video" to "视频", "document" to "文档")) {
                    ChipBtn(name, active = filter == k) { filter = k }
                }
            }
            Spacer(Modifier.height(12.dp))
            NeonBtn("完成", modifier = Modifier.fillMaxWidth()) { sortOpen = false }
        }
    }
}

fun Modifier.swipeLeftModifier(onSwipeLeft: () -> Unit): Modifier =
    this.pointerInput(onSwipeLeft) {
        var total = 0f
        var fired = false
        detectHorizontalDragGestures(
            onDragStart = { total = 0f; fired = false },
            onHorizontalDrag = { change, dragAmount ->
                total += dragAmount
                if (!fired && total < -56f) {
                    fired = true
                    change.consume()
                    onSwipeLeft()
                }
            },
        )
    }

@Composable
fun GridCard(
    sessionId: Long,
    item: Item,
    selected: Boolean,
    selecting: Boolean,
    onTap: () -> Unit,
    onLong: () -> Unit,
    onSwipeLeft: () -> Unit,
) {
    val ctx = LocalContext.current
    val pal = paletteFor(item.key)
    val bmp by produceState<ImageBitmap?>(initialValue = null, sessionId, item.key, item.size) {
        value = loadImage(ctx, sessionId, item, 360)
    }
    Column(
        Modifier
            .fillMaxWidth()
            .swipeLeftModifier(onSwipeLeft)
            .combinedClickable(onClick = onTap, onLongClick = onLong)
            .clip(RoundedCornerShape(3.dp))
            .background(CARD)
            .border(1.dp, if (selected) PINK else LINE, RoundedCornerShape(3.dp)),
    ) {
        Box(
            Modifier.fillMaxWidth().height(if (item.isDir) 56.dp else 118.dp)
                .background(Brush.linearGradient(pal)),
            contentAlignment = Alignment.Center,
        ) {
            if (bmp != null) {
                Image(bmp!!, contentDescription = null, contentScale = ContentScale.Crop, modifier = Modifier.fillMaxSize())
            } else {
                Box(Modifier.background(Color(0xCCFFFFFF)).padding(horizontal = 6.dp, vertical = 2.dp)) {
                    T(badgeOf(item), color = Color(0xFF061018), size = 10.sp, weight = FontWeight.ExtraBold, mono = true)
                }
            }
            if (selecting && selected) {
                Box(Modifier.align(Alignment.TopEnd).padding(6.dp).size(18.dp).clip(RoundedCornerShape(9.dp)).background(PINK), contentAlignment = Alignment.Center) {
                    T("✓", color = Color.White, size = 10.sp, weight = FontWeight.Bold)
                }
            }
        }
        Column(Modifier.padding(horizontal = 7.dp, vertical = 6.dp)) {
            T(item.name, color = if (selected) Color.White else INK, size = 11.sp, weight = FontWeight.SemiBold, maxLines = 1)
            Spacer(Modifier.height(2.dp))
            T(
                if (item.isDir) "目录 · ${fmtSize(item.size)}" else "${fmtSize(item.size)} · ${fmtTime(item.mtime)}",
                color = FAINT,
                size = 8.sp,
                mono = true,
                maxLines = 1,
            )
        }
    }
}

@Composable
fun ListRow(
    item: Item,
    selected: Boolean,
    onTap: () -> Unit,
    onLong: () -> Unit,
    onSwipeLeft: () -> Unit,
) {
    val pal = paletteFor(item.key)
    Row(
        Modifier
            .fillMaxWidth()
            .swipeLeftModifier(onSwipeLeft)
            .combinedClickable(onClick = onTap, onLongClick = onLong)
            .background(if (selected) PINK.copy(alpha = 0.12f) else Color.Transparent)
            .padding(horizontal = 10.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Box(
            Modifier.size(34.dp).clip(RoundedCornerShape(3.dp))
                .background(if (item.isDir) Brush.linearGradient(listOf(Color(0xFF0B2C38), Color(0xFF1B7E8A))) else Brush.linearGradient(pal)),
            contentAlignment = Alignment.Center,
        ) {
            T(if (item.isDir) "▸" else badgeOf(item), color = if (item.isDir) CYAN else Color(0xFF061018), size = if (item.isDir) 14.sp else 8.sp, weight = FontWeight.Bold, mono = true)
        }
        Spacer(Modifier.width(10.dp))
        Column(Modifier.weight(1f)) {
            T(item.name, color = if (selected) Color.White else INK, size = 12.sp, weight = FontWeight.SemiBold, maxLines = 1)
            Spacer(Modifier.height(2.dp))
            T(
                if (item.isDir) "目录 · ${fmtSize(item.size)}" else "${fmtSize(item.size)} · ${fmtTime(item.mtime)}",
                color = FAINT,
                size = 9.sp,
                mono = true,
                maxLines = 1,
            )
        }
        T(if (selected) "✓" else "›", color = if (selected) PINK else FAINT, size = 13.sp)
    }
}

// ───────── 抽屉 ─────────

@Composable
fun DrawerOverlay(
    sessions: List<SessionInfo>,
    accounts: List<AccountInfo>,
    activeUrl: String,
    onClose: () -> Unit,
    onSelectSession: (SessionInfo) -> Unit,
    onAddAccount: () -> Unit,
    onSavedConnect: (String) -> Unit,
    onClearExported: () -> Unit,
    onOpenSettings: () -> Unit,
    onManageAccount: (AccountInfo) -> Unit = {},
    onDisconnectSession: (SessionInfo) -> Unit = {},
    onOpenMaintenance: () -> Unit = {},
    quotaText: String = "",
) {
    BackHandler { onClose() }
    Box(Modifier.fillMaxSize()) {
        Box(Modifier.fillMaxSize().background(Color(0xB303040A)).clickable { onClose() })
        Column(
            Modifier
                .fillMaxHeight()
                .width(250.dp)
                .background(Color(0xFF0A0D1B))
                .border(1.dp, LINE)
                .clickable(enabled = false) {}
                .padding(vertical = 16.dp, horizontal = 10.dp),
        ) {
            T("// 云上时光", color = CYAN, size = 15.sp, weight = FontWeight.ExtraBold, mono = true, modifier = Modifier.padding(horizontal = 8.dp))
            Spacer(Modifier.height(14.dp))
            T("空间 / 账号", color = FAINT, size = 10.sp, mono = true, modifier = Modifier.padding(horizontal = 8.dp))
            Spacer(Modifier.height(6.dp))
            for (s in sessions) {
                val on = s.url == activeUrl
                Row(
                    Modifier
                        .fillMaxWidth()
                        .padding(vertical = 3.dp)
                        .clip(RoundedCornerShape(2.dp))
                        .background(if (on) PINK.copy(alpha = 0.12f) else Color.Transparent)
                        .border(1.dp, if (on) LINE_PINK else Color.Transparent, RoundedCornerShape(2.dp))
                        .clickable { onSelectSession(s) }
                        .padding(horizontal = 8.dp, vertical = 9.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Box(Modifier.size(10.dp).border(1.5.dp, if (on) Color(0xFFFF8EE8) else SOFT).padding(2.dp)) {
                        Box(Modifier.fillMaxSize().background(if (on) Color(0xFFFF8EE8) else SOFT))
                    }
                    Spacer(Modifier.width(8.dp))
                    T(s.label, color = if (on) Color(0xFFFF8EE8) else SOFT, size = 11.sp, weight = if (on) FontWeight.Bold else FontWeight.Normal, modifier = Modifier.weight(1f), maxLines = 1)
                    T("●", color = CYAN, size = 7.sp)
                    Box(
                        Modifier.padding(start = 6.dp).size(26.dp).clickable {
                            val acc = accounts.firstOrNull { it.url == s.url }
                            if (acc != null) onManageAccount(acc)
                        },
                        contentAlignment = Alignment.Center,
                    ) {
                        T("⋯", color = SOFT, size = 14.sp)
                    }
                }
            }
            if (sessions.any { it.url == activeUrl }) {
                Spacer(Modifier.height(6.dp))
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 8.dp).clip(RoundedCornerShape(2.dp)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable {
                        sessions.firstOrNull { it.url == activeUrl }?.let { onDisconnectSession(it) }
                    }.padding(vertical = 7.dp),
                    horizontalArrangement = Arrangement.Center,
                ) {
                    T("断开当前空间", color = SOFT, size = 10.sp, mono = true)
                }
            }
            if (quotaText.isNotEmpty()) {
                Spacer(Modifier.height(6.dp))
                T(quotaText, color = FAINT, size = 9.sp, mono = true, modifier = Modifier.padding(horizontal = 8.dp))
            }
            val offline = accounts.filter { a -> sessions.none { it.url == a.url } }
            if (offline.isNotEmpty()) {
                Spacer(Modifier.height(6.dp))
                T("未连接", color = FAINT, size = 9.sp, mono = true, modifier = Modifier.padding(horizontal = 8.dp))
                for (a in offline) {
                    Row(
                        Modifier.fillMaxWidth().clickable { onSavedConnect(a.url) }.padding(horizontal = 8.dp, vertical = 7.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        T(a.label, color = SOFT, size = 11.sp, modifier = Modifier.weight(1f), maxLines = 1)
                        T("连接 ›", color = CYAN, size = 9.sp, mono = true)
                    }
                }
            }
            Spacer(Modifier.height(8.dp))
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 8.dp).clip(RoundedCornerShape(2.dp)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable { onAddAccount() }.padding(vertical = 8.dp),
                horizontalArrangement = Arrangement.Center,
            ) {
                T("＋ 添加网盘账号", color = CYAN, size = 11.sp, mono = true)
            }
            Spacer(Modifier.height(8.dp))
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 8.dp).clip(RoundedCornerShape(2.dp)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable { onOpenSettings() }.padding(vertical = 8.dp),
                horizontalArrangement = Arrangement.Center,
            ) {
                T("设置", color = CYAN, size = 11.sp, mono = true)
            }
            Spacer(Modifier.height(8.dp))
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 8.dp).clip(RoundedCornerShape(2.dp)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable { onOpenMaintenance() }.padding(vertical = 8.dp),
                horizontalArrangement = Arrangement.Center,
            ) {
                T("维护与校验", color = CYAN, size = 11.sp, mono = true)
            }
            Spacer(Modifier.height(8.dp))
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 8.dp).clip(RoundedCornerShape(2.dp)).border(1.dp, LINE, RoundedCornerShape(2.dp)).clickable { onClearExported() }.padding(vertical = 8.dp),
                horizontalArrangement = Arrangement.Center,
            ) {
                T("清除已导出文件", color = SOFT, size = 11.sp, mono = true)
            }
            Spacer(Modifier.weight(1f))
            T("SECURE CLOUD DRIVE", color = FAINT, size = 8.sp, mono = true, modifier = Modifier.padding(horizontal = 8.dp))
        }
    }
}

// ───────── 沉浸查看器 ─────────

/** 条目详情内容（列表页与查看器共用）。 */
@Composable
fun ItemDetailInfo(item: Item) {
    T(item.name, color = INK, size = 13.sp, weight = FontWeight.Bold)
    Spacer(Modifier.height(8.dp))
    val kind = when {
        item.isDir -> "目录"
        isImage(item) -> "图片"
        isVideo(item) -> "视频"
        isText(item) -> "文本"
        else -> "文件"
    }
    T("类型：$kind", color = SOFT, size = 11.sp, mono = true)
    T("大小：${fmtSize(item.size)}", color = SOFT, size = 11.sp, mono = true)
    T("修改时间：${fmtTime(item.mtime)}", color = SOFT, size = 11.sp, mono = true)
    T("MIME：${item.mime.ifEmpty { "—" }}", color = SOFT, size = 11.sp, mono = true)
    T("路径：${item.key}", color = SOFT, size = 11.sp, mono = true)
}

fun Context.findActivity(): android.app.Activity? {
    var c: Context = this
    while (c is android.content.ContextWrapper) {
        if (c is android.app.Activity) return c
        c = c.baseContext
    }
    return null
}

/** 查看器全屏/横屏切换：横屏时隐藏系统栏，退出时恢复竖屏与系统栏。 */
fun setViewerFullscreen(ctx: Context, on: Boolean) {
    val act = ctx.findActivity() ?: return
    act.requestedOrientation =
        if (on) ActivityInfo.SCREEN_ORIENTATION_SENSOR_LANDSCAPE else ActivityInfo.SCREEN_ORIENTATION_UNSPECIFIED
    runCatching {
        val controller = WindowCompat.getInsetsController(act.window, act.window.decorView)
        if (on) {
            controller.systemBarsBehavior =
                androidx.core.view.WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            controller.hide(WindowInsetsCompat.Type.systemBars())
        } else {
            controller.show(WindowInsetsCompat.Type.systemBars())
        }
    }
}

@Suppress("DEPRECATION")
fun requestLegacyAudioFocus(am: AudioManager, listener: AudioManager.OnAudioFocusChangeListener) {
    am.requestAudioFocus(listener, AudioManager.STREAM_MUSIC, AudioManager.AUDIOFOCUS_GAIN)
}

@Suppress("DEPRECATION")
fun abandonLegacyAudioFocus(am: AudioManager, listener: AudioManager.OnAudioFocusChangeListener) {
    am.abandonAudioFocus(listener)
}

@UnstableApi
@Composable
fun ViewerOverlay(
    sessionId: Long,
    items: List<Item>,
    startIndex: Int,
    onClose: () -> Unit,
    onAction: (String, Item) -> Unit = { _, _ -> },
) {
    val ctx = LocalContext.current
    var index by remember { mutableIntStateOf(startIndex.coerceIn(0, (items.size - 1).coerceAtLeast(0))) }
    var showInfo by remember { mutableStateOf(false) }
    var landscape by remember { mutableStateOf(false) }
    DisposableEffect(Unit) {
        onDispose { setViewerFullscreen(ctx, false) }
    }
    BackHandler {
        if (landscape) {
            landscape = false
            setViewerFullscreen(ctx, false)
        } else {
            onClose()
        }
    }
    val item = items.getOrNull(index) ?: return
    Box(Modifier.fillMaxSize().background(Color(0xFF03040A)).statusBarsPadding()) {
        Column(Modifier.fillMaxSize()) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Box(Modifier.size(36.dp).clickable { onClose() }, contentAlignment = Alignment.Center) {
                    T("‹", color = INK, size = 24.sp)
                }
                T(item.name, color = INK, size = 12.sp, weight = FontWeight.SemiBold, modifier = Modifier.weight(1f), maxLines = 1)
                T("${index + 1} / ${items.size}", color = FAINT, size = 10.sp, mono = true)
                Box(
                    Modifier.size(36.dp).clickable {
                        landscape = !landscape
                        setViewerFullscreen(ctx, landscape)
                    },
                    contentAlignment = Alignment.Center,
                ) {
                    T(if (landscape) "⤡" else "⛶", color = SOFT, size = 16.sp)
                }
            }
            Box(Modifier.weight(1f).fillMaxWidth(), contentAlignment = Alignment.Center) {
                when {
                    isVideo(item) -> VideoPane(sessionId, item)
                    isImage(item) -> ImagePane(
                        sessionId = sessionId,
                        item = item,
                        onPrev = { if (index > 0) index-- },
                        onNext = { if (index < items.size - 1) index++ },
                    )
                    else -> TextPane(sessionId, item)
                }
            }
            Row(
                Modifier.fillMaxWidth().horizontalScroll(rememberScrollState())
                    .padding(horizontal = 10.dp, vertical = 10.dp),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                ChipBtn("‹ 上一项") { if (index > 0) index-- }
                ChipBtn("导出") { onAction("export", item) }
                ChipBtn("分享") { onAction("share", item) }
                ChipBtn("重命名") { onAction("rename", item) }
                ChipBtn("删除") { onAction("delete", item) }
                ChipBtn("ⓘ 详情") { showInfo = true }
                ChipBtn("下一项 ›") { if (index < items.size - 1) index++ }
            }
        }
    }
    if (showInfo) {
        CyberDialog(title = "详情", onClose = { showInfo = false }) {
            ItemDetailInfo(item)
            Spacer(Modifier.height(12.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                NeonBtn("导出", modifier = Modifier.weight(1f)) { onAction("export", item) }
                NeonBtn("分享", modifier = Modifier.weight(1f)) { onAction("share", item) }
            }
            Spacer(Modifier.height(6.dp))
            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                NeonBtn("重命名", modifier = Modifier.weight(1f)) { onAction("rename", item) }
                NeonBtn("删除", modifier = Modifier.weight(1f)) { onAction("delete", item) }
            }
            Spacer(Modifier.height(6.dp))
            NeonBtn("关闭", modifier = Modifier.fillMaxWidth()) { showInfo = false }
        }
    }
}

/** 文本预览：1 MB 上限、UTF-8 解码，可滚动查看。 */
@Composable
fun TextPane(sessionId: Long, item: Item) {
    var reloadTick by remember(item.key) { mutableIntStateOf(0) }
    val state by produceState<TextState>(initialValue = TextState.Loading, sessionId, item.key, reloadTick) {
        value = loadTextState(sessionId, item)
    }
    when (val s = state) {
        TextState.Loading -> T("正在读取文本…", color = SOFT, size = 11.sp, mono = true)
        is TextState.Error -> Column(horizontalAlignment = Alignment.CenterHorizontally) {
            T(s.message, color = PINK, size = 11.sp, mono = true)
            Spacer(Modifier.height(10.dp))
            ChipBtn("重试") { reloadTick++ }
        }
        is TextState.Loaded -> Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(12.dp),
        ) {
            T(s.text.ifEmpty { "（空文件）" }, color = INK, size = 11.sp, mono = true)
        }
    }
}

@Composable
fun ImagePane(
    sessionId: Long,
    item: Item,
    onPrev: () -> Unit = {},
    onNext: () -> Unit = {},
) {
    val ctx = LocalContext.current
    var reloadTick by remember(item.key) { mutableIntStateOf(0) }
    val pair by produceState<Pair<ImageState, android.graphics.drawable.Drawable?>>(
        initialValue = ImageState.Loading to null,
        sessionId,
        item.key,
        reloadTick,
    ) {
        // GIF 优先用 ImageDecoder 播放动画（Android 9+）；失败再回退首帧位图。
        if (Build.VERSION.SDK_INT >= 28 && extOf(item.name) == "GIF") {
            val d = loadAnimatedGif(sessionId, item)
            if (d != null) {
                value = ImageState.Loading to d
                return@produceState
            }
        }
        value = loadImageState(ctx, sessionId, item, 2048) to null
    }
    val state = pair.first
    val gif = pair.second
    var scale by remember(item.key) { mutableFloatStateOf(1f) }
    var offset by remember(item.key) { mutableStateOf(Offset.Zero) }
    var swipeAccum by remember(item.key) { mutableFloatStateOf(0f) }
    var swipeFired by remember(item.key) { mutableStateOf(false) }
    Box(
        Modifier.fillMaxSize()
            .pointerInput(item.key) {
                detectTapGestures(
                    onDoubleTap = {
                        if (scale > 1f) {
                            scale = 1f
                            offset = Offset.Zero
                        } else {
                            scale = 2.5f
                        }
                    },
                )
            }
            .pointerInput(item.key) {
                detectTransformGestures { _, pan, zoom, _ ->
                    if (scale > 1f || zoom != 1f) {
                        scale = (scale * zoom).coerceIn(1f, 5f)
                        offset = if (scale > 1f) Offset(offset.x + pan.x, offset.y + pan.y) else Offset.Zero
                        swipeAccum = 0f
                    } else if (!swipeFired) {
                        // 未放大时单指横向滑动：切上一张/下一张。
                        swipeAccum += pan.x
                        if (swipeAccum < -110f) {
                            swipeFired = true
                            onNext()
                        } else if (swipeAccum > 110f) {
                            swipeFired = true
                            onPrev()
                        }
                    }
                }
            },
        contentAlignment = Alignment.Center,
    ) {
        if (gif != null) {
            Box(
                Modifier.fillMaxSize().graphicsLayer {
                    scaleX = scale
                    scaleY = scale
                    translationX = offset.x
                    translationY = offset.y
                },
            ) {
                AndroidView(
                    factory = { c ->
                        ImageView(c).apply { scaleType = ImageView.ScaleType.FIT_CENTER }
                    },
                    update = { iv ->
                        iv.setImageDrawable(gif)
                        (gif as? android.graphics.drawable.AnimatedImageDrawable)?.start()
                    },
                    modifier = Modifier.fillMaxSize(),
                )
            }
        } else {
            when (val s = state) {
                ImageState.Loading -> T("正在加载图片…", color = SOFT, size = 11.sp, mono = true)
                is ImageState.Error -> Column(horizontalAlignment = Alignment.CenterHorizontally) {
                    T(s.message, color = PINK, size = 11.sp, mono = true)
                    Spacer(Modifier.height(10.dp))
                    ChipBtn("重试") { reloadTick++ }
                }
                is ImageState.Loaded -> Image(
                    s.bitmap,
                    contentDescription = item.name,
                    contentScale = ContentScale.Fit,
                    modifier = Modifier.fillMaxSize().graphicsLayer {
                        scaleX = scale
                        scaleY = scale
                        translationX = offset.x
                        translationY = offset.y
                    },
                )
            }
        }
    }
}

@UnstableApi
@Composable
fun VideoPane(sessionId: Long, item: Item) {
    val ctx = LocalContext.current
    val appPrefs = remember(ctx) { prefs(ctx) }
    var handle by remember(item.key) { mutableStateOf<Long?>(null) }
    var err by remember(item.key) { mutableStateOf("") }
    var retryTick by remember(item.key) { mutableIntStateOf(0) }
    LaunchedEffect(sessionId, item.key, retryTick) {
        err = ""
        handle = null
        runCatching { apiOpen(sessionId, item.key) }
            .onSuccess { handle = it }
            .onFailure { err = it.message ?: "打开视频失败" }
    }
    val exo = remember(item.key, handle) {
        if (handle == null) null else runCatching { ExoPlayer.Builder(ctx).build() }.getOrNull()
    }
    DisposableEffect(item.key, handle, exo) {
        val h = handle
        val player = exo
        if (player != null && h != null) {
            val uri = Uri.parse("fsc://video/${Uri.encode(item.name)}")
            val factory = object : DataSource.Factory {
                override fun createDataSource(): DataSource = FscDataSource(h, uri)
            }
            val posKey = "video_pos:${item.key}"
            val listener = object : Player.Listener {
                override fun onPlayerError(error: PlaybackException) {
                    err = "播放失败：${error.errorCodeName} ${error.message ?: ""}".trim()
                }

                override fun onPlaybackStateChanged(state: Int) {
                    if (state == Player.STATE_READY) {
                        val dur = player.duration
                        // 上次已看到结尾附近：从头重播。
                        if (dur > 0 && player.currentPosition >= dur - 3000) player.seekTo(0)
                    }
                }
            }
            player.addListener(listener)
            runCatching {
                val source = ProgressiveMediaSource.Factory(factory).createMediaSource(MediaItem.fromUri(uri))
                player.setMediaSource(source)
                val saved = appPrefs.getLong(posKey, 0L)
                if (saved > 1000L) player.seekTo(saved)
                player.prepare()
                player.playWhenReady = true
            }.onFailure { err = it.message ?: "播放器初始化失败" }

            // 音频焦点与耳机拔出暂停。
            val am = ctx.getSystemService(Context.AUDIO_SERVICE) as AudioManager
            val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
                if (change == AudioManager.AUDIOFOCUS_LOSS ||
                    change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT ||
                    change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT_CAN_DUCK
                ) {
                    player.pause()
                }
            }
            val focusReq = if (Build.VERSION.SDK_INT >= 26) {
                AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN)
                    .setAudioAttributes(
                        AudioAttributes.Builder()
                            .setUsage(AudioAttributes.USAGE_MEDIA)
                            .setContentType(AudioAttributes.CONTENT_TYPE_MOVIE)
                            .build()
                    )
                    .setOnAudioFocusChangeListener(focusListener)
                    .build()
            } else null
            runCatching {
                if (Build.VERSION.SDK_INT >= 26) {
                    am.requestAudioFocus(focusReq!!)
                } else {
                    requestLegacyAudioFocus(am, focusListener)
                }
            }
            val noisy = object : BroadcastReceiver() {
                override fun onReceive(c: Context?, i: Intent?) {
                    player.pause()
                }
            }
            runCatching {
                ContextCompat.registerReceiver(
                    ctx,
                    noisy,
                    IntentFilter(AudioManager.ACTION_AUDIO_BECOMING_NOISY),
                    ContextCompat.RECEIVER_NOT_EXPORTED,
                )
            }
            onDispose {
                runCatching { appPrefs.edit().putLong(posKey, player.currentPosition).apply() }
                runCatching { ctx.unregisterReceiver(noisy) }
                runCatching {
                    if (Build.VERSION.SDK_INT >= 26) {
                        am.abandonAudioFocusRequest(focusReq!!)
                    } else {
                        abandonLegacyAudioFocus(am, focusListener)
                    }
                }
                player.removeListener(listener)
                player.release()
                if (h != null) {
                    Thread { runCatching { Native.data("close", JSONObject().put("handle", h)) } }.start()
                }
            }
        } else {
            onDispose { }
        }
    }
    if (err.isNotEmpty()) {
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            T(err, color = PINK, size = 11.sp, mono = true)
            Spacer(Modifier.height(10.dp))
            ChipBtn("重试") { retryTick++ }
        }
    } else if (exo != null) {
        AndroidView(
            factory = { c ->
                PlayerView(c).apply {
                    player = exo
                    useController = true
                }
            },
            modifier = Modifier.fillMaxSize(),
        )
    } else {
        T("正在打开视频…", color = SOFT, size = 11.sp, mono = true)
    }
}
