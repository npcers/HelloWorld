@file:OptIn(androidx.compose.foundation.ExperimentalFoundationApi::class)

package com.fsc.android

import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.net.Uri
import android.provider.OpenableColumns
import android.os.Bundle
import android.os.Environment
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectHorizontalDragGestures
import androidx.compose.foundation.gestures.detectTransformGestures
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
import androidx.media3.common.MediaItem
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DataSource
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import androidx.media3.ui.PlayerView
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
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
data class AccountInfo(val channel: String, val url: String, val label: String, val connected: Boolean)
data class Item(
    val key: String,
    val name: String,
    val kind: String,
    val size: Long,
    val mtime: Long,
    val mime: String,
) {
    val isDir: Boolean get() = kind == "dir"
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

suspend fun loadImage(session: Long, item: Item, maxDim: Int): ImageBitmap? {
    if (item.isDir || item.size <= 0 || item.size > 40L * 1024 * 1024) return null
    if (!isImage(item)) return null
    return withContext(Dispatchers.IO) {
        runCatching {
            val h = Native.data("open", JSONObject().put("session", session).put("key", item.key)) as JSONObject
            val handle = h.getLong("handle")
            try {
                decodeSampled(readAllPlain(handle, item.size.toInt()), maxDim)?.asImageBitmap()
            } finally {
                runCatching { Native.data("close", JSONObject().put("handle", handle)) }
            }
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

fun uniqueDest(dir: File, name: String): File {
    var f = File(dir, name)
    if (!f.exists()) return f
    val dot = name.lastIndexOf('.')
    val stem = if (dot > 0) name.substring(0, dot) else name
    val ext = if (dot > 0) name.substring(dot) else ""
    var i = 2
    while (f.exists()) {
        f = File(dir, "$stem（$i）$ext")
        i++
    }
    return f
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
    Box(
        modifier
            .height(38.dp)
            .clip(RoundedCornerShape(2.dp))
            .background(Color(0xFF070912))
            .border(1.dp, LINE, RoundedCornerShape(2.dp))
            .padding(horizontal = 10.dp),
        contentAlignment = Alignment.CenterStart,
    ) {
        BasicTextField(
            value = value,
            onValueChange = onValue,
            singleLine = true,
            textStyle = TextStyle(color = INK, fontSize = 12.sp, fontFamily = MONO),
            visualTransformation = if (password) PasswordVisualTransformation() else VisualTransformation.None,
            modifier = Modifier.fillMaxWidth(),
            decorationBox = { inner ->
                Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.CenterStart) {
                    if (value.isEmpty()) T(placeholder, color = FAINT, size = 11.sp, mono = true)
                    inner()
                }
            },
        )
    }
}

@Composable
fun CyberDialog(title: String, onClose: () -> Unit, content: @Composable ColumnScope.() -> Unit) {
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

fun toast(ctx: android.content.Context, msg: String) {
    Toast.makeText(ctx, msg, Toast.LENGTH_SHORT).show()
}

// ───────── Activity ─────────

class MainActivity : ComponentActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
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
    var bootError by remember { mutableStateOf("") }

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
            newAccounts.add(AccountInfo(o.optString("channel"), o.optString("url"), o.optString("label"), o.optBoolean("connected")))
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
        refreshAccounts()
        return res
    }

    suspend fun authLoop(channel: String, op: String, params: JSONObject, onMessage: (String) -> Unit): JSONObject {
        var reply = apiIO("auth", JSONObject().put("channel", channel).put("op", op).put("params", params)) as JSONObject
        var step = 0
        while (reply.optString("status") == "need_webview" && step < 4) {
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
        while (reply.optString("status") == "need_webview" && step < 4) {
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
            }
            refreshAccounts()
            if (sessions.isEmpty()) showConnect = true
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
                    scope.launch {
                        setBusy(true)
                        setStatus("")
                        try {
                            doWebAuth(channel) { msg -> setStatus(msg) }
                        } catch (e: Throwable) {
                            setStatus("登录失败：${e.message}")
                        } finally {
                            setBusy(false)
                        }
                    }
                },
                onSmsSend = { channel, phone, setStatus, setBusy ->
                    scope.launch {
                        setBusy(true)
                        setStatus("")
                        try {
                            val r = authLoop(channel, "sms_send", JSONObject().put("phone", phone)) { msg -> setStatus(msg) }
                            setStatus(r.optString("message").ifEmpty { "验证码已发送，请查收短信" })
                        } catch (e: Throwable) {
                            setStatus("发送验证码失败：${e.message}")
                        } finally {
                            setBusy(false)
                        }
                    }
                },
                onSmsLogin = { channel, phone, code, setStatus, setBusy ->
                    scope.launch {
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
                        } catch (e: Throwable) {
                            setStatus("登录失败：${e.message}")
                        } finally {
                            setBusy(false)
                        }
                    }
                },
                onFormLogin = { channel, username, password, setStatus, setBusy ->
                    scope.launch {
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
                        } catch (e: Throwable) {
                            setStatus("登录失败：${e.message}")
                        } finally {
                            setBusy(false)
                        }
                    }
                },
                onBaiduAuth = { a, b, c, onQr, setBusy ->
                    scope.launch {
                        setBusy(true)
                        try {
                            doBaidu(a, b, c) { msg, bmp -> onQr(msg, bmp) }
                        } catch (e: Throwable) {
                            onQr("登录失败：${e.message}", null)
                        } finally {
                            setBusy(false)
                        }
                    }
                },
            )
        } else {
            val sid = activeSession ?: return@Box
            BrowseScreen(
                sessionId = sid,
                label = activeLabel,
                onMenu = { drawerOpen = true },
                onOpenViewer = { list, idx ->
                    viewerItems = list
                    viewerIndex = idx
                },
            )
            if (drawerOpen) {
                DrawerOverlay(
                    sessions = sessions,
                    accounts = accounts,
                    activeUrl = sessions.firstOrNull { it.session == sid }?.url ?: "",
                    onClose = { drawerOpen = false },
                    onSelectSession = { s ->
                        activeSession = s.session
                        activeLabel = s.label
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
                                refreshAccounts()
                                toast(ctx, "已连接：${res.optString("label")}")
                            } catch (e: Throwable) {
                                toast(ctx, "连接失败：${e.message}")
                            }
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
            )
        }
    }
}

