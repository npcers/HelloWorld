package com.vesper.app.grid

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TopAppBar
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.vesper.core.layout.FlowLayout
import com.vesper.core.layout.FlowRow
import com.vesper.core.model.AssetEntry
import com.vesper.core.model.SortField
import com.vesper.feature.grid.GridState

/**
 * 权限状态。UI 只按这三态决定"给什么主按钮"，不在界面里重算版本矩阵。
 */
enum class AccessState {
    /** 还没检查过（首帧的一瞬）。 */
    Unknown,

    /** 能列出全部媒体。 */
    Full,

    /** Android 14 "部分照片"：只有用户选中的那几张可见。 */
    Partial,

    /** 没有权限。 */
    Denied,
}

/**
 * 首屏除列表之外的所有状态。
 *
 * 与 [GridState] 分工：本类只描述"能不能扫、扫到哪一步、扫的是哪儿"，
 * [GridState] 描述"已经载入了什么"。两者分开是因为后者是可在纯 JVM 上单测的逻辑，
 * 前者只依赖 Android 权限与系统选择器。
 */
data class GridUiState(
    val scanning: Boolean = false,
    val access: AccessState = AccessState.Unknown,
    val folders: List<String> = emptyList(),
    val hint: String? = null,
)

/** 首屏向外发的动作，避免 Composable 参数爆炸。 */
data class GridActions(
    val pickFolder: () -> Unit = {},
    val useAllMedia: () -> Unit = {},
    val rescan: () -> Unit = {},
    val requestPermission: () -> Unit = {},
    val openSettings: () -> Unit = {},
    /** 纯逻辑层的状态变了（排序/全选），通知宿主持久化并触发重组。 */
    val stateChanged: () -> Unit = {},
)

