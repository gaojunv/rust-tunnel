package com.rusttunnel.controller.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.rounded.VolumeOff
import androidx.compose.material.icons.automirrored.rounded.VolumeUp
import androidx.compose.material.icons.rounded.BarChart
import androidx.compose.material.icons.rounded.Check
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.ContentCopy
import androidx.compose.material.icons.rounded.ContentPaste
import androidx.compose.material.icons.rounded.FiberManualRecord
import androidx.compose.material.icons.rounded.FolderOpen
import androidx.compose.material.icons.rounded.HelpOutline
import androidx.compose.material.icons.rounded.Keyboard
import androidx.compose.material.icons.rounded.KeyboardArrowDown
import androidx.compose.material.icons.rounded.KeyboardArrowUp
import androidx.compose.material.icons.rounded.Lock
import androidx.compose.material.icons.rounded.Monitor
import androidx.compose.material.icons.rounded.PowerSettingsNew
import androidx.compose.material.icons.rounded.MoreHoriz
import androidx.compose.material.icons.rounded.RestartAlt
import androidx.compose.material.icons.rounded.SelectAll
import androidx.compose.material.icons.rounded.Stop
import androidx.compose.material.icons.rounded.SwapHoriz
import androidx.compose.material.icons.rounded.Tune
import androidx.compose.material.icons.rounded.Undo
import androidx.compose.material.icons.rounded.KeyboardCapslock
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.input.InputMode
import com.rusttunnel.controller.model.ControllerState
import com.rusttunnel.controller.model.RemoteDisplay
import java.io.File
import java.util.Locale
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * 会话页底部控制条的输入状态快照（只读，避免一长串参数）。
 *
 * 会话页每帧/每状态变化重建一份；工具栏的所有动作都在 [SessionBarActions] 里。
 */
data class SessionBarState(
    val quality: Int,
    val frameRate: Int,
    val display: Int,
    val displays: List<RemoteDisplay>,
    val inputMode: InputMode,
    val pointerAvailable: Boolean,
    val sensitivity: Float,
    val zoom: Float,
    val statsVisible: Boolean,
    val recording: Boolean,
    val audioAvailable: Boolean,
    val audioEnabled: Boolean,
    val audioVolume: Int = 100,
    /** 活动会话数量（多开切换入口只在 >1 时显示，单会话不占工具条空间）。 */
    val sessionCount: Int = 1,
    /** 会话切换面板是否展开（工具条按钮高亮同步）。 */
    val sessionsOpen: Boolean = false,
    /** 焦点会话被控端平台标识（`macos` / `windows` / `linux`…）；快捷键文案据此显示 ⌘ 或 Ctrl。 */
    val peerPlatform: String = "",
)

/** 底部控制条的回调集合；会话页给每个动作包一层 `pokeChrome()` 以重置自动隐藏计时。 */
data class SessionBarActions(
    val onQuality: (Int) -> Unit,
    val onFrameRate: (Int) -> Unit,
    val onSelectDisplay: (Int) -> Unit,
    val onInputMode: (InputMode) -> Unit,
    val onSensitivity: (Float) -> Unit,
    val onKeyboard: () -> Unit,
    val onSendClipboard: () -> Unit,
    val onRequestClipboard: () -> Unit,
    val onLockScreen: () -> Unit,
    val onToggleStats: () -> Unit,
    val onResetZoom: () -> Unit,
    val onToggleRecording: () -> Unit,
    val onToggleAudio: () -> Unit,
    val onAudioVolume: (Int) -> Unit,
    /** 打开文件传输入口：仅文件传输模式下直接展示面板，其余模式提示切换并重连。 */
    val onFiles: () -> Unit,
    /** 展开/收起会话切换面板（多开时工具条「会话」按钮）。 */
    val onSessions: () -> Unit = {},
    /** 复制远端所选：发 {⌘/Ctrl}+C 并拉取远端剪贴板到本机。 */
    val onCopyRemote: () -> Unit = {},
    /** 粘贴本机剪贴板到远端：同步剪贴板后发 {⌘/Ctrl}+V。 */
    val onPasteRemote: () -> Unit = {},
    /** 全选（{⌘/Ctrl}+A）。 */
    val onSelectAll: () -> Unit = {},
    /** 撤销（{⌘/Ctrl}+Z）。 */
    val onUndo: () -> Unit = {},
    /** 切换被控端大小写锁定（Caps Lock）。 */
    val onCapsLock: () -> Unit = {},
)

// ── 顶部状态胶囊 ────────────────────────────────────────────────────────────

/**
 * 顶部浮动状态胶囊：断开按钮 + 目标名 + 连接状态（路径 / fps / 延迟）+ 记录标识。
 *
 * [modeBadge] 非空时在标题行显示模式标识（如「仅观看」「仅文件传输」）。
 */
@Composable
fun SessionStatusPill(
    state: ControllerState,
    recording: Boolean,
    onDisconnect: () -> Unit,
    modifier: Modifier = Modifier,
    modeBadge: String? = null,
) {
    val rt = LocalRt.current
    Surface(
        modifier = modifier
            .statusBarsPadding()
            .padding(top = 4.dp)
            .widthIn(max = 480.dp),
        shape = RoundedCornerShape(50),
        color = rt.glass,
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder),
        shadowElevation = 8.dp,
    ) {
        Row(
            modifier = Modifier.padding(start = 6.dp, end = 16.dp, top = 6.dp, bottom = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(
                modifier = Modifier
                    .size(36.dp)
                    .clip(CircleShape)
                    .background(rt.danger.copy(alpha = 0.2f))
                    .clickable(role = Role.Button, onClick = onDisconnect),
                contentAlignment = Alignment.Center,
            ) {
                Icon(
                    imageVector = Icons.Rounded.Close,
                    contentDescription = "断开连接",
                    tint = Color(0xFFFFA8A8),
                    modifier = Modifier.size(18.dp),
                )
            }
            Spacer(Modifier.width(10.dp))
            Column(verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        text = state.target?.takeIf { it.isNotBlank() } ?: "远程会话",
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.SemiBold,
                        color = Color.White,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.widthIn(max = 240.dp),
                    )
                    if (modeBadge != null) {
                        Spacer(Modifier.width(6.dp))
                        Pill(
                            text = modeBadge,
                            color = rt.accentSoft,
                            contentColor = MaterialTheme.colorScheme.primary,
                        )
                    }
                    if (recording) {
                        Spacer(Modifier.width(8.dp))
                        RecordingBadge()
                    }
                }
                Row(verticalAlignment = Alignment.CenterVertically) {
                    StatusDot(
                        color = if (state.isActiveSession) rt.success else connectionColor(state),
                        size = 6.dp,
                    )
                    Spacer(Modifier.width(1.dp))
                    Text(
                        text = statusLine(state),
                        style = MaterialTheme.typography.labelSmall,
                        color = Color.White.copy(alpha = 0.72f),
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        }
    }
}

/** 「● 记录中」小标识（顶部胶囊与统计卡片共用）。 */
@Composable
fun RecordingBadge(modifier: Modifier = Modifier) {
    val rt = LocalRt.current
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(50),
        color = rt.danger.copy(alpha = 0.22f),
        contentColor = Color(0xFFFFB4B4),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusDot(rt.danger, size = 6.dp)
            Spacer(Modifier.width(1.dp))
            Text("记录中", style = MaterialTheme.typography.labelSmall)
        }
    }
}

