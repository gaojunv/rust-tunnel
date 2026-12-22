package com.rusttunnel.controller.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Computer
import androidx.compose.material.icons.rounded.ErrorOutline
import androidx.compose.material.icons.rounded.Settings
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Snackbar
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.HostController
import com.rusttunnel.controller.Prefs
import com.rusttunnel.controller.model.PeerInfo

/**
 * 顶层导航（契约 §6）：
 * - 会话已建立 → [SessionScreen]（全屏，不显示导航壳）
 * - 自动启动中 → 启动占位（不要闪一下配置页）
 * - 宿主未启动 / 用户打开设置 → [ConfigScreen]
 * - 其余 → [DevicesScreen]
 *
 * 可用宽度 ≥ 840dp 时左侧固定导航（品牌标 + 设备 / 设置）；紧凑屏保留单页流
 * （设备页右上角进入设置，设置页可返回）。
 */
@Composable
fun AppRoot() {
    val context = LocalContext.current
    val handle by HostController.handle.collectAsState()
    val state by HostController.state.collectAsState()
    val starting by HostController.starting.collectAsState()
    val snackbarHostState = remember { SnackbarHostState() }
    var showSettings by remember { mutableStateOf(false) }
    var selectedPeer by remember { mutableStateOf<PeerInfo?>(null) }

    LaunchedEffect(Unit) {
        var lastClipboard: String? = null
        HostController.events.collect { event ->
            when (event) {
                is HostController.Event.Info -> snackbarHostState.showSnackbar(event.message)
                is HostController.Event.Error -> snackbarHostState.showSnackbar(
                    message = "错误：${event.message}",
                    withDismissAction = true,
                    duration = SnackbarDuration.Long,
                )

                is HostController.Event.ClipboardReceived -> {
                    if (event.text.isEmpty()) {
                        snackbarHostState.showSnackbar("远端剪贴板为空")
                    } else {
                        copyTextToClipboard(context, event.text)
                        // 自动同步开启时静默写回（防刷屏）；手动拉取时同内容不重复提示。
                        val autoSync = Prefs(context).clipboardAutoSync
                        val changed = event.text != lastClipboard
                        lastClipboard = event.text
                        if (!autoSync && changed) {
                            snackbarHostState.showSnackbar("已接收远端剪贴板（${event.text.length} 字）")
                        }
                    }
                }

                is HostController.Event.SessionEnded ->
                    snackbarHostState.showSnackbar(
                        message = "会话已结束：${friendlyErrorText(event.reason) ?: event.reason}",
                        withDismissAction = true,
                        duration = SnackbarDuration.Long,
                    )
            }
        }
    }

    BoxWithConstraints(Modifier.fillMaxSize()) {
        val expanded = maxWidth >= 840.dp
        // 会话页显示条件：存在**焦点**活动会话（多开时只展示当前焦点那一场，其余在后台
        // 保持连接）；全部会话结束（焦点回到 none/ended）自动回设备页。
        val sessionActive = handle != 0L && state.isFocusedSessionActive

        Scaffold(
            modifier = Modifier.fillMaxSize(),
            snackbarHost = {
                SnackbarHost(snackbarHostState) { data ->
                    Snackbar(
                        snackbarData = data,
                        modifier = Modifier.padding(12.dp),
                        shape = RoundedCornerShape(16.dp),
                        containerColor = MaterialTheme.colorScheme.inverseSurface,
                        contentColor = MaterialTheme.colorScheme.inverseOnSurface,
                        actionColor = MaterialTheme.colorScheme.primary,
                        dismissActionContentColor = MaterialTheme.colorScheme.inverseOnSurface,
                    )
                }
            },
            containerColor = MaterialTheme.colorScheme.background,
        ) { padding ->
            when {
                // 会话全屏，导航壳完全隐藏。
                sessionActive -> SessionScreen(modifier = Modifier.fillMaxSize())

                // 自动启动中：占位，避免先闪出配置页再跳走。
                handle == 0L && starting -> StartingPlaceholder(
                    modifier = Modifier
                        .padding(padding)
                        .fillMaxSize(),
                )

                // 宿主未启动：直接进配置页。
                handle == 0L -> ConfigScreen(
                    running = false,
                    canGoBack = false,
                    onBack = { showSettings = false },
                    onStarted = { showSettings = false },
                    onStopped = { showSettings = false },
                    expanded = expanded,
                    modifier = Modifier
                        .padding(padding)
                        .fillMaxSize(),
                )

                // 平板：左侧导航 + 内容区。
                expanded -> Row(
                    modifier = Modifier
                        .padding(padding)
                        .fillMaxSize(),
                ) {
                    SideNav(
                        showSettings = showSettings,
                        onSelect = { showSettings = it },
                    )
                    Box(
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxHeight(),
                    ) {
                        if (showSettings) {
                            ConfigScreen(
                                running = true,
                                canGoBack = false,
                                onBack = { showSettings = false },
                                onStarted = { showSettings = false },
                                onStopped = { showSettings = false },
                                expanded = true,
                                modifier = Modifier.fillMaxSize(),
                            )
                        } else {
                            Column(Modifier.fillMaxSize()) {
                                ReconnectNoticeBar()
                                DevicesScreen(
                                    state = state,
                                    onOpenSettings = { showSettings = true },
                                    onRefresh = { HostController.refreshSnapshot() },
                                    expanded = true,
                                    selectedPeer = selectedPeer,
                                    onPeerSelected = { selectedPeer = it },
                                    modifier = Modifier
                                        .weight(1f)
                                        .fillMaxWidth(),
                                )
                            }
                        }
                    }
                }

                // 紧凑屏：设置是独立单页，可返回设备页。
                showSettings -> ConfigScreen(
                    running = true,
                    canGoBack = true,
                    onBack = { showSettings = false },
                    onStarted = { showSettings = false },
                    onStopped = { showSettings = false },
                    expanded = false,
                    modifier = Modifier
                        .padding(padding)
                        .fillMaxSize(),
                )

                else -> Column(
                    modifier = Modifier
                        .padding(padding)
                        .fillMaxSize(),
                ) {
                    ReconnectNoticeBar()
                    DevicesScreen(
                        state = state,
                        onOpenSettings = { showSettings = true },
                        onRefresh = { HostController.refreshSnapshot() },
                        expanded = false,
                        selectedPeer = selectedPeer,
                        onPeerSelected = { selectedPeer = it },
                        modifier = Modifier
                            .weight(1f)
                            .fillMaxWidth(),
                    )
                }
            }
        }
    }
}