suspend fun doConnectSaved(url: String): JSONObject {
    return apiIO("connect_saved", JSONObject().put("url", url)) as JSONObject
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
) {
    var selected by remember { mutableStateOf(channels.firstOrNull()?.id ?: "webdav") }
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
                    selected = ch.id
                    status = ""
                    qrBitmap = null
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
                                if (busy) "…" else "获取验证码",
                                enabled = !busy && smsPhone.isNotBlank(),
                            ) {
                                status = ""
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
        if (accounts.isNotEmpty()) {
            Spacer(Modifier.height(16.dp))
            T("已保存账号（点击直接连接）", color = FAINT, size = 10.sp, mono = true)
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
    onMenu: () -> Unit,
    onOpenViewer: (List<Item>, Int) -> Unit,
) {
    val ctx = LocalContext.current
    var path by remember(sessionId) { mutableStateOf("/") }
    var trail by remember(sessionId) { mutableStateOf(listOf("/" to "云上时光")) }
    var items by remember(sessionId) { mutableStateOf<List<Item>>(emptyList()) }
    var loading by remember(sessionId) { mutableStateOf(true) }
    var error by remember(sessionId) { mutableStateOf("") }
    var reloadTick by remember { mutableIntStateOf(0) }
    var viewMode by remember { mutableStateOf("grid") }
    var filter by remember { mutableStateOf("all") }
    var query by remember { mutableStateOf("") }
    var searching by remember { mutableStateOf(false) }
    var sortBy by remember { mutableStateOf("name") }
    var sortDesc by remember { mutableStateOf(false) }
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
    val scope = rememberCoroutineScope()
    val pickLauncher = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) {
            scope.launch {
                busy = true
                busyText = "正在读取文件…"
                val tmp = File(ctx.cacheDir, "fsc-upload-${System.currentTimeMillis()}.tmp")
                try {
                    val name = queryDisplayName(ctx, uri) ?: "file_${System.currentTimeMillis()}"
                    val mime = ctx.contentResolver.getType(uri) ?: ""
                    withContext(Dispatchers.IO) {
                        val input = ctx.contentResolver.openInputStream(uri) ?: throw RuntimeException("无法读取所选文件")
                        input.use { i -> tmp.outputStream().use { o -> i.copyTo(o) } }
                    }
                    busyText = "正在加密上传：$name …"
                    withContext(Dispatchers.IO) {
                        Native.data(
                            "upload",
                            JSONObject()
                                .put("session", sessionId)
                                .put("dir", path)
                                .put("localPath", tmp.absolutePath)
                                .put("name", name)
                                .put("mime", mime),
                        )
                    }
                    reloadTick++
                    toast(ctx, "已上传：$name")
                } catch (e: Throwable) {
                    toast(ctx, "上传失败：${e.message}")
                } finally {
                    runCatching { tmp.delete() }
                    busy = false
                }
            }
        }
    }

    fun exportSelected() {
        val targets = visible.filter { selected.contains(it.key) }
        if (targets.isEmpty()) return
        scope.launch {
            busy = true
            busyText = "正在解密导出…"
            try {
                val dir = File(ctx.getExternalFilesDir(Environment.DIRECTORY_DOWNLOADS), "").apply { mkdirs() }
                var okCount = 0
                for (item in targets) {
                    if (item.isDir) {
                        toast(ctx, "暂不支持导出目录：${item.name}（Phase C 后续）")
                        continue
                    }
                    val dest = uniqueDest(dir, item.name)
                    withContext(Dispatchers.IO) {
                        Native.data(
                            "export",
                            JSONObject().put("session", sessionId).put("key", item.key).put("dest", dest.absolutePath),
                        )
                    }
                    okCount++
                }
                if (okCount > 0) toast(ctx, "已导出 $okCount 个文件到：${dir.absolutePath}")
                selecting = false
                rangeMode = false
                anchorIndex = -1
                selected = emptySet()
            } catch (e: Throwable) {
                toast(ctx, "导出失败：${e.message}")
            } finally {
                busy = false
            }
        }
    }

    fun resetSelection() {
        selecting = false
        rangeMode = false
        anchorIndex = -1
        selected = emptySet()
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
    LaunchedEffect(sessionId, path) { resetSelection() }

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
            } else if (isImage(item) || isVideo(item)) {
                val media = visible.filter { isImage(it) || isVideo(it) }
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
                T(trail.joinToString(" / ") { it.second }, color = FAINT, size = 9.sp, mono = true, maxLines = 1)
            }
            Box(Modifier.size(36.dp).clickable { dialog = "add" }, contentAlignment = Alignment.Center) {
                T("＋", color = CYAN, size = 20.sp)
            }
            Box(Modifier.size(36.dp).clickable { reloadTick++ }, contentAlignment = Alignment.Center) {
                T("⟳", color = if (loading) CYAN else SOFT, size = 16.sp)
            }
        }
        if (selecting) {
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                T("已选 ${selected.size} 项", color = INK, size = 12.sp, weight = FontWeight.Bold, modifier = Modifier.weight(1f))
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
                Box(Modifier.padding(horizontal = 10.dp, vertical = 4.dp)) {
                    CyberInput(query, { query = it }, "搜索当前目录…", Modifier.fillMaxWidth())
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
                if (trail.size > 1) {
                    val names = listOf("all" to "全部", "image" to "图片", "video" to "视频", "document" to "文档")
                    for (f in names) {
                        if (f.first == "all" || filter == f.first) {
                            ChipBtn(f.second, active = filter == f.first) { filter = f.first }
                        }
                    }
                }
            }
        }
        Box(Modifier.weight(1f).fillMaxWidth()) {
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
                    columns = GridCells.Fixed(2),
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
    if (dialog == "add") {
        CyberDialog(title = "添加", onClose = { dialog = "" }) {
            NeonBtn("新建目录", modifier = Modifier.fillMaxWidth()) {
                nameInput = ""
                dialog = "newdir"
            }
            Spacer(Modifier.height(8.dp))
            NeonBtn("上传文件（加密上传）", modifier = Modifier.fillMaxWidth()) {
                dialog = ""
                pickLauncher.launch(arrayOf("*/*"))
            }
            Spacer(Modifier.height(8.dp))
            T("上传文件：系统文件选择器选一个文件 → 本地加密成密文分片 → 上传并更新目录索引。", color = FAINT, size = 10.sp)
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
                    busy = true
                    busyText = "正在删除…"
                    try {
                        val arr = JSONArray()
                        for (k in keys) arr.put(k.key)
                        withContext(Dispatchers.IO) {
                            Native.data("delete", JSONObject().put("session", sessionId).put("keys", arr))
                        }
                        resetSelection()
                        reloadTick++
                        toast(ctx, "已删除 ${keys.size} 个条目")
                    } catch (e: Throwable) {
                        toast(ctx, "删除失败：${e.message}")
                        reloadTick++
                    } finally {
                        busy = false
                    }
                }
            }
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
    val pal = paletteFor(item.key)
    val bmp by produceState<ImageBitmap?>(initialValue = null, sessionId, item.key, item.size) {
        value = loadImage(sessionId, item, 360)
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
) {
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
                }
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
            Spacer(Modifier.weight(1f))
            T("SECURE CLOUD DRIVE", color = FAINT, size = 8.sp, mono = true, modifier = Modifier.padding(horizontal = 8.dp))
        }
    }
}

