package com.rusttunnel.controller.ui

import android.content.Context
import android.net.Uri
import android.provider.OpenableColumns
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.ArrowUpward
import androidx.compose.material.icons.rounded.ChevronRight
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.Download
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.Folder
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.Info
import androidx.compose.material.icons.rounded.InsertDriveFile
import androidx.compose.material.icons.rounded.Refresh
import androidx.compose.material.icons.rounded.Upload
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.model.ControllerState
import com.rusttunnel.controller.model.RemoteFileEntry
import com.rusttunnel.controller.model.RemoteTransfer
import java.io.File
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * 文件传输面板（「仅文件传输」会话的主界面）。
 *
 * - 顶部：目标 / 当前远端虚拟目录 + 「上级」「刷新」「上传」；
 * - 中部：在途传输进度列表（方向 / 名称 / 进度条 / 已传与总量 / 取消）+ 远端目录条目；
 * - 状态全部来自会话状态 JSON（[ControllerState.remoteDir] / `remoteEntries` / `transfers` /
 *   `transferNote`），操作后由引擎异步推回，因此这里不维护本地列表拷贝；
 * - 上传走系统文件选择器（`OpenDocument`）：先复制到本机 `cacheDir/uploads/`（IO 线程），
 *   再把缓存路径与「当前远端目录 + 文件名」交给 [onUpload]（Rust 读本机路径发送）。
 */
