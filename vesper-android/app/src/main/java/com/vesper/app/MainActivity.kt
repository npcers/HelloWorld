package com.vesper.app

import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.core.content.ContextCompat
import com.vesper.app.grid.AccessState
import com.vesper.app.grid.GridActions
import com.vesper.app.grid.GridScreen
import com.vesper.app.grid.GridUiState
import com.vesper.app.grid.ThumbStore
import com.vesper.app.imaging.AndroidThumbDecoder
import com.vesper.app.media.MediaPermissions
import com.vesper.app.media.MediaStoreScanner
import com.vesper.app.media.ScanRoots
import com.vesper.core.layout.ThumbBuckets
import com.vesper.core.layout.ThumbPurpose
import com.vesper.core.model.ScanRequest
import com.vesper.core.model.SessionId
import com.vesper.data.thumbnail.ThumbRequest
import com.vesper.data.thumbnail.ThumbnailScheduler
import com.vesper.feature.grid.GridState
import java.io.File
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * 首屏接线：权限 → 扫描 → 合并 → 网格，外加目录选择与操作栏。
 *
 * 线程模型故意用最笨的写法，让"哪段在哪个线程"一眼可见：
 *  - 扫描：单线程执行器（每次扫描换新会话，旧的直接 shutdownNow）；
 *  - 解码：`ThumbnailScheduler` 自己的 worker 循环（4 个），UI 不参与；
 *  - 状态更新：一律 post 到 main —— `GridState` 不是线程安全的，**必须在主线程改**。
 *
 * ⚠️ 上一版有两个已真机确认的缺陷，本版修复：
 *  ① `startScan()` 从未调用 `state.begin(session)`，而 `ScanMerger.accept()` 在
 *    `session == null` 时把批次当"过期会话"整批丢弃 → 无论扫到多少照片，恒显示 0 项；
 *  ② 界面只有一行计数，没有 TopAppBar、没有菜单、没有空态引导。
 */
class MainActivity : ComponentActivity() {

    private val state = GridState()
    private val scheduler = ThumbnailScheduler()
    private val main = Handler(Looper.getMainLooper())

    /** 会话号。**必须是 Long**：`SessionId` 的构造参数是 Long，`Int` 变量不能隐式提升。 */
    private var sessionSeq = 0L
    private var scanExecutor: ExecutorService? = null

    private lateinit var scanner: MediaStoreScanner
    private lateinit var decoder: AndroidThumbDecoder
    private lateinit var thumbStore: ThumbStore
    private lateinit var roots: ScanRoots

    /** 列表变化的信号：GridState 不是 Compose 状态，靠这个 int 触发重组。 */
    private var tick by mutableIntStateOf(0)
    private var ui by mutableStateOf(GridUiState())

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { _ ->
        val access = currentAccess()
        ui = ui.copy(
            access = access,
            hint = if (access == AccessState.Denied) "系统拒绝了媒体权限，列表会是空的" else null,
        )
        if (access != AccessState.Denied) startScan() else tick++
    }

    private val folderLauncher = registerForActivityResult(
        ActivityResultContracts.OpenDocumentTree(),
    ) { tree: Uri? ->
        if (tree == null) return@registerForActivityResult

        // 持久化授权失败（部分 provider 不支持）时**不要**记住这个树：
        // 重启后读不了，表现出来就是"选了目录却永远是空的"。
        val persisted = runCatching {
            contentResolver.takePersistableUriPermission(
                tree,
                Intent.FLAG_GRANT_READ_URI_PERMISSION,
            )
        }.isSuccess

        if (!persisted) {
            ui = ui.copy(hint = "这个目录不允许长期授权，重启后需要重新选择")
        }
        roots.add(tree.toString())
        ui = ui.copy(folders = roots.labels())
        startScan()
    }

    private val gridActions by lazy {
        GridActions(
            pickFolder = { folderLauncher.launch(null) },
            useAllMedia = { useAllMedia() },
            rescan = { startScan() },
            requestPermission = { permissionLauncher.launch(MediaPermissions.required()) },
            openSettings = { openAppSettings() },
            stateChanged = { tick++ },
        )
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        roots = ScanRoots(this)
        scanner = MediaStoreScanner(this)
        decoder = AndroidThumbDecoder(this, File(cacheDir, "thumbs"))
        thumbStore = ThumbStore(scheduler) { entry ->
            val edge = ThumbBuckets.forBox(
                boxWidthDip = CELL_SIZE,
                boxHeightDip = CELL_SIZE,
                dpiScale = resources.displayMetrics.density.toDouble(),
                sourceWidth = entry.pixelWidth ?: 1,
                sourceHeight = entry.pixelHeight ?: 1,
            )
            ThumbRequest(
                assetId = entry.id.toString(),
                sourcePath = entry.path,
                sourceIdentity = entry.path,
                stamp = entry.stamp,
                purpose = ThumbPurpose.GRID,
                edge = edge,
                sourceWidth = entry.pixelWidth,
                sourceHeight = entry.pixelHeight,
            )
        }

        startWorkers()

        ui = ui.copy(access = currentAccess(), folders = roots.labels())

        setContent {
            // 读取 tick 与 ui 即订阅：扫描批次到达 / 状态切换后自增或替换，界面随之重组。
            val refresh = tick
            val snapshot = ui

            MaterialTheme {
                Surface(modifier = Modifier.fillMaxSize()) {
                    GridScreen(
                        state = state,
                        thumbStore = thumbStore,
                        cellSize = CELL_SIZE,
                        refreshToken = refresh,
                        ui = snapshot,
                        actions = gridActions,
                        onOpen = { /* TODO(M4): 灯箱 */ },
                    )
                }
            }

            // 首帧之后再动权限/扫描：onCreate 里直接 launch 会在 Activity 尚未
            // STARTED 时排队，行为依赖版本，放到 LaunchedEffect 里最稳。
            LaunchedEffect(Unit) {
                val access = currentAccess()
                ui = ui.copy(access = access)
                if (access == AccessState.Full || access == AccessState.Partial) {
                    startScan()
                } else {
                    permissionLauncher.launch(MediaPermissions.required())
                }
            }
        }
    }