/**
 * 工具栏隐藏时浮现的小胶囊：连接状态点 +（可选模式标识）+ 延迟 + 实测帧率。
 *
 * 只负责视觉：点击（唤出工具栏）与拖动（改变位置、持久化到 Prefs）由调用方在 `modifier`
 * 上的手势处理，避免这里内置 `clickable` 与拖动手势争抢事件。
 */
@Composable
fun ChromeRevealPill(
    latencyMs: Int?,
    fps: Int,
    modifier: Modifier = Modifier,
    statusColor: Color = Color.White,
    modeTag: String? = null,
) {
    val rt = LocalRt.current
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(50),
        color = rt.glass.copy(alpha = 0.78f),
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder.copy(alpha = 0.7f)),
        shadowElevation = 4.dp,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusDot(statusColor, size = 5.dp)
            Spacer(Modifier.width(6.dp))
            Text(
                text = "${modeTag?.let { "$it · " }.orEmpty()}" +
                    "${latencyMs?.let { "$it ms" } ?: UNKNOWN_VALUE} · $fps fps",
                style = MaterialTheme.typography.labelSmall.merge(TabularNums),
                color = Color.White.copy(alpha = 0.78f),
                maxLines = 1,
            )
        }
    }
}

// ── 底部控制坞 ──────────────────────────────────────────────────────────────

/**
 * 底部浮动控制坞（玻璃质感胶囊）。
 *
 * - 分组：输入模式 ｜ 画面（宽屏直接展开画质 / 帧率 / 显示器分段；紧凑屏收进「画面」菜单）｜ 工具；
 * - 工具：声音 / 键盘 / 剪贴板（发送 · 拉取）/ 锁屏 / 统计 / 更多（灵敏度 · 重置缩放 · 手势说明 · 性能记录）；
 * - 宽屏单行排开，紧凑屏两行，各自可横向滚动。
 */
@Composable
fun SessionControlBar(
    bar: SessionBarState,
    actions: SessionBarActions,
    modifier: Modifier = Modifier,
) {
    val rt = LocalRt.current
    Surface(
        modifier = modifier
            .imePadding()
            .navigationBarsPadding()
            .padding(horizontal = 12.dp)
            .padding(bottom = 10.dp)
            .widthIn(max = 1340.dp),
        shape = RoundedCornerShape(26.dp),
        color = rt.glassStrong,
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder),
        shadowElevation = 12.dp,
    ) {
        BoxWithConstraints(modifier = Modifier.padding(horizontal = 10.dp, vertical = 7.dp)) {
            if (maxWidth >= 760.dp) {
                Row(
                    modifier = Modifier.horizontalScroll(rememberScrollState()),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    InputModeSegment(bar, actions)
                    DockDivider()
                    QualitySegment(bar, actions)
                    Spacer(Modifier.width(6.dp))
                    FrameRateSegment(bar, actions)
                    Spacer(Modifier.width(6.dp))
                    DisplayMenu(bar, actions)
                    DockDivider()
                    DockActions(bar, actions)
                }
            } else {
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Row(
                        modifier = Modifier.horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        InputModeSegment(bar, actions)
                        DockDivider()
                        ScreenMenu(bar, actions)
                    }
                    Row(
                        modifier = Modifier.horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        DockActions(bar, actions)
                    }
                }
            }
        }
    }
}

@Composable
private fun InputModeSegment(bar: SessionBarState, actions: SessionBarActions) {
    val modeIndex = when (bar.inputMode) {
        InputMode.Touch -> 0
        InputMode.Trackpad -> 1
        InputMode.Lock -> 2
    }
    SegmentedTrack(
        options = listOf("触控", "触控板", "锁定"),
        selected = modeIndex,
        enabled = { index -> index != 2 || bar.pointerAvailable },
        onSelect = { index ->
            actions.onInputMode(
                when (index) {
                    1 -> InputMode.Trackpad
                    2 -> InputMode.Lock
                    else -> InputMode.Touch
                },
            )
        },
    )
}

/** 画质档位与引擎约定：1=流畅、0=均衡、2=高清、3=原生。 */
private fun qualityIndex(quality: Int): Int = when (quality) {
    1 -> 0
    2 -> 2
    3 -> 3
    else -> 1
}

private fun qualityValue(index: Int): Int = when (index) {
    0 -> 1
    2 -> 2
    3 -> 3
    else -> 0
}

/** 画质档位标签，下标与 [qualityValue] 一致。 */
private val QUALITY_LABELS = listOf("流畅", "均衡", "高清", "原生")

@Composable
private fun QualitySegment(bar: SessionBarState, actions: SessionBarActions) {
    SegmentedTrack(
        options = QUALITY_LABELS,
        selected = qualityIndex(bar.quality),
        onSelect = { actions.onQuality(qualityValue(it)) },
    )
}

/** 可选帧率上限档位（引擎允许 15..120）。 */
private val FRAME_RATE_OPTIONS = listOf(30, 60, 90, 120)

