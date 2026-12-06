package com.vesper.app

import android.os.Bundle
import android.os.Handler
import android.os.Looper
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import com.vesper.app.grid.GridScreen
import com.vesper.app.grid.ThumbStore
import com.vesper.app.imaging.AndroidThumbDecoder
import com.vesper.app.media.MediaPermissions
import com.vesper.app.media.MediaStoreScanner
import com.vesper.core.layout.ThumbBuckets
import com.vesper.core.layout.ThumbPurpose
import com.vesper.core.model.ScanRequest
import com.vesper.core.model.SessionId
import com.vesper.data.thumbnail.ThumbRequest
import com.vesper.data.thumbnail.ThumbnailScheduler
import com.vesper.feature.grid.GridState
import java.io.File
import java.util.concurrent.Executors

/**
 * 首屏接线：权限 → 扫描 → 合并 → 网格。
 *
 * ⚠️ 骨架代码：**未编译、未真机**。本机要验证的点在文件末尾。
 *
 * 线程模型故意用最笨的写法，让"哪段在哪个线程"一眼可见：
 *  - 扫描：单线程执行器；
 *  - 解码：`ThumbnailScheduler` 自己的 worker 循环（4 个），UI 不参与；
 *  - 状态更新：调度器回调 → main Handler → Compose state（`tick`）。
 * 生产应换成 `viewModelScope + callbackFlow`，语义不变。
 */
class MainActivity : ComponentActivity() {

    private val session = SessionId(1)
    private val state = GridState()
    private val scheduler = ThumbnailScheduler()
    private val main = Handler(Looper.getMainLooper())
    private val scanExecutor = Executors.newSingleThreadExecutor()

    private lateinit var scanner: MediaStoreScanner
    private lateinit var decoder: AndroidThumbDecoder
    private lateinit var thumbStore: ThumbStore

    /** 列表变化的信号：GridState 不是 Compose 状态，靠这个 int 触发重组。 */
    private var tick by mutableIntStateOf(0)

    private var permissionHint by mutableStateOf<String?>(null)

    private val permissionLauncher = registerForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions(),
    ) { grants ->
        if (grants.values.all { it }) {
            permissionHint = null
            startScan()
        } else {
            permissionHint = "需要媒体访问权限才能列出照片与视频"
        }
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        scanner = MediaStoreScanner(this)
        decoder = AndroidThumbDecoder(this, File(cacheDir, "thumbs"))
        thumbStore = ThumbStore(scheduler) { entry ->
            val edge = ThumbBuckets.forBox(
                boxWidthDip = DEFAULT_CELL_SIZE,
                boxHeightDip = DEFAULT_CELL_SIZE,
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

        setContent {
            // 读取 tick 即订阅：扫描批次到达后自增，网格随之重组。
            val refresh = tick

            MaterialTheme {
                Surface(modifier = Modifier.fillMaxSize()) {
                    GridScreen(
                        state = state,
                        thumbStore = thumbStore,
                        cellSize = DEFAULT_CELL_SIZE,
                        refreshToken = refresh,
                        onOpen = { /* TODO(M4): 灯箱 */ },
                    )

                    // 空态/引导交给 UI，扫描本身不抛给界面。
                    permissionHint?.let { hint ->
                        Text(text = hint, modifier = Modifier.fillMaxSize())
                    }
                }
            }
        }

        if (MediaPermissions.hasFullAccess(this)) {
            startScan()
        } else {
            permissionLauncher.launch(MediaPermissions.required())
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

    private fun startScan() {
        // 骨架先扫全部图片/视频（空前缀）；接 SAF 后这里会追加用户选的树。
        val request = ScanRequest(
            session = session,
            roots = listOf(""),
            recurseSubdirectories = true,
            includeNonMedia = false,
        )

        scanExecutor.execute {
            scanner.scan(request) { batch ->
                main.post {
                    if (state.acceptBatch(batch)) {
                        tick++
                    }
                }
                true
            }
        }
    }

    override fun onDestroy() {
        super.onDestroy()
        scanExecutor.shutdownNow()
        thumbStore.clear()
    }

    private companion object {
        const val DEFAULT_CELL_SIZE = 170.0
    }

    // ⚠️ 本机需验证：
    // 1) 权限通过后首屏是否出现卡片；若一直"已载入 0 项"，先看 `MediaPermissions.hasFullAccess`
    //    与 `MediaStoreScanner` 的 RELATIVE_PATH 过滤（空串时应不过滤）。
    // 2) 4 个 worker 用 `Thread.sleep` 轮询 drain，空闲时各唤醒一次/16ms——生产要换成阻塞队列，
    //    否则待机耗电会难看。
    // 3) 权限被拒只有一行文字，没有"去设置"入口。
    // 4) 扫描根写死空串，没有目录选择、没有持久化 SAF 授权（重启后树 URI 会失效）。
    // 5) 退出时只 shutdownNow 扫描线程，worker 线程靠 interrupt 退出——本骨架没有显式 stop，
    //    进程被杀时才回收。
}