package com.vesper.app.grid

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import androidx.compose.foundation.Image
import com.vesper.core.layout.FlowLayout
import com.vesper.core.layout.FlowRow
import com.vesper.core.model.AssetEntry
import com.vesper.feature.grid.GridState

/**
 * 网格首屏。
 *
 * ⚠️ 骨架代码：**未编译、未真机**。本机要验证的点在文件末尾。
 *
 * 关键约束（都来自 `FlowLayout` 的语义，这里只是消费）：
 *  - 行高 = (可用宽 − 间距) / 宽高比之和，**由实测宽度算**，不用估算；
 *  - 末行套"锚点 × 1.25"上限，靠 `FlowLayout.resolveLastRowCap`；
 *  - 卡片内信息栏高度固定 15dp（`CardMetrics.FIXED_INFO_BAR_HEIGHT`），
 *    图块比例只作用于图块部分——忘了扣它，图片会被裁或留白。
 */
@OptIn(ExperimentalFoundationApi::class)
@Composable
fun GridScreen(
    state: GridState,
    thumbStore: ThumbStore,
    cellSize: Double,
    refreshToken: Int,
    modifier: Modifier = Modifier,
    onOpen: (AssetEntry) -> Unit = {},
) {
    val density = LocalDensity.current
    val gap = 8.0

    Column(modifier.fillMaxSize()) {
        StatusBar(state, refreshToken)

        BoxWithConstraints(Modifier.fillMaxSize()) {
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
}

@Composable
private fun StatusBar(state: GridState, refreshToken: Int) {
    Surface(color = MaterialTheme.colorScheme.surfaceVariant, modifier = Modifier.fillMaxWidth()) {
        Row(
            modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            // refreshToken 只是让文案随状态变化重组（GridState 本身不是 Compose 状态）。
            @Suppress("UNUSED_EXPRESSION")
            refreshToken
            Text(
                text = state.statusText(),
                style = MaterialTheme.typography.labelMedium,
            )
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

// ⚠️ 本机需验证：
// 1) 行宽是否**精确**等于可用宽度（差 1–2 dp 会看出右侧留白或卡片被裁）；
// 2) `row === rows.last()` 依赖对象引用，`remember` 重算后是否仍成立（成立才套末行上限）；
// 3) 长按后再点按的手感（本骨架把长按当"扩选"，桌面是长按进多选、点按加选）；
// 4) `Tile` 的 `weight(aspect)` 在极端比例（6.0 / 0.32）下是否压瘪相邻卡片；
// 5) 信息栏 15dp 与 `CardMetrics` 常量必须同源，改一处要同步 app 内的常量。