// ───────── 沉浸查看器 ─────────

@UnstableApi
@Composable
fun ViewerOverlay(
    sessionId: Long,
    items: List<Item>,
    startIndex: Int,
    onClose: () -> Unit,
) {
    var index by remember { mutableIntStateOf(startIndex.coerceIn(0, (items.size - 1).coerceAtLeast(0))) }
    var showInfo by remember { mutableStateOf(false) }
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
            }
            Box(Modifier.weight(1f).fillMaxWidth(), contentAlignment = Alignment.Center) {
                if (isVideo(item)) VideoPane(sessionId, item) else ImagePane(sessionId, item)
            }
            Row(
                Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 10.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically,
            ) {
                ChipBtn("‹ 上一项") { if (index > 0) index-- }
                ChipBtn("ⓘ 详情") { showInfo = true }
                ChipBtn("下一项 ›") { if (index < items.size - 1) index++ }
            }
        }
    }
    if (showInfo) {
        CyberDialog(title = "详情", onClose = { showInfo = false }) {
            T(item.name, color = INK, size = 13.sp, weight = FontWeight.Bold)
            Spacer(Modifier.height(8.dp))
            T("类型：${if (isVideo(item)) "视频" else "图片"}", color = SOFT, size = 11.sp, mono = true)
            T("大小：${fmtSize(item.size)}", color = SOFT, size = 11.sp, mono = true)
            T("修改时间：${fmtTime(item.mtime)}", color = SOFT, size = 11.sp, mono = true)
            T("MIME：${item.mime.ifEmpty { "—" }}", color = SOFT, size = 11.sp, mono = true)
            Spacer(Modifier.height(10.dp))
            T("导出 / 重命名 / 删除将在 Phase C 接入", color = FAINT, size = 10.sp, mono = true)
            Spacer(Modifier.height(12.dp))
            NeonBtn("关闭", modifier = Modifier.fillMaxWidth()) { showInfo = false }
        }
    }
}

