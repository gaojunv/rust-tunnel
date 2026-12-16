package com.rusttunnel.controller.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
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
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.input.InputMode
import com.rusttunnel.controller.model.ControllerState
import com.rusttunnel.controller.model.RemoteDisplay
import java.io.File
import kotlin.math.abs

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
)

/** 顶部浮动状态胶囊：断开、目标名、连接状态（路径 / fps / 延迟）与记录标识。 */
@Composable
fun SessionStatusPill(
    state: ControllerState,
    recording: Boolean,
    onDisconnect: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Box(modifier.statusBarsPadding()) {
        Surface(
            shape = RoundedCornerShape(50),
            color = Color(0xC4111820),
            contentColor = Color.White,
            shadowElevation = 4.dp,
        ) {
            Row(
                modifier = Modifier.padding(horizontal = 10.dp, vertical = 6.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                ToolChip(label = "断开", onClick = onDisconnect)
                Column(modifier = Modifier.padding(horizontal = 2.dp)) {
                    Text(
                        text = state.target?.takeIf { it.isNotBlank() } ?: "远程会话",
                        style = MaterialTheme.typography.titleSmall,
                        fontWeight = FontWeight.SemiBold,
                        color = Color.White,
                    )
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        StatusDot(
                            if (state.isActiveSession) Color(0xFF4ADE80) else connectionColor(state),
                        )
                        Spacer(Modifier.width(6.dp))
                        Text(
                            text = statusLine(state),
                            style = MaterialTheme.typography.labelSmall,
                            color = Color.White.copy(alpha = 0.72f),
                        )
                    }
                }
                if (recording) {
                    Spacer(Modifier.width(8.dp))
                    RecordingBadge()
                }
            }
        }
    }
}

/** 「● 记录中」小标识（顶部胶囊与统计卡片共用）。 */
@Composable
fun RecordingBadge(modifier: Modifier = Modifier) {
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(50),
        color = Color(0x33F87171),
        contentColor = Color(0xFFFCA5A5),
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            StatusDot(Color(0xFFF87171))
            Spacer(Modifier.width(5.dp))
            Text("记录中", style = MaterialTheme.typography.labelSmall)
        }
    }
}

/** 工具栏隐藏时浮现的小胶囊，点一下唤出顶部/底部工具条。 */
@Composable
fun ChromeRevealPill(
    onReveal: () -> Unit,
    modifier: Modifier = Modifier,
) {
    Surface(
        modifier = modifier.clickable(onClick = onReveal),
        shape = RoundedCornerShape(50),
        color = Color(0xB3111820),
        contentColor = Color.White,
        shadowElevation = 4.dp,
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 14.dp, vertical = 7.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text("☰", style = MaterialTheme.typography.labelLarge)
            Spacer(Modifier.width(6.dp))
            Text(
                text = "工具栏",
                style = MaterialTheme.typography.labelLarge,
                color = Color.White.copy(alpha = 0.85f),
            )
        }
    }
}

/**
 * 底部浮动控制条。
 *
 * - 第一行：画质 / 帧率 / 显示器；
 * - 第二行：输入模式 / 声音开关 / 键盘 / 剪贴板 / 锁屏 / 统计 / 重置缩放 / 更多（灵敏度 + 性能记录）；
 * - 宽屏一行排开，窄屏两行各自横向滚动；外框圆角半透明，不贴满整宽。
 */
@Composable
fun SessionControlBar(
    bar: SessionBarState,
    actions: SessionBarActions,
    modifier: Modifier = Modifier,
) {
    Surface(
        modifier = modifier
            .imePadding()
            .navigationBarsPadding()
            .padding(horizontal = 12.dp)
            .padding(bottom = 10.dp)
            .widthIn(max = 1340.dp),
        shape = RoundedCornerShape(18.dp),
        color = Color(0xDD0E141C),
        contentColor = Color.White,
        shadowElevation = 8.dp,
    ) {
        BoxWithConstraints(modifier = Modifier.padding(horizontal = 10.dp, vertical = 8.dp)) {
            if (maxWidth >= 760.dp) {
                Row(
                    modifier = Modifier.horizontalScroll(rememberScrollState()),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    QualityFrameDisplay(bar, actions)
                    GroupDivider()
                    InputAndTools(bar, actions)
                }
            } else {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Row(
                        modifier = Modifier.horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        QualityFrameDisplay(bar, actions)
                    }
                    Row(
                        modifier = Modifier.horizontalScroll(rememberScrollState()),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        InputAndTools(bar, actions)
                    }
                }
            }
        }
    }
}