/**
 * 网格首屏：顶部操作栏 + 状态行 + （空态 | 网格）。
 *
 * ⚠️ 本轮才第一次真机验证，以下为已确认行为：
 *  - 顶部 `⋮` 是**唯一入口**，里面放选择文件夹、全部媒体、重新扫描、排序、选择操作、权限引导；
 *  - 列表为空时不再是一片空白，而是给出"为什么空 + 一个能点的按钮"；
 *  - 空列表的三种成因（无权限 / 只授权部分 / 真的没有照片）文案各不相同，
 *    否则用户无法判断该去授权还是该换目录。
 *
 * 关键约束（都来自 `FlowLayout` 的语义，这里只是消费）：
 *  - 行高 = (可用宽 − 间距) / 宽高比之和，**由实测宽度算**，不用估算；
 *  - 末行套"锚点 × 1.25"上限，靠 `FlowLayout.resolveLastRowCap`；
 *  - 卡片内信息栏高度固定 15dp（`CardMetrics.FIXED_INFO_BAR_HEIGHT`），
 *    图块比例只作用于图块部分——忘了扣它，图片会被裁或留白。
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
fun GridScreen(
    state: GridState,
    thumbStore: ThumbStore,
    cellSize: Double,
    refreshToken: Int,
    ui: GridUiState,
    actions: GridActions,
    modifier: Modifier = Modifier,
    onOpen: (AssetEntry) -> Unit = {},
) {
    var menuOpen by remember { mutableStateOf(false) }

    Column(modifier.fillMaxSize()) {
        TopAppBar(
            title = { Text("Vesper") },
            actions = {
                IconButton(onClick = { menuOpen = true }) {
                    Text("⋮", style = MaterialTheme.typography.titleLarge)
                }
                GridMenu(
                    expanded = menuOpen,
                    onDismiss = { menuOpen = false },
                    state = state,
                    ui = ui,
                    actions = actions,
                )
            },
        )

        StatusBar(state = state, refreshToken = refreshToken, ui = ui)

        if (state.visible.isEmpty()) {
            EmptyState(ui = ui, actions = actions, modifier = Modifier.weight(1f))
        } else {
            Gallery(
                state = state,
                thumbStore = thumbStore,
                cellSize = cellSize,
                refreshToken = refreshToken,
                onOpen = onOpen,
                modifier = Modifier.weight(1f),
            )
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun GridMenu(
    expanded: Boolean,
    onDismiss: () -> Unit,
    state: GridState,
    ui: GridUiState,
    actions: GridActions,
) {
    fun close(then: () -> Unit) {
        onDismiss()
        then()
    }

    DropdownMenu(expanded = expanded, onDismissRequest = onDismiss) {
        DropdownMenuItem(
            text = { Text(if (ui.folders.isEmpty()) "选择文件夹…" else "重选文件夹…") },
            onClick = { close(actions.pickFolder) },
        )
        DropdownMenuItem(
            text = { Text("显示全部媒体") },
            enabled = ui.folders.isNotEmpty(),
            onClick = { close(actions.useAllMedia) },
        )
        DropdownMenuItem(
            text = { Text(if (ui.scanning) "正在扫描…" else "重新扫描") },
            enabled = !ui.scanning,
            onClick = { close(actions.rescan) },
        )

        HorizontalDivider()

        Text(
            text = "排序（再点同一项切换升降序）",
            style = MaterialTheme.typography.labelSmall,
            modifier = Modifier.padding(horizontal = 16.dp, vertical = 6.dp),
        )
        listOf(
            SortField.NAME to "名称",
            SortField.MODIFIED to "修改时间",
            SortField.SIZE to "大小",
            SortField.KIND to "类型",
            SortField.SOURCE to "来源目录",
        ).forEach { (field, label) ->
            val active = state.sortSpec.field == field
            val mark = when {
                !active -> ""
                state.sortSpec.descending -> " ↓"
                else -> " ↑"
            }
            DropdownMenuItem(
                text = { Text("$label$mark") },
                onClick = {
                    // 点同一字段 = 切换方向；点别的字段 = 切过去并保持升序。
                    val descending = active && !state.sortSpec.descending
                    state.setSort(field, descending)
                    close(actions.stateChanged)
                },
            )
        }

        HorizontalDivider()

        DropdownMenuItem(
            text = { Text("全选（${state.visibleCount}）") },
            enabled = state.visibleCount > 0,
            onClick = {
                state.selectAll()
                close(actions.stateChanged)
            },
        )
        DropdownMenuItem(
            text = { Text("反选") },
            enabled = state.visibleCount > 0,
            onClick = {
                state.invert()
                close(actions.stateChanged)
            },
        )
        DropdownMenuItem(
            text = { Text("清除选择（${state.selectedCount}）") },
            enabled = state.selectedCount > 0,
            onClick = {
                state.clearSelection()
                close(actions.stateChanged)
            },
        )

        if (ui.access != AccessState.Full) {
            HorizontalDivider()
            DropdownMenuItem(
                text = { Text("授予媒体权限") },
                onClick = { close(actions.requestPermission) },
            )
            DropdownMenuItem(
                text = { Text("打开系统设置") },
                onClick = { close(actions.openSettings) },
            )
        }
    }
}

@Composable
private fun StatusBar(state: GridState, refreshToken: Int, ui: GridUiState) {
    Surface(color = MaterialTheme.colorScheme.surfaceVariant, modifier = Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            // refreshToken 只是让文案随状态变化重组（GridState 本身不是 Compose 状态）。
            @Suppress("UNUSED_EXPRESSION")
            refreshToken
            Text(text = state.statusText(), style = MaterialTheme.typography.labelMedium)
            if (ui.scanning) {
                Text(
                    text = "  ·  扫描中…",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            ui.folders.firstOrNull()?.let { folder ->
                Text(
                    text = "  ·  $folder",
                    style = MaterialTheme.typography.labelMedium,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            state.filterMessage?.let {
                Text(
                    text = "  ·  $it",
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.error,
                )
            }
        }
    }
}

/**
 * 空态：**必须给出可点的下一步**。
 *
 * 上一版这里什么都没有（只有一行计数），用户看到的就是"一片空白且无从下手"。
 * 三种成因对应三个不同的主按钮：授权 / 去设置 / 选目录——文案错了会把人引到错的地方。
 */