    /** 4 个 worker 循环：谁先解、要不要退让，全由调度器决定。 */
    private fun startWorkers() {
        repeat(scheduler.concurrency) {
            Thread {
                while (!Thread.currentThread().isInterrupted) {
                    when (scheduler.drainOnce(decoder).kind) {
                        ThumbnailScheduler.DrainKind.IDLE -> Thread.sleep(16)
                        ThumbnailScheduler.DrainKind.BUSY -> Thread.sleep(8)
                        ThumbnailScheduler.DrainKind.DEFERRED -> Thread.sleep(8)
                        else -> Unit
                    }
                }
            }.apply { isDaemon = true }.start()
        }
    }

    /**
     * 权限三态。**不要用 `isPartialAccess` 反推 Full**：Android 14 的"部分照片"会把
     * READ_MEDIA_IMAGES 也算作 granted，`hasFullAccess` 会返回 true，两者互相矛盾。
     */
    private fun currentAccess(): AccessState {
        if (MediaPermissions.hasFullAccess(this)) return AccessState.Full
        val userSelected = Build.VERSION.SDK_INT >= 34 &&
            ContextCompat.checkSelfPermission(
                this,
                Manifest.permission.READ_MEDIA_VISUAL_USER_SELECTED,
            ) == PackageManager.PERMISSION_GRANTED
        return if (userSelected) AccessState.Partial else AccessState.Denied
    }

    /**
     * 开始一次扫描。
     *
     * 三条必须一起做的动作，缺一条就会出现"扫了但界面不动"：
     *  ① 换新 `SessionId` —— 旧会话在途的批次会被 `ScanMerger` 当过期丢弃（这正是刷新语义）；
     *  ② `state.begin(...)` —— **不 begin 就永远 0 项**（上一版的 bug 就在这里）；
     *  ③ `state.rebuild()` —— begin 只清合并器，`visible` 还留着上一次的列表。
     */
    private fun startScan() {
        scanExecutor?.shutdownNow()
        val executor = Executors.newSingleThreadExecutor()
        scanExecutor = executor

        val session = SessionId(++sessionSeq)
        state.begin(session, append = false)
        state.rebuild()
        tick++

        val selected = roots.uris()
        // 选了目录就只扫目录：同时扫"全部媒体"会和 SAF 树里的同一批文件重复，
        // 而替换模式（append=false）**不去重**，列表里会出现两份。
        val scanRoots = if (selected.isEmpty()) listOf("") else selected

        ui = ui.copy(scanning = true, hint = null, folders = roots.labels())

        val request = ScanRequest(
            session = session,
            roots = scanRoots,
            recurseSubdirectories = true,
            includeNonMedia = false,
        )

        executor.execute {
            val result = runCatching {
                scanner.scan(request) { batch ->
                    val isFinal = batch.isFinal
                    main.post {
                        val changed = state.acceptBatch(batch)
                        if (isFinal) {
                            val empty = state.totalCount == 0
                            ui = ui.copy(scanning = false)
                            if (empty && ui.access == AccessState.Full) {
                                ui = ui.copy(hint = "没有找到照片或视频")
                            }
                            tick++
                        } else if (changed) {
                            tick++
                        }
                    }
                    true
                }
            }

            result.exceptionOrNull()?.let { error ->
                main.post {
                    ui = ui.copy(
                        scanning = false,
                        hint = "扫描失败：${error.message ?: error.javaClass.simpleName}",
                    )
                    tick++
                }
            }
        }
    }

    private fun useAllMedia() {
        roots.clear()
        ui = ui.copy(folders = emptyList())
        startScan()
    }

    private fun openAppSettings() {
        val intent = Intent(
            Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
            Uri.fromParts("package", packageName, null),
        )
        runCatching { startActivity(intent) }
    }

    override fun onDestroy() {
        super.onDestroy()
        scanExecutor?.shutdownNow()
        thumbStore.clear()
    }

    private companion object {
        const val CELL_SIZE = 170.0
    }
}