/** 当前帧率 → 最接近的档位下标（引擎快照可能给出 15..120 之间的任意值）。 */
private fun frameRateIndex(fps: Int): Int {
    var bestIndex = 0
    var bestDiff = Int.MAX_VALUE
    FRAME_RATE_OPTIONS.forEachIndexed { index, value ->
        val diff = abs(value - fps)
        if (diff < bestDiff) {
            bestDiff = diff
            bestIndex = index
        }
    }
    return bestIndex
}

@Composable
private fun FrameRateSegment(bar: SessionBarState, actions: SessionBarActions) {
    SegmentedTrack(
        options = FRAME_RATE_OPTIONS.map { "$it fps" },
        selected = frameRateIndex(bar.frameRate),
        onSelect = { actions.onFrameRate(FRAME_RATE_OPTIONS[it]) },
    )
}

/** 触控 / 触控板 / 锁定分段控件：轨道 + 选中滑块，44dp 触控高度。 */
@Composable
private fun SegmentedTrack(
    options: List<String>,
    selected: Int,
    modifier: Modifier = Modifier,
    enabled: (Int) -> Boolean = { true },
    onSelect: (Int) -> Unit,
) {
    Row(
        modifier = modifier
            .clip(RoundedCornerShape(50))
            .background(Color.White.copy(alpha = 0.08f))
            .padding(3.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        options.forEachIndexed { index, label ->
            val isSelected = index == selected
            val isEnabled = enabled(index)
            val background = if (isSelected) MaterialTheme.colorScheme.primary else Color.Transparent
            val foreground = when {
                !isEnabled -> Color.White.copy(alpha = 0.28f)
                isSelected -> MaterialTheme.colorScheme.onPrimary
                else -> Color.White.copy(alpha = 0.82f)
            }
            Box(
                modifier = Modifier
                    .clip(RoundedCornerShape(50))
                    .background(background)
                    .clickable(enabled = isEnabled, role = Role.RadioButton) { onSelect(index) }
                    .padding(horizontal = 14.dp, vertical = 9.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelLarge,
                    fontWeight = if (isSelected) FontWeight.SemiBold else FontWeight.Medium,
                    color = foreground,
                    maxLines = 1,
                )
            }
        }
    }
}

/** 工具坞里的图标按钮：图标 + 小字标签，最小 48dp 高触控区。 */
@Composable
private fun DockButton(
    icon: ImageVector,
    label: String,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    selected: Boolean = false,
    enabled: Boolean = true,
    tint: Color? = null,
    /** 图标右上角的小数字徽标（多开时的会话数）。 */
    badge: Int? = null,
) {
    val foreground = when {
        !enabled -> Color.White.copy(alpha = 0.3f)
        selected -> MaterialTheme.colorScheme.primary
        tint != null -> tint
        else -> Color.White.copy(alpha = 0.9f)
    }
    val background = when {
        selected -> MaterialTheme.colorScheme.primary.copy(alpha = 0.2f)
        else -> Color.Transparent
    }
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(14.dp))
            .background(background)
            .clickable(enabled = enabled, role = Role.Button, onClick = onClick)
            .padding(horizontal = 10.dp, vertical = 6.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Box {
            Icon(icon, contentDescription = null, tint = foreground, modifier = Modifier.size(22.dp))
            if (badge != null) {
                Text(
                    text = badge.toString(),
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onPrimary,
                    modifier = Modifier
                        .align(Alignment.TopEnd)
                        .offset(x = 9.dp, y = (-5).dp)
                        .background(MaterialTheme.colorScheme.primary, RoundedCornerShape(50))
                        .padding(horizontal = 4.dp, vertical = 1.dp),
                )
            }
        }
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = foreground,
            maxLines = 1,
        )
    }
}

/** 工具组：声音 / 键盘 / 剪贴板 / 文件 / 锁屏 / 统计 / 更多。 */
@Composable
private fun DockActions(bar: SessionBarState, actions: SessionBarActions) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        DockButton(
            icon = if (bar.audioEnabled) {
                Icons.AutoMirrored.Rounded.VolumeUp
            } else {
                Icons.AutoMirrored.Rounded.VolumeOff
            },
            label = if (bar.audioEnabled) "声音" else "静音",
            selected = bar.audioEnabled,
            enabled = bar.audioAvailable,
            onClick = actions.onToggleAudio,
        )
        DockButton(icon = Icons.Rounded.Keyboard, label = "键盘", onClick = actions.onKeyboard)
        ClipboardMenu(bar, actions)
        DockButton(icon = Icons.Rounded.FolderOpen, label = "文件", onClick = actions.onFiles)
        if (bar.sessionCount > 1) {
            // 多开才显示：会话数 == 1 时隐藏，不占工具条空间。
            DockButton(
                icon = Icons.Rounded.SwapHoriz,
                label = "会话",
                selected = bar.sessionsOpen,
                badge = bar.sessionCount,
                onClick = actions.onSessions,
            )
        }
        DockButton(icon = Icons.Rounded.Lock, label = "锁屏", onClick = actions.onLockScreen)
        DockButton(
            icon = Icons.Rounded.BarChart,
            label = "统计",
            selected = bar.statsVisible,
            onClick = actions.onToggleStats,
        )
        MoreMenu(bar, actions)
    }
}

@Composable
private fun DockDivider() {
    Box(
        modifier = Modifier
            .padding(horizontal = 8.dp)
            .width(1.dp)
            .height(24.dp)
            .background(Color.White.copy(alpha = 0.14f)),
    )
}