@Composable
fun ImagePane(sessionId: Long, item: Item) {
    val bmp by produceState<ImageBitmap?>(initialValue = null, sessionId, item.key) {
        value = loadImage(sessionId, item, 2048)
    }
    var scale by remember(item.key) { mutableFloatStateOf(1f) }
    var offset by remember(item.key) { mutableStateOf(Offset.Zero) }
    Box(
        Modifier.fillMaxSize().pointerInput(item.key) {
            detectTransformGestures { _, pan, zoom, _ ->
                scale = (scale * zoom).coerceIn(1f, 5f)
                offset = if (scale > 1f) Offset(offset.x + pan.x, offset.y + pan.y) else Offset.Zero
            }
        },
        contentAlignment = Alignment.Center,
    ) {
        if (bmp == null) {
            T("正在加载图片…", color = SOFT, size = 11.sp, mono = true)
        } else {
            Image(
                bmp!!,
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

@UnstableApi
@Composable
fun VideoPane(sessionId: Long, item: Item) {
    val ctx = LocalContext.current
    var handle by remember(item.key) { mutableStateOf<Long?>(null) }
    var err by remember(item.key) { mutableStateOf("") }
    LaunchedEffect(sessionId, item.key) {
        runCatching { apiOpen(sessionId, item.key) }
            .onSuccess { handle = it }
            .onFailure { err = it.message ?: "打开视频失败" }
    }
    val exo = remember(item.key, handle) {
        if (handle == null) null else runCatching { ExoPlayer.Builder(ctx).build() }.getOrNull()
    }
    DisposableEffect(item.key, handle, exo) {
        val h = handle
        if (exo != null && h != null) {
            val uri = Uri.parse("fsc://video/${Uri.encode(item.name)}")
            val factory = object : DataSource.Factory {
                override fun createDataSource(): DataSource = FscDataSource(h, uri)
            }
            runCatching {
                val source = ProgressiveMediaSource.Factory(factory).createMediaSource(MediaItem.fromUri(uri))
                exo.setMediaSource(source)
                exo.prepare()
                exo.playWhenReady = true
            }.onFailure { err = it.message ?: "播放器初始化失败" }
        }
        onDispose {
            exo?.release()
            if (h != null) {
                Thread { runCatching { Native.data("close", JSONObject().put("handle", h)) } }.start()
            }
        }
    }
    if (exo != null) {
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
        T(if (err.isNotEmpty()) err else "正在打开视频…", color = if (err.isNotEmpty()) PINK else SOFT, size = 11.sp, mono = true)
    }
}