@Composable
private fun QualityFrameDisplay(bar: SessionBarState, actions: SessionBarActions) {
    // 画质档位与引擎约定：1=流畅、0=均衡、2=高清。
    Segmented(
        labels = listOf("流畅", "均衡", "高清"),
        selected = when (bar.quality) {
            1 -> 0
            2 -> 2
            else -> 1
        },
        onSelect = { index ->
            actions.onQuality(
                when (index) {
                    0 -> 1
                    2 -> 2
                    else -> 0
                },
            )
        },
    )
    Spacer(Modifier.width(6.dp))
    Segmented(
        labels = listOf("30 fps", "60 fps"),
        selected = if (bar.frameRate >= 60) 1 else 0,
        onSelect = { actions.onFrameRate(if (it == 0) 30 else 60) },
    )
    Spacer(Modifier.width(6.dp))
    DisplayMenu(bar, actions)
}

@Composable
private fun InputAndTools(bar: SessionBarState, actions: SessionBarActions) {
    val modeIndex = when (bar.inputMode) {
        InputMode.Touch -> 0
        InputMode.Trackpad -> 1
        InputMode.Lock -> 2
    }
    Segmented(
        labels = listOf("触控", "触控板", "锁定"),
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
    if (!bar.pointerAvailable) {
        Text(
            text = "需外接鼠标",
            style = MaterialTheme.typography.labelSmall,
            color = Color.White.copy(alpha = 0.45f),
            modifier = Modifier.padding(end = 8.dp),
        )
    }
    ToolChip(
        label = if (bar.audioEnabled) "声音" else "静音",
        selected = bar.audioEnabled,
        enabled = bar.audioAvailable,
        onClick = actions.onToggleAudio,
    )
    ToolChip(label = "键盘", onClick = actions.onKeyboard)
    ToolChip(label = "发送剪贴板", onClick = actions.onSendClipboard)
    ToolChip(label = "请求剪贴板", onClick = actions.onRequestClipboard)
    ToolChip(label = "锁屏", onClick = actions.onLockScreen)
    ToolChip(
        label = "统计",
        selected = bar.statsVisible,
        onClick = actions.onToggleStats,
    )
    ToolChip(
        label = "重置缩放",
        enabled = bar.zoom > 1.001f,
        onClick = actions.onResetZoom,
    )
    MoreMenu(bar, actions)
}

@Composable
private fun DisplayMenu(bar: SessionBarState, actions: SessionBarActions) {
    var open by remember { mutableStateOf(false) }
    val items = bar.displays.ifEmpty { listOf(RemoteDisplay(bar.display, 0, 0, true)) }
    Box {
        ToolChip(
            label = "显示器 ${bar.display + 1}/${items.size}",
            onClick = { open = true },
        )
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            items.forEach { item ->
                DropdownMenuItem(
                    text = { Text(item.label) },
                    trailingIcon = { if (item.id == bar.display) Text("✓") },
                    onClick = {
                        open = false
                        actions.onSelectDisplay(item.id)
                    },
                )
            }
        }
    }
}

/** 「更多」菜单：触控板/锁定灵敏度 + 性能记录开关。 */
@Composable
private fun MoreMenu(bar: SessionBarState, actions: SessionBarActions) {
    var open by remember { mutableStateOf(false) }
    Box {
        ToolChip(
            label = if (bar.recording) "更多 · 记录中" else "更多",
            selected = bar.recording,
            onClick = { open = true },
        )
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            Text(
                text = "输入灵敏度（触控板 / 锁定）",
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(horizontal = 16.dp, vertical = 6.dp),
            )
            SensitivityItem("低（0.7×）", 0.7f, bar, actions) { open = false }
            SensitivityItem("中（1.0×）", 1.0f, bar, actions) { open = false }
            SensitivityItem("高（1.4×）", 1.4f, bar, actions) { open = false }
            if (!bar.pointerAvailable) {
                Text(
                    text = "提示：锁定模式需要外接鼠标",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier.padding(horizontal = 16.dp, vertical = 6.dp),
                )
            }
            HorizontalDivider()
            DropdownMenuItem(
                text = { Text(if (bar.recording) "停止性能记录" else "开始性能记录") },
                onClick = {
                    open = false
                    actions.onToggleRecording()
                },
            )
        }
    }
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
    DropdownMenuItem(
        text = { Text(if (selected) "✓ $label" else label) },
        onClick = {
            onDone()
            actions.onSensitivity(value)
        },
    )
}

/** 通用分段按钮行（用 [ToolChip] 渲染，选中项高亮）。 */
@Composable
private fun Segmented(
    labels: List<String>,
    selected: Int,
    enabled: (Int) -> Boolean = { true },
    onSelect: (Int) -> Unit,
) {
    Row(verticalAlignment = Alignment.CenterVertically) {
        labels.forEachIndexed { index, label ->
            ToolChip(
                label = label,
                selected = index == selected,
                enabled = enabled(index),
                onClick = { onSelect(index) },
            )
        }
    }
}