/** 剪贴板菜单：同步本机/远端剪贴板，以及「复制 / 粘贴 / 全选 / 撤销 / 大小写」快捷键。 */
@Composable
private fun ClipboardMenu(bar: SessionBarState, actions: SessionBarActions) {
    var open by remember { mutableStateOf(false) }
    // 与 HostController 的发送逻辑保持一致：macOS 被控端用 ⌘，其余用 Ctrl。
    val platform = bar.peerPlatform.lowercase()
    val mod = if (platform.contains("mac") || platform.contains("darwin")) "⌘" else "Ctrl"
    Box {
        DockButton(
            icon = Icons.Rounded.ContentPaste,
            label = "剪贴板",
            selected = open,
            onClick = { open = true },
        )
        DropdownMenu(
            expanded = open,
            onDismissRequest = { open = false },
            shape = RoundedCornerShape(16.dp),
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        ) {
            DropdownMenuItem(
                text = { Text("发送本机剪贴板到远端") },
                leadingIcon = { Icon(Icons.Rounded.ContentCopy, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onSendClipboard()
                },
            )
            DropdownMenuItem(
                text = { Text("拉取远端剪贴板到本机") },
                leadingIcon = { Icon(Icons.Rounded.ContentPaste, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onRequestClipboard()
                },
            )
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            DropdownMenuItem(
                text = { Text("粘贴到远端（$mod+V）") },
                leadingIcon = { Icon(Icons.Rounded.ContentPaste, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onPasteRemote()
                },
            )
            DropdownMenuItem(
                text = { Text("复制远端所选（$mod+C）") },
                leadingIcon = { Icon(Icons.Rounded.ContentCopy, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onCopyRemote()
                },
            )
            DropdownMenuItem(
                text = { Text("全选（$mod+A）") },
                leadingIcon = { Icon(Icons.Rounded.SelectAll, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onSelectAll()
                },
            )
            DropdownMenuItem(
                text = { Text("撤销（$mod+Z）") },
                leadingIcon = { Icon(Icons.Rounded.Undo, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onUndo()
                },
            )
            DropdownMenuItem(
                text = { Text("切换大小写（Caps Lock）") },
                leadingIcon = { Icon(Icons.Rounded.KeyboardCapslock, contentDescription = null) },
                onClick = {
                    open = false
                    actions.onCapsLock()
                },
            )
        }
    }
}

/** 显示器下拉。 */
@Composable
private fun DisplayMenu(bar: SessionBarState, actions: SessionBarActions) {
    var open by remember { mutableStateOf(false) }
    val items = bar.displays.ifEmpty { listOf(RemoteDisplay(bar.display, 0, 0, true)) }
    val currentIndex = items.indexOfFirst { it.id == bar.display }.coerceAtLeast(0)
    Box {
        DockButton(
            icon = Icons.Rounded.Monitor,
            label = "显示器 ${currentIndex + 1}/${items.size}",
            selected = open,
            onClick = { open = true },
        )
        DropdownMenu(
            expanded = open,
            onDismissRequest = { open = false },
            shape = RoundedCornerShape(16.dp),
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        ) {
            items.forEach { item ->
                DropdownMenuItem(
                    text = { Text(item.label) },
                    trailingIcon = {
                        if (item.id == bar.display) {
                            Icon(Icons.Rounded.Check, contentDescription = "当前", tint = MaterialTheme.colorScheme.primary)
                        }
                    },
                    onClick = {
                        open = false
                        actions.onSelectDisplay(item.id)
                    },
                )
            }
        }
    }
}

/** 紧凑屏的「画面」菜单：画质 / 帧率 / 显示器三组合并。 */
@Composable
private fun ScreenMenu(bar: SessionBarState, actions: SessionBarActions) {
    var open by remember { mutableStateOf(false) }
    val displays = bar.displays.ifEmpty { listOf(RemoteDisplay(bar.display, 0, 0, true)) }
    val currentDisplay = displays.indexOfFirst { it.id == bar.display }.coerceAtLeast(0)
    Box {
        DockButton(
            icon = Icons.Rounded.Tune,
            label = "画面",
            selected = open,
            onClick = { open = true },
        )
        DropdownMenu(
            expanded = open,
            onDismissRequest = { open = false },
            shape = RoundedCornerShape(16.dp),
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        ) {
            MenuSection("画质")
            QUALITY_LABELS.forEachIndexed { index, label ->
                MenuCheckItem(
                    label = label,
                    selected = qualityIndex(bar.quality) == index,
                    onClick = {
                        open = false
                        actions.onQuality(qualityValue(index))
                    },
                )
            }
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            MenuSection("帧率")
            val selectedFrameRate = frameRateIndex(bar.frameRate)
            FRAME_RATE_OPTIONS.forEachIndexed { index, fps ->
                MenuCheckItem(
                    label = "$fps fps",
                    selected = selectedFrameRate == index,
                    onClick = {
                        open = false
                        actions.onFrameRate(fps)
                    },
                )
            }
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            MenuSection("显示器")
            displays.forEachIndexed { index, item ->
                MenuCheckItem(
                    label = item.label,
                    selected = item.id == bar.display || (currentDisplay == index && displays.none { it.id == bar.display }),
                    onClick = {
                        open = false
                        actions.onSelectDisplay(item.id)
                    },
                )
            }
        }
    }
}

/** 「更多」菜单：音量、灵敏度、重置缩放、手势说明、性能记录开关。 */
@Composable
private fun MoreMenu(bar: SessionBarState, actions: SessionBarActions) {
    var open by remember { mutableStateOf(false) }
    var showHelp by remember { mutableStateOf(false) }
    Box {
        DockButton(
            icon = Icons.Rounded.MoreHoriz,
            label = "更多",
            selected = open || bar.recording,
            onClick = { open = true },
        )
        DropdownMenu(
            expanded = open,
            onDismissRequest = { open = false },
            shape = RoundedCornerShape(16.dp),
            containerColor = MaterialTheme.colorScheme.surfaceContainerHigh,
        ) {
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            MenuSection("音量（${bar.audioVolume}%）")
            Box(
                modifier = Modifier
                    .width(260.dp)
                    .padding(horizontal = 16.dp, vertical = 2.dp),
            ) {
                Slider(
                    value = bar.audioVolume.toFloat().coerceIn(0f, 100f),
                    onValueChange = { actions.onAudioVolume(it.roundToInt().coerceIn(0, 100)) },
                    valueRange = 0f..100f,
                    enabled = bar.audioAvailable,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
            if (!bar.audioAvailable) {
                Text(
                    text = "当前会话不可用远端声音（被控端未开启音频转发）",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 16.dp, vertical = 2.dp),
                )
            }
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            MenuSection("输入灵敏度（触控板 / 锁定）")
            SensitivityItem("低 · 0.7×", 0.7f, bar, actions) { open = false }
            SensitivityItem("标准 · 1.0×", 1.0f, bar, actions) { open = false }
            SensitivityItem("高 · 1.4×", 1.4f, bar, actions) { open = false }
            if (!bar.pointerAvailable) {
                Text(
                    text = "锁定模式需要外接鼠标",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
                )
            }
            HorizontalDivider(Modifier.padding(vertical = 4.dp))
            MenuCheckItem(
                label = "重置缩放（${(bar.zoom * 100).toInt()}%）",
                selected = false,
                enabled = bar.zoom > 1.001f,
                icon = Icons.Rounded.RestartAlt,
                onClick = {
                    open = false
                    actions.onResetZoom()
                },
            )
            MenuCheckItem(
                label = if (bar.recording) "停止性能记录" else "开始性能记录",
                selected = bar.recording,
                icon = if (bar.recording) Icons.Rounded.Stop else Icons.Rounded.FiberManualRecord,
                tint = if (bar.recording) LocalRt.current.danger else null,
                onClick = {
                    open = false
                    actions.onToggleRecording()
                },
            )
            MenuCheckItem(
                label = "操作手势",
                selected = false,
                icon = Icons.Rounded.HelpOutline,
                onClick = {
                    open = false
                    showHelp = true
                },
            )
        }
    }
    if (showHelp) {
        GestureHelpDialog(onDismiss = { showHelp = false })
    }
}

@Composable
private fun MenuSection(text: String) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 4.dp),
    )
}

@Composable
private fun MenuCheckItem(
    label: String,
    selected: Boolean,
    onClick: () -> Unit,
    enabled: Boolean = true,
    icon: ImageVector? = null,
    tint: Color? = null,
) {
    DropdownMenuItem(
        text = {
            Text(
                text = label,
                style = MaterialTheme.typography.bodyMedium,
                color = if (enabled) {
                    MaterialTheme.colorScheme.onSurface
                } else {
                    MaterialTheme.colorScheme.onSurface.copy(alpha = 0.38f)
                },
            )
        },
        leadingIcon = {
            when {
                icon != null -> Icon(
                    imageVector = icon,
                    contentDescription = null,
                    tint = tint ?: MaterialTheme.colorScheme.onSurfaceVariant,
                )

                selected -> Icon(
                    imageVector = Icons.Rounded.Check,
                    contentDescription = "已选中",
                    tint = MaterialTheme.colorScheme.primary,
                )

                else -> Spacer(Modifier.width(24.dp))
            }
        },
        enabled = enabled,
        onClick = onClick,
    )
}

@Composable
private fun SensitivityItem(
    label: String,
    value: Float,
    bar: SessionBarState,
    actions: SessionBarActions,
    onDone: () -> Unit,
) {
    val selected = abs(bar.sensitivity - value) < 0.01f
    MenuCheckItem(
        label = label,
        selected = selected,
        onClick = {
            onDone()
            actions.onSensitivity(value)
        },
    )
}

/** 操作手势说明（含工具栏唤出 / 拖动说明），供「更多 → 操作手势」与首次提示卡复用。 */
@Composable
fun GestureHelpContent(modifier: Modifier = Modifier) {
    Column(
        modifier = modifier,
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        GestureGroup(
            title = "触控（默认）",
            lines = listOf(
                "单指点按 = 左键 · 拖动 = 左键拖动 · 长按 = 右键",
                "双指上下滑 = 滚轮 · 双指轻点 = 右键",
                "双指捏合 = 本机缩放 / 平移",
            ),
        )
        GestureGroup(
            title = "触控板",
            lines = listOf(
                "单指拖动 = 移动虚拟光标 · 单指点按 = 左键",
                "长按 / 双指点按 = 右键 · 三指点按 = 中键",
                "双指拖动 = 滚轮",
            ),
        )
        GestureGroup(
            title = "指针锁定",
            lines = listOf(
                "外接鼠标被捕获后相对移动，按 Esc 或经工具条退出",
                "触摸仍按绝对位置工作",
            ),
        )
        GestureGroup(
            title = "外接鼠标 / 触控板",
            lines = listOf("悬停移动 · 左 / 右 / 中键 · 竖向与横向滚轮"),
        )
        GestureGroup(
            title = "工具条与更多",
            lines = listOf(
                "无操作 6 秒后自动隐藏；轻点右下角悬浮胶囊或按系统返回键唤出",
                "悬浮胶囊可拖动（位置会记住）",
                "「更多」里可调音量、灵敏度、性能记录，并再次查看本说明",
            ),
        )
    }
}

/** 操作手势说明弹窗（原设备页底部的手势卡收进会话内「更多」菜单）。 */
@Composable
fun GestureHelpDialog(onDismiss: () -> Unit) {
    RtDialog(
        icon = Icons.Rounded.HelpOutline,
        title = "操作手势",
        confirmLabel = "知道了",
        dismissLabel = null,
        tone = RtTone.Neutral,
        onConfirm = onDismiss,
        onDismiss = onDismiss,
    ) {
        GestureHelpContent(
            modifier = Modifier
                .heightIn(max = 380.dp)
                .verticalScroll(rememberScrollState()),
        )
    }
}

/** 首次进入会话页的操作提示卡（只覆盖卡片自身区域，不阻塞卡片外的远端点击）。 */
@Composable
fun SessionHintCard(
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val rt = LocalRt.current
    Surface(
        modifier = modifier.widthIn(max = 460.dp),
        shape = RoundedCornerShape(22.dp),
        color = rt.glassStrong,
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder),
        shadowElevation = 14.dp,
    ) {
        Column(
            modifier = Modifier.padding(horizontal = 18.dp, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                IconTile(
                    icon = Icons.Rounded.HelpOutline,
                    size = 38.dp,
                    iconSize = 19.dp,
                    container = MaterialTheme.colorScheme.primary.copy(alpha = 0.22f),
                    tint = MaterialTheme.colorScheme.primary,
                )
                Spacer(Modifier.width(10.dp))
                Text(
                    text = "会话手势速览",
                    style = MaterialTheme.typography.titleMedium,
                    color = Color.White,
                )
            }
            GestureGroup(
                title = "触摸",
                lines = listOf(
                    "点按 = 左键 · 拖动 = 拖拽 · 长按 = 右键",
                    "双指滑动 = 滚轮 · 双指轻点 = 右键 · 捏合 = 本机缩放",
                ),
            )
            GestureGroup(
                title = "工具栏",
                lines = listOf(
                    "6 秒无操作自动隐藏：轻点悬浮胶囊或按系统返回键唤出（胶囊可拖动）",
                    "底部工具条可切换触控 / 触控板 / 锁定、画质与帧率",
                ),
            )
            GestureGroup(
                title = "更多",
                lines = listOf("音量、灵敏度、性能记录与完整手势说明都在「更多」菜单里"),
            )
            PrimaryButton(
                text = "知道了",
                onClick = onDismiss,
                modifier = Modifier.align(Alignment.End),
            )
        }
    }
}

@Composable
private fun GestureGroup(title: String, lines: List<String>) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(
            text = title,
            style = MaterialTheme.typography.labelLarge,
            color = MaterialTheme.colorScheme.primary,
        )
        lines.forEach { line ->
            Row(verticalAlignment = Alignment.Top) {
                Box(
                    modifier = Modifier
                        .padding(top = 6.dp, end = 8.dp)
                        .size(4.dp)
                        .clip(CircleShape)
                        .background(MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.6f)),
                )
                Text(
                    text = line,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
    }
}

// ── 会话统计卡片 ────────────────────────────────────────────────────────────

private const val UNKNOWN_VALUE = "—"

/**
 * 可开合的会话统计 HUD（点标题栏折叠 / 展开）。
 *
 * 对齐桌面端会话角标：
 * - 头部：图标 + 标题 +（记录中徽标）+ 会话时长 + 折叠箭头；
 * - 首屏三块核心指标砖（延迟按档位上色 / 实测帧率 / 码率）+ 右对齐的摘要读数行；
 * - 「展开详细遥测」按组展开半透明面板：链路 / 被控端 / 本端·解码，每行并排两对标签-值。
 */
@Composable
fun SessionStatsCard(
    state: ControllerState,
    frameWidth: Int,
    frameHeight: Int,
    displayWidth: Int,
    displayHeight: Int,
    display: Int,
    displayCount: Int,
    cursor: Int,
    zoom: Float,
    inputMode: InputMode,
    sessionSecs: Long,
    recording: Boolean,
    recordingFile: File?,
    audioEnabled: Boolean,
    onToggleRecording: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val rt = LocalRt.current
    var expanded by rememberSaveable { mutableStateOf(true) }
    var detailed by rememberSaveable { mutableStateOf(false) }
    val screenWidth = LocalConfiguration.current.screenWidthDp.dp
    val panelWidth = (screenWidth - 24.dp).coerceIn(292.dp, 420.dp)

    Surface(
        modifier = modifier.width(panelWidth),
        shape = RoundedCornerShape(20.dp),
        color = rt.glassStrong,
        contentColor = Color.White,
        border = BorderStroke(1.dp, rt.glassBorder),
        shadowElevation = 10.dp,
    ) {
        Column(modifier = Modifier.padding(horizontal = 14.dp, vertical = 10.dp)) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clip(RoundedCornerShape(10.dp))
                    .clickable { expanded = !expanded }
                    .padding(vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(
                    imageVector = Icons.Rounded.BarChart,
                    contentDescription = null,
                    tint = MaterialTheme.colorScheme.primary,
                    modifier = Modifier.size(18.dp),
                )
                Spacer(Modifier.width(6.dp))
                Text(
                    text = "会话统计",
                    style = MaterialTheme.typography.titleSmall,
                    color = Color.White,
                    modifier = Modifier.weight(1f),
                )
                if (recording) {
                    RecordingBadge()
                    Spacer(Modifier.width(6.dp))
                }
                if (sessionSecs > 0) {
                    Text(
                        text = formatDuration(sessionSecs),
                        style = MaterialTheme.typography.labelSmall.merge(TabularNums),
                        color = Color.White.copy(alpha = 0.55f),
                    )
                    Spacer(Modifier.width(6.dp))
                }
                Icon(
                    imageVector = if (expanded) {
                        Icons.Rounded.KeyboardArrowUp
                    } else {
                        Icons.Rounded.KeyboardArrowDown
                    },
                    contentDescription = if (expanded) "收起" else "展开",
                    tint = Color.White.copy(alpha = 0.7f),
                    modifier = Modifier.size(20.dp),
                )
            }
            if (expanded) {
                Spacer(Modifier.height(8.dp))
                // 头部固定，内容区按视口高度限高滚动（预留顶部状态栏与底部控制坞）：详细遥测
                // 在矮屏（横屏手机）上也不会把卡片顶出屏幕或盖住底部控制坞。
                val screenHeight = LocalConfiguration.current.screenHeightDp.dp
                val maxStatsHeight = (screenHeight - 300.dp).coerceAtLeast(120.dp)
                Column(
                    modifier = Modifier
                        .heightIn(max = maxStatsHeight)
                        .verticalScroll(rememberScrollState()),
                ) {
                    val (kbpsValue, kbpsUnit) = bitrateParts(state.kbps)
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        MetricTile(
                            label = "延迟",
                            value = state.latencyMs?.toString() ?: UNKNOWN_VALUE,
                            unit = if (state.latencyMs != null) "ms" else "",
                            valueColor = latencyValueColor(state.latencyMs, rt),
                            modifier = Modifier.weight(1f),
                        )
                        MetricTile(
                            label = "实测帧率",
                            value = if (state.isActiveSession) "${state.fps}" else UNKNOWN_VALUE,
                            unit = if (state.isActiveSession) "fps" else "",
                            valueColor = Color.White,
                            modifier = Modifier.weight(1f),
                        )
                        MetricTile(
                            label = "码率",
                            value = kbpsValue,
                            unit = kbpsUnit,
                            valueColor = Color.White,
                            modifier = Modifier.weight(1f),
                        )
                    }
                    Spacer(Modifier.height(10.dp))
                    StatLine("路径", pathText(state.path))
                    StatLine("编码", codecText(state.codec))
                    StatLine("画面", if (frameWidth > 0) "${frameWidth}×${frameHeight}" else UNKNOWN_VALUE)
                    StatLine(
                        "显示器",
                        displaySummary(display, displayCount, displayWidth, displayHeight, zoom),
                    )
                    StatLine("输入", inputModeText(inputMode))
                    StatLine("光标", cursorText(cursor))
                    StatLine(
                        "音频",
                        when {
                            !state.audioAvailable -> "不可用"
                            audioEnabled -> "播放中"
                            else -> "已静音"
                        },
                    )

                    Spacer(Modifier.height(6.dp))
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .clickable { detailed = !detailed }
                            .padding(vertical = 5.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(
                            imageVector = Icons.Rounded.Tune,
                            contentDescription = null,
                            tint = Color.White.copy(alpha = 0.6f),
                            modifier = Modifier.size(15.dp),
                        )
                        Spacer(Modifier.width(6.dp))
                        Text(
                            text = if (detailed) "收起详细遥测" else "展开详细遥测（链路 / 被控端 / 解码）",
                            style = MaterialTheme.typography.labelSmall,
                            color = Color.White.copy(alpha = 0.72f),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.weight(1f),
                        )
                        Icon(
                            imageVector = if (detailed) {
                                Icons.Rounded.KeyboardArrowUp
                            } else {
                                Icons.Rounded.KeyboardArrowDown
                            },
                            contentDescription = null,
                            tint = Color.White.copy(alpha = 0.6f),
                            modifier = Modifier.size(18.dp),
                        )
                    }
                    if (detailed) {
                        Spacer(Modifier.height(2.dp))
                        TelemetryPanel("链路", linkTelemetryRows(state))
                        Spacer(Modifier.height(6.dp))
                        TelemetryPanel("被控端", hostTelemetryRows(state))
                        Spacer(Modifier.height(6.dp))
                        TelemetryPanel(
                            "本端 / 解码",
                            localTelemetryRows(
                                state = state,
                                frameWidth = frameWidth,
                                frameHeight = frameHeight,
                                displayWidth = displayWidth,
                                displayHeight = displayHeight,
                                zoom = zoom,
                                cursor = cursor,
                                inputMode = inputMode,
                                audioEnabled = audioEnabled,
                            ),
                        )
                    }

                    HorizontalDivider(
                        modifier = Modifier.padding(top = 10.dp, bottom = 8.dp),
                        color = Color.White.copy(alpha = 0.1f),
                    )
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clip(RoundedCornerShape(10.dp))
                            .clickable(onClick = onToggleRecording)
                            .padding(vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(
                            imageVector = if (recording) {
                                Icons.Rounded.Stop
                            } else {
                                Icons.Rounded.FiberManualRecord
                            },
                            contentDescription = null,
                            tint = if (recording) rt.danger else Color.White.copy(alpha = 0.85f),
                            modifier = Modifier.size(16.dp),
                        )
                        Spacer(Modifier.width(8.dp))
                        Column(Modifier.weight(1f)) {
                            Text(
                                text = if (recording) "停止性能记录" else "开始性能记录",
                                style = MaterialTheme.typography.labelMedium,
                                color = Color.White,
                            )
                            if (recording) {
                                Text(
                                    text = recordingFile?.name ?: UNKNOWN_VALUE,
                                    style = MaterialTheme.typography.labelSmall,
                                    color = Color.White.copy(alpha = 0.55f),
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis,
                                )
                            }
                        }
                    }
                }
            }
        }
    }
}

/** 核心指标砖：小标签在上、大数字 + 单位在下（单位贴数字基线）。 */
@Composable
private fun MetricTile(
    label: String,
    value: String,
    unit: String,
    valueColor: Color,
    modifier: Modifier = Modifier,
) {
    Column(
        modifier = modifier
            .clip(RoundedCornerShape(12.dp))
            .background(Color.White.copy(alpha = 0.07f))
            .padding(horizontal = 10.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = Color.White.copy(alpha = 0.55f),
            maxLines = 1,
        )
        Row(verticalAlignment = Alignment.Bottom) {
            Text(
                text = value,
                style = MaterialTheme.typography.titleLarge.merge(TabularNums),
                color = valueColor,
                maxLines = 1,
            )
            if (unit.isNotEmpty()) {
                Text(
                    text = unit,
                    style = MaterialTheme.typography.labelSmall,
                    color = Color.White.copy(alpha = 0.55f),
                    maxLines = 1,
                    modifier = Modifier.padding(start = 3.dp, bottom = 4.dp),
                )
            }
        }
    }
}

/** 摘要读数行：标签靠左、值靠右（等宽数字），扫一眼就能对上数值。 */
@Composable
private fun StatLine(label: String, value: String) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(vertical = 2.5.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = Color.White.copy(alpha = 0.52f),
            modifier = Modifier.width(72.dp),
        )
        Text(
            text = value,
            style = MaterialTheme.typography.labelSmall.merge(TabularNums),
            color = Color.White.copy(alpha = 0.92f),
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
            textAlign = TextAlign.End,
            modifier = Modifier.weight(1f),
        )
    }
}