/** 宽屏左侧固定导航：品牌标 + 设备 / 设置 两个入口。 */
@Composable
private fun SideNav(showSettings: Boolean, onSelect: (Boolean) -> Unit) {
    Row(Modifier.fillMaxHeight()) {
        Column(
            modifier = Modifier
                .width(96.dp)
                .fillMaxHeight()
                .background(MaterialTheme.colorScheme.surfaceContainerLowest)
                .padding(top = 20.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            BrandMark(size = 40.dp)
            Spacer(Modifier.height(28.dp))
            SideNavItem(
                icon = Icons.Rounded.Computer,
                label = "设备",
                selected = !showSettings,
                onClick = { onSelect(false) },
            )
            Spacer(Modifier.height(8.dp))
            SideNavItem(
                icon = Icons.Rounded.Settings,
                label = "设置",
                selected = showSettings,
                onClick = { onSelect(true) },
            )
        }
        Box(
            Modifier
                .width(1.dp)
                .fillMaxHeight()
                .background(LocalRt.current.hairline),
        )
    }
}

@Composable
private fun SideNavItem(
    icon: ImageVector,
    label: String,
    selected: Boolean,
    onClick: () -> Unit,
) {
    val tint = if (selected) {
        MaterialTheme.colorScheme.primary
    } else {
        MaterialTheme.colorScheme.onSurfaceVariant
    }
    Column(
        modifier = Modifier
            .width(72.dp)
            .clip(RoundedCornerShape(18.dp))
            .background(if (selected) LocalRt.current.accentSoft else androidx.compose.ui.graphics.Color.Transparent)
            .clickable(onClick = onClick)
            .padding(vertical = 10.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        Icon(icon, contentDescription = null, tint = tint, modifier = Modifier.size(24.dp))
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = tint,
            fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
        )
    }
}

/** 自动启动宿主的等待占位。 */
@Composable
private fun StartingPlaceholder(modifier: Modifier = Modifier) {
    Box(modifier, contentAlignment = Alignment.Center) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            BrandMark(size = 72.dp)
            Spacer(Modifier.height(10.dp))
            CircularProgressIndicator(
                modifier = Modifier.size(22.dp),
                strokeWidth = 2.5.dp,
            )
            Spacer(Modifier.height(2.dp))
            Text(
                text = "正在连接服务器",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
            )
            Text(
                text = "已读取保存的配置，正在启动控制通道",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                textAlign = TextAlign.Center,
            )
        }
    }
}

/** 通用确认对话框（危险操作：确认按钮用主题错误色，统一走 [RtDialog]）。 */
@Composable
fun ConfirmDialog(
    title: String,
    text: String,
    confirmLabel: String,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
) {
    RtDialog(
        icon = Icons.Rounded.ErrorOutline,
        title = title,
        message = text,
        confirmLabel = confirmLabel,
        tone = RtTone.Danger,
        onConfirm = {
            onDismiss()
            onConfirm()
        },
        onDismiss = onDismiss,
    )
}
