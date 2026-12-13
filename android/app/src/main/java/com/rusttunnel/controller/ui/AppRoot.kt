package com.rusttunnel.controller.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationRail
import androidx.compose.material3.NavigationRailItem
import androidx.compose.material3.Scaffold
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import com.rusttunnel.controller.HostController
import com.rusttunnel.controller.model.PeerInfo

/**
 * 顶层导航（契约 §6）：
 * - 会话已建立 → [SessionScreen]（全屏，不显示导航壳）
 * - 自动启动中 → 启动占位（不要闪一下配置页）
 * - 宿主未启动 / 用户打开设置 → [ConfigScreen]
 * - 其余 → [DevicesScreen]
 *
 * 可用宽度 ≥ 840dp 时用 `NavigationRail` 承载「设备 / 设置」；
 * 紧凑屏保留单页流（设备页右上角进入设置，设置页可返回）。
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
                        snackbarHostState.showSnackbar("已接收远端剪贴板（${event.text.length} 字）")
                    }
                }

                is HostController.Event.SessionEnded ->
                    snackbarHostState.showSnackbar(
                        message = "会话已结束：${event.reason}",
                        withDismissAction = true,
                        duration = SnackbarDuration.Long,
                    )
            }
        }
    }

    BoxWithConstraints(Modifier.fillMaxSize()) {
        val expanded = maxWidth >= 840.dp
        val sessionActive = handle != 0L && state.isActiveSession

        Scaffold(
            modifier = Modifier.fillMaxSize(),
            snackbarHost = { SnackbarHost(snackbarHostState) },
            containerColor = MaterialTheme.colorScheme.background,
        ) { padding ->
            Box(Modifier.fillMaxSize()) {
                when {
                    // 会话全屏，导航壳完全隐藏。
                    sessionActive -> SessionScreen(modifier = Modifier.fillMaxSize())

                    // 自动启动中：占位，避免先闪出配置页再跳走。
                    handle == 0L && starting -> StartingPlaceholder()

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

                    // 平板：导航栏 + 内容区（设置用导航选中态，不进入全屏设置页）。
                    expanded -> Row(
                        modifier = Modifier
                            .padding(padding)
                            .fillMaxSize(),
                    ) {
                        NavigationRail(modifier = Modifier.fillMaxHeight()) {
                            Spacer(Modifier.height(12.dp))
                            NavigationRailItem(
                                selected = !showSettings,
                                onClick = { showSettings = false },
                                icon = { Icon(Icons.Default.Computer, contentDescription = "设备") },
                                label = { Text("设备") },
                            )
                            NavigationRailItem(
                                selected = showSettings,
                                onClick = { showSettings = true },
                                icon = { Icon(Icons.Default.Settings, contentDescription = "设置") },
                                label = { Text("设置") },
                            )
                        }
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
                                DevicesScreen(
                                    state = state,
                                    onOpenSettings = { showSettings = true },
                                    onRefresh = { HostController.refreshSnapshot() },
                                    expanded = true,
                                    selectedPeer = selectedPeer,
                                    onPeerSelected = { selectedPeer = it },
                                    modifier = Modifier.fillMaxSize(),
                                )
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

                    else -> DevicesScreen(
                        state = state,
                        onOpenSettings = { showSettings = true },
                        onRefresh = { HostController.refreshSnapshot() },
                        expanded = false,
                        selectedPeer = selectedPeer,
                        onPeerSelected = { selectedPeer = it },
                        modifier = Modifier
                            .padding(padding)
                            .fillMaxSize(),
                    )
                }
            }
        }
    }
}

/** 自动启动宿主的等待占位。 */
@Composable
private fun StartingPlaceholder() {
    Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.spacedBy(14.dp),
        ) {
            CircularProgressIndicator()
            Text(
                text = "正在启动宿主…",
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
            )
            Text(
                text = "已读取保存的配置，正在连接服务端",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

/** 通用确认对话框。 */
@Composable
fun ConfirmDialog(
    title: String,
    text: String,
    confirmLabel: String,
    onConfirm: () -> Unit,
    onDismiss: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(title) },
        text = { Text(text) },
        confirmButton = {
            TextButton(
                onClick = {
                    onDismiss()
                    onConfirm()
                },
            ) { Text(confirmLabel) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text("取消") }
        },
    )
}