/** 详细遥测面板：半透明浅底 + 细描边 + 强调色竖条标题，行内并排两对「标签 → 值」。 */
@Composable
private fun TelemetryPanel(title: String, rows: List<Pair<String, String>>) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .clip(RoundedCornerShape(12.dp))
            .background(Color.White.copy(alpha = 0.055f))
            .padding(horizontal = 10.dp, vertical = 8.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(
                modifier = Modifier
                    .width(3.dp)
                    .height(11.dp)
                    .clip(RoundedCornerShape(2.dp))
                    .background(MaterialTheme.colorScheme.primary),
            )
            Spacer(Modifier.width(5.dp))
            Text(
                text = title,
                style = MaterialTheme.typography.labelMedium,
                color = Color.White,
            )
        }
        rows.chunked(2).forEach { pair ->
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                pair.forEach { (label, value) ->
                    Row(
                        modifier = Modifier.weight(1f),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            text = label,
                            style = MaterialTheme.typography.labelSmall,
                            color = Color.White.copy(alpha = 0.5f),
                            maxLines = 1,
                        )
                        Spacer(Modifier.weight(1f))
                        Spacer(Modifier.width(6.dp))
                        Text(
                            text = value,
                            style = MaterialTheme.typography.labelSmall.merge(TabularNums),
                            color = Color.White.copy(alpha = 0.9f),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            textAlign = TextAlign.End,
                        )
                    }
                }
                if (pair.size == 1) {
                    Spacer(Modifier.weight(1f))
                }
            }
        }
    }
}