@Composable
fun FileTransferPanel(
    state: ControllerState,
    onListDir: (String) -> Unit,
    onDownload: (String) -> Unit,
    onUpload: (localPath: String, remotePath: String) -> Unit,
    onCancelTransfer: (Long) -> Unit,
    modifier: Modifier = Modifier,
) {
    val context = LocalContext.current
    val rt = LocalRt.current
    val scheme = MaterialTheme.colorScheme
    val scope = rememberCoroutineScope()
    var copying by remember { mutableStateOf(false) }
    var localError by remember { mutableStateOf<String?>(null) }

    // 选择器返回时使用最新的远端目录（避免回调闭包捕获旧值）。
    val currentDir by rememberUpdatedState(state.remoteDir)

    val uploadLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.OpenDocument(),
    ) { uri: Uri? ->
        if (uri == null) return@rememberLauncherForActivityResult
        copying = true
        localError = null
        scope.launch {
            val result = withContext(Dispatchers.IO) { prepareUpload(context, uri) }
            copying = false
            result.fold(
                onSuccess = { prepared ->
                    onUpload(
                        prepared.localPath,
                        joinVirtualPath(currentDir, prepared.displayName),
                    )
                },
                onFailure = { error ->
                    localError = error.message ?: "读取所选文件失败"
                },
            )
        }
    }

    // 进入面板时列出当前目录（无会话 / 句柄为空时 HostController 侧静默忽略）。
    LaunchedEffect(Unit) { onListDir(state.remoteDir) }

    val parent = parentVirtualDir(state.remoteDir)

    Column(
        modifier = modifier
            .fillMaxSize()
            .background(scheme.background)
            .statusBarsPadding()
            .navigationBarsPadding()
            .padding(start = 16.dp, end = 16.dp, top = 58.dp, bottom = 12.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        // 标题（顶部中央悬浮的会话状态胶囊占位由 top padding 预留）
        Row(verticalAlignment = Alignment.CenterVertically) {
            IconTile(icon = Icons.Rounded.FolderOpen, size = 38.dp, iconSize = 19.dp)
            Spacer(Modifier.width(10.dp))
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(1.dp),
            ) {
                Text(
                    text = state.target?.takeIf { it.isNotBlank() }?.let { "文件传输 · $it" }
                        ?: "文件传输",
                    style = MaterialTheme.typography.titleMedium,
                    color = scheme.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = "浏览被控端共享目录，点文件下载到本机，或上传本机文件",
                    style = MaterialTheme.typography.bodySmall,
                    color = scheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Spacer(Modifier.width(8.dp))
            CircleIconButton(
                icon = Icons.Rounded.Refresh,
                contentDescription = "刷新当前目录",
                onClick = { onListDir(state.remoteDir) },
                container = scheme.surfaceContainerHigh,
                tint = scheme.onSurface,
            )
        }

        // 当前目录 + 上级 / 上传
        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(18.dp),
            color = scheme.surfaceContainerLow,
            border = BorderStroke(1.dp, rt.hairline),
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Icon(
                    imageVector = Icons.Rounded.Folder,
                    contentDescription = null,
                    tint = scheme.primary,
                    modifier = Modifier.size(20.dp),
                )
                Column(
                    modifier = Modifier.weight(1f),
                    verticalArrangement = Arrangement.spacedBy(1.dp),
                ) {
                    Text(
                        text = "当前目录",
                        style = MaterialTheme.typography.labelSmall,
                        color = scheme.onSurfaceVariant,
                    )
                    Text(
                        text = displayVirtualDir(state.remoteDir),
                        style = MaterialTheme.typography.titleSmall,
                        color = scheme.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
                PanelChipButton(
                    text = "上级",
                    icon = Icons.Rounded.ArrowUpward,
                    enabled = parent != null,
                    onClick = { parent?.let(onListDir) },
                )
                if (copying) {
                    CircularProgressIndicator(
                        modifier = Modifier.size(18.dp),
                        strokeWidth = 2.dp,
                        color = scheme.primary,
                    )
                }
                PanelChipButton(
                    text = if (copying) "读取中…" else "上传",
                    icon = Icons.Rounded.Upload,
                    enabled = !copying,
                    container = scheme.primary,
                    contentColor = scheme.onPrimary,
                    onClick = { uploadLauncher.launch(arrayOf("*/*")) },
                )
            }
        }

        state.transferNote?.takeIf { it.isNotBlank() }?.let { note ->
            PanelNotice(
                icon = Icons.Rounded.Info,
                text = note,
                container = rt.accentSoft,
                contentColor = scheme.primary,
            )
        }
        localError?.let { message ->
            PanelNotice(
                icon = Icons.Rounded.ErrorOutline,
                text = message,
                container = rt.dangerContainer,
                contentColor = rt.onDangerContainer,
            )
        }

        // 传输进度 + 远端目录
        Surface(
            modifier = Modifier
                .fillMaxWidth()
                .weight(1f),
            shape = RoundedCornerShape(20.dp),
            color = scheme.surfaceContainerLow,
            border = BorderStroke(1.dp, rt.hairline),
        ) {
            if (state.remoteEntries.isEmpty() && state.transfers.isEmpty()) {
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .padding(24.dp),
                    contentAlignment = Alignment.Center,
                ) {
                    Column(
                        horizontalAlignment = Alignment.CenterHorizontally,
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.FolderOpen,
                            contentDescription = null,
                            tint = scheme.onSurfaceVariant,
                            modifier = Modifier.size(40.dp),
                        )
                        Text(
                            text = "这个目录是空的",
                            style = MaterialTheme.typography.titleSmall,
                            color = scheme.onSurface,
                        )
                        Text(
                            text = "上传本机文件，或点上方「上级」「刷新」查看其他目录",
                            style = MaterialTheme.typography.bodySmall,
                            color = scheme.onSurfaceVariant,
                            textAlign = TextAlign.Center,
                        )
                    }
                }
            } else {
                LazyColumn(
                    modifier = Modifier.fillMaxSize(),
                    contentPadding = PaddingValues(12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (state.transfers.isNotEmpty()) {
                        item(key = "transfers-title") { PanelSectionLabel("传输进度") }
                        items(
                            items = state.transfers,
                            key = { "transfer-${it.id}-${it.name}" },
                        ) { transfer ->
                            TransferRow(
                                transfer = transfer,
                                onCancel = { onCancelTransfer(transfer.id) },
                            )
                        }
                        item(key = "entries-title") { PanelSectionLabel("远端目录") }
                    }
                    if (state.remoteEntries.isEmpty()) {
                        item(key = "entries-empty") {
                            Text(
                                text = "该目录暂无文件",
                                style = MaterialTheme.typography.bodySmall,
                                color = scheme.onSurfaceVariant,
                                modifier = Modifier.padding(8.dp),
                            )
                        }
                    } else {
                        items(
                            items = state.remoteEntries,
                            key = { "entry-${it.path}-${it.name}" },
                        ) { entry ->
                            RemoteEntryRow(
                                entry = entry,
                                onOpen = { onListDir(entry.path) },
                                onDownload = { onDownload(entry.path) },
                            )
                        }
                    }
                }
            }
        }
    }
}

// ── 子组件 ────────────────────────────────────────────────────────────────

@Composable
private fun PanelSectionLabel(text: String) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(start = 4.dp, top = 2.dp, bottom = 2.dp),
    )
}