@Composable
private fun EmptyState(ui: GridUiState, actions: GridActions, modifier: Modifier = Modifier) {
    val title = when {
        ui.scanning -> "正在扫描…"
        ui.access == AccessState.Denied || ui.access == AccessState.Unknown -> "还没有媒体访问权限"
        ui.access == AccessState.Partial -> "只授权了部分照片"
        ui.folders.isNotEmpty() -> "这个文件夹里没有照片或视频"
        else -> "还没有照片或视频"
    }

    val detail = when {
        ui.scanning -> "首次扫描大相册可能需要十几秒，扫到一批就先显示一批"
        ui.access == AccessState.Denied || ui.access == AccessState.Unknown ->
            "系统不允许读取照片，列表只可能是空的。点下面的按钮授权。"
        ui.access == AccessState.Partial ->
            "系统只把你自己勾选的那几张给了这个应用，其余照片读不到。"
        else -> "点“选择文件夹”指定要载入的目录，或直接看系统索引里的全部媒体。"
    }

    val primaryLabel: String
    val primaryAction: () -> Unit
    when {
        ui.access == AccessState.Denied || ui.access == AccessState.Unknown -> {
            primaryLabel = "授予媒体权限"
            primaryAction = actions.requestPermission
        }

        ui.access == AccessState.Partial -> {
            primaryLabel = "去设置改为“全部允许”"
            primaryAction = actions.openSettings
        }

        else -> {
            primaryLabel = "选择文件夹"
            primaryAction = actions.pickFolder
        }
    }

    Column(
        modifier = modifier.fillMaxSize().padding(24.dp),
        verticalArrangement = Arrangement.Center,
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        Text(text = title, style = MaterialTheme.typography.titleMedium)
        Spacer(Modifier.height(8.dp))
        Text(
            text = detail,
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        ui.hint?.let {
            Spacer(Modifier.height(6.dp))
            Text(
                text = it,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.error,
            )
        }
        Spacer(Modifier.height(16.dp))
        Button(onClick = primaryAction) { Text(primaryLabel) }
        if (ui.access == AccessState.Full && ui.folders.isNotEmpty()) {
            Spacer(Modifier.height(8.dp))
            Button(onClick = actions.useAllMedia) { Text("显示全部媒体") }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun Gallery(
    state: GridState,
    thumbStore: ThumbStore,
    cellSize: Double,
    refreshToken: Int,
    onOpen: (AssetEntry) -> Unit,
    modifier: Modifier = Modifier,
) {
    val density = LocalDensity.current
    val gap = 8.0

    BoxWithConstraints(modifier.fillMaxSize()) {
        val widthDp = with(density) { constraints.maxWidth.toDp().value.toDouble() }

        val rows: List<FlowRow> = remember(state.visible, widthDp, cellSize, refreshToken) {
            FlowLayout.build(state.visible, widthDp, cellSize, gap)
        }
        val lastRowCap = remember(rows, cellSize) {
            val previous = if (rows.size >= 2) {
                FlowLayout.rowHeightForRow(rows[rows.size - 2], widthDp, gap)
            } else {
                null
            }
            FlowLayout.resolveLastRowCap(previous, cellSize, rows.lastOrNull()?.count ?: 0)
        }

        LazyColumn(Modifier.fillMaxSize()) {
            items(rows) { row ->
                val isLast = row === rows.last()
                val height = FlowLayout.rowHeightForRow(row, widthDp, gap)
                    .let { if (isLast) minOf(it, lastRowCap) else it }

                Row(Modifier.fillMaxWidth()) {
                    row.items.forEach { item ->
                        val entry = state.visible[item.index]
                        Tile(
                            modifier = Modifier.weight(item.aspect.toFloat()),
                            entry = entry,
                            aspect = item.aspect,
                            heightDp = height,
                            gap = gap,
                            selected = state.selection.isSelected(entry.id),
                            thumbStore = thumbStore,
                            onClick = { state.click(entry.id) },
                            onLongClick = { state.shiftClick(entry.id) },
                            onDoubleClick = { onOpen(entry) },
                        )
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun Tile(
    modifier: Modifier = Modifier,
    entry: AssetEntry,
    aspect: Double,
    heightDp: Double,
    gap: Double,
    selected: Boolean,
    thumbStore: ThumbStore,
    onClick: () -> Unit,
    onLongClick: () -> Unit,
    onDoubleClick: () -> Unit,
) {
    // 信息栏固定高度：卡片总高 = 图块高 + 15dp，比例只作用于图块。
    val infoBar = 15.0
    val tileHeight = (heightDp - infoBar).coerceAtLeast(24.0)

    Box(
        modifier = modifier
            .height(heightDp.dp)
            .padding((gap / 2).dp)
            .clip(RoundedCornerShape(6.dp))
            .background(if (selected) MaterialTheme.colorScheme.primaryContainer else Color(0xFF202020))
            .combinedClickable(
                onClick = onClick,
                onLongClick = onLongClick,
                onDoubleClick = onDoubleClick,
            ),
    ) {
        val bitmap: ImageBitmap? = thumbStore.image(entry)

        // 订阅租约绑在条目上：进入组合订阅、离开组合释放。
        DisposableEffect(entry.id) {
            thumbStore.subscribe(entry)
            onDispose { thumbStore.release(entry) }
        }

        Box(
            modifier = Modifier
                .fillMaxWidth()
                .height(tileHeight.dp),
        ) {
            val image = bitmap
            if (image != null) {
                Image(
                    bitmap = image,
                    contentDescription = null,
                    modifier = Modifier.fillMaxSize(),
                    contentScale = ContentScale.Crop,
                )
            } else {
                Text(
                    text = if (thumbStore.hasFailed(entry)) "无预览" else "…",
                    style = MaterialTheme.typography.labelSmall,
                    modifier = Modifier.align(Alignment.Center),
                    color = Color(0xFFB0B0B0),
                )
            }
        }

        Text(
            text = entry.stem,
            style = MaterialTheme.typography.labelSmall,
            maxLines = 1,
            modifier = Modifier
                .align(Alignment.BottomStart)
                .fillMaxWidth()
                .height(infoBar.dp)
                .padding(horizontal = 4.dp),
        )
    }
}