// ── 统计行数据 ──────────────────────────────────────────────────────────────

private fun latencyValueColor(ms: Int?, rt: RtPalette): Color = when {
    ms == null -> Color.White.copy(alpha = 0.55f)
    ms < 60 -> rt.success
    ms < 150 -> rt.warning
    else -> rt.danger
}

private fun kbpsText(kbps: Int?): String {
    if (kbps == null) return UNKNOWN_VALUE
    val (value, unit) = bitrateParts(kbps)
    return if (unit.isEmpty()) value else "$value $unit"
}

private fun msText(value: Int?): String = value?.let { "$it ms" } ?: UNKNOWN_VALUE

private fun perSecText(value: Int?): String = value?.let { "$it/s" } ?: UNKNOWN_VALUE

private fun yesNoText(value: Boolean?): String = when (value) {
    true -> "是"
    false -> "否"
    null -> UNKNOWN_VALUE
}

private fun textOrDash(value: String?): String = value?.takeIf { it.isNotBlank() } ?: UNKNOWN_VALUE

private fun gpuFlag(gpu: Boolean?): String = when (gpu) {
    true -> "GPU 零拷贝"
    false -> "CPU"
    null -> UNKNOWN_VALUE
}

private fun displaySummary(
    display: Int,
    displayCount: Int,
    width: Int,
    height: Int,
    zoom: Float,
): String {
    val parts = mutableListOf("第 ${display + 1}${if (displayCount > 1) " / $displayCount" else ""} 台")
    if (width > 0 && height > 0) parts.add("${width}×${height}")
    parts.add("缩放 ${(zoom * 100).toInt()}%")
    return parts.joinToString(" · ")
}