@Composable
private fun PanelNotice(
    icon: ImageVector,
    text: String,
    container: Color,
    contentColor: Color,
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .background(container, RoundedCornerShape(14.dp))
            .padding(horizontal = 12.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Icon(
            imageVector = icon,
            contentDescription = null,
            tint = contentColor,
            modifier = Modifier.size(18.dp),
        )
        Text(
            text = text,
            style = MaterialTheme.typography.bodySmall,
            color = contentColor,
            modifier = Modifier.weight(1f),
        )
    }
}

/** 面板内小胶囊按钮（40dp 左右触控高度，不挤占列表）。 */
@Composable
private fun PanelChipButton(
    text: String,
    icon: ImageVector,
    onClick: () -> Unit,
    enabled: Boolean = true,
    container: Color = MaterialTheme.colorScheme.surfaceContainerHigh,
    contentColor: Color = MaterialTheme.colorScheme.onSurface,
) {
    val rt = LocalRt.current
    val background = if (enabled) container else container.copy(alpha = 0.4f)
    val foreground = if (enabled) contentColor else contentColor.copy(alpha = 0.4f)
    Surface(
        onClick = onClick,
        enabled = enabled,
        shape = RoundedCornerShape(50),
        color = background,
        contentColor = foreground,
        border = BorderStroke(1.dp, rt.hairline),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(
                imageVector = icon,
                contentDescription = null,
                tint = foreground,
                modifier = Modifier.size(15.dp),
            )
            Spacer(Modifier.width(4.dp))
            Text(
                text = text,
                style = MaterialTheme.typography.labelMedium,
                color = foreground,
                maxLines = 1,
            )
        }
    }
}

/** 远端目录条目：目录点击进入（`listDir`），文件点击下载（`downloadFile`）。 */
@Composable
private fun RemoteEntryRow(
    entry: RemoteFileEntry,
    onOpen: () -> Unit,
    onDownload: () -> Unit,
) {
    val scheme = MaterialTheme.colorScheme
    Surface(
        onClick = { if (entry.isDir) onOpen() else onDownload() },
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(14.dp),
        color = scheme.surfaceContainerHigh.copy(alpha = 0.55f),
        contentColor = scheme.onSurface,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Icon(
                imageVector = if (entry.isDir) Icons.Rounded.Folder else Icons.Rounded.InsertDriveFile,
                contentDescription = null,
                tint = if (entry.isDir) scheme.primary else scheme.onSurfaceVariant,
                modifier = Modifier.size(22.dp),
            )
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(1.dp),
            ) {
                Text(
                    text = entry.name,
                    style = MaterialTheme.typography.bodyMedium,
                    color = scheme.onSurface,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
                Text(
                    text = if (entry.isDir) {
                        "文件夹 · 点击进入"
                    } else {
                        "${formatTransferSize(entry.size)} · 点击下载到本机"
                    },
                    style = MaterialTheme.typography.labelSmall,
                    color = scheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            Icon(
                imageVector = if (entry.isDir) Icons.Rounded.ChevronRight else Icons.Rounded.Download,
                contentDescription = if (entry.isDir) "进入目录" else "下载文件",
                tint = if (entry.isDir) scheme.onSurfaceVariant else scheme.primary,
                modifier = Modifier.size(20.dp),
            )
        }
    }
}

/** 一次传输的进度行：方向图标 + 名称 + 进度条 + 已传 / 总量 + 取消。 */
@Composable
private fun TransferRow(
    transfer: RemoteTransfer,
    onCancel: () -> Unit,
) {
    val rt = LocalRt.current
    val scheme = MaterialTheme.colorScheme
    val fraction = if (transfer.total > 0L) {
        (transfer.done.toFloat() / transfer.total.toFloat()).coerceIn(0f, 1f)
    } else {
        0f
    }
    val finished = transfer.total > 0L && transfer.done >= transfer.total
    val detail = buildString {
        append(formatTransferSize(transfer.done))
        append(" / ")
        append(if (transfer.total > 0L) formatTransferSize(transfer.total) else "大小未知")
        if (transfer.total > 0L) append(" · ${(fraction * 100f).toInt()}%")
    }
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(14.dp),
        color = scheme.surfaceContainerHigh.copy(alpha = 0.55f),
        contentColor = scheme.onSurface,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 10.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Icon(
                imageVector = if (transfer.isUpload) Icons.Rounded.Upload else Icons.Rounded.Download,
                contentDescription = null,
                tint = scheme.primary,
                modifier = Modifier.size(20.dp),
            )
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        text = transfer.name,
                        style = MaterialTheme.typography.bodyMedium,
                        color = scheme.onSurface,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.weight(1f),
                    )
                    Spacer(Modifier.width(8.dp))
                    Text(
                        text = if (transfer.isUpload) "上传" else "下载",
                        style = MaterialTheme.typography.labelSmall,
                        color = scheme.onSurfaceVariant,
                    )
                }
                LinearProgressIndicator(
                    progress = { fraction },
                    modifier = Modifier
                        .fillMaxWidth()
                        .height(5.dp)
                        .clip(RoundedCornerShape(50)),
                    color = if (finished) rt.success else scheme.primary,
                    trackColor = scheme.surfaceContainerHighest,
                )
                Text(
                    text = detail,
                    style = MaterialTheme.typography.labelSmall.merge(TabularNums),
                    color = scheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
            PanelChipButton(
                text = "取消",
                icon = Icons.Rounded.Close,
                enabled = transfer.id >= 0L,
                onClick = onCancel,
            )
        }
    }
}