@Composable
private fun GroupDivider() {
    Box(
        modifier = Modifier
            .padding(horizontal = 6.dp)
            .width(1.dp)
            .height(18.dp)
            .background(Color.White.copy(alpha = 0.18f)),
    )
}

/**
 * 可开合的会话统计卡片（点标题栏折叠/展开）。
 *
 * 默认展开；是否显示由会话页的「统计」开关控制（默认隐藏）。
 */
@Composable
fun SessionStatsCard(
    state: ControllerState,
    frameWidth: Int,
    frameHeight: Int,
    displayWidth: Int,
    displayHeight: Int,
    display: Int,
    cursor: Int,
    zoom: Float,
    inputMode: InputMode,
    recording: Boolean,
    recordingFile: File?,
    audioEnabled: Boolean,
    onToggleRecording: () -> Unit,
    modifier: Modifier = Modifier,
) {
    var expanded by rememberSaveable { mutableStateOf(true) }
    Surface(
        modifier = modifier.widthIn(max = 380.dp),
        shape = RoundedCornerShape(12.dp),
        color = Color(0xDD0B1018),
        contentColor = Color.White,
        shadowElevation = 6.dp,
    ) {
        Column(modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .clickable { expanded = !expanded },
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(
                    text = "会话统计",
                    style = MaterialTheme.typography.labelMedium,
                    color = Color.White.copy(alpha = 0.7f),
                    modifier = Modifier.weight(1f),
                )
                RecordingBadgeVisible(recording)
                Spacer(Modifier.width(8.dp))
                Text(
                    text = if (expanded) "收起" else "展开",
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.primary,
                )
            }
            if (expanded) {
                Spacer(Modifier.height(4.dp))
                StatLine("画面", if (frameWidth > 0) "${frameWidth}×${frameHeight}" else "—")
                // 编码帧尺寸 vs 显示器物理尺寸：两者不同时输入坐标按后者换算，是排查光标
                // 落点偏移的第一现场。
                StatLine(
                    "显示器尺寸",
                    if (displayWidth > 0) "${displayWidth}×${displayHeight}" else "—",
                )
                StatLine("会话", sessionText(state))
                StatLine("编码", codecText(state.codec))
                StatLine("路径", pathText(state.path))
                StatLine("帧率", if (state.fps > 0) "${state.fps} fps" else "—")
                StatLine("码率", formatKbps(state.kbps))
                StatLine("延迟", state.latencyMs?.let { "$it ms" } ?: "—")
                StatLine("显示器", "${display + 1}")
                StatLine("缩放", "${(zoom * 100).toInt()}%")
                StatLine("光标", cursorText(cursor))
                StatLine("输入", inputModeText(inputMode))
                StatLine(
                    "音频",
                    when {
                        !state.audioAvailable -> "不可用"
                        audioEnabled -> "播放中"
                        else -> "已静音"
                    },
                )
                StatLine(
                    label = "记录",
                    value = if (recording) "记录中（点此停止）" else "关闭（点此开始）",
                    onClick = onToggleRecording,
                )
                if (recording) {
                    StatLine("文件", recordingFile?.name ?: "—")
                }
            }
        }
    }
}

/** 统计卡片标题行里只显示一个紧凑的「● 记录中」，避免复用过大的胶囊。 */
@Composable
private fun RecordingBadgeVisible(recording: Boolean) {
    if (!recording) return
    Row(verticalAlignment = Alignment.CenterVertically) {
        StatusDot(Color(0xFFF87171))
        Spacer(Modifier.width(4.dp))
        Text(
            text = "记录中",
            style = MaterialTheme.typography.labelSmall,
            color = Color(0xFFFCA5A5),
        )
    }
}

@Composable
private fun StatLine(
    label: String,
    value: String,
    onClick: (() -> Unit)? = null,
) {
    Row(
        modifier = Modifier.then(
            if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier,
        ),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = Color.White.copy(alpha = 0.6f),
            modifier = Modifier.width(52.dp),
        )
        Text(
            text = value,
            style = MaterialTheme.typography.labelSmall,
            color = Color.White,
        )
    }
}

private fun statusLine(state: ControllerState): String = buildString {
    append(if (state.isActiveSession) "已连接" else connectionText(state))
    state.path?.let { append(" · ").append(pathText(it)) }
    if (state.fps > 0) append(" · ").append(state.fps).append(" fps")
    state.latencyMs?.let { append(" · ").append(it).append(" ms") }
}

private fun inputModeText(mode: InputMode): String = when (mode) {
    InputMode.Touch -> "触控"
    InputMode.Trackpad -> "触控板"
    InputMode.Lock -> "锁定"
}

private fun formatKbps(kbps: Int): String = when {
    kbps <= 0 -> "—"
    kbps >= 1000 -> String.format(java.util.Locale.US, "%.1f Mbps", kbps / 1000f)
    else -> "$kbps kbps"
}