private fun formatDuration(secs: Long): String = when {
    secs < 60 -> "${secs}s"
    secs < 3600 -> "${secs / 60}m ${secs % 60}s"
    else -> "${secs / 3600}h ${(secs % 3600) / 60}m"
}

private fun linkTelemetryRows(state: ControllerState): List<Pair<String, String>> {
    val transport = state.transportRto?.let { rto ->
        val fast = state.transportFastRetransmit?.let { " · 快重传 $it" }.orEmpty()
        "RTO $rto$fast"
    } ?: UNKNOWN_VALUE
    return listOf(
        "延迟" to msText(state.latencyMs),
        "抖动" to msText(state.jitterMs),
        "解码" to msText(state.decodeMs),
        "端到端" to msText(state.e2eMs),
        "上屏" to msText(state.presentMs),
        "解出帧" to perSecText(state.decodeFrames),
        "丢帧" to perSecText(state.decodeDropped),
        "收包" to perSecText(state.decodePackets),
        "补丁" to perSecText(state.decodePatches),
        "积压" to (state.decodeBacklog?.let { "$it 帧" } ?: UNKNOWN_VALUE),
        "重传" to transport,
        "乱序" to (state.transportOutOfOrder?.toString() ?: UNKNOWN_VALUE),
    )
}