// ── 路径 / 大小工具 ────────────────────────────────────────────────────────

private fun displayVirtualDir(dir: String): String {
    val trimmed = dir.trim().trim('/')
    return if (trimmed.isEmpty()) "根目录 /" else "/$trimmed"
}

/** 上一级虚拟目录；已在根目录返回 `null`。 */
private fun parentVirtualDir(dir: String): String? {
    val trimmed = dir.trim().trim('/')
    if (trimmed.isEmpty()) return null
    val index = trimmed.lastIndexOf('/')
    return if (index <= 0) "" else trimmed.substring(0, index)
}

/** 远端虚拟目录 + 文件名（均为无前导 `/` 的约定；根目录拼接后就是文件名）。 */
private fun joinVirtualPath(dir: String, name: String): String {
    val parent = dir.trim().trim('/')
    val child = name.trim().trim('/')
    return when {
        parent.isEmpty() -> child
        child.isEmpty() -> parent
        else -> "$parent/$child"
    }
}

/** 字节数 → 自适应单位文本（1024 进制，1 位小数）。 */
private fun formatTransferSize(bytes: Long): String {
    if (bytes <= 0L) return "0 B"
    val units = arrayOf("B", "KB", "MB", "GB", "TB")
    var value = bytes.toDouble()
    var index = 0
    while (value >= 1024.0 && index < units.lastIndex) {
        value /= 1024.0
        index++
    }
    return if (index == 0) {
        "$bytes B"
    } else {
        String.format(Locale.US, "%.1f %s", value, units[index])
    }
}

// ── 本机文件选择 → 缓存副本 ────────────────────────────────────────────────

private class PreparedUpload(val localPath: String, val displayName: String)

/**
 * 把 `OpenDocument` 返回的 Uri 复制到应用缓存目录，返回本地绝对路径与展示文件名。
 *
 * 上传是异步的（Rust 随后读取本地路径），因此缓存文件不立即删除；系统会在存储紧张时
 * 自动清理 `cacheDir`。
 */
private fun prepareUpload(context: Context, uri: Uri): Result<PreparedUpload> = runCatching {
    val resolver = context.contentResolver
    val queriedName = runCatching {
        resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { cursor ->
            if (cursor.moveToFirst()) {
                val index = cursor.getColumnIndex(OpenableColumns.DISPLAY_NAME)
                if (index >= 0) cursor.getString(index) else null
            } else {
                null
            }
        }
    }.getOrNull()
    val displayName = sanitizeUploadName(queriedName, uri)
    val uploadDir = File(context.cacheDir, "uploads")
    if (!uploadDir.exists() && !uploadDir.mkdirs()) {
        error("无法创建上传缓存目录")
    }
    val dest = File(uploadDir, "${System.currentTimeMillis()}_$displayName")
    val input = resolver.openInputStream(uri) ?: error("无法打开所选文件")
    input.use { source ->
        dest.outputStream().use { sink -> source.copyTo(sink) }
    }
    if (dest.length() <= 0L) {
        dest.delete()
        error("所选文件为空")
    }
    PreparedUpload(dest.absolutePath, displayName)
}

private fun sanitizeUploadName(name: String?, uri: Uri): String {
    val raw = (name?.takeIf { it.isNotBlank() }
        ?: uri.lastPathSegment.orEmpty().substringAfterLast('/'))
        .trim()
        .replace(Regex("""[\\/:*?"<>|\u0000-\u001F]"""), "_")
        .trim('.', ' ')
    val limited = if (raw.length > 120) raw.take(120) else raw
    return limited.ifBlank { "upload.bin" }
}