private fun hostTelemetryRows(state: ControllerState): List<Pair<String, String>> {
    val queue = if (state.hostOutQueueDepth != null || state.hostOutQueueSkips != null) {
        "${state.hostOutQueueDepth ?: 0} 帧 / ${state.hostOutQueueSkips ?: 0}/s"
    } else {
        UNKNOWN_VALUE
    }
    return listOf(
        "采集" to textOrDash(state.hostCapture),
        "编码器" to textOrDash(state.hostEncoder),
        "GPU 采集" to gpuFlag(state.hostGpuCapture),
        "GPU 编码" to gpuFlag(state.hostGpuEncode),
        "原生分辨率" to yesNoText(state.hostNative),
        "采集耗时" to (
            state.hostCaptureUs?.let { String.format(Locale.US, "%.1f ms", it / 1000f) }
                ?: UNKNOWN_VALUE
            ),
        "编码耗时" to msText(state.hostEncodeMs),
        "编码帧率" to (state.hostFps?.let { "$it fps" } ?: UNKNOWN_VALUE),
        "出码码率" to kbpsText(state.hostSentKbps),
        "目标码率" to kbpsText(state.hostBitrateKbps),
        "关键帧" to perSecText(state.hostKeyframes),
        "变化面积" to (
            state.hostChangedPermille?.let { String.format(Locale.US, "%.1f%%", it / 10f) }
                ?: UNKNOWN_VALUE
            ),
        "补丁模式" to yesNoText(state.hostPatchMode),
        "队列 / 跳过" to queue,
    )
}

@Suppress("LongParameterList")
private fun localTelemetryRows(
    state: ControllerState,
    frameWidth: Int,
    frameHeight: Int,
    displayWidth: Int,
    displayHeight: Int,
    zoom: Float,
    cursor: Int,
    inputMode: InputMode,
    audioEnabled: Boolean,
): List<Pair<String, String>> = listOf(
    "解码后端" to textOrDash(state.decodeBackend),
    "硬件解码" to yesNoText(state.decodeHardware),
    "帧率上限" to (state.targetFps?.let { "$it fps" } ?: UNKNOWN_VALUE),
    "编码帧" to if (frameWidth > 0) "${frameWidth}×${frameHeight}" else UNKNOWN_VALUE,
    "显示尺寸" to if (displayWidth > 0) "${displayWidth}×${displayHeight}" else UNKNOWN_VALUE,
    "缩放" to "${(zoom * 100).toInt()}%",
    "输入模式" to inputModeText(inputMode),
    "光标" to cursorText(cursor),
    "音频" to when {
        !state.audioAvailable -> "不可用"
        audioEnabled -> "播放中"
        else -> "已静音"
    },
)

// ── 文案 / 格式化 ───────────────────────────────────────────────────────────

private fun statusLine(state: ControllerState): String {
    val parts = mutableListOf<String>()
    if (!state.isActiveSession) parts.add(connectionText(state))
    state.path?.let { parts.add(pathText(it)) }
    if (state.isActiveSession || state.fps > 0) parts.add("${state.fps} fps")
    state.latencyMs?.let { parts.add("$it ms") }
    if (state.isActiveSession || state.kbps > 0) parts.add(kbpsText(state.kbps))
    return parts.joinToString(" · ")
}

private fun inputModeText(mode: InputMode): String = when (mode) {
    InputMode.Touch -> "触控"
    InputMode.Trackpad -> "触控板"
    InputMode.Lock -> "锁定"
}

/** 码率拆成「数值 + 单位」，供指标砖分字号排版。 */
private fun bitrateParts(kbps: Int): Pair<String, String> = when {
    kbps <= 0 -> "—" to ""
    kbps >= 1000 -> String.format(Locale.US, "%.1f", kbps / 1000f) to "Mbps"
    else -> "$kbps" to "kbps"